// SPDX-License-Identifier: GPL-3.0-or-later
//! Typed [`PowerSupervisor`] core state, queries, battery intake, ignition/ACC, and pre-wake.

use super::battery::BatteryMonitor;
use super::{
    DisplayPowerMode, PowerAction, PowerConfig, PowerLifecycle, PowerPhase, SafeShutdownLatch,
    CRITICAL_BATTERY_MV,
};
use mzd_protocol::{HalEvent, IgnitionState, ShutdownReason};

#[derive(Debug, Clone)]
pub struct PowerSupervisor {
    pub(super) cfg: PowerConfig,
    pub(super) acc_on: bool,
    /// Authoritative hardware `GPIO106` (`DI_ACC_SENSE`) state once observed (`Some(false)` when
    /// booted with `init_acc_on == false` such as Door-Open Stealth Pre-Wake, or updated by
    /// `on_gpio106_acc`). When `Some(false)`, lagging 1 Hz CAN ignition telemetry (`0x0118[9]` /
    /// `0x00E2`) MUST NEVER re-assert `acc_on = true`, clear `stealth_dark`, or cancel `AccOff`.
    gpio106_acc: Option<bool>,
    pub ignition: IgnitionState,
    pub(super) battery: BatteryMonitor,
    pub(super) lifecycle: PowerLifecycle,
    pub(super) safe_shutdown: SafeShutdownLatch,
    pub(super) deferred_shutdown_reason: Option<ShutdownReason>,
    pub(super) client_hold_requested: bool,
    pub(super) flush_pending: bool,
    /// Exact pre-release phase, retained until the board has queued the VIP frames.
    pub(super) before_release: Option<PowerLifecycle>,
    pub(super) hw_power_hold: bool,
}

impl PowerSupervisor {
    pub fn new(cfg: PowerConfig) -> Self {
        let prewake_boot = cfg.prewake_enabled && !cfg.init_acc_on;
        let lifecycle = if cfg.init_acc_on {
            PowerLifecycle::Running
        } else if prewake_boot {
            PowerLifecycle::PreWake { started_ms: 0 }
        } else {
            PowerLifecycle::AccOffDebounce {
                started_ms: 0,
                stealth_dark: false,
            }
        };
        Self {
            cfg,
            acc_on: cfg.init_acc_on,
            gpio106_acc: (!cfg.init_acc_on).then_some(false),
            ignition: if cfg.init_acc_on {
                IgnitionState::Acc
            } else {
                IgnitionState::Off
            },
            battery: BatteryMonitor::default(),
            lifecycle,
            safe_shutdown: SafeShutdownLatch::None,
            deferred_shutdown_reason: None,
            client_hold_requested: false,
            flush_pending: false,
            before_release: None,
            hw_power_hold: prewake_boot || cfg.init_acc_on,
        }
    }

    #[inline]
    pub const fn lifecycle(&self) -> PowerLifecycle {
        self.lifecycle
    }

    #[inline]
    pub const fn safe_shutdown(&self) -> SafeShutdownLatch {
        self.safe_shutdown
    }

    #[inline]
    pub const fn power_phase(&self) -> PowerPhase {
        self.lifecycle.to_power_phase()
    }

    #[inline]
    pub const fn display_power_mode(&self) -> DisplayPowerMode {
        self.lifecycle.display_power_mode()
    }

    #[inline]
    pub const fn acc_on(&self) -> bool {
        self.acc_on
    }

    #[inline]
    pub const fn is_prewake_active(&self) -> bool {
        self.lifecycle.is_prewake()
    }

    #[inline]
    pub const fn is_stealth_dark(&self) -> bool {
        self.lifecycle.is_stealth_dark()
    }

    #[inline]
    pub const fn is_quiescing(&self) -> bool {
        self.lifecycle.is_quiescing()
    }

    #[inline]
    pub const fn is_safe_shutdown_seen(&self) -> bool {
        self.safe_shutdown.is_seen()
    }

    #[inline]
    pub const fn is_safe_shutdown_pending(&self) -> bool {
        self.safe_shutdown.is_pending()
    }

    #[inline]
    pub const fn is_power_hold_active(&self) -> bool {
        self.hw_power_hold
    }

    #[inline]
    pub const fn is_post_drive_hold_active(&self) -> bool {
        self.client_hold_requested && !self.acc_on && self.lifecycle.is_post_drive_hold()
    }

    #[inline]
    pub const fn battery_mv(&self) -> Option<u16> {
        self.battery.mv()
    }

    #[inline]
    pub const fn battery_ts_ms(&self) -> Option<u64> {
        self.battery.ts_ms()
    }

    #[inline]
    pub fn is_battery_fresh(&self, now_ms: u64) -> bool {
        self.battery.is_fresh(now_ms)
    }

    #[inline]
    pub fn is_battery_fresh_and_safe(&self, now_ms: u64) -> bool {
        self.battery.is_fresh_and_safe(now_ms)
    }

    #[inline]
    pub const fn is_battery_calibrated(&self) -> bool {
        self.battery.is_calibrated()
    }

    #[inline]
    pub const fn low_voltage_streak(&self) -> u8 {
        self.battery.low_voltage_streak()
    }

    #[inline]
    pub const fn has_deferred_shutdown(&self) -> bool {
        self.deferred_shutdown_reason.is_some()
    }

    #[inline]
    pub const fn acc_off_since_ms(&self) -> Option<u64> {
        match self.lifecycle {
            PowerLifecycle::AccOffDebounce { started_ms, .. }
            | PowerLifecycle::PowerHold { started_ms, .. } => Some(started_ms),
            PowerLifecycle::PreWake { .. }
            | PowerLifecycle::Running
            | PowerLifecycle::Quiescing { .. }
            | PowerLifecycle::PoweringDown { .. } => None,
        }
    }

    pub fn on_battery_mv(&mut self, mv: u16, now_ms: u64) -> Option<u16> {
        let (accepted, _) = self.on_battery_sample(mv, now_ms, false);
        accepted
    }

    /// Clear cached battery sample in simulator mode (`SimInject::BatteryMv { mv: 0 }`).
    pub fn clear_battery_for_sim(&mut self) {
        self.battery.clear_for_sim();
    }

    /// Apply simulator-injected ACC and ignition transitions.
    ///
    /// When `instant_acc_off` is `true` (virtual CMU profile), falling ACC outside Reverse and
    /// `PowerHold` enters `Quiescing(AccOff)` immediately without the `3 s` physical starter-crank
    /// ride-through delay, while preserving FMVSS 111 Reverse power hold and `PowerHold` semantics.
    pub fn on_sim_acc_changed(
        &mut self,
        on: bool,
        ignition: IgnitionState,
        now_ms: u64,
        reverse_active: bool,
        instant_acc_off: bool,
    ) -> Vec<PowerAction> {
        if on {
            let acts = self.on_acc_changed_with_reverse(true, now_ms, reverse_active);
            self.ignition = ignition;
            return acts;
        }
        let mut acts = self.on_acc_changed_with_reverse(false, now_ms, reverse_active);
        self.ignition = ignition;
        if instant_acc_off && !self.client_hold_requested && !self.lifecycle.is_quiescing() {
            if reverse_active {
                self.deferred_shutdown_reason = Some(ShutdownReason::AccOff);
                if !self.hw_power_hold {
                    self.hw_power_hold = true;
                    acts.push(PowerAction::SetPowerHold(true));
                }
            } else {
                acts.extend(self.begin_quiesce(ShutdownReason::AccOff, now_ms));
            }
        }
        acts
    }

    /// Ingest a calibrated 12 V rail sample (`mV`), enforcing fail-closed plausibility bounds
    /// (`5_000..=20_000 mV`) and ACC-OFF battery protection without short-circuiting the
    /// `3_000 ms` `AccOffDebounce` starter-crank ride-through window.
    pub fn on_battery_sample(
        &mut self,
        mv: u16,
        now_ms: u64,
        reverse_active: bool,
    ) -> (Option<u16>, Vec<PowerAction>) {
        let Some(mv) = self.battery.record_sample(mv, now_ms) else {
            return (None, Vec::new());
        };
        if self.acc_on {
            self.battery.reset_low_voltage_streak();
            return (Some(mv), Vec::new());
        }

        let mut actions = Vec::new();
        if mv <= CRITICAL_BATTERY_MV {
            match self.lifecycle {
                PowerLifecycle::PreWake { .. } | PowerLifecycle::PowerHold { .. } => {
                    if reverse_active {
                        self.deferred_shutdown_reason = Some(ShutdownReason::LowVoltage);
                    } else {
                        self.safe_shutdown.confirm_if_pending();
                        self.release_client_hold_state();
                        actions.extend(self.begin_quiesce(ShutdownReason::LowVoltage, now_ms));
                    }
                }
                PowerLifecycle::Quiescing { .. } => {
                    if reverse_active {
                        self.deferred_shutdown_reason = Some(ShutdownReason::LowVoltage);
                    } else {
                        actions.extend(self.finish_powerdown());
                    }
                }
                PowerLifecycle::Running
                | PowerLifecycle::AccOffDebounce { .. }
                | PowerLifecycle::PoweringDown { .. } => {}
            }
            return (Some(mv), actions);
        }

        if self.is_post_drive_hold_active()
            && !reverse_active
            && self.battery.advance_hold_low_voltage(mv)
        {
            self.release_client_hold_state();
            actions.extend(self.begin_quiesce(ShutdownReason::LowVoltage, now_ms));
        }

        (Some(mv), actions)
    }

    pub fn on_ignition(&mut self, ign: IgnitionState, now_ms: u64) -> Vec<PowerAction> {
        if self.gpio106_acc == Some(false)
            || self.safe_shutdown.is_seen()
            || self.lifecycle.is_powering_down()
        {
            // While a crank-debounced `0x00E1` is pending under `acc_on == true`, track
            // change-driven CAN ignition updates (`Start -> Run`) while returning 0 actions
            // so CAN ignition can never cancel `SafeShutdownLatch`.
            if self.safe_shutdown.is_pending()
                && self.acc_on
                && !self.lifecycle.is_quiescing()
                && self.gpio106_acc != Some(false)
            {
                self.ignition = ign;
            }
            return Vec::new();
        }
        self.ignition = ign;
        // Never synthesize AccOff from IgnitionState::Off (ACC-only mode and bench CMUs stay ON).
        if ign != IgnitionState::Off {
            self.on_acc_changed(true, now_ms)
        } else {
            Vec::new()
        }
    }

    /// Apply an authoritative debounced edge from hardware `GPIO106` (`DI_ACC_SENSE`).
    pub fn on_gpio106_acc(
        &mut self,
        on: bool,
        now_ms: u64,
        reverse_active: bool,
    ) -> Vec<PowerAction> {
        self.gpio106_acc = Some(on);
        self.on_acc_changed_with_reverse(on, now_ms, reverse_active)
    }

    pub fn on_acc_changed(&mut self, on: bool, now_ms: u64) -> Vec<PowerAction> {
        self.on_acc_changed_with_reverse(on, now_ms, false)
    }

    pub fn on_acc_changed_with_reverse(
        &mut self,
        on: bool,
        now_ms: u64,
        reverse_active: bool,
    ) -> Vec<PowerAction> {
        let was_stealth = self.lifecycle.is_stealth_dark();
        let was_quiescing = self.lifecycle.is_quiescing();
        if self.acc_on == on && !(on && (was_stealth || was_quiescing)) {
            return Vec::new();
        }
        let was_acc_on = self.acc_on;
        self.acc_on = on;
        let mut actions = Vec::new();
        if on {
            self.battery.reset_low_voltage_streak();
            self.deferred_shutdown_reason = None;
            self.safe_shutdown = SafeShutdownLatch::None;
            self.flush_pending = false;
            self.before_release = None;
            self.lifecycle = PowerLifecycle::Running;
            if was_stealth {
                actions.push(PowerAction::SyncStealth {
                    stealth_dark: false,
                    stealth_muted: false,
                });
            }
            if !self.hw_power_hold || !was_acc_on || was_quiescing {
                self.hw_power_hold = true;
                actions.push(PowerAction::SetPowerHold(true));
            }
            return actions;
        }

        self.ignition = IgnitionState::Off;
        self.battery.reset_low_voltage_streak();
        if self.lifecycle.is_quiescing() {
            return actions;
        }
        let started_ms = self.acc_off_since_ms().unwrap_or(now_ms);
        self.lifecycle = PowerLifecycle::AccOffDebounce {
            started_ms,
            stealth_dark: was_stealth,
        };
        if self.client_hold_requested {
            if self.battery.is_fresh_critical(now_ms) || self.safe_shutdown.is_pending() {
                self.safe_shutdown.confirm_if_pending();
                if reverse_active {
                    self.deferred_shutdown_reason = Some(ShutdownReason::LowVoltage);
                } else {
                    self.release_client_hold_state();
                    actions.extend(self.begin_quiesce(ShutdownReason::LowVoltage, now_ms));
                }
            } else if !reverse_active {
                self.lifecycle = PowerLifecycle::PowerHold {
                    started_ms: now_ms,
                    battery_anchor_ms: now_ms,
                };
                if !self.hw_power_hold {
                    self.hw_power_hold = true;
                    actions.push(PowerAction::SetPowerHold(true));
                }
            }
        }
        actions
    }

    pub fn on_door_unlock(&mut self, now_ms: u64) -> Vec<PowerAction> {
        // Repeat unlock reports must neither extend pre-wake nor cancel shutdown.
        if self.acc_on
            || !self.cfg.prewake_enabled
            || self.battery.is_below_low_cutoff()
            || self.is_prewake_active()
            || self.is_quiescing()
            || self.is_safe_shutdown_seen()
            || self.has_deferred_shutdown()
        {
            return Vec::new();
        }
        self.lifecycle = PowerLifecycle::PreWake { started_ms: now_ms };
        let mut actions = vec![PowerAction::SyncStealth {
            stealth_dark: true,
            stealth_muted: true,
        }];
        if !self.hw_power_hold {
            self.hw_power_hold = true;
            actions.push(PowerAction::SetPowerHold(true));
        }
        actions
    }

    pub fn to_hal_event(&self, now_ms: u64) -> HalEvent {
        HalEvent::Power {
            acc_on: self.acc_on,
            ignition: self.ignition,
            battery_mv: self.battery.mv(),
            prewake_active: self.lifecycle.is_prewake(),
            stealth_dark: self.lifecycle.is_stealth_dark(),
            quiescing: self.lifecycle.is_quiescing(),
            power_hold_active: self.hw_power_hold,
            battery_fresh: self.battery.is_fresh(now_ms),
            power_phase: self.lifecycle.to_power_phase(),
            display_power_mode: self.lifecycle.display_power_mode(),
        }
    }
}
