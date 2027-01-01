// SPDX-License-Identifier: GPL-3.0-or-later
//! Capability readiness tiers, audio/EQ enums, vehicle setting keys, and descriptor types.

/// Fail-closed capability readiness tier (`0 = Unsupported` by default).
#[repr(u8)]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub enum CapabilitySupport {
    #[default]
    Unsupported = 0,
    Verified = 1,
    OptInExperimental = 2,
}

impl TryFrom<u8> for CapabilitySupport {
    type Error = u8;
    fn try_from(v: u8) -> Result<Self, u8> {
        match v {
            0 => Ok(Self::Unsupported),
            1 => Ok(Self::Verified),
            2 => Ok(Self::OptInExperimental),
            other => Err(other),
        }
    }
}

#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum AudioStream {
    Media = 0,
    Nav = 1,
    Voice = 2,
    Call = 3,
    Chime = 4,
}

impl TryFrom<u8> for AudioStream {
    type Error = u8;
    fn try_from(v: u8) -> Result<Self, u8> {
        match v {
            0 => Ok(Self::Media),
            1 => Ok(Self::Nav),
            2 => Ok(Self::Voice),
            3 => Ok(Self::Call),
            4 => Ok(Self::Chime),
            other => Err(other),
        }
    }
}

/// Entertainment source feeding the amplifier (`CmdSetMediaSource`).
#[repr(u8)]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub enum MediaSource {
    /// The Guest's own media stream (default).
    #[default]
    Guest = 0,
    /// The car's FM/AM tuner, on the band selected with `CmdTuneRadio`.
    Tuner = 1,
    /// The disc in the car's CD drive, controlled with `CmdDisc`.
    Disc = 2,
    /// Whatever is plugged into the car's AUX jack. Only if [`HalHello::has_aux`] is set: an older
    /// `mzdd` closes the connection.
    Aux = 3,
}

impl TryFrom<u8> for MediaSource {
    type Error = u8;
    fn try_from(v: u8) -> Result<Self, u8> {
        match v {
            0 => Ok(Self::Guest),
            1 => Ok(Self::Tuner),
            2 => Ok(Self::Disc),
            3 => Ok(Self::Aux),
            other => Err(other),
        }
    }
}

#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum AudioEqParam {
    Bass = 0,
    Treble = 1,
    Fade = 2,
    Balance = 3,
    SpeedVolume = 4,
    Centerpoint = 5,
    Audiopilot = 6,
}

impl TryFrom<u8> for AudioEqParam {
    type Error = u8;
    fn try_from(v: u8) -> Result<Self, u8> {
        match v {
            0 => Ok(Self::Bass),
            1 => Ok(Self::Treble),
            2 => Ok(Self::Fade),
            3 => Ok(Self::Balance),
            4 => Ok(Self::SpeedVolume),
            5 => Ok(Self::Centerpoint),
            6 => Ok(Self::Audiopilot),
            other => Err(other),
        }
    }
}

impl AudioEqParam {
    /// All 7 canonical Mazda Connect Gen-1 EQ parameters in wire-ID order (`0..=6`).
    pub const ALL: [Self; 7] = [
        Self::Bass,
        Self::Treble,
        Self::Fade,
        Self::Balance,
        Self::SpeedVolume,
        Self::Centerpoint,
        Self::Audiopilot,
    ];

    #[inline]
    pub const fn mask_bit(self) -> u32 {
        1u32 << (self as u8)
    }

    /// Canonical `(min, max)` inclusive wire range for this EQ parameter (single source of truth).
    #[inline]
    pub const fn bounds(self) -> (i8, i8) {
        match self {
            Self::Bass | Self::Treble => (-6, 6),
            Self::Fade | Self::Balance => (-8, 8),
            Self::SpeedVolume => (0, 7),
            Self::Centerpoint | Self::Audiopilot => (0, 1),
        }
    }

    /// Canonical neutral/default value (`0` for all parameters).
    #[inline]
    pub const fn default_value(self) -> i8 {
        0
    }

    /// Returns `true` for Bose-only parameters (`Centerpoint`, `Audiopilot`).
    #[inline]
    pub const fn is_bose_only(self) -> bool {
        matches!(self, Self::Centerpoint | Self::Audiopilot)
    }

    /// Returns `true` for non-Bose (standard) only parameters (`SpeedVolume` / ALC `0x34`).
    /// Bose-equipped vehicles replace ALC with `Audiopilot` (`0x84`).
    #[inline]
    pub const fn is_non_bose_only(self) -> bool {
        matches!(self, Self::SpeedVolume)
    }

    /// Returns `true` if this EQ parameter is supported on the given amp trim.
    #[inline]
    pub const fn is_supported_on(self, bose_amp: bool) -> bool {
        if bose_amp {
            !self.is_non_bose_only()
        } else {
            !self.is_bose_only()
        }
    }

    /// Returns `true` if `value` lies within [`Self::bounds()`].
    #[inline]
    pub const fn is_valid(self, value: i8) -> bool {
        let (min, max) = self.bounds();
        value >= min && value <= max
    }

    /// Clamp `value` into [`Self::bounds()`].
    #[inline]
    pub const fn clamp(self, value: i8) -> i8 {
        let (min, max) = self.bounds();
        if value < min {
            min
        } else if value > max {
            max
        } else {
            value
        }
    }

    /// Canonical [`AudioEqDescriptor`] list advertised in `EvtHello` for the given amp trim.
    pub fn canonical_descriptors(bose_amp: bool, live_tx: bool) -> Vec<AudioEqDescriptor> {
        let mut out = Vec::with_capacity(Self::ALL.len());
        for param in Self::ALL {
            let (min, max) = param.bounds();
            let support = if param.is_supported_on(bose_amp) {
                CapabilitySupport::Verified
            } else {
                CapabilitySupport::Unsupported
            };
            out.push(AudioEqDescriptor {
                param,
                support,
                min,
                max,
                default: param.default_value(),
                live_tx: live_tx && support == CapabilitySupport::Verified,
            });
        }
        out
    }

    /// Canonical `EvtHello::verified_eq_mask` bitmask for the given amp trim.
    ///
    /// - Bose (`bose_amp == true`): `0x6F` (Bass, Treble, Fade, Balance, Centerpoint, Audiopilot;
    ///   `SpeedVolume` / Non-Bose ALC bit 4 is clear because Bose uses AudioPilot).
    /// - Standard (`bose_amp == false`): `0x1F` (Bass, Treble, Fade, Balance, SpeedVolume).
    #[inline]
    pub const fn verified_mask(bose_amp: bool) -> u32 {
        let base = Self::Bass.mask_bit()
            | Self::Treble.mask_bit()
            | Self::Fade.mask_bit()
            | Self::Balance.mask_bit();
        if bose_amp {
            base | Self::Centerpoint.mask_bit() | Self::Audiopilot.mask_bit()
        } else {
            base | Self::SpeedVolume.mask_bit()
        }
    }
}

/// Multi-Mazda vehicle market region (`MZD_REGION_*` in `sdk/include/mzd.h`).
#[repr(u8)]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub enum VehicleRegion {
    #[default]
    Unknown = 0,
    NorthAmerica = 1,
    Europe = 2,
    Japan = 3,
}

impl TryFrom<u8> for VehicleRegion {
    type Error = u8;
    fn try_from(v: u8) -> Result<Self, u8> {
        match v {
            0 => Ok(Self::Unknown),
            1 => Ok(Self::NorthAmerica),
            2 => Ok(Self::Europe),
            3 => Ok(Self::Japan),
            other => Err(other),
        }
    }
}

pub use super::settings_key::{VehicleSettingDescriptor, VehicleSettingKey};

/// Reason `mzdd` requests the active Guest to release DRM Master (`EvtYieldDrmMaster`).
#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DrmYieldReason {
    Reverse = 1,
    Recovery = 2,
    BootPrompt = 3,
}

impl TryFrom<u8> for DrmYieldReason {
    type Error = u8;
    fn try_from(v: u8) -> Result<Self, u8> {
        match v {
            1 => Ok(Self::Reverse),
            2 => Ok(Self::Recovery),
            3 => Ok(Self::BootPrompt),
            other => Err(other),
        }
    }
}

/// Origin of a [`VolumeUiEvent`] (`MZD_VOL_ORIGIN_*` in `sdk/include/mzd.h`).
#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum VolumeEventOrigin {
    UserKnob = 0,
    UserSwc = 1,
    UserMute = 2,
    HardwareSync = 3,
}

impl TryFrom<u8> for VolumeEventOrigin {
    type Error = u8;
    fn try_from(v: u8) -> Result<Self, u8> {
        match v {
            0 => Ok(Self::UserKnob),
            1 => Ok(Self::UserSwc),
            2 => Ok(Self::UserMute),
            3 => Ok(Self::HardwareSync),
            other => Err(other),
        }
    }
}

/// Normalized volume-change notification emitted by Layer 1 (`EvtVolumeUi`, `0x0011`).
///
/// `user_initiated == true` indicates a genuine driver-initiated volume/mute change (after Layer 1
/// filters Mazda's 500 ms TAU `0x019b` boot bursts, stream-switch echoes, and unchanged resyncs);
/// `user_initiated == false` indicates a silent hardware/amp state sync. Guests decide how to
/// present volume feedback.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VolumeUiEvent {
    pub display_stream: AudioStream,
    pub latched_stream: AudioStream,
    pub level: u8,
    pub max_level: u8,
    pub music_muted: bool,
    pub user_initiated: bool,
    pub event_origin: VolumeEventOrigin,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AudioEqDescriptor {
    pub param: AudioEqParam,
    pub support: CapabilitySupport,
    pub min: i8,
    pub max: i8,
    pub default: i8,
    pub live_tx: bool,
}

#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum GuestStorageBacking {
    Memory = 0,
    Boot1 = 1,
    Removable = 2,
}

impl TryFrom<u8> for GuestStorageBacking {
    type Error = u8;
    fn try_from(v: u8) -> Result<Self, u8> {
        match v {
            0 => Ok(Self::Memory),
            1 => Ok(Self::Boot1),
            2 => Ok(Self::Removable),
            other => Err(other),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GuestStorageInfo {
    pub path: String,
    pub backing: GuestStorageBacking,
    pub quota_bytes: u64,
}
