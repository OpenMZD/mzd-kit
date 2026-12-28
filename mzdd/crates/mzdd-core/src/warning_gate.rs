// SPDX-License-Identifier: GPL-3.0-or-later
//! Factory-parity ignition-settle and vehicle-trim allowable state machine for live CAN warnings
//! across `EvtVehicleWarnings` (`0x0022`), `EvtSafetyAndAdas` (`0x001B`), and
//! `EvtBodyLightingWipers` (`0x001A`).

use crate::power::ACC_OFF_DEBOUNCE_MS;
use mzd_protocol::{
    IgnitionState, ADAS_FAULT_ACC_FAIL, ADAS_FAULT_DRSS_FAIL, ADAS_FAULT_PCS_FAIL,
    ADAS_FAULT_RADAR_BLOCKED, WARN_AWD_4X4, WARN_BATTERY_CHARGING, WARN_BITS_MASK_0102,
    WARN_BITS_MASK_0106, WARN_BITS_MASK_0143, WARN_BITS_MASK_0157, WARN_BITS_MASK_0158, WARN_DPF,
    WARN_FUEL_CAP_OFF, WARN_FUEL_FILTER, WARN_GLOWPLUG, WARN_MIL, WARN_OIL_LEVEL,
    WARN_OIL_PRESSURE, WARN_REGEN_BRK_FAIL, WARN_SEDIMENT, WARN_TPMS,
};

/// Settled ignition dwell duration (`5.0 s`) matching the VIP MCU `0x0167` (`mask & 0x01`)
/// 5-second warning-allowable timer, used as a monotonic fallback on mid-drive reboots where the
/// one-shot `0x0167` pulse fired before `mzdd` booted.
pub const WARNING_IGNITION_SETTLE_MS: u64 = 5_000;

const WARN_ENGINE_RUN_NON_HEV_MASK: u64 =
    WARN_MIL | WARN_BATTERY_CHARGING | WARN_FUEL_CAP_OFF | WARN_OIL_PRESSURE;
const WARN_DIESEL_ONLY_MASK: u64 = WARN_GLOWPLUG | WARN_FUEL_FILTER | WARN_DPF | WARN_SEDIMENT;

/// Explicit ACC power gate for [`WarningAllowableState`].
///
/// Replaces loose `(acc_on: bool, acc_off_since_ms: Option<u64>)` so starter-crank ride-through
/// grace (`< ACC_OFF_DEBOUNCE_MS`) and sustained ACC-OFF expiration are mutually exclusive states.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AccPowerGate {
    /// ACC power is active.
    On,
    /// ACC dropped within `< ACC_OFF_DEBOUNCE_MS`; preserves `ig_raw` across starter crank sags
    /// or brief VIP-SPI vs `GPIO106` ordering races.
    OffCrankGrace { since_ms: u64 },
    /// ACC is off and any cached ignition state has expired.
    OffExpired,
}

impl AccPowerGate {
    #[inline]
    pub const fn is_on(self) -> bool {
        matches!(self, Self::On)
    }

    #[inline]
    fn expire_if_grace(&mut self) {
        if matches!(self, Self::OffCrankGrace { .. }) {
            *self = Self::OffExpired;
        }
    }
}

/// Explicit 5-second ignition-settle gate for [`WarningAllowableState`].
///
/// Replaces loose `(allowable_*: bool, sustained_*_since_ms: Option<u64>)` so a warning class
/// cannot simultaneously claim to be allowed and still settling.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SettleGate {
    /// Preconditions unmet (fail-closed).
    #[default]
    Blocked,
    /// Preconditions met and awaiting `WARNING_IGNITION_SETTLE_MS` (`5.0 s`) fallback dwell
    /// (or earlier VIP `0x0167` confirmation).
    Settling { since_ms: u64 },
    /// Ignition preconditions settled and live-CAN warnings allowed.
    Allowed,
}

impl SettleGate {
    #[inline]
    pub const fn is_allowed(self) -> bool {
        matches!(self, Self::Allowed)
    }

    #[inline]
    pub const fn is_blocked(self) -> bool {
        matches!(self, Self::Blocked)
    }

    #[inline]
    fn arm_if_blocked(&mut self, now_ms: u64) {
        if matches!(self, Self::Blocked) {
            *self = Self::Settling { since_ms: now_ms };
        }
    }

    #[inline]
    fn cancel_settling(&mut self) {
        if matches!(self, Self::Settling { .. }) {
            *self = Self::Blocked;
        }
    }

    #[inline]
    fn poll_elapsed(&mut self, now_ms: u64, settle_ms: u64) -> bool {
        if let Self::Settling { since_ms } = *self {
            if now_ms.saturating_sub(since_ms) >= settle_ms {
                *self = Self::Allowed;
                return true;
            }
        }
        false
    }
}

/// Factory-parity ignition-settle and vehicle-trim allowable state machine for live CAN warnings.
///
/// Starts strictly fail-closed at boot (`ig_on_gate = Blocked`, `engine_run_gate = Blocked`) so
/// pre-5 s bulb-check frames and KOEO (`0x0118[9] == 4`) engine-off telltales (`MIL`, charging,
/// oil pressure, fuel cap) never trigger false alerts. Trim/equipment gates fail open while
/// unobserved (`None`) and enforce exact factory trim preconditions once observed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WarningAllowableState {
    acc_gate: AccPowerGate,
    ig_raw: Option<u8>,
    ig_on_gate: SettleGate,
    engine_run_gate: SettleGate,
    fuel_type_primary: Option<u8>,
    fuel_type_fallback: Option<u8>,
    regen_type: Option<u8>,
    drive_type: Option<u8>,
    pcs_mrcc_type: Option<u8>,
    washer_lvl_equipped: Option<bool>,
}

impl WarningAllowableState {
    pub const fn new(acc_on: bool) -> Self {
        Self {
            acc_gate: if acc_on {
                AccPowerGate::On
            } else {
                AccPowerGate::OffExpired
            },
            ig_raw: None,
            ig_on_gate: SettleGate::Blocked,
            engine_run_gate: SettleGate::Blocked,
            fuel_type_primary: None,
            fuel_type_fallback: None,
            regen_type: None,
            drive_type: None,
            pcs_mrcc_type: None,
            washer_lvl_equipped: None,
        }
    }

    #[inline]
    pub const fn acc_gate(&self) -> AccPowerGate {
        self.acc_gate
    }

    #[inline]
    pub const fn ig_on_gate(&self) -> SettleGate {
        self.ig_on_gate
    }

    #[inline]
    pub const fn engine_run_gate(&self) -> SettleGate {
        self.engine_run_gate
    }

    #[inline]
    pub const fn ig_raw(&self) -> Option<u8> {
        self.ig_raw
    }

    #[inline]
    pub const fn is_ig_on_allowed(&self) -> bool {
        self.ig_on_gate.is_allowed()
    }

    #[inline]
    pub const fn is_engine_run_allowed(&self) -> bool {
        self.engine_run_gate.is_allowed()
    }

    /// Record primary powertrain fuel type (`0x0121 p[1]`), ignoring `0` (unset) and `0xFF` (SNA).
    /// Returns `true` when the stored value changed.
    #[inline]
    pub fn set_fuel_type_primary(&mut self, fuel: u8) -> bool {
        if fuel == 0 || fuel == 0xff || self.fuel_type_primary == Some(fuel) {
            return false;
        }
        self.fuel_type_primary = Some(fuel);
        true
    }

    /// Record fallback as-built fuel capability (`0x0123 C103`), ignoring `0` (unset) and `0xFF` (SNA).
    /// Returns `true` when the stored value changed.
    #[inline]
    pub fn set_fuel_type_fallback(&mut self, fuel: u8) -> bool {
        if fuel == 0 || fuel == 0xff || self.fuel_type_fallback == Some(fuel) {
            return false;
        }
        self.fuel_type_fallback = Some(fuel);
        true
    }

    /// Record regenerative braking config (`0x0123 BF10` `REGEN_Types`), ignoring `0xFF` (SNA).
    /// Returns `true` when the stored value changed.
    #[inline]
    pub fn set_regen_type(&mut self, regen: u8) -> bool {
        if regen == 0xff || self.regen_type == Some(regen) {
            return false;
        }
        self.regen_type = Some(regen);
        true
    }

    /// Record drivetrain config (`0x0123 BF01` `Drive_Type`), ignoring `0xFF` (SNA).
    /// Returns `true` when the stored value changed.
    #[inline]
    pub fn set_drive_type(&mut self, drive: u8) -> bool {
        if drive == 0xff || self.drive_type == Some(drive) {
            return false;
        }
        self.drive_type = Some(drive);
        true
    }

    /// Record forward radar/MRCC trim (`0x0123 BF05` `PCS_MRCC_Types`), ignoring `0xFF` (SNA).
    /// Returns `true` when the stored value changed.
    #[inline]
    pub fn set_pcs_mrcc_type(&mut self, pcs_mrcc: u8) -> bool {
        if pcs_mrcc == 0xff || self.pcs_mrcc_type == Some(pcs_mrcc) {
            return false;
        }
        self.pcs_mrcc_type = Some(pcs_mrcc);
        true
    }

    /// Record washer-fluid level sensor equipment (`0x0123 BF06` `WshrLvl_Cnfg_B_Stat`).
    /// Returns `true` when the stored value changed.
    #[inline]
    pub fn set_washer_lvl_equipped(&mut self, equipped: bool) -> bool {
        if self.washer_lvl_equipped == Some(equipped) {
            return false;
        }
        self.washer_lvl_equipped = Some(equipped);
        true
    }

    #[inline]
    fn is_valid_ig_raw(raw: u8) -> bool {
        matches!(raw, 0 | 2 | 4 | 5 | 6)
    }

    #[inline]
    fn fuel_type(&self) -> Option<u8> {
        self.fuel_type_primary.or(self.fuel_type_fallback)
    }

    fn expire_stale_ig_if_acc_off(&mut self, now_ms: u64) {
        if let AccPowerGate::OffCrankGrace { since_ms } = self.acc_gate {
            if now_ms.saturating_sub(since_ms) >= ACC_OFF_DEBOUNCE_MS {
                self.ig_raw = None;
                self.acc_gate = AccPowerGate::OffExpired;
            }
        }
    }

    pub fn on_shutdown_requested(&mut self) {
        self.ig_raw = None;
        self.acc_gate.expire_if_grace();
        self.ig_on_gate = SettleGate::Blocked;
        self.engine_run_gate = SettleGate::Blocked;
    }

    pub fn on_acc_changed(&mut self, acc_on: bool, now_ms: u64) -> bool {
        if !acc_on {
            let was_acc = self.acc_gate.is_on();
            if was_acc {
                self.acc_gate = AccPowerGate::OffCrankGrace { since_ms: now_ms };
            }
            let cleared = !self.ig_on_gate.is_blocked() || !self.engine_run_gate.is_blocked();
            self.ig_on_gate = SettleGate::Blocked;
            self.engine_run_gate = SettleGate::Blocked;
            // Preserve `ig_raw` strictly across brief `< ACC_OFF_DEBOUNCE_MS` crank sags /
            // ACC dips so recovery re-arms the 5 s fallback and accepts `0x0167` without waiting
            // for a change-driven `0x0118` frame; expire once sustained ACC-OFF reaches debounce.
            self.expire_stale_ig_if_acc_off(now_ms);
            return was_acc || cleared;
        }

        match self.acc_gate {
            AccPowerGate::On => false,
            AccPowerGate::OffCrankGrace { since_ms } => {
                if now_ms.saturating_sub(since_ms) >= ACC_OFF_DEBOUNCE_MS {
                    self.ig_raw = None;
                }
                self.acc_gate = AccPowerGate::On;
                self.arm_settle_gates_from_ig_raw(now_ms);
                true
            }
            AccPowerGate::OffExpired => {
                self.acc_gate = AccPowerGate::On;
                self.arm_settle_gates_from_ig_raw(now_ms);
                true
            }
        }
    }

    fn arm_settle_gates_from_ig_raw(&mut self, now_ms: u64) {
        if matches!(self.ig_raw, Some(4 | 5)) {
            self.ig_on_gate.arm_if_blocked(now_ms);
        }
        if self.ig_raw == Some(5) {
            self.engine_run_gate.arm_if_blocked(now_ms);
        }
    }

    pub fn on_ignition_state(&mut self, ign: IgnitionState) {
        match ign {
            IgnitionState::Off => {
                self.ig_raw = Some(0);
                self.acc_gate.expire_if_grace();
                self.ig_on_gate = SettleGate::Blocked;
                self.engine_run_gate = SettleGate::Blocked;
            }
            IgnitionState::Acc => {
                self.ig_raw = Some(2);
                self.acc_gate.expire_if_grace();
                self.ig_on_gate = SettleGate::Blocked;
                self.engine_run_gate = SettleGate::Blocked;
            }
            IgnitionState::Start => {
                self.ig_raw = Some(6);
                self.ig_on_gate.cancel_settling();
                self.engine_run_gate = SettleGate::Blocked;
            }
            IgnitionState::Run => {
                // 1-bit `0x00E2` maps both KOEO (`4`) and Engine Running (`5`) to `Run`;
                // leave multi-state ignition discrimination strictly to `0x0118[9]` & `0x0167`.
            }
        }
    }

    pub fn on_ignition_ctrl_raw(&mut self, raw: u8, now_ms: u64) {
        if !Self::is_valid_ig_raw(raw) {
            return;
        }
        self.ig_raw = Some(raw);
        if !self.acc_gate.is_on() {
            // While ACC is off, keep `4 | 5 | 6` strictly for the `< ACC_OFF_DEBOUNCE_MS`
            // VIP-SPI vs `GPIO106` race window so stray frames cannot persist indefinitely.
            self.acc_gate = if matches!(raw, 4..=6) {
                AccPowerGate::OffCrankGrace { since_ms: now_ms }
            } else {
                AccPowerGate::OffExpired
            };
            self.ig_on_gate = SettleGate::Blocked;
            self.engine_run_gate = SettleGate::Blocked;
            return;
        }
        match raw {
            0 | 2 => {
                self.ig_on_gate = SettleGate::Blocked;
                self.engine_run_gate = SettleGate::Blocked;
            }
            4 => {
                self.engine_run_gate = SettleGate::Blocked;
                self.ig_on_gate.arm_if_blocked(now_ms);
            }
            5 => {
                self.ig_on_gate.arm_if_blocked(now_ms);
                self.engine_run_gate.arm_if_blocked(now_ms);
            }
            6 => {
                self.ig_on_gate.cancel_settling();
                self.engine_run_gate = SettleGate::Blocked;
            }
            _ => {}
        }
        let _ = self.poll_timers(now_ms);
    }

    pub fn on_ignition_timer_5sec(&mut self, raw: u8, now_ms: u64) {
        if !Self::is_valid_ig_raw(raw) {
            return;
        }
        if !self.acc_gate.is_on() || matches!(self.ig_raw, Some(0 | 2)) {
            return;
        }
        match raw {
            0 | 2 => {
                self.ig_on_gate = if matches!(self.ig_raw, Some(4 | 5)) {
                    SettleGate::Settling { since_ms: now_ms }
                } else {
                    SettleGate::Blocked
                };
                self.engine_run_gate = if self.ig_raw == Some(5) {
                    SettleGate::Settling { since_ms: now_ms }
                } else {
                    SettleGate::Blocked
                };
            }
            4 | 6 => {
                self.ig_on_gate = SettleGate::Allowed;
                if self.ig_raw != Some(5) {
                    self.engine_run_gate = SettleGate::Blocked;
                }
            }
            5 => {
                self.ig_on_gate = SettleGate::Allowed;
                self.engine_run_gate = if matches!(self.ig_raw, None | Some(5)) {
                    SettleGate::Allowed
                } else {
                    SettleGate::Blocked
                };
            }
            _ => {}
        }
    }

    pub fn poll_timers(&mut self, now_ms: u64) -> bool {
        if !self.acc_gate.is_on() {
            self.expire_stale_ig_if_acc_off(now_ms);
            return false;
        }
        let mut changed = false;
        if matches!(self.ig_raw, Some(4 | 5))
            && self
                .ig_on_gate
                .poll_elapsed(now_ms, WARNING_IGNITION_SETTLE_MS)
        {
            changed = true;
        }
        if self.ig_raw == Some(5)
            && self
                .engine_run_gate
                .poll_elapsed(now_ms, WARNING_IGNITION_SETTLE_MS)
        {
            self.ig_on_gate = SettleGate::Allowed;
            changed = true;
        }
        changed
    }

    pub fn allowed_vehicle_warning_bits(&self) -> u64 {
        if !self.ig_on_gate.is_allowed() {
            return 0;
        }
        let fuel = self.fuel_type();
        let is_hev = fuel == Some(5);
        let diesel_allowed = fuel.map_or(true, |f| matches!(f, 3 | 4 | 11));
        let ieloop_allowed = self.regen_type.map_or(true, |r| r == 2);
        let awd_allowed = self.drive_type.map_or(true, |d| d == 4);

        let mut allowed = WARN_BITS_MASK_0157
            | WARN_BITS_MASK_0106
            | WARN_BITS_MASK_0143
            | WARN_BITS_MASK_0102
            | WARN_BITS_MASK_0158;

        if !self.engine_run_gate.is_allowed() || is_hev {
            allowed &= !WARN_ENGINE_RUN_NON_HEV_MASK;
        }
        if is_hev {
            allowed &= !WARN_OIL_LEVEL;
        } else if fuel.is_some() {
            // Cluster-mediated `0x0143 p[8]` (`WARN_TPMS`) is strictly HEV (`fuel_type == 5`);
            // non-HEV vehicles emit TPMS alerts on `0x0120 p[2]` (`EvtSafetyAndAdas.tpms_display`).
            allowed &= !WARN_TPMS;
        }
        if !diesel_allowed {
            allowed &= !WARN_DIESEL_ONLY_MASK;
        }
        if !ieloop_allowed {
            allowed &= !WARN_REGEN_BRK_FAIL;
        }
        if !awd_allowed {
            allowed &= !WARN_AWD_4X4;
        }
        allowed
    }

    #[inline]
    pub fn allows_engine_run_non_hev(&self) -> bool {
        self.ig_on_gate.is_allowed()
            && self.engine_run_gate.is_allowed()
            && self.fuel_type() != Some(5)
    }

    #[inline]
    pub fn allows_tpms_0120(&self) -> bool {
        self.ig_on_gate.is_allowed() && self.fuel_type() != Some(5)
    }

    pub fn allowed_smartbrake_fault_bits(&self) -> u8 {
        if !self.ig_on_gate.is_allowed() {
            return 0;
        }
        let mut allowed = 0u8;
        if self
            .pcs_mrcc_type
            .map_or(true, |p| matches!(p, 2 | 7 | 8 | 9))
        {
            allowed |= ADAS_FAULT_ACC_FAIL;
        }
        if self
            .pcs_mrcc_type
            .map_or(true, |p| matches!(p, 2 | 4 | 5 | 7 | 8 | 9 | 11 | 12))
        {
            allowed |= ADAS_FAULT_PCS_FAIL;
        }
        allowed
    }

    pub fn allowed_ccm_fault_bits(&self) -> u8 {
        if !self.ig_on_gate.is_allowed() {
            return 0;
        }
        let mut allowed = 0u8;
        if self
            .pcs_mrcc_type
            .map_or(true, |p| matches!(p, 7 | 8 | 11 | 12))
        {
            allowed |= ADAS_FAULT_DRSS_FAIL;
        }
        if self
            .pcs_mrcc_type
            .map_or(true, |p| matches!(p, 2 | 4 | 5 | 7 | 8 | 9 | 11 | 12))
        {
            allowed |= ADAS_FAULT_RADAR_BLOCKED;
        }
        allowed
    }

    #[inline]
    pub fn allows_washer_fluid_warn(&self) -> bool {
        self.ig_on_gate.is_allowed() && self.washer_lvl_equipped != Some(false)
    }
}

#[cfg(test)]
#[path = "test_warning_gate.rs"]
mod tests;
