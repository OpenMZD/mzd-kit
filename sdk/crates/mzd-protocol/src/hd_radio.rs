// SPDX-License-Identifier: GPL-3.0-or-later
//! HD Radio on `/run/mzd/hal.sock`: `EvtHdRadio` and `CmdHdRadio` (`docs/PROTOCOL_V1.md` §6.17).
//!
//! Next to its analog sound a station can send up to eight digital channels. HD1 has the program of
//! the analog sound, HD2 to HD8 have others. The car's tuner receives them by itself and feeds the
//! amplifier directly: a Guest chooses the channel and shows what the tuner reports. To hear it,
//! choose [`MediaSource::Tuner`](crate::hal::MediaSource::Tuner) as well.

use crate::hal::{tlv_tags, AckStatus, ProtocolError, RadioBand, VehicleRegion};
use crate::tlv::{push_tlv_str, tlv_as_str, TlvIter};
use std::ops::RangeInclusive;

/// A station has at most HD1 to HD8.
pub const HD_CHANNELS: RangeInclusive<u8> = 1..=8;

impl VehicleRegion {
    /// Whether cars for this region have HD Radio. Like for the frequencies, an unknown region counts
    /// as North America.
    pub const fn has_hd_radio(self) -> bool {
        matches!(self, Self::NorthAmerica | Self::Unknown)
    }
}

/// What the tuner makes of HD Radio on the chosen station.
#[repr(u8)]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub enum HdRadioStatus {
    /// The tuner has not said anything about HD Radio; the car may not have it.
    #[default]
    Unknown = 0,
    Off = 1,
    /// The station is not in HD.
    Analog = 2,
    /// The station is in HD and the tuner tries to get its digital sound, which takes some seconds.
    /// Until then HD1 plays the analog sound; the other channels have none.
    Acquiring = 3,
    /// The digital sound is playing.
    Digital = 4,
    /// Like [`HdRadioStatus::Acquiring`], but the tuner has tried for a while: the reception is too
    /// weak. It keeps trying.
    Weak = 5,
}

impl TryFrom<u8> for HdRadioStatus {
    type Error = u8;
    fn try_from(v: u8) -> Result<Self, u8> {
        match v {
            0 => Ok(Self::Unknown),
            1 => Ok(Self::Off),
            2 => Ok(Self::Analog),
            3 => Ok(Self::Acquiring),
            4 => Ok(Self::Digital),
            5 => Ok(Self::Weak),
            other => Err(other),
        }
    }
}

/// HD Radio on the chosen station (`EvtHdRadio`); each event replaces everything.
///
/// Sent on every change and before the `Ack` of a `CmdGuestReady` that carries
/// [`GUEST_CAP_HD_RADIO`](crate::hal::GUEST_CAP_HD_RADIO). The texts are written by the station:
/// `mzdd` removes control characters and limits their length.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct HdRadioState {
    pub status: HdRadioStatus,
    /// The setting of [`HdRadioCommand::SetOn`], which is kept when the car is switched off.
    pub on: bool,
    /// The chosen channel, from `1` = HD1 to `8` = HD8 (`0` = not known).
    pub channel: u8,
    /// Which channels the station has, from bit `0` = HD1 to bit `7` = HD8.
    pub channels: u8,
    /// Name that the station sends digitally, at most 12 characters.
    pub station: Option<String>,
    /// What is playing on the chosen channel. A new song replaces all three at once.
    pub title: Option<String>,
    pub artist: Option<String>,
    pub album: Option<String>,
}

impl HdRadioState {
    /// The channels that the station has, for one button each: `1` = HD1.
    pub fn channel_list(&self) -> impl Iterator<Item = u8> {
        let channels = self.channels;
        HD_CHANNELS.filter(move |c| channels & (1 << (c - 1)) != 0)
    }
}

/// A request to the tuner (`CmdHdRadio`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HdRadioCommand {
    /// Switch HD Radio on or off for all stations. It is on unless somebody switches it off.
    SetOn(bool),
    /// Tune an FM station and choose one of its channels, `1` = HD1. For another channel of the
    /// station that is playing, repeat its frequency.
    ///
    /// `CmdTuneRadio` and `CmdSeekRadio` lead to HD1.
    Tune { freq_khz: u32, channel: u8 },
}

impl HdRadioCommand {
    /// Whether this can be done now. `mzdd` and the simulator decide with it.
    pub fn check(
        self,
        state: &HdRadioState,
        region: VehicleRegion,
    ) -> Result<(), (AckStatus, &'static str)> {
        if !region.has_hd_radio() {
            return Err((AckStatus::Unsupported, "no HD Radio in this region"));
        }
        let Self::Tune { freq_khz, channel } = self else {
            return Ok(());
        };
        if !RadioBand::Fm.is_valid_frequency(region, freq_khz) {
            Err((AckStatus::InvalidValue, "invalid radio frequency"))
        } else if !HD_CHANNELS.contains(&channel) {
            Err((AckStatus::InvalidValue, "no such HD channel"))
        } else if channel > 1 && !state.on {
            Err((AckStatus::BlockedByInterlock, "HD Radio is switched off"))
        } else {
            Ok(())
        }
    }
}

const FLAG_ON: u8 = 1 << 0;

pub(crate) fn encode_hd_radio_state(s: &HdRadioState) -> Result<Vec<u8>, ProtocolError> {
    let flags = if s.on { FLAG_ON } else { 0 };
    let mut p = Vec::with_capacity(128);
    p.extend_from_slice(&[s.status as u8, s.channel, s.channels, flags]);
    for (tag, text) in [
        (tlv_tags::STATION_NAME, &s.station),
        (tlv_tags::HD_TITLE, &s.title),
        (tlv_tags::HD_ARTIST, &s.artist),
        (tlv_tags::HD_ALBUM, &s.album),
    ] {
        if let Some(text) = text {
            push_tlv_str(&mut p, tag, text)?;
        }
    }
    Ok(p)
}

pub(crate) fn decode_hd_radio_state(p: &[u8]) -> Result<HdRadioState, ProtocolError> {
    if p.len() < 4 {
        return Err(ProtocolError::Truncated);
    }
    if p[1] > *HD_CHANNELS.end() {
        return Err(ProtocolError::InvalidField("hd_radio.channel"));
    }
    let mut s = HdRadioState {
        status: HdRadioStatus::try_from(p[0])
            .map_err(|_| ProtocolError::InvalidField("hd_radio.status"))?,
        on: (p[3] & FLAG_ON) != 0,
        channel: p[1],
        channels: p[2],
        ..HdRadioState::default()
    };
    for item in TlvIter::new(&p[4..]) {
        let (tag, val) = item?;
        let slot = match tag {
            tlv_tags::STATION_NAME => &mut s.station,
            tlv_tags::HD_TITLE => &mut s.title,
            tlv_tags::HD_ARTIST => &mut s.artist,
            tlv_tags::HD_ALBUM => &mut s.album,
            _ => continue,
        };
        *slot = Some(tlv_as_str(val)?.to_owned());
    }
    Ok(s)
}

pub(crate) fn encode_hd_radio_command(cmd: HdRadioCommand) -> [u8; 8] {
    let (op, value, freq_khz) = match cmd {
        HdRadioCommand::SetOn(on) => (1, u8::from(on), 0),
        HdRadioCommand::Tune { freq_khz, channel } => (2, channel, freq_khz),
    };
    let [a, b, c, d] = u32::to_le_bytes(freq_khz);
    [op, value, 0, 0, a, b, c, d]
}

pub(crate) fn decode_hd_radio_command(p: &[u8]) -> Result<HdRadioCommand, ProtocolError> {
    if p.len() < 8 {
        return Err(ProtocolError::Truncated);
    }
    match (p[0], p[1]) {
        (1, 0) => Ok(HdRadioCommand::SetOn(false)),
        (1, 1) => Ok(HdRadioCommand::SetOn(true)),
        (1, _) => Err(ProtocolError::InvalidField("hd_radio.on")),
        (2, channel) => Ok(HdRadioCommand::Tune {
            freq_khz: u32::from_le_bytes([p[4], p[5], p[6], p[7]]),
            channel,
        }),
        _ => Err(ProtocolError::InvalidField("hd_radio.op")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hal::{HalCommand, HalEvent, HalFrame, SimInject};
    use crate::hal::{GUEST_CAP_HD_RADIO, MZD_HAL_HDR_SIZE};

    fn body(frame: &HalFrame) -> Vec<u8> {
        let raw = frame.encode().unwrap();
        assert_eq!(&HalFrame::decode(&raw).unwrap(), frame);
        raw[MZD_HAL_HDR_SIZE..].to_vec()
    }

    /// `frame` with its payload replaced by `payload`.
    fn with_body(frame: &HalFrame, payload: &[u8]) -> Vec<u8> {
        let mut raw = frame.encode().unwrap();
        raw.truncate(MZD_HAL_HDR_SIZE);
        raw[12..16].copy_from_slice(&(payload.len() as u32).to_le_bytes());
        raw.extend_from_slice(payload);
        raw
    }

    fn sample() -> HdRadioState {
        HdRadioState {
            status: HdRadioStatus::Digital,
            on: true,
            channel: 2,
            channels: 0b0000_0111,
            station: Some("MZD-FM".into()),
            title: Some("Été".into()),
            artist: Some(String::new()),
            album: None,
        }
    }

    #[test]
    fn state_layout_and_unknown_values() {
        let frame = HalFrame::Event(HalEvent::HdRadio(sample()));
        let wire = body(&frame);
        assert_eq!(wire[..4], [4, 2, 7, 1]);
        // The station name has the same tag as in `EvtTuner`.
        assert_eq!(wire[4..8], [0x07, 0, 6, 0]);
        assert!(matches!(
            HalFrame::decode(&with_body(&frame, &wire[..3])),
            Err(ProtocolError::Truncated)
        ));
        // A value this build does not know is an error, never a silent default.
        for bad in [[6, 2, 7, 1], [4, 9, 7, 1]] {
            assert!(matches!(
                HalFrame::decode(&with_body(&frame, &bad)),
                Err(ProtocolError::InvalidField(_))
            ));
        }
        let nothing = HalFrame::Event(HalEvent::HdRadio(HdRadioState::default()));
        assert_eq!(body(&nothing), [0, 0, 0, 0]);
    }

    #[test]
    fn longest_texts_fit_into_one_event() {
        // 128 characters are at most 256 bytes, because the tuner only has ISO 8859-1.
        let text = || Some("é".repeat(128));
        body(&HalFrame::Event(HalEvent::HdRadio(HdRadioState {
            title: text(),
            artist: text(),
            album: text(),
            ..sample()
        })));
    }

    #[test]
    fn channels_become_buttons_from_hd1_on() {
        let list = |channels| {
            let state = HdRadioState {
                channels,
                ..HdRadioState::default()
            };
            state.channel_list().collect::<Vec<_>>()
        };
        assert_eq!(list(0), []);
        assert_eq!(list(0b0000_0101), [1, 3]);
        assert_eq!(list(0xFF), [1, 2, 3, 4, 5, 6, 7, 8]);
    }

    #[test]
    fn commands_reject_unknown_ops_and_values() {
        let command = |cmd| HalFrame::Command {
            id: 1,
            want_ack: true,
            cmd: HalCommand::HdRadio(cmd),
        };
        let tune = command(HdRadioCommand::Tune {
            freq_khz: 0x0403_0201,
            channel: 3,
        });
        assert_eq!(body(&tune), [2, 3, 0, 0, 1, 2, 3, 4]);
        let off = command(HdRadioCommand::SetOn(false));
        assert_eq!(body(&off), [1, 0, 0, 0, 0, 0, 0, 0]);
        body(&command(HdRadioCommand::SetOn(true)));
        for bad in [[0; 8], [3, 0, 0, 0, 0, 0, 0, 0], [1, 2, 0, 0, 0, 0, 0, 0]] {
            assert!(matches!(
                HalFrame::decode(&with_body(&tune, &bad)),
                Err(ProtocolError::InvalidField(_))
            ));
        }
        assert!(matches!(
            HalFrame::decode(&with_body(&tune, &[2, 3, 0, 0])),
            Err(ProtocolError::Truncated)
        ));
    }

    #[test]
    fn check_knows_stations_channels_and_the_setting() {
        let on = sample();
        let off = HdRadioState {
            on: false,
            ..sample()
        };
        let na = VehicleRegion::NorthAmerica;
        let status = |cmd: HdRadioCommand, state, region| {
            cmd.check(state, region).err().map(|(status, _)| status)
        };
        let tune = |freq_khz, channel| HdRadioCommand::Tune { freq_khz, channel };
        let invalid = Some(AckStatus::InvalidValue);

        assert_eq!(status(tune(101_500, 1), &on, na), None);
        assert_eq!(status(tune(101_500, 8), &on, na), None);
        assert_eq!(status(tune(101_500, 0), &on, na), invalid);
        assert_eq!(status(tune(101_500, 9), &on, na), invalid);
        assert_eq!(status(tune(101_600, 1), &on, na), invalid);
        assert_eq!(status(tune(101_500, 1), &off, na), None);
        assert_eq!(
            status(tune(101_500, 2), &off, na),
            Some(AckStatus::BlockedByInterlock)
        );
        assert_eq!(status(HdRadioCommand::SetOn(true), &off, na), None);
        let unsupported = Some(AckStatus::Unsupported);
        assert_eq!(status(tune(101_500, 1), &on, VehicleRegion::Unknown), None);
        assert_eq!(
            status(tune(101_500, 1), &on, VehicleRegion::Europe),
            unsupported
        );
        assert_eq!(
            status(HdRadioCommand::SetOn(true), &on, VehicleRegion::Japan),
            unsupported
        );
    }

    #[test]
    fn simulator_injection_roundtrip() {
        body(&HalFrame::Command {
            id: 2,
            want_ack: true,
            cmd: HalCommand::SimInject(SimInject::HdRadio(sample())),
        });
    }

    #[test]
    fn only_clients_that_ask_get_hd_radio_events() {
        let ev = HalEvent::HdRadio(HdRadioState::default());
        assert_eq!(ev.required_guest_cap(), GUEST_CAP_HD_RADIO);
        assert!(!ev.requires_extended_telemetry());
    }
}
