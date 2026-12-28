// SPDX-License-Identifier: GPL-3.0-or-later
//! `/run/mzd/input.sock` — 16-byte zero-allocation binary input stream (`< 5 us`, zero JSON).
//!
//! Uses `AF_UNIX` `SOCK_SEQPACKET` on Linux (CMU + `mzd-vm`) and transparently frames the
//! identical 16-byte fixed C-ABI struct over `AF_UNIX` `SOCK_STREAM` on macOS dev/sim.

mod socket;
#[cfg(test)]
mod tests;

pub use socket::{InputClient, InputServer};

use std::mem::{offset_of, size_of};

pub const INPUT_FLAG_SIM: u8 = 1 << 0;
pub const INPUT_FLAG_REPEAT: u8 = 1 << 1;
/// Factual observation bit: Layer 1 woke a dimmed/off display on this input event.
/// Guests decide policy (e.g. ignore first wake tap or act on it directly).
pub const INPUT_FLAG_WAKE_CONSUMED: u8 = 1 << 2;
pub const INPUT_FLAG_REVERSE_ACTIVE: u8 = 1 << 3;
pub const INPUT_FLAG_STEALTH_DARK: u8 = 1 << 4;
// Bit 5 is reserved (retired `INPUT_FLAG_L1_CONSUMED` in v0.4.0: Layer 1 consumes hardware
// volume/mute controls below the API and never emits them on `/run/mzd/input.sock`).

#[repr(u8)]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum InputKind {
    Rotary = 1,
    Button = 2,
    Touch = 3,
}

impl TryFrom<u8> for InputKind {
    type Error = u8;
    fn try_from(v: u8) -> Result<Self, u8> {
        match v {
            1 => Ok(Self::Rotary),
            2 => Ok(Self::Button),
            3 => Ok(Self::Touch),
            other => Err(other),
        }
    }
}

#[repr(u8)]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum RotaryId {
    Commander = 0,
    /// Hardware volume knob (used internally by Layer-1 hardware adapters & `SimInject::Input`;
    /// consumed by Layer 1 into `state.shm` + `EvtAudio` + `EvtVolumeUi`, NEVER emitted on
    /// `/run/mzd/input.sock`).
    Volume = 1,
}

impl TryFrom<u8> for RotaryId {
    type Error = u8;
    fn try_from(v: u8) -> Result<Self, u8> {
        match v {
            0 => Ok(Self::Commander),
            1 => Ok(Self::Volume),
            other => Err(other),
        }
    }
}

#[repr(u8)]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum CarKey {
    Nav = 0,
    Home = 1,
    Music = 2,
    Back = 3,
    Favorites = 4,
    CommanderPush = 5,
    CommanderUp = 6,
    CommanderDown = 7,
    CommanderLeft = 8,
    CommanderRight = 9,
    /// Steering-wheel Vol+ (Layer-1 consumed into `state.shm` + `EvtVolumeUi`; internal / `SimInject` only, never emitted on `input.sock`).
    SwcVolUp = 10,
    /// Steering-wheel Vol- (Layer-1 consumed into `state.shm` + `EvtVolumeUi`; internal / `SimInject` only, never emitted on `input.sock`).
    SwcVolDown = 11,
    /// Steering-wheel / console volume-knob Mute (Layer-1 consumed into `state.shm` + `EvtVolumeUi`; internal / `SimInject` only, never emitted on `input.sock`).
    SwcMute = 12,
    SwcTrackNext = 13,
    SwcTrackPrev = 14,
    SwcVoice = 15,
    SwcCallAnswer = 16,
    SwcCallHangup = 17,
}

impl TryFrom<u8> for CarKey {
    type Error = u8;
    fn try_from(v: u8) -> Result<Self, u8> {
        match v {
            0 => Ok(Self::Nav),
            1 => Ok(Self::Home),
            2 => Ok(Self::Music),
            3 => Ok(Self::Back),
            4 => Ok(Self::Favorites),
            5 => Ok(Self::CommanderPush),
            6 => Ok(Self::CommanderUp),
            7 => Ok(Self::CommanderDown),
            8 => Ok(Self::CommanderLeft),
            9 => Ok(Self::CommanderRight),
            10 => Ok(Self::SwcVolUp),
            11 => Ok(Self::SwcVolDown),
            12 => Ok(Self::SwcMute),
            13 => Ok(Self::SwcTrackNext),
            14 => Ok(Self::SwcTrackPrev),
            15 => Ok(Self::SwcVoice),
            16 => Ok(Self::SwcCallAnswer),
            17 => Ok(Self::SwcCallHangup),
            other => Err(other),
        }
    }
}

#[repr(u8)]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum InputPhase {
    Up = 0,
    Down = 1,
    Move = 2,
    Cancel = 3,
}

impl TryFrom<u8> for InputPhase {
    type Error = u8;
    fn try_from(v: u8) -> Result<Self, u8> {
        match v {
            0 => Ok(Self::Up),
            1 => Ok(Self::Down),
            2 => Ok(Self::Move),
            3 => Ok(Self::Cancel),
            other => Err(other),
        }
    }
}

/// Exact 16-byte binary input event (`struct mzd_input_event` in `sdk/include/mzd.h`).
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct MzdInputEvent {
    pub ts_ms: u32,
    pub kind: u8,
    pub code: u8,
    pub phase: u8,
    pub flags: u8,
    pub x: i16,
    pub y: i16,
    pub seq: u32,
}

const _: () = {
    assert!(size_of::<MzdInputEvent>() == 16);
    assert!(offset_of!(MzdInputEvent, ts_ms) == 0);
    assert!(offset_of!(MzdInputEvent, kind) == 4);
    assert!(offset_of!(MzdInputEvent, code) == 5);
    assert!(offset_of!(MzdInputEvent, phase) == 6);
    assert!(offset_of!(MzdInputEvent, flags) == 7);
    assert!(offset_of!(MzdInputEvent, x) == 8);
    assert!(offset_of!(MzdInputEvent, y) == 10);
    assert!(offset_of!(MzdInputEvent, seq) == 12);
};

impl MzdInputEvent {
    pub const WIRE_LEN: usize = 16;

    pub fn rotary(ts_ms: u32, id: RotaryId, delta: i16, seq: u32) -> Self {
        Self {
            ts_ms,
            kind: InputKind::Rotary as u8,
            code: id as u8,
            phase: 0,
            flags: 0,
            x: delta,
            y: 0,
            seq,
        }
    }

    pub fn button(ts_ms: u32, key: CarKey, pressed: bool, seq: u32) -> Self {
        Self {
            ts_ms,
            kind: InputKind::Button as u8,
            code: key as u8,
            phase: if pressed {
                InputPhase::Down as u8
            } else {
                InputPhase::Up as u8
            },
            flags: 0,
            x: 0,
            y: 0,
            seq,
        }
    }

    pub fn touch(ts_ms: u32, slot: u8, phase: InputPhase, x: i16, y: i16, seq: u32) -> Self {
        Self {
            ts_ms,
            kind: InputKind::Touch as u8,
            code: slot.min(3),
            phase: phase as u8,
            flags: 0,
            x,
            y,
            seq,
        }
    }

    /// Returns `true` if this event represents a hardware volume/mute control (`RotaryId::Volume`,
    /// `CarKey::SwcVolUp`, `CarKey::SwcVolDown`, `CarKey::SwcMute`) that Layer 1 consumes below
    /// the API into `state.shm` + `EvtAudio` + `EvtVolumeUi` and NEVER emits on `/run/mzd/input.sock`.
    #[inline]
    pub const fn is_l1_volume_control(&self) -> bool {
        (self.kind == InputKind::Rotary as u8 && self.code == RotaryId::Volume as u8)
            || (self.kind == InputKind::Button as u8
                && (self.code == CarKey::SwcVolUp as u8
                    || self.code == CarKey::SwcVolDown as u8
                    || self.code == CarKey::SwcMute as u8))
    }

    #[inline]
    pub fn to_le_bytes(self) -> [u8; 16] {
        let mut out = [0u8; 16];
        out[0..4].copy_from_slice(&self.ts_ms.to_le_bytes());
        out[4] = self.kind;
        out[5] = self.code;
        out[6] = self.phase;
        out[7] = self.flags;
        out[8..10].copy_from_slice(&self.x.to_le_bytes());
        out[10..12].copy_from_slice(&self.y.to_le_bytes());
        out[12..16].copy_from_slice(&self.seq.to_le_bytes());
        out
    }

    #[inline]
    pub fn from_le_bytes(raw: &[u8; 16]) -> Self {
        Self {
            ts_ms: u32::from_le_bytes([raw[0], raw[1], raw[2], raw[3]]),
            kind: raw[4],
            code: raw[5],
            phase: raw[6],
            flags: raw[7],
            x: i16::from_le_bytes([raw[8], raw[9]]),
            y: i16::from_le_bytes([raw[10], raw[11]]),
            seq: u32::from_le_bytes([raw[12], raw[13], raw[14], raw[15]]),
        }
    }
}
