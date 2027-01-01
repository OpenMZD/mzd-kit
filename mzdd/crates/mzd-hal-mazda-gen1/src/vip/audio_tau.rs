// SPDX-License-Identifier: GPL-3.0-or-later
//! Mazda Gen-1 Private CAN audio/TAU/VolMgr RX decoders (`0x0195`, `0x019B`, `0x019C`, `0x019D`,
//! `0x01AA`, `0x0242`, `0x0245`).

use super::wire::{decode_amp_bool_flag, parse_continuation_pid_mask};
use crate::text::{latin1, readable};
use mzd_protocol::RadioBand;
use mzd_protocol::{AudioEqParam, AudioStream};
use mzdd_core::audio::AMP_MAX_VOLUME;
use mzdd_core::bus::{
    AmpStatus1Snapshot, AmpStatus2Snapshot, FmChannelSnapshot, FmChannelStatus, HwBusEvent,
    SoundSelectStatusSnapshot, TauStatusSnapshot,
};
use mzdd_core::radio_search::TunerMode;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct AmpStatus2 {
    pub event_mute: Option<bool>,
    pub sw_mute: Option<bool>,
    pub system_mute: Option<bool>,
    pub bthf_vol_active: Option<bool>,
    pub ringtone_vol_active: Option<bool>,
    pub navi_vol_active: Option<bool>,
    pub volume: Option<u8>,
}

impl AmpStatus2 {
    pub fn decode(payload: &[u8]) -> Option<Self> {
        let (mask, mut idx) = parse_continuation_pid_mask(payload)?;
        let mut out = Self::default();
        for bit in 0u16..12 {
            if (mask & (1u16 << bit)) != 0 {
                let val = *payload.get(idx)?;
                idx += 1;
                match bit {
                    // Bits 0/1/2 are mute booleans; bits 5/6/7 (AMP_BTHF_VOL, AMP_RINGTONE_VOL,
                    // AMP_NAVI_VOL) are 1-byte boolean active-group flags (0=inactive, 1=active,
                    // other=SNA); bit 11 (AMP_VOL) carries the shared 0..=63 volume of the active group.
                    0 => out.event_mute = decode_amp_bool_flag(val),
                    1 => out.sw_mute = decode_amp_bool_flag(val),
                    2 => out.system_mute = decode_amp_bool_flag(val),
                    5 => out.bthf_vol_active = decode_amp_bool_flag(val),
                    6 => out.ringtone_vol_active = decode_amp_bool_flag(val),
                    7 => out.navi_vol_active = decode_amp_bool_flag(val),
                    11 if val <= AMP_MAX_VOLUME => out.volume = Some(val),
                    _ => {}
                }
            }
        }
        Some(out)
    }

    pub const fn to_snapshot(&self) -> AmpStatus2Snapshot {
        AmpStatus2Snapshot {
            event_mute: self.event_mute,
            sw_mute: self.sw_mute,
            system_mute: self.system_mute,
            bthf_vol_active: self.bthf_vol_active,
            ringtone_vol_active: self.ringtone_vol_active,
            navi_vol_active: self.navi_vol_active,
            volume: self.volume,
            raw_len: 0,
            raw_payload: [0u8; 16],
        }
    }

    /// Stateless single-frame active group resolution (`Nav > Call > Voice > Media`).
    /// Full stateful partial-mask sticky tracking lives in `AudioController::on_amp_status2`.
    pub const fn resolve_stream(&self) -> AudioStream {
        if matches!(self.navi_vol_active, Some(true)) {
            AudioStream::Nav
        } else if matches!(self.bthf_vol_active, Some(true)) {
            AudioStream::Call
        } else if matches!(self.ringtone_vol_active, Some(true)) {
            AudioStream::Voice
        } else {
            AudioStream::Media
        }
    }
}

/// Stateful `0x019B` (`AMP_Status_2`) layout tracker supporting both standard 12-PID (`FF 1F`,
/// slot 11 = volume) and pre-v70 11-PID (`13 B`, `FF 0F`, slot 10 = volume) VIP MCU firmware.
///
/// Pre-v70 VIP firmware omits `DABTA_VOL`, shifting `AMP_VOL` from slot 11 to slot 10 in an
/// exact 13-byte `0x07FF` frame with 10 valid `0/1` flag bytes. The moment any frame with bit 11
/// set is ever observed in this session, slot-10 volume fallback is permanently locked out.
#[derive(Debug, Default)]
pub struct AmpStatus2LayoutTracker {
    slot11_ever_seen: bool,
    short_layout_active: bool,
}

impl AmpStatus2LayoutTracker {
    pub fn decode(&mut self, payload: &[u8]) -> Option<AmpStatus2Snapshot> {
        let mut snap = AmpStatus2::decode(payload)?.to_snapshot().with_raw(payload);
        let (mask, _) = parse_continuation_pid_mask(payload)?;
        if (mask & (1u16 << 11)) != 0 {
            if !self.slot11_ever_seen {
                self.slot11_ever_seen = true;
                if self.short_layout_active {
                    self.short_layout_active = false;
                    eprintln!(
                        "mzd-vip: 0x019b slot 11 observed; locking out pre-v70 slot 10 volume decode"
                    );
                }
            }
        } else if !self.slot11_ever_seen
            && mask == 0x07ff
            && payload.len() == 13
            && payload[2..12].iter().all(|&b| b <= 1)
            && payload[12] <= AMP_MAX_VOLUME
        {
            if !self.short_layout_active {
                self.short_layout_active = true;
                eprintln!(
                    "mzd-vip: detected pre-v70 13-byte 0x019b (mask=0x07ff); decoding volume from slot 10"
                );
            }
            snap.volume = Some(payload[12]);
        }
        Some(snap)
    }

    pub(super) fn observe(&mut self, payload: &[u8], out: &mut Vec<HwBusEvent>) {
        if let Some(snap) = self.decode(payload) {
            if snap.has_any_field() {
                out.push(HwBusEvent::AmpStatus2(snap));
            }
        }
    }
}

/// Decoded Mazda Gen-1 Private CAN `0x019c` (`MSG_AMP_STATUS_1`) 8-PID amp & EQ status frame:
/// - `b0` (`0xA0B4`): AudioPilot (`0=off, 1=on`)
/// - `b1` (`0xA0B5`): Centerpoint (`0=off, 1=on`)
/// - `b2` (`0xA0B6`): Bose external amp flag (`0=Standard, 1=Bose`)
/// - `b3` (`0xA0A8`): Bass (`i8 -6..=+6`)
/// - `b4` (`0xA0A9`): Treble (`i8 -6..=+6`)
/// - `b5` (`0xA0AA`): Balance (`i8 -8..=+8`)
/// - `b6` (`0xA0AB`): Fade (`i8 -8..=+8`)
/// - `b7` (`0xA0AC`): Non-Bose SpeedVolume / ALC (`u8 0..=7`)
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct AmpStatus1 {
    pub audiopilot: Option<bool>,
    pub centerpoint: Option<bool>,
    pub bose_amp: Option<bool>,
    pub bass: Option<i8>,
    pub treble: Option<i8>,
    pub balance: Option<i8>,
    pub fade: Option<i8>,
    pub speed_volume: Option<u8>,
}

impl AmpStatus1 {
    pub fn decode(payload: &[u8]) -> Option<Self> {
        let (mask, mut idx) = parse_continuation_pid_mask(payload)?;
        let mut st = Self::default();
        for bit in 0u16..8 {
            if (mask & (1u16 << bit)) != 0 {
                let val = *payload.get(idx)?;
                idx += 1;
                match bit {
                    0 => st.audiopilot = decode_amp_bool_flag(val),
                    1 => st.centerpoint = decode_amp_bool_flag(val),
                    2 => st.bose_amp = decode_amp_bool_flag(val),
                    3 => {
                        let v = val as i8;
                        st.bass = AudioEqParam::Bass.is_valid(v).then_some(v);
                    }
                    4 => {
                        let v = val as i8;
                        st.treble = AudioEqParam::Treble.is_valid(v).then_some(v);
                    }
                    5 => {
                        let v = val as i8;
                        st.balance = AudioEqParam::Balance.is_valid(v).then_some(v);
                    }
                    6 => {
                        let v = val as i8;
                        st.fade = AudioEqParam::Fade.is_valid(v).then_some(v);
                    }
                    7 => {
                        st.speed_volume = (val <= 7).then_some(val);
                    }
                    _ => {}
                }
            }
        }
        Some(st)
    }

    pub const fn to_snapshot(&self) -> AmpStatus1Snapshot {
        AmpStatus1Snapshot {
            audiopilot: self.audiopilot,
            centerpoint: self.centerpoint,
            bose_amp: self.bose_amp,
            bass: self.bass,
            treble: self.treble,
            balance: self.balance,
            fade: self.fade,
            speed_volume: self.speed_volume,
        }
    }
}

pub fn decode_amp_status_1_bose(payload: &[u8]) -> Option<bool> {
    AmpStatus1::decode(payload).and_then(|st| st.bose_amp)
}

/// Decode Mazda Gen-1 `0x0195` (`MSG_TAU_STATUS`, CAN0 `0x411[4..5]`, 1-byte mask `0x7f`).
/// Rejects empty payloads, continuation-bit masks (`0x80`), zero masks, or truncated payloads.
pub fn decode_tau_status(payload: &[u8]) -> Option<TauStatusSnapshot> {
    let mask = *payload.first()?;
    if (mask & 0x80) != 0 || (mask & 0x7f) == 0 {
        return None;
    }
    let needed = 1 + (mask & 0x7f).count_ones() as usize;
    if payload.len() < needed {
        return None;
    }
    let mut idx = 1usize;
    let mut slots = [None; 7];
    for (bit, slot) in slots.iter_mut().enumerate() {
        if (mask & (1u8 << bit)) != 0 {
            *slot = Some(payload[idx]);
            idx += 1;
        }
    }
    Some(
        TauStatusSnapshot {
            tau_type: slots[0],
            dest_code: slots[1],
            xm_config: slots[2],
            connect_standby: slots[3],
            rses_connect: slots[4],
            aux_connect: slots[5],
            dab_config: slots[6],
            ..TauStatusSnapshot::default()
        }
        .with_raw(payload),
    )
}

/// Decode Mazda Gen-1 `0x019D` (`MSG_SOUND_SELECT_STATUS`, CAN0 `0x419`):
/// - 3 B `[0x01, active_src, interrupt_idx]` on pre-v70 VIP firmware (`ducking_state: None`)
/// - 4 B `[0x01, active_src, interrupt_idx, ducking_state]` (`ducking_state: Some(p[3])`)
pub fn decode_sound_select_status(payload: &[u8]) -> Option<SoundSelectStatusSnapshot> {
    if payload.len() < 3 {
        return None;
    }
    let mask = payload[0];
    if (mask & 0x80) != 0 || (mask & 0x01) == 0 {
        return None;
    }
    let (ducking_state, raw_end) = if payload.len() >= 4 {
        (Some(payload[3]), 4)
    } else {
        (None, 3)
    };
    Some(
        SoundSelectStatusSnapshot {
            active_src: payload[1],
            interrupt_idx: payload[2],
            ducking_state,
            ..SoundSelectStatusSnapshot::default()
        }
        .with_raw(&payload[..raw_end]),
    )
}

/// Decode Mazda Gen-1 `0x0198` (`MSG_TUNER_STATUS`, 13 B `[0x07, mode, band, channel_lo, channel_hi,
/// name[8]]`): the channel the tuner is on, what it is doing there, and the station's name (RDS).
///
/// Read from the code of Stock `74.00.324A` (`libjcimod_can @ 0x188b8`, `libjcimod_radio @ 0x1a558`),
/// which puts the mode first and only uses messages with all three parts. In a 2016 CX-5 the channel
/// was right.
pub fn decode_tuner_status(payload: &[u8]) -> Option<HwBusEvent> {
    let [0x07, mode, band, channel_lo, channel_hi, ref name @ ..] = *payload else {
        return None;
    };
    Some(HwBusEvent::TunerChannel {
        band: match band {
            0x00 => RadioBand::Fm,
            0x10 => RadioBand::Am,
            _ => return None,
        },
        channel: u16::from_le_bytes([channel_lo, channel_hi]),
        mode: match mode {
            1 => TunerMode::Settled,
            6 | 7 => TunerMode::Seeking,
            10 => TunerMode::Listing,
            _ => TunerMode::Other,
        },
        name: readable(&latin1(name)),
    })
}

/// Decode VIP VolMgr prompt-volume snapshot `0x0245` (`[bthf_vol, ringtone_vol, navi_vol]`).
/// Rejects truncated payloads (`< 3 B`) or any out-of-range / SNA slot (`> AMP_MAX_VOLUME = 63`).
pub fn decode_vol_mgr_status(payload: &[u8]) -> Option<(u8, u8, u8)> {
    if payload.len() < 3 {
        return None;
    }
    let bthf = payload[0];
    let ringtone = payload[1];
    let navi = payload[2];
    if bthf > AMP_MAX_VOLUME || ringtone > AMP_MAX_VOLUME || navi > AMP_MAX_VOLUME {
        return None;
    }
    Some((bthf, ringtone, navi))
}

pub(super) fn rx_tau_status(p: &[u8], out: &mut Vec<HwBusEvent>) {
    if let Some(snap) = decode_tau_status(p) {
        if snap.has_any_field() {
            out.push(HwBusEvent::TauStatus(snap));
        }
    }
}

pub(super) fn rx_amp_status_1(p: &[u8], out: &mut Vec<HwBusEvent>) {
    if let Some(st) = AmpStatus1::decode(p) {
        let snap = st.to_snapshot();
        if snap.has_any_field() {
            out.push(HwBusEvent::AmpStatus1(snap));
        }
    }
}

/// Capture the channel header even when its layout is unknown. The final eight
/// bytes of a complete report contain the station name and are intentionally omitted.
fn decode_fm_channel(p: &[u8]) -> FmChannelSnapshot {
    let mut header = [0; 5];
    let n = p.len().min(header.len());
    header[..n].copy_from_slice(&p[..n]);
    let status = if p.len() != 13 {
        FmChannelStatus::InvalidLength
    } else if p[0] != 0x07 {
        FmChannelStatus::InvalidMask
    } else if p[1] != 0x01 {
        FmChannelStatus::OtherMode
    } else if p[2] != 0x00 {
        FmChannelStatus::OtherBand
    } else {
        match u16::from_le_bytes([p[3], p[4]]) {
            0 => FmChannelStatus::ZeroStep,
            step => FmChannelStatus::StableStep(step),
        }
    };
    FmChannelSnapshot {
        status,
        raw_len: p.len() as u8,
        header,
    }
}

pub(super) fn rx_sound_select_status(p: &[u8], out: &mut Vec<HwBusEvent>) {
    if let Some(snap) = decode_sound_select_status(p) {
        out.push(HwBusEvent::SoundSelectStatus(snap));
    }
}

pub(super) fn rx_radio_status(p: &[u8], out: &mut Vec<HwBusEvent>) {
    if let [0x03, 0..=3, stereo @ 0..=1] = p {
        out.push(HwBusEvent::RadioStereo(*stereo == 1));
    }
}

pub(super) fn rx_radio_channel(p: &[u8], out: &mut Vec<HwBusEvent>) {
    out.push(HwBusEvent::FmChannel(decode_fm_channel(p)));
}

pub(super) fn rx_entertainment_mute(p: &[u8], out: &mut Vec<HwBusEvent>) {
    if let Some(&b0) = p.first() {
        if b0 == 0x01 || b0 == 0x02 {
            out.push(HwBusEvent::EntertainmentMute(b0 == 0x02));
        }
    }
}

pub(super) fn rx_last_mode(p: &[u8], out: &mut Vec<HwBusEvent>) {
    if p.len() >= 5 {
        out.push(HwBusEvent::LastMode {
            ent_muted: p[0] == 0x02,
            active_src: p[1],
            prev_src: p[2],
            broadcast_src: p[3],
            current_src: p[4],
        });
    }
}

pub(super) fn rx_vol_mgr_status(p: &[u8], out: &mut Vec<HwBusEvent>) {
    if let Some((bthf_vol, ringtone_vol, navi_vol)) = decode_vol_mgr_status(p) {
        out.push(HwBusEvent::PromptVolumes {
            bthf_vol,
            ringtone_vol,
            navi_vol,
        });
    }
}
