// SPDX-License-Identifier: GPL-3.0-or-later
//! Live Mazda Gen-1 Vehicle Settings Parity (`RBCM`, `SSU`, `HEC`, `FSC1`, `FSC2`, `CCM`,
//! `ADD HUD`, `Units`).
//!
//! Single source of truth for:
//! - Bidirectional wire <-> [`VehicleSettingValue`] codecs & non-monotonic LUTs
//!   (`DD 13`, `DD 14`, sparse AT6 `DA 24` `5 <-> 0x0A`, inverted `DD 5C = 14 - h` & `DD 5F` Auto/Manual)
//! - Exact `status_byte in 1..=254` live capability discovery (zero false positives on bench CMUs
//!   or unequipped trims; `DoorLockMode` AT6 > AT5 > MT dynamic variant precedence & advertised
//!   `VEH_SETTING_DESC` trim bounds; `HudTilt` strictly gated on WHUD/J78 `hud_type == 2` or
//!   verified non-zero rotation RX)
//! - Fail-closed safety interlocks (`InhibitedByReverse`, ignition/active power, parked check for
//!   chassis/door/lighting/turn/safety writes, `MZD_BCM_LIVE_TX=0` kill switch)
//! - `450 ms` per-key pending-TX echo guard eliminating UI snap-back during slow CAN round-trips

mod codec;
mod controller;
mod hud_persist;
mod rx;
mod safety_trim;
#[cfg(feature = "sim")]
mod sim_defaults;
#[cfg(test)]
mod tests;

pub use codec::{
    decode_door_lock_wire, decode_setting_wire, encode_door_lock_wire, encode_setting_tx,
    hud_brightness_pct_to_step, is_status_supported,
};
pub use controller::VehicleSettingsController;
pub use hud_persist::{is_persisted_hud_key, PersistedHudPrefs};

use mzd_protocol::{HalEvent, VehicleSettingKey};

/// Per-key settle window (`450 ms`) after a valid vehicle-setting TX during which conflicting
/// stale periodic RX echoes are suppressed (releasing early once RX matches the commanded value).
pub const SETTING_TX_SETTLE_MS: u64 = 450;

pub const MSG_FSC1_CUSTOMIZE_TX: u16 = 0x0125;
pub const MSG_FSC2_CUSTOMIZE_TX: u16 = 0x0127;
pub const MSG_RBCM_CUSTOMIZE_TX: u16 = 0x0129;
pub const MSG_CCM_CUSTOMIZE_TX: u16 = 0x012d;
pub const MSG_HEC_CUSTOMIZE_TX: u16 = 0x012f;
pub const MSG_CMU_CONTROL_TX: u16 = 0x0131;
pub const MSG_HUD_SETTINGS_TX: u16 = 0x0133;
pub const MSG_SSU_CUSTOMIZE_TX: u16 = 0x0135;

/// Active RBCM `DoorLockMode` variant detected live from `0x013A` (`p[13]`, `p[1]`, `p[9]`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DoorLockVariant {
    /// 6-mode Automatic Transmission (`0x013A p[13]`, TX `0x0129 [DD 11 01 DA 24 val]`, `0..=5`, `5 <-> 0x0A`).
    At6,
    /// 5-mode Automatic Transmission (`0x013A p[1]`, TX `0x0129 [DD 11 01 DD 12 val]`, `0..=4`).
    At5,
    /// 3-mode Manual Transmission (`0x013A p[9]`, TX `0x0129 [DD 11 01 DD 1A val]`, `0..=2`).
    Mt,
}

impl DoorLockVariant {
    #[inline]
    pub const fn max_mode(self) -> i32 {
        match self {
            Self::At6 => 5,
            Self::At5 => 4,
            Self::Mt => 2,
        }
    }

    #[inline]
    pub const fn tx_item_pid(self) -> [u8; 2] {
        match self {
            Self::At6 => [0xda, 0x24],
            Self::At5 => [0xdd, 0x12],
            Self::Mt => [0xdd, 0x1a],
        }
    }
}

/// Live vehicle interlock snapshot passed to [`VehicleSettingsController::try_write`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SettingWriteContext {
    pub reverse_active: bool,
    pub ignition_active: bool,
    pub is_parked: bool,
    pub now_ms: u64,
}

/// Output of processing a [`crate::bus::VehicleSettingsBusDelta`] frame.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct VehicleSettingsStep {
    /// True whenever `verified_bcm_mask` or `vehicle_settings` descriptors changed.
    pub hello_changed: bool,
    /// Value change events to broadcast (after `HalFrame::Hello` if `hello_changed`).
    pub events: Vec<HalEvent>,
    /// Newly discovered setting keys (for concise FlightRecorder logging).
    pub newly_discovered: Vec<VehicleSettingKey>,
}
