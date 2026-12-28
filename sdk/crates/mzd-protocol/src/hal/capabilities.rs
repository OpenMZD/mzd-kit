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

/// Typed `u16` vehicle/BCM setting key IDs (`MZD_VEH_SETTING_*` in `sdk/include/mzd.h`).
#[repr(u16)]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum VehicleSettingKey {
    #[default]
    Custom = 0,
    WalkAwayLock = 1,
    ThreeBlinkTurnSignal = 2,
    AutoHeadlightSensitivity = 3,
    HudHeight = 4,
    InteriorLightTimeoutSec = 5,
    AutoRelockTimeSec = 6,
    RainSensingWipers = 7,
    DoorLockMode = 8,
    HudBrightness = 9,
    HudTilt = 10,
    InteriorLightDoorOpenMin = 11,
    HeadlightOffTimerSec = 12,
    KeylessUnlockMode = 13,
    KeylessBeepVolume = 14,
    TurnSignalVolume = 15,
    HeadlightOnWarningVol = 16,
    BsmVolume = 17,
    BsmEnabled = 18,
    FuelTripASync = 19,
    HighBeamControl = 20,
    LdwsAlertSound = 21,
    LdwsVolume = 22,
    HudActive = 23,
    HudAutoBrightness = 24,
    HudCalibration = 25,
    DistanceUnitMiles = 26,
    TempUnitFahrenheit = 27,
    DrlEnabled = 28,
    ComingHomeLightSec = 29,
    LeavingHomeLight = 30,
    AfsEnabled = 31,
}

impl VehicleSettingKey {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Custom => "",
            Self::WalkAwayLock => "walk_away_lock",
            Self::ThreeBlinkTurnSignal => "three_blink_turn_signal",
            Self::AutoHeadlightSensitivity => "auto_headlight_sensitivity",
            Self::HudHeight => "hud_height",
            Self::InteriorLightTimeoutSec => "interior_light_timeout_sec",
            Self::AutoRelockTimeSec => "auto_relock_time_sec",
            Self::RainSensingWipers => "rain_sensing_wipers",
            Self::DoorLockMode => "door_lock_mode",
            Self::HudBrightness => "hud_brightness",
            Self::HudTilt => "hud_tilt",
            Self::InteriorLightDoorOpenMin => "interior_light_door_open_min",
            Self::HeadlightOffTimerSec => "headlight_off_timer_sec",
            Self::KeylessUnlockMode => "keyless_unlock_mode",
            Self::KeylessBeepVolume => "keyless_beep_volume",
            Self::TurnSignalVolume => "turn_signal_volume",
            Self::HeadlightOnWarningVol => "headlight_on_warning_vol",
            Self::BsmVolume => "bsm_volume",
            Self::BsmEnabled => "bsm_enabled",
            Self::FuelTripASync => "fuel_trip_a_sync",
            Self::HighBeamControl => "high_beam_control",
            Self::LdwsAlertSound => "ldws_alert_sound",
            Self::LdwsVolume => "ldws_volume",
            Self::HudActive => "hud_active",
            Self::HudAutoBrightness => "hud_auto_brightness",
            Self::HudCalibration => "hud_calibration",
            Self::DistanceUnitMiles => "distance_unit_miles",
            Self::TempUnitFahrenheit => "temp_unit_fahrenheit",
            Self::DrlEnabled => "drl_enabled",
            Self::ComingHomeLightSec => "coming_home_light_sec",
            Self::LeavingHomeLight => "leaving_home_light",
            Self::AfsEnabled => "afs_enabled",
        }
    }

    pub fn from_key_str(s: &str) -> Self {
        match s {
            "walk_away_lock" => Self::WalkAwayLock,
            "three_blink_turn_signal" => Self::ThreeBlinkTurnSignal,
            "auto_headlight_sensitivity" => Self::AutoHeadlightSensitivity,
            "hud_height" => Self::HudHeight,
            "interior_light_timeout_sec" => Self::InteriorLightTimeoutSec,
            "auto_relock_time_sec" | "auto_relock_s" => Self::AutoRelockTimeSec,
            "rain_sensing_wipers" => Self::RainSensingWipers,
            "door_lock_mode" => Self::DoorLockMode,
            "hud_brightness" => Self::HudBrightness,
            "hud_tilt" => Self::HudTilt,
            "interior_light_door_open_min" => Self::InteriorLightDoorOpenMin,
            "headlight_off_timer_sec" => Self::HeadlightOffTimerSec,
            "keyless_unlock_mode" => Self::KeylessUnlockMode,
            "keyless_beep_volume" => Self::KeylessBeepVolume,
            "turn_signal_volume" => Self::TurnSignalVolume,
            "headlight_on_warning_vol" => Self::HeadlightOnWarningVol,
            "bsm_volume" => Self::BsmVolume,
            "bsm_enabled" => Self::BsmEnabled,
            "fuel_trip_a_sync" => Self::FuelTripASync,
            "high_beam_control" => Self::HighBeamControl,
            "ldws_alert_sound" => Self::LdwsAlertSound,
            "ldws_volume" => Self::LdwsVolume,
            "hud_active" => Self::HudActive,
            "hud_auto_brightness" => Self::HudAutoBrightness,
            "hud_calibration" => Self::HudCalibration,
            "distance_unit_miles" => Self::DistanceUnitMiles,
            "temp_unit_fahrenheit" => Self::TempUnitFahrenheit,
            "drl_enabled" => Self::DrlEnabled,
            "coming_home_light_sec" => Self::ComingHomeLightSec,
            "leaving_home_light" => Self::LeavingHomeLight,
            "afs_enabled" => Self::AfsEnabled,
            _ => Self::Custom,
        }
    }

    /// True when this typed key carries a [`VehicleSettingValue::Bool`] payload.
    #[inline]
    pub const fn is_bool(self) -> bool {
        matches!(
            self,
            Self::WalkAwayLock
                | Self::ThreeBlinkTurnSignal
                | Self::RainSensingWipers
                | Self::BsmEnabled
                | Self::FuelTripASync
                | Self::HighBeamControl
                | Self::HudActive
                | Self::HudAutoBrightness
                | Self::DistanceUnitMiles
                | Self::TempUnitFahrenheit
                | Self::DrlEnabled
                | Self::LeavingHomeLight
                | Self::AfsEnabled
        )
    }

    /// True when this key belongs to Mazda Active Driving Display (ADD HUD, VIP `0x0133`).
    #[inline]
    pub const fn is_hud(self) -> bool {
        matches!(
            self,
            Self::HudHeight
                | Self::HudBrightness
                | Self::HudTilt
                | Self::HudActive
                | Self::HudAutoBrightness
                | Self::HudCalibration
        )
    }

    /// True when this key belongs to cluster display units (VIP `0x0131`).
    #[inline]
    pub const fn is_unit(self) -> bool {
        matches!(self, Self::DistanceUnitMiles | Self::TempUnitFahrenheit)
    }

    /// True when writing this key requires the vehicle to be parked (`speed == 0`, not `D`/`L`/`R`).
    ///
    /// Chassis / door / lighting / turn / safety writes (`0x0129`, `0x0135`, `0x012F`, `0x0127`)
    /// require a parked vehicle, whereas HUD (`0x0133`) and cluster Units (`0x0131`) are allowed
    /// whenever ignition is on and Reverse is inactive.
    #[inline]
    pub const fn requires_parked(self) -> bool {
        !(self.is_hud() || self.is_unit())
    }

    #[inline]
    pub const fn mask_bit(self) -> u32 {
        let id = self as u16;
        if id == 0 || id >= 32 {
            0
        } else {
            1u32 << id
        }
    }
}

impl TryFrom<u16> for VehicleSettingKey {
    type Error = u16;
    fn try_from(v: u16) -> Result<Self, u16> {
        match v {
            0 => Ok(Self::Custom),
            1 => Ok(Self::WalkAwayLock),
            2 => Ok(Self::ThreeBlinkTurnSignal),
            3 => Ok(Self::AutoHeadlightSensitivity),
            4 => Ok(Self::HudHeight),
            5 => Ok(Self::InteriorLightTimeoutSec),
            6 => Ok(Self::AutoRelockTimeSec),
            7 => Ok(Self::RainSensingWipers),
            8 => Ok(Self::DoorLockMode),
            9 => Ok(Self::HudBrightness),
            10 => Ok(Self::HudTilt),
            11 => Ok(Self::InteriorLightDoorOpenMin),
            12 => Ok(Self::HeadlightOffTimerSec),
            13 => Ok(Self::KeylessUnlockMode),
            14 => Ok(Self::KeylessBeepVolume),
            15 => Ok(Self::TurnSignalVolume),
            16 => Ok(Self::HeadlightOnWarningVol),
            17 => Ok(Self::BsmVolume),
            18 => Ok(Self::BsmEnabled),
            19 => Ok(Self::FuelTripASync),
            20 => Ok(Self::HighBeamControl),
            21 => Ok(Self::LdwsAlertSound),
            22 => Ok(Self::LdwsVolume),
            23 => Ok(Self::HudActive),
            24 => Ok(Self::HudAutoBrightness),
            25 => Ok(Self::HudCalibration),
            26 => Ok(Self::DistanceUnitMiles),
            27 => Ok(Self::TempUnitFahrenheit),
            28 => Ok(Self::DrlEnabled),
            29 => Ok(Self::ComingHomeLightSec),
            30 => Ok(Self::LeavingHomeLight),
            31 => Ok(Self::AfsEnabled),
            other => Err(other),
        }
    }
}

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

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VehicleSettingDescriptor {
    pub key_id: VehicleSettingKey,
    pub key: String,
    pub support: CapabilitySupport,
    /// `0` = boolean (`VehicleSettingValue::Bool`), `1` = signed 32-bit int (`VehicleSettingValue::Int`).
    pub value_kind: u8,
    pub live_tx: bool,
    /// Optional authoritative trim-specific inclusive minimum (`Some` when advertised by Layer 1).
    pub min_value: Option<i8>,
    /// Optional authoritative trim-specific inclusive maximum (`Some` when advertised by Layer 1).
    pub max_value: Option<i8>,
}

impl VehicleSettingDescriptor {
    /// Effective `(min, max)` inclusive bounds, preferring Layer-1 trim-advertised bounds when
    /// present and falling back to [`VehicleSettingKey::default_bounds`] for legacy daemons.
    #[inline]
    pub const fn effective_bounds(&self) -> (i32, i32) {
        match (self.min_value, self.max_value) {
            (Some(lo), Some(hi)) => (lo as i32, hi as i32),
            _ => self.key_id.default_bounds(),
        }
    }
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
