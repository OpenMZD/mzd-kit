// SPDX-License-Identifier: GPL-3.0-or-later
//! Shutdown, post-drive `PowerHold`, Reverse-inhibit, and `tick()` lifecycle transitions
//! for [`PowerSupervisor`].

use super::supervisor::PowerSupervisor;
use super::{
    PowerAction, PowerLifecycle, SafeShutdownLatch, ACC_OFF_DEBOUNCE_MS, BATTERY_MAX_AGE_MS,
    SAFE_SHUTDOWN_CRANK_DEBOUNCE_MS, UNCALIBRATED_POWER_HOLD_MS,
};
use mzd_protocol::{
    AckStatus, ShutdownReason, GUEST_QUIESCE_BUDGET_MS, MAX_POWER_HOLD_MS, VIP_POWER_CUT_CEILING_MS,
};

impl PowerSupervisor {
    pub fn on_safe_shutdown(&mut self, now_ms: u64) -> Vec<PowerAction> {
        self.on_safe_shutdown_with_reverse(now_ms, false)
    }

    /// Handle VIP `MSG_SAFE_SHUTDOWN` (`0x00e1`) using [`SafeShutdownLatch`] and [`PowerLifecycle`].
    pub fn on_safe_shutdown_with_reverse(
        &mut self,
        now_ms: u64,
        reverse_active: bool,
    ) -> Vec<PowerAction> {
        if self.lifecycle.is_powering_down() {
            return Vec::new();
        }
        let immediate_phase = self.deferred_shutdown_reason.is_some()
            || match self.lifecycle {
                PowerLifecycle::PreWake { .. }
                | PowerLifecycle::PowerHold { .. }
                | PowerLifecycle::Quiescing { .. }
                | PowerLifecycle::PoweringDown { .. } => true,
                PowerLifecycle::AccOffDebounce { started_ms, .. } => {
                    self.client_hold_requested
                        || now_ms.saturating_sub(started_ms) >= ACC_OFF_DEBOUNCE_MS
                }
                PowerLifecycle::Running => false,
            };
        if !immediate_phase {
            if matches!(self.safe_shutdown, SafeShutdownLatch::None) {
                self.safe_shutdown = SafeShutdownLatch::PendingCrankDebounce {
                    armed_at_ms: now_ms,
                };
            }
            return self.ensure_hw_power_hold_if(reverse_active);
        }
        self.safe_shutdown = SafeShutdownLatch::Confirmed;
        if reverse_active {
            self.deferred_shutdown_reason = Some(ShutdownReason::LowVoltage);
            return self.ensure_hw_power_hold_if(true);
        }
        self.release_client_hold_state();
        self.begin_quiesce(ShutdownReason::LowVoltage, now_ms)
    }

    pub fn set_client_power_hold(&mut self, hold: bool, now_ms: u64) -> Vec<PowerAction> {
        self.set_client_power_hold_checked(hold, now_ms, false)
            .unwrap_or_default()
    }

    /// Assert or release Guest `CmdPowerHold` (fail-closed `InhibitedByReverse` on release in Reverse).
    pub fn set_client_power_hold_checked(
        &mut self,
        hold: bool,
        now_ms: u64,
        reverse_active: bool,
    ) -> Result<Vec<PowerAction>, AckStatus> {
        if !hold && reverse_active {
            return Err(AckStatus::InhibitedByReverse);
        }
        let mut actions = Vec::new();
        if hold {
            self.client_hold_requested = true;
            if !self.acc_on && !reverse_active && !self.lifecycle.is_quiescing() {
                if self.safe_shutdown.confirm_if_pending() || self.battery.is_fresh_critical(now_ms)
                {
                    self.release_client_hold_state();
                    actions.extend(self.begin_quiesce(ShutdownReason::LowVoltage, now_ms));
                    return Ok(actions);
                }
                if matches!(self.lifecycle, PowerLifecycle::AccOffDebounce { .. }) {
                    self.lifecycle = PowerLifecycle::PowerHold {
                        started_ms: now_ms,
                        battery_anchor_ms: now_ms,
                    };
                }
            }
            actions.extend(self.ensure_hw_power_hold_if(true));
        } else {
            let was_holding_post_drive = self.is_post_drive_hold_active();
            let debounce_elapsed = match self.lifecycle {
                PowerLifecycle::AccOffDebounce { started_ms, .. } => {
                    now_ms.saturating_sub(started_ms) >= ACC_OFF_DEBOUNCE_MS
                }
                _ => false,
            };
            self.release_client_hold_state();
            if !self.acc_on
                && !self.lifecycle.is_prewake()
                && !self.lifecycle.is_quiescing()
                && (was_holding_post_drive || debounce_elapsed)
            {
                actions.extend(self.begin_quiesce(ShutdownReason::AccOff, now_ms));
            }
        }
        Ok(actions)
    }

    pub fn on_guest_powerdown_ready(&mut self) -> Vec<PowerAction> {
        self.on_guest_powerdown_ready_checked(false)
            .unwrap_or_default()
    }

    /// Defer a guest acknowledgment until the next hardware drain. An ACC or
    /// Reverse edge received in the same tick can still cancel the release.
    pub fn begin_quiesce_flush(&mut self) {
        self.flush_pending = matches!(self.lifecycle, PowerLifecycle::Quiescing { .. });
    }

    pub fn poll_quiesce_flush(&mut self, done: bool) {
        // Never delay a low-voltage shutdown for optional diagnostic output.
        if done
            || !matches!(
                self.lifecycle,
                PowerLifecycle::Quiescing {
                    reason: ShutdownReason::AccOff,
                    ..
                }
            )
        {
            self.flush_pending = false;
        }
    }

    pub fn awaiting_quiesce_flush(&self) -> bool {
        self.flush_pending
            && matches!(
                self.lifecycle,
                PowerLifecycle::Quiescing {
                    guest_acked: true,
                    ..
                }
            )
    }

    pub(crate) fn guest_powerdown_acked(&self) -> bool {
        matches!(
            self.before_release,
            Some(PowerLifecycle::Quiescing {
                guest_acked: true,
                ..
            })
        )
    }

    /// Restore the original deadline and reason when a GPIO edge arrives during
    /// the storage barrier and neither power release reached the VIP FIFO.
    pub fn retract_unqueued_powerdown(&mut self, held: bool) {
        if self.lifecycle.is_powering_down() {
            if let Some(previous) = self.before_release.take() {
                self.lifecycle = previous;
                self.hw_power_hold = held;
            }
        }
    }

    pub(crate) fn quiesce_deadline_ms(&self) -> Option<u64> {
        match self.lifecycle {
            PowerLifecycle::Quiescing { started_ms, .. } => {
                Some(started_ms.saturating_add(u64::from(GUEST_QUIESCE_BUDGET_MS)))
            }
            _ => None,
        }
    }

    /// Guest confirmed `$MZD_GUEST_DIR` flush complete (`CmdPowerdownReady`).
    pub fn on_guest_powerdown_ready_checked(
        &mut self,
        reverse_active: bool,
    ) -> Result<Vec<PowerAction>, AckStatus> {
        if reverse_active {
            return Err(AckStatus::InhibitedByReverse);
        }
        if let PowerLifecycle::Quiescing {
            ref mut guest_acked,
            ..
        } = self.lifecycle
        {
            *guest_acked = true;
            if self.flush_pending {
                return Ok(Vec::new());
            }
            Ok(self.finish_powerdown())
        } else {
            Ok(Vec::new())
        }
    }

    /// Synchronize power safety state on hardware Reverse engage / release transitions.
    pub fn on_reverse_changed(&mut self, engaged: bool, now_ms: u64) -> Vec<PowerAction> {
        if engaged {
            self.pause_quiescing_for_reverse(now_ms);
            return self.ensure_hw_power_hold_if(true);
        }
        if let Some(reason) = self.deferred_shutdown_reason.take() {
            self.safe_shutdown.confirm_if_pending();
            self.release_client_hold_state();
            return self.begin_quiesce(reason, now_ms);
        }
        if let Some(ss_actions) = self.resolve_pending_safe_shutdown(now_ms, false) {
            return ss_actions;
        }
        if !self.acc_on
            && self.client_hold_requested
            && matches!(self.lifecycle, PowerLifecycle::AccOffDebounce { .. })
        {
            self.lifecycle = PowerLifecycle::PowerHold {
                started_ms: now_ms,
                battery_anchor_ms: now_ms,
            };
        }
        Vec::new()
    }

    pub fn tick(&mut self, now_ms: u64, reverse_active: bool) -> Vec<PowerAction> {
        if reverse_active {
            return self.tick_reverse(now_ms);
        }

        let mut actions = Vec::new();
        if let Some(reason) = self.deferred_shutdown_reason.take() {
            self.safe_shutdown.confirm_if_pending();
            self.release_client_hold_state();
            actions.extend(self.begin_quiesce(reason, now_ms));
        }

        if let Some(ss_actions) = self.resolve_pending_safe_shutdown(now_ms, false) {
            actions.extend(ss_actions);
        }

        match self.lifecycle {
            PowerLifecycle::PowerHold {
                started_ms,
                battery_anchor_ms,
            } => actions.extend(self.tick_power_hold(now_ms, started_ms, battery_anchor_ms)),
            PowerLifecycle::PreWake { started_ms } => {
                actions.extend(self.tick_prewake(now_ms, started_ms));
            }
            PowerLifecycle::AccOffDebounce { started_ms, .. } => {
                actions.extend(self.tick_acc_off_debounce(now_ms, started_ms));
            }
            PowerLifecycle::Running
            | PowerLifecycle::Quiescing { .. }
            | PowerLifecycle::PoweringDown { .. } => {}
        }

        if let PowerLifecycle::Quiescing {
            started_ms,
            guest_acked,
            ..
        } = self.lifecycle
        {
            let timed_out = now_ms.saturating_sub(started_ms) >= u64::from(GUEST_QUIESCE_BUDGET_MS);
            if (guest_acked && !self.flush_pending) || timed_out {
                actions.extend(self.finish_powerdown());
            }
        }

        actions
    }

    fn tick_reverse(&mut self, now_ms: u64) -> Vec<PowerAction> {
        self.pause_quiescing_for_reverse(now_ms);
        let _ = self.resolve_pending_safe_shutdown(now_ms, true);
        self.ensure_hw_power_hold_if(true)
    }

    fn tick_power_hold(
        &mut self,
        now_ms: u64,
        started_ms: u64,
        battery_anchor_ms: u64,
    ) -> Vec<PowerAction> {
        if self.acc_on || !self.client_hold_requested {
            return Vec::new();
        }
        let cap = if self.battery.is_calibrated() {
            u64::from(MAX_POWER_HOLD_MS)
        } else {
            UNCALIBRATED_POWER_HOLD_MS
        }
        .min(u64::from(VIP_POWER_CUT_CEILING_MS));
        if now_ms.saturating_sub(started_ms) >= cap {
            self.release_client_hold_state();
            return self.begin_quiesce(ShutdownReason::AccOff, now_ms);
        }
        if self.battery.is_calibrated() {
            let last_atod = self.battery.ts_ms().unwrap_or(0).max(battery_anchor_ms);
            if now_ms.saturating_sub(last_atod) >= BATTERY_MAX_AGE_MS {
                self.release_client_hold_state();
                return self.begin_quiesce(ShutdownReason::LowVoltage, now_ms);
            }
        }
        Vec::new()
    }

    fn tick_prewake(&mut self, now_ms: u64, started_ms: u64) -> Vec<PowerAction> {
        if self.acc_on {
            return Vec::new();
        }
        let cap = self
            .cfg
            .prewake_timeout_ms
            .min(u64::from(MAX_POWER_HOLD_MS))
            .min(u64::from(VIP_POWER_CUT_CEILING_MS));
        let low_batt = self.battery.is_below_low_cutoff();
        let expired = now_ms.saturating_sub(started_ms) >= cap;
        if low_batt || expired {
            let reason = if low_batt {
                ShutdownReason::LowVoltage
            } else {
                ShutdownReason::AccOff
            };
            return self.begin_quiesce(reason, now_ms);
        }
        Vec::new()
    }

    fn tick_acc_off_debounce(&mut self, now_ms: u64, started_ms: u64) -> Vec<PowerAction> {
        if self.acc_on {
            return Vec::new();
        }
        if self.client_hold_requested {
            self.lifecycle = PowerLifecycle::PowerHold {
                started_ms: now_ms,
                battery_anchor_ms: now_ms,
            };
            return self.tick_power_hold(now_ms, now_ms, now_ms);
        }
        if now_ms.saturating_sub(started_ms) >= ACC_OFF_DEBOUNCE_MS {
            let reason = if self.safe_shutdown.confirm_if_pending()
                || self.battery.is_fresh_critical(now_ms)
            {
                ShutdownReason::LowVoltage
            } else {
                ShutdownReason::AccOff
            };
            return self.begin_quiesce(reason, now_ms);
        }
        Vec::new()
    }

    /// Single SSOT expiry resolver for crank-debounced VIP `0x00E1` across `on_reverse_changed`,
    /// reverse-active `tick`, and normal `tick`.
    ///
    /// Cancels `SafeShutdownLatch` strictly when `self.acc_on && self.battery.is_proven_healthy(now_ms)`;
    /// otherwise fails closed to `Confirmed` (deferring under Reverse or beginning `LowVoltage` quiesce).
    fn resolve_pending_safe_shutdown(
        &mut self,
        now_ms: u64,
        reverse_active: bool,
    ) -> Option<Vec<PowerAction>> {
        let SafeShutdownLatch::PendingCrankDebounce { armed_at_ms } = self.safe_shutdown else {
            return None;
        };
        if self.lifecycle.is_quiescing()
            || now_ms.saturating_sub(armed_at_ms) < SAFE_SHUTDOWN_CRANK_DEBOUNCE_MS
        {
            return None;
        }
        if self.acc_on && self.battery.is_proven_healthy(now_ms) {
            self.safe_shutdown = SafeShutdownLatch::None;
            return Some(Vec::new());
        }
        self.safe_shutdown = SafeShutdownLatch::Confirmed;
        if reverse_active {
            self.deferred_shutdown_reason = Some(ShutdownReason::LowVoltage);
            Some(Vec::new())
        } else {
            self.release_client_hold_state();
            Some(self.begin_quiesce(ShutdownReason::LowVoltage, now_ms))
        }
    }

    fn pause_quiescing_for_reverse(&mut self, now_ms: u64) {
        if let PowerLifecycle::Quiescing {
            reason,
            stealth_dark,
            ..
        } = self.lifecycle
        {
            self.flush_pending = false;
            self.deferred_shutdown_reason.get_or_insert(reason);
            self.lifecycle = if self.acc_on {
                PowerLifecycle::Running
            } else {
                PowerLifecycle::AccOffDebounce {
                    started_ms: now_ms,
                    stealth_dark,
                }
            };
        }
    }

    fn ensure_hw_power_hold_if(&mut self, needed: bool) -> Vec<PowerAction> {
        if needed && !self.hw_power_hold {
            self.hw_power_hold = true;
            vec![PowerAction::SetPowerHold(true)]
        } else {
            Vec::new()
        }
    }

    pub(super) fn release_client_hold_state(&mut self) {
        self.client_hold_requested = false;
        self.battery.reset_low_voltage_streak();
    }

    pub(super) fn begin_quiesce(
        &mut self,
        reason: ShutdownReason,
        now_ms: u64,
    ) -> Vec<PowerAction> {
        if self.lifecycle.is_quiescing() {
            return Vec::new();
        }
        let stealth_dark = self.lifecycle.is_stealth_dark();
        self.lifecycle = PowerLifecycle::Quiescing {
            reason,
            started_ms: now_ms,
            guest_acked: false,
            stealth_dark,
        };
        self.flush_pending = false;
        vec![PowerAction::EmitShutdown {
            reason,
            deadline_ms: GUEST_QUIESCE_BUDGET_MS,
        }]
    }

    pub(super) fn finish_powerdown(&mut self) -> Vec<PowerAction> {
        let stealth_dark = self.lifecycle.is_stealth_dark();
        self.before_release = Some(self.lifecycle);
        self.lifecycle = PowerLifecycle::PoweringDown { stealth_dark };
        self.release_client_hold_state();
        let mut actions = vec![PowerAction::SignalPowerdownReady];
        if self.hw_power_hold {
            self.hw_power_hold = false;
            actions.push(PowerAction::SetPowerHold(false));
        }
        actions
    }
}
