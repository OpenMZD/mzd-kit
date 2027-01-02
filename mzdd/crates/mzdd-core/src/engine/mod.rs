// SPDX-License-Identifier: GPL-3.0-or-later
//! Unified board-agnostic `MzdCoreEngine` shared 1:1 by `mzdd` (hardware) and `mzd-vm` (simulator).

mod audio_sync;
mod bluetooth;
mod bus_events;
mod cadence;
mod camera;
mod commands;
mod drm;
mod guest_session;
mod hud;
mod input;
mod oem_lifecycle;
mod power_sync;
mod radio;
#[cfg(feature = "sim")]
mod sim_inject;
mod snapshot;
mod state;
mod telemetry;
mod tick;
mod types;
mod usb_prompt;
mod vip_diag;
#[cfg(feature = "sim")]
mod virtual_cmu;
mod warnings;

#[cfg(test)]
mod tests;

pub use crate::warning_gate::WARNING_IGNITION_SETTLE_MS;
pub use state::MzdCoreEngine;
pub use types::{
    BootLifecycleConfig, BootPromptOutcome, BtBackendUpdate, BtHwCommand, DrmFailoverMode,
    EngineConfig, EngineHardwareCaps, EngineStepOutput, FirstCommanderKind, FirstCommanderRx,
    LifecycleRequest, StepPersistence, UsbUpdateRequest, DEFAULT_BT_ADAPTER_NAME,
};

use mzd_protocol::{
    ADAS_FAULT_ACC_FAIL, ADAS_FAULT_CAM_OVERTEMP, ADAS_FAULT_DRSS_FAIL, ADAS_FAULT_PCS_FAIL,
    ADAS_FAULT_RADAR_BLOCKED, ADAS_FAULT_SCBS_BLOCKED, ADAS_FAULT_SCBS_UNAVAIL,
    BOOT_PROMPT_YIELD_TIMEOUT_MS as PROTO_BOOT_PROMPT_YIELD_MS,
    CRASH_LOOP_BANNER_THRESHOLD as PROTO_CRASH_THRESH, DRM_YIELD_TIMEOUT_MS as PROTO_DRM_YIELD_MS,
    WARN_BITS_MASK_0102, WARN_BITS_MASK_0106, WARN_BITS_MASK_0143, WARN_BITS_MASK_0157,
    WARN_BITS_MASK_0158,
};

/// Cooperative `EvtYieldDrmMaster` -> `CmdDrmYielded` deadline (`150 ms`) before `SIGKILL` eviction
/// for default `CAP_REVERSE_RENDER = 0` Guests.
pub const DRM_YIELD_TIMEOUT_MS: u64 = PROTO_DRM_YIELD_MS as u64;
/// Non-lethal cooperative `EvtYieldDrmMaster(BootPrompt)` budget (`500 ms`); NEVER evicts Guest.
pub const BOOT_PROMPT_YIELD_TIMEOUT_MS: u64 = PROTO_BOOT_PROMPT_YIELD_MS as u64;
/// Consecutive crashes without `CmdGuestReady` (outside Reverse) before showing recovery banner.
pub const CRASH_LOOP_BANNER_THRESHOLD: u8 = PROTO_CRASH_THRESH;
/// Steady monotonic emission cadence (`10 s`) for `EvtVehicleClock` (`0x0025`).
///
/// First observation, newly-valid flags, `power_mode_raw` transitions, and non-monotonic /
/// discontinuous jumps bypass this throttle and emit immediately.
pub const VEHICLE_CLOCK_STEADY_CADENCE_MS: u64 = 10_000;
/// Maximum `GlobalRealTime` vs `CLOCK_MONOTONIC` drift (`2.0 s`) treated as steady monotonic ticking.
pub const VEHICLE_CLOCK_GRT_JUMP_MS: u64 = 2_000;
/// Maximum `ig_OnTimer` vs `CLOCK_MONOTONIC` drift (`3.0 s`) treated as steady monotonic ticking.
pub const VEHICLE_CLOCK_IG_JUMP_MS: u64 = 3_000;
/// Minimum interval (`50 ms` = `<= 20 Hz`) between consecutive `EvtVehicleDynamics` (`0x001D`)
/// IPC broadcasts during continuous IMU/brake streaming.
///
/// First valid observation and first-time newly-valid sensor bits bypass this throttle and emit
/// immediately; subsequent changes within the `50 ms` window are coalesced and flushed by `tick()`.
pub const VEHICLE_DYNAMICS_MIN_CADENCE_MS: u64 = 50;
/// Maximum wait (`8.0 s`) for BlueZ to confirm `Powered && Pairable && Discoverable` after
/// `CmdBtStartPairing` before failing loud with an explicit Bluetooth fault instead of faking a
/// 120 s countdown. Safely exceeds Linux's 5.12 s BR/EDR `HCI_OP_CREATE_CONN` page timeout plus
/// BlueZ D-Bus round-trip latency.
pub const BT_PAIRING_CONFIRM_TIMEOUT_MS: u64 = 8_000;
/// Default live-CAN warning assertion debounce (`1.0 s`) matching factory warning management
/// (absorbs single-frame bus glitches and post-crank transition spikes).
pub const WARNING_SET_DEBOUNCE_DEFAULT_MS: u64 = 1_000;
/// Live-CAN charging-system (`WARN_BATTERY_CHARGING`) assertion debounce (`5.0 s`), absorbing
/// transient alternator/belt/start-stop voltage dips even after engine-running ignition settles.
pub const WARNING_SET_DEBOUNCE_CHARGING_MS: u64 = 5_000;
/// Live-CAN active bonnet (`WARN_ACTIVE_BONNET`) assertion debounce (`300 ms`).
pub const WARNING_SET_DEBOUNCE_ACTIVE_BONNET_MS: u64 = 300;
/// Default live-CAN warning clear debounce (`1.0 s`) while ignition/trim preconditions remain
/// allowable; ignition or trim loss always clears immediately (`0 ms`).
pub const WARNING_RESET_DEBOUNCE_DEFAULT_MS: u64 = 1_000;
/// Live-CAN active bonnet (`WARN_ACTIVE_BONNET`) clear debounce (`6.0 s`) while ignition remains
/// allowable; ignition loss still clears immediately (`0 ms`).
pub const WARNING_RESET_DEBOUNCE_ACTIVE_BONNET_MS: u64 = 6_000;

pub(super) const WARN_ALL_KNOWN_BITS: u64 = WARN_BITS_MASK_0157
    | WARN_BITS_MASK_0106
    | WARN_BITS_MASK_0143
    | WARN_BITS_MASK_0102
    | WARN_BITS_MASK_0158;
pub(super) const SAFETY_SCBS_FAULT_BITS: u8 =
    ADAS_FAULT_SCBS_UNAVAIL | ADAS_FAULT_SCBS_BLOCKED | ADAS_FAULT_CAM_OVERTEMP;
pub(super) const SAFETY_SMARTBRAKE_FAULT_BITS: u8 = ADAS_FAULT_ACC_FAIL | ADAS_FAULT_PCS_FAIL;
pub(super) const SAFETY_CCM_FAULT_BITS: u8 = ADAS_FAULT_RADAR_BLOCKED | ADAS_FAULT_DRSS_FAIL;

const _: () = assert!((WARN_ALL_KNOWN_BITS >> 29) == 0);
const _: () = assert!(
    (SAFETY_SCBS_FAULT_BITS | SAFETY_SMARTBRAKE_FAULT_BITS | SAFETY_CCM_FAULT_BITS) == 0x7f
);
