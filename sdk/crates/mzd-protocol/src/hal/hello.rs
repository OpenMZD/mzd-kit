// SPDX-License-Identifier: GPL-3.0-or-later
//! `HalHello`, `HalAck`, and core vehicle/audio/power/display enumerations.

use super::capabilities::{
    AudioEqDescriptor, AudioEqParam, CapabilitySupport, GuestStorageInfo, VehicleRegion,
    VehicleSettingDescriptor, VehicleSettingKey,
};

#[derive(Debug, Clone, PartialEq, Eq)]
#[allow(clippy::struct_excessive_bools)]
pub struct HalHello {
    pub board_id: String,
    pub display: [u16; 2],
    pub has_backup_camera: bool,
    pub has_carplay: bool,
    pub has_tuner: bool,
    /// The car's AUX jack can be chosen ([`MediaSource::Aux`]).
    pub has_aux: bool,
    pub has_hud: bool,
    pub hud_support: CapabilitySupport,
    pub hud_live_tx_enabled: bool,
    pub bose_amp: bool,
    pub max_volume: u8,
    pub region: VehicleRegion,
    pub boot1_bytes: u64,
    pub verified_eq_mask: u32,
    pub verified_bcm_mask: u32,
    pub audio_eq: Vec<AudioEqDescriptor>,
    pub vehicle_settings: Vec<VehicleSettingDescriptor>,
    pub guest_storage: GuestStorageInfo,
}

impl HalHello {
    #[inline]
    pub const fn has_bose(&self) -> bool {
        self.bose_amp
    }

    #[inline]
    pub const fn has_camera(&self) -> bool {
        self.has_backup_camera
    }

    /// Look up the [`AudioEqDescriptor`] advertised for `param`, if present.
    #[inline]
    pub fn eq_descriptor(&self, param: AudioEqParam) -> Option<&AudioEqDescriptor> {
        self.audio_eq.iter().find(|d| d.param == param)
    }

    /// Returns `true` if `param` is verified and accepts live TX writes on this vehicle.
    ///
    /// When `audio_eq` descriptors are present, requires `support == Verified && live_tx`.
    /// When `audio_eq` is empty, falls back to `verified_eq_mask`.
    #[inline]
    pub fn is_eq_live(&self, param: AudioEqParam) -> bool {
        if let Some(d) = self.eq_descriptor(param) {
            d.support == CapabilitySupport::Verified && d.live_tx
        } else if self.audio_eq.is_empty() {
            (self.verified_eq_mask & param.mask_bit()) != 0
        } else {
            false
        }
    }

    /// Look up the [`VehicleSettingDescriptor`] advertised for a typed [`VehicleSettingKey`]
    /// (`1..=39`). Always returns `None` for [`VehicleSettingKey::Custom`].
    #[inline]
    pub fn setting_descriptor(&self, key: VehicleSettingKey) -> Option<&VehicleSettingDescriptor> {
        if key == VehicleSettingKey::Custom {
            return None;
        }
        self.vehicle_settings.iter().find(|d| d.key_id == key)
    }

    /// Returns `true` if a typed [`VehicleSettingKey`] (`1..=39`) is verified and accepts live TX
    /// writes on this vehicle.
    ///
    /// Always returns `false` for [`VehicleSettingKey::Custom`]. When `vehicle_settings`
    /// descriptors are present, requires `support == Verified && live_tx`. When `vehicle_settings`
    /// is empty, falls back to `verified_bcm_mask`.
    #[inline]
    pub fn is_setting_live(&self, key: VehicleSettingKey) -> bool {
        if key == VehicleSettingKey::Custom {
            return false;
        }
        if let Some(d) = self.setting_descriptor(key) {
            d.support == CapabilitySupport::Verified && d.live_tx
        } else if self.vehicle_settings.is_empty() {
            (self.verified_bcm_mask & key.mask_bit()) != 0
        } else {
            false
        }
    }

    /// Return authoritative `(min, max)` bounds for a verified [`VehicleSettingKey`], if present.
    #[inline]
    pub fn setting_bounds(&self, key: VehicleSettingKey) -> Option<(i32, i32)> {
        self.setting_descriptor(key)
            .map(VehicleSettingDescriptor::effective_bounds)
    }

    /// Return authoritative inclusive maximum for a verified [`VehicleSettingKey`], if present.
    #[inline]
    pub fn setting_max_value(&self, key: VehicleSettingKey) -> Option<i32> {
        self.setting_bounds(key).map(|(_, max)| max)
    }
}

#[repr(u16)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum AckStatus {
    Ok = 0,
    Unsupported = 1,
    DisabledByPolicy = 2,
    InhibitedByReverse = 3,
    InhibitedByTbtOwner = 4,
    BlockedByInterlock = 5,
    InvalidValue = 6,
    BadRequest = 7,
    UnknownOpcode = 8,
}

impl TryFrom<u16> for AckStatus {
    type Error = u16;
    fn try_from(v: u16) -> Result<Self, u16> {
        match v {
            0 => Ok(Self::Ok),
            1 => Ok(Self::Unsupported),
            2 => Ok(Self::DisabledByPolicy),
            3 => Ok(Self::InhibitedByReverse),
            4 => Ok(Self::InhibitedByTbtOwner),
            5 => Ok(Self::BlockedByInterlock),
            6 => Ok(Self::InvalidValue),
            7 => Ok(Self::BadRequest),
            8 => Ok(Self::UnknownOpcode),
            other => Err(other),
        }
    }
}

#[must_use = "inspect HalAck::status instead of ignoring command failure"]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HalAck {
    pub status: AckStatus,
    pub detail: String,
    pub persisted: bool,
}

#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ReverseSource {
    Gpio = 0,
    Vip = 1,
    Sim = 2,
}

impl TryFrom<u8> for ReverseSource {
    type Error = u8;
    fn try_from(v: u8) -> Result<Self, u8> {
        match v {
            0 => Ok(Self::Gpio),
            1 => Ok(Self::Vip),
            2 => Ok(Self::Sim),
            other => Err(other),
        }
    }
}

#[repr(u8)]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub enum VideoStandard {
    #[default]
    Unknown = 0,
    Ntsc = 1,
    Pal = 2,
}

impl TryFrom<u8> for VideoStandard {
    type Error = u8;
    fn try_from(v: u8) -> Result<Self, u8> {
        match v {
            0 => Ok(Self::Unknown),
            1 => Ok(Self::Ntsc),
            2 => Ok(Self::Pal),
            other => Err(other),
        }
    }
}

#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum IgnitionState {
    Off = 0,
    Acc = 1,
    Run = 2,
    Start = 3,
}

impl TryFrom<u8> for IgnitionState {
    type Error = u8;
    fn try_from(v: u8) -> Result<Self, u8> {
        match v {
            0 => Ok(Self::Off),
            1 => Ok(Self::Acc),
            2 => Ok(Self::Run),
            3 => Ok(Self::Start),
            other => Err(other),
        }
    }
}

/// Normalized Layer-1 vehicle power-management phase (`MZD_POWER_PHASE_*` in `sdk/include/mzd.h`).
#[repr(u8)]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub enum PowerPhase {
    #[default]
    Running = 0,
    PreWake = 1,
    AccOffDebounce = 2,
    PowerHold = 3,
    Quiescing = 4,
    PoweringDown = 5,
}

impl TryFrom<u8> for PowerPhase {
    type Error = u8;
    fn try_from(v: u8) -> Result<Self, u8> {
        match v {
            0 => Ok(Self::Running),
            1 => Ok(Self::PreWake),
            2 => Ok(Self::AccOffDebounce),
            3 => Ok(Self::PowerHold),
            4 => Ok(Self::Quiescing),
            5 => Ok(Self::PoweringDown),
            other => Err(other),
        }
    }
}

#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ShutdownReason {
    AccOff = 0,
    LowVoltage = 1,
    Thermal = 2,
    User = 3,
}

impl TryFrom<u8> for ShutdownReason {
    type Error = u8;
    fn try_from(v: u8) -> Result<Self, u8> {
        match v {
            0 => Ok(Self::AccOff),
            1 => Ok(Self::LowVoltage),
            2 => Ok(Self::Thermal),
            3 => Ok(Self::User),
            other => Err(other),
        }
    }
}

#[repr(u8)]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub enum VehicleGear {
    #[default]
    Unknown = 0,
    Park = 1,
    Reverse = 2,
    Neutral = 3,
    Drive = 4,
    Low = 5,
}

impl TryFrom<u8> for VehicleGear {
    type Error = u8;
    fn try_from(v: u8) -> Result<Self, u8> {
        match v {
            0 => Ok(Self::Unknown),
            1 => Ok(Self::Park),
            2 => Ok(Self::Reverse),
            3 => Ok(Self::Neutral),
            4 => Ok(Self::Drive),
            5 => Ok(Self::Low),
            other => Err(other),
        }
    }
}

/// Ownership of the native FM tuner, independent of temporary voice/call focus.
/// Only a confirmed station (Tuned) carries a nonzero frequency.
#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum TunerState {
    /// This session cannot control a native tuner.
    Unavailable = 0,
    /// CMU media is selected or no switch out of CMU was needed.
    Released = 1,
    /// Awaiting source and station feedback.
    Tuning = 2,
    Tuned = 3,
    /// Explicit release queued, awaiting the end of interruptions and/or CMU confirmation.
    Releasing = 4,
    /// Involuntary loss of the station or an unconfirmed transition.
    Lost = 5,
}

impl TryFrom<u8> for TunerState {
    type Error = u8;
    fn try_from(v: u8) -> Result<Self, u8> {
        match v {
            0 => Ok(Self::Unavailable),
            1 => Ok(Self::Released),
            2 => Ok(Self::Tuning),
            3 => Ok(Self::Tuned),
            4 => Ok(Self::Releasing),
            5 => Ok(Self::Lost),
            other => Err(other),
        }
    }
}

#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum RadioBand {
    Fm = 0,
    Am = 1,
}

impl TryFrom<u8> for RadioBand {
    type Error = u8;
    fn try_from(v: u8) -> Result<Self, u8> {
        match v {
            0 => Ok(Self::Fm),
            1 => Ok(Self::Am),
            other => Err(other),
        }
    }
}

impl RadioBand {
    /// Canonical `(min_khz, max_khz, step_khz)` grid for this band and market region
    /// (`VehicleRegion::Unknown` falls back to `NorthAmerica`).
    #[inline]
    pub const fn region_grid(self, region: VehicleRegion) -> (u32, u32, u32) {
        match (self, region) {
            (Self::Fm, VehicleRegion::NorthAmerica | VehicleRegion::Unknown) => (
                crate::FM_NA_MIN_KHZ,
                crate::FM_NA_MAX_KHZ,
                crate::FM_NA_STEP_KHZ,
            ),
            (Self::Am, VehicleRegion::NorthAmerica | VehicleRegion::Unknown) => (
                crate::AM_NA_MIN_KHZ,
                crate::AM_NA_MAX_KHZ,
                crate::AM_NA_STEP_KHZ,
            ),
            (Self::Fm, VehicleRegion::Europe) => (
                crate::FM_EU_MIN_KHZ,
                crate::FM_EU_MAX_KHZ,
                crate::FM_EU_STEP_KHZ,
            ),
            (Self::Am, VehicleRegion::Europe) => (
                crate::AM_EU_MIN_KHZ,
                crate::AM_EU_MAX_KHZ,
                crate::AM_EU_STEP_KHZ,
            ),
            (Self::Fm, VehicleRegion::Japan) => (
                crate::FM_JP_MIN_KHZ,
                crate::FM_JP_MAX_KHZ,
                crate::FM_JP_STEP_KHZ,
            ),
            (Self::Am, VehicleRegion::Japan) => (
                crate::AM_JP_MIN_KHZ,
                crate::AM_JP_MAX_KHZ,
                crate::AM_JP_STEP_KHZ,
            ),
        }
    }

    /// Returns `true` if `freq_khz` is within range and aligned to the regional step grid.
    #[inline]
    pub const fn is_valid_frequency(self, region: VehicleRegion, freq_khz: u32) -> bool {
        let (min, max, step) = self.region_grid(region);
        freq_khz >= min && freq_khz <= max && (freq_khz - min) % step == 0
    }

    /// Step one channel up or down within the regional band grid (wrapping cleanly at bounds).
    #[inline]
    pub const fn step_frequency(self, region: VehicleRegion, freq_khz: u32, up: bool) -> u32 {
        let (min, max, step) = self.region_grid(region);
        if up {
            if freq_khz < min || freq_khz + step > max {
                min
            } else {
                freq_khz + step
            }
        } else if freq_khz > max || freq_khz < min + step {
            max
        } else {
            freq_khz - step
        }
    }
}

#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum NightModePolicy {
    Auto = 0,
    Day = 1,
    Night = 2,
}

impl TryFrom<u8> for NightModePolicy {
    type Error = u8;
    fn try_from(v: u8) -> Result<Self, u8> {
        match v {
            0 => Ok(Self::Auto),
            1 => Ok(Self::Day),
            2 => Ok(Self::Night),
            other => Err(other),
        }
    }
}

#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum HudGuidanceSource {
    Carplay = 0,
    NativeMaps = 1,
    Guest = 2,
}

impl TryFrom<u8> for HudGuidanceSource {
    type Error = u8;
    fn try_from(v: u8) -> Result<Self, u8> {
        match v {
            0 => Ok(Self::Carplay),
            1 => Ok(Self::NativeMaps),
            2 => Ok(Self::Guest),
            other => Err(other),
        }
    }
}

#[repr(u8)]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub enum InterlockBlock {
    #[default]
    None = 0,
    Reverse = 1,
    NotParked = 2,
    AccOff = 3,
    LowBattery = 4,
    StaleVip = 5,
    UnverifiedBackup = 6,
}

impl TryFrom<u8> for InterlockBlock {
    type Error = u8;
    fn try_from(v: u8) -> Result<Self, u8> {
        match v {
            0 => Ok(Self::None),
            1 => Ok(Self::Reverse),
            2 => Ok(Self::NotParked),
            3 => Ok(Self::AccOff),
            4 => Ok(Self::LowBattery),
            5 => Ok(Self::StaleVip),
            6 => Ok(Self::UnverifiedBackup),
            other => Err(other),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VehicleSettingValue {
    Bool(bool),
    Int(i32),
}

/// Maximum transient backlight PWM ramp duration (`MZD_BACKLIGHT_SCALE_MAX_RAMP_MS` in `sdk/include/mzd.h`).
pub const BACKLIGHT_SCALE_MAX_RAMP_MS: u16 = 3_000;

/// Flag bits for [`HalEvent::Bluetooth`] (`MZD_BT_FLAG_*` in `sdk/include/mzd.h`).
pub const BT_FLAG_DISCOVERABLE: u8 = 1 << 0;
pub const BT_FLAG_PAIRABLE: u8 = 1 << 1;
/// Set once `bluetoothd` is online, initial `GetManagedObjects` bootstrap succeeded, and no fault is active.
pub const BT_FLAG_READY: u8 = 1 << 2;
