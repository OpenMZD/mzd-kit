// SPDX-License-Identifier: GPL-3.0-or-later
//! Scan and station list on `/run/mzd/hal.sock`: `EvtRadioSearch` and `CmdRadioSearch`
//! (`docs/PROTOCOL_V1.md` §6.19).
//!
//! The car's tuner finds stations by itself. A Guest says what it should look for and shows what it
//! reports; the station that is playing stays in `EvtTuner`.

use crate::hal::{tlv_tags, ProtocolError, RadioBand};
use crate::tlv::{push_tlv, tlv_as_str, TlvIter};

/// The tuner lists at most ten stations.
pub const MAX_RADIO_STATIONS: usize = 10;

/// What the tuner is doing by itself right now.
#[repr(u8)]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub enum RadioSearch {
    /// It stays on its station.
    #[default]
    Idle = 0,
    /// On its way to the next station (`CmdSeekRadio`).
    Seeking = 1,
    /// One station after the other plays for five seconds.
    Scanning = 2,
    /// It looks for the strongest stations. The radio is silent meanwhile.
    Listing = 3,
}

impl TryFrom<u8> for RadioSearch {
    type Error = u8;
    fn try_from(v: u8) -> Result<Self, u8> {
        match v {
            0 => Ok(Self::Idle),
            1 => Ok(Self::Seeking),
            2 => Ok(Self::Scanning),
            3 => Ok(Self::Listing),
            other => Err(other),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RadioStation {
    pub freq_khz: u32,
    /// Name that the station sends, at most 8 characters.
    pub name: Option<String>,
}

/// `EvtRadioSearch`; each event replaces everything.
///
/// Sent on every change and before the `Ack` of a `CmdGuestReady` that carries
/// [`GUEST_CAP_RADIO_SEARCH`](crate::hal::GUEST_CAP_RADIO_SEARCH).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RadioSearchState {
    pub activity: RadioSearch,
    /// Band of `stations`.
    pub band: RadioBand,
    /// The strongest stations when [`RadioSearchCommand::List`] was last carried out, by frequency.
    /// At most [`MAX_RADIO_STATIONS`]; empty until then.
    pub stations: Vec<RadioStation>,
}

impl Default for RadioSearchState {
    fn default() -> Self {
        Self {
            activity: RadioSearch::Idle,
            band: RadioBand::Fm,
            stations: Vec::new(),
        }
    }
}

/// A request to the tuner (`CmdRadioSearch`). The first two need the radio to be playing.
#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RadioSearchCommand {
    /// Play each station of the band for five seconds, one after the other, until
    /// [`RadioSearchCommand::Stop`].
    Scan = 1,
    /// Look for the strongest stations of the band. The station from before plays again afterwards.
    List = 2,
    /// End whatever the tuner is doing. After a scan, the station that is playing stays.
    Stop = 3,
}

impl TryFrom<u8> for RadioSearchCommand {
    type Error = u8;
    fn try_from(v: u8) -> Result<Self, u8> {
        match v {
            1 => Ok(Self::Scan),
            2 => Ok(Self::List),
            3 => Ok(Self::Stop),
            other => Err(other),
        }
    }
}

pub(crate) fn encode_radio_search_state(s: &RadioSearchState) -> Result<Vec<u8>, ProtocolError> {
    let mut p = vec![s.activity as u8, s.band as u8, 0, 0];
    for station in s.stations.iter().take(MAX_RADIO_STATIONS) {
        let mut item = station.freq_khz.to_le_bytes().to_vec();
        item.extend_from_slice(station.name.as_deref().unwrap_or_default().as_bytes());
        push_tlv(&mut p, tlv_tags::RADIO_STATION, &item)?;
    }
    Ok(p)
}

pub(crate) fn decode_radio_search_state(p: &[u8]) -> Result<RadioSearchState, ProtocolError> {
    let &[activity, band, _, _, ref list @ ..] = p else {
        return Err(ProtocolError::Truncated);
    };
    let mut s = RadioSearchState {
        activity: RadioSearch::try_from(activity)
            .map_err(|_| ProtocolError::InvalidField("radio_search.activity"))?,
        band: RadioBand::try_from(band)
            .map_err(|_| ProtocolError::InvalidField("radio_search.band"))?,
        stations: Vec::new(),
    };
    for item in TlvIter::new(list) {
        let (tag, val) = item?;
        if tag != tlv_tags::RADIO_STATION || s.stations.len() == MAX_RADIO_STATIONS {
            continue;
        }
        let &[a, b, c, d, ref name @ ..] = val else {
            return Err(ProtocolError::Truncated);
        };
        let name = tlv_as_str(name)?;
        s.stations.push(RadioStation {
            freq_khz: u32::from_le_bytes([a, b, c, d]),
            name: (!name.is_empty()).then(|| name.to_owned()),
        });
    }
    Ok(s)
}

pub(crate) fn encode_radio_search_command(cmd: RadioSearchCommand) -> [u8; 4] {
    [cmd as u8, 0, 0, 0]
}

pub(crate) fn decode_radio_search_command(p: &[u8]) -> Result<RadioSearchCommand, ProtocolError> {
    let &[op, _, _, _, ..] = p else {
        return Err(ProtocolError::Truncated);
    };
    RadioSearchCommand::try_from(op).map_err(|_| ProtocolError::InvalidField("radio_search.op"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hal::{HalCommand, HalEvent, HalFrame};
    use crate::hal::{GUEST_CAP_RADIO_SEARCH, MZD_HAL_HDR_SIZE};

    fn body(frame: &HalFrame) -> Vec<u8> {
        let raw = frame.encode().unwrap();
        assert_eq!(&HalFrame::decode(&raw).unwrap(), frame);
        raw[MZD_HAL_HDR_SIZE..].to_vec()
    }

    fn station(freq_khz: u32, name: Option<&str>) -> RadioStation {
        RadioStation {
            freq_khz,
            name: name.map(str::to_owned),
        }
    }

    #[test]
    fn a_list_keeps_its_stations_with_and_without_a_name() {
        let state = RadioSearchState {
            activity: RadioSearch::Listing,
            band: RadioBand::Am,
            stations: vec![station(640, Some("Été")), station(1_070, None)],
        };
        let event = HalEvent::RadioSearch(state);
        assert_eq!(event.required_guest_cap(), GUEST_CAP_RADIO_SEARCH);
        let wire = body(&HalFrame::Event(event));
        assert_eq!(wire[..4], [3, 1, 0, 0]);
        assert_eq!(wire[4..12], [0x22, 0, 9, 0, 0x80, 0x02, 0, 0]);
        assert_eq!(wire.len(), 4 + (4 + 12) + (4 + 4));
        body(&HalFrame::Event(HalEvent::RadioSearch(
            RadioSearchState::default(),
        )));
    }

    #[test]
    fn a_list_cannot_grow_without_end() {
        let state = RadioSearchState {
            stations: vec![station(89_900, None); 40],
            ..RadioSearchState::default()
        };
        let mut wire = encode_radio_search_state(&state).unwrap();
        assert_eq!(wire.len(), 4 + MAX_RADIO_STATIONS * 8);
        wire.extend_from_within(4..);
        let read = decode_radio_search_state(&wire).unwrap();
        assert_eq!(read.stations.len(), MAX_RADIO_STATIONS);
    }

    #[test]
    fn unknown_values_and_half_messages_are_refused() {
        for bad in [&[4, 0, 0, 0][..], &[0, 2, 0, 0], &[0, 0, 0], &[]] {
            assert!(decode_radio_search_state(bad).is_err(), "{bad:?}");
        }
        let half_a_frequency = [0, 0, 0, 0, 0x22, 0, 2, 0, 1, 1, 0, 0];
        assert!(decode_radio_search_state(&half_a_frequency).is_err());
        for bad in [&[0, 0, 0, 0][..], &[4, 0, 0, 0], &[1, 0, 0], &[]] {
            assert!(decode_radio_search_command(bad).is_err(), "{bad:?}");
        }
        for cmd in [
            RadioSearchCommand::Scan,
            RadioSearchCommand::List,
            RadioSearchCommand::Stop,
        ] {
            let frame = HalFrame::Command {
                id: 1,
                want_ack: true,
                cmd: HalCommand::RadioSearch(cmd),
            };
            assert_eq!(body(&frame), [cmd as u8, 0, 0, 0]);
        }
    }
}
