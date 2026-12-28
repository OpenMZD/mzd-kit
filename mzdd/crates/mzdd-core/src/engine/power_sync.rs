// SPDX-License-Identifier: GPL-3.0-or-later
//! Power actions, ACC/GPIO106 transitions, GPIO43 Reverse coordination, camera power, and power tick.

use super::state::MzdCoreEngine;
use super::types::EngineStepOutput;
use crate::bus::HwBusCommand;
use crate::power::{PowerAction, PowerPhase, ACC_OFF_DEBOUNCE_MS, SAFE_SHUTDOWN_CRANK_DEBOUNCE_MS};
use mzd_protocol::{HalEvent, IgnitionState, ShutdownReason};

impl MzdCoreEngine {
    pub(super) fn record_power_diag(
        &mut self,
        now_ms: u64,
        msg: String,
        out: &mut EngineStepOutput,
    ) {
        self.flight.record(now_ms, "power", &msg);
        out.power_logs.push(msg);
    }

    pub(super) fn sync_camera_power(&mut self, now_ms: u64, out: &mut EngineStepOutput) {
        let rev = self.dual_rev.is_effective_reverse();
        let detected = self.cam.is_detected();
        let camera_power_sleep = self.power.is_quiescing()
            || (self.power.is_safe_shutdown_seen() && !self.power.is_safe_shutdown_pending())
            || self.power.is_stealth_dark();
        let speed_x10 = self.telem.speed_kph_x10();
        if let Some(en) =
            self.cam_pwr
                .evaluate(now_ms, rev, camera_power_sleep, detected, speed_x10)
        {
            self.flight.record(
                now_ms,
                "camera",
                &format!("power_en={en} rev={rev} detected={detected} speed_x10={speed_x10}"),
            );
            out.bus_tx.push(HwBusCommand::CameraPower(en));
        }
    }

    pub(super) fn apply_power_actions(
        &mut self,
        actions: Vec<PowerAction>,
        now_ms: u64,
        out: &mut EngineStepOutput,
    ) {
        for a in actions {
            match a {
                PowerAction::SetPowerHold(h) => out.bus_tx.push(HwBusCommand::PowerHold(h)),
                PowerAction::EmitShutdown {
                    reason,
                    deadline_ms,
                } => {
                    out.persistence.guest_storage_sync = true;
                    out.desired_pwm = Some(self.effective_lvds_pwm());
                    self.audio.tau_gate.on_acc_off();
                    self.hud.clear_for_safety(
                        "shutdown",
                        &mut self.oem,
                        &mut self.hud_tx,
                        now_ms,
                        &mut self.flight,
                        out,
                    );
                    self.hud_tx.on_power_sleep();
                    if !self.dual_rev.is_effective_reverse() {
                        self.audio.set_stealth_muted(true);
                        out.audio_hw = Some(self.audio.hw_target());
                        if self.audio.is_bose() {
                            out.bus_tx.push(HwBusCommand::TauMute {
                                muted: true,
                                mute_type: crate::audio::MUTE_TYPE_EVENT,
                            });
                        }
                    }
                    out.hal_events.push(HalEvent::ShutdownRequested {
                        reason,
                        deadline_ms,
                    });
                    self.record_power_diag(
                        now_ms,
                        format!(
                            "shutdown_requested reason={reason:?} deadline_ms={deadline_ms} acc={} batt_mv={:?} fresh={} safe_shutdown={}",
                            self.power.acc_on(),
                            self.power.battery_mv(),
                            self.power.is_battery_fresh(now_ms),
                            self.power.is_safe_shutdown_seen()
                        ),
                        out,
                    );
                    self.warnings
                        .on_shutdown_requested(now_ms, &mut self.flight, out);
                }
                PowerAction::SignalPowerdownReady => {
                    self.flight.record(
                        now_ms,
                        "power",
                        &format!(
                            "powerdown_storage_begin guest_ack={}",
                            self.power.guest_powerdown_acked()
                        ),
                    );

                    out.persistence.guest_storage_sync = true;
                    out.bus_tx.push(HwBusCommand::PowerdownReady);
                    self.record_power_diag(
                        now_ms,
                        format!(
                            "powerdown_ready vip_tx=0x0051:1,0x0043:{} batt_mv={:?}",
                            u8::from(self.power.is_power_hold_active()),
                            self.power.battery_mv()
                        ),
                        out,
                    );
                }
                PowerAction::SyncStealth {
                    stealth_dark,
                    stealth_muted,
                } => {
                    self.backlight.set_stealth_dark(stealth_dark);
                    self.audio.set_stealth_muted(stealth_muted);
                    if stealth_dark {
                        self.hud.clear_for_safety(
                            "stealth",
                            &mut self.oem,
                            &mut self.hud_tx,
                            now_ms,
                            &mut self.flight,
                            out,
                        );
                        self.hud_tx.on_power_sleep();
                    }
                    out.desired_pwm = Some(self.effective_lvds_pwm());
                    if !stealth_dark && self.is_display_modeset_ready() {
                        out.lvds_wake_requested = true;
                    }
                    out.audio_hw = Some(self.audio.hw_target());
                    out.hal_events
                        .push(self.backlight.to_hal_event(self.is_drm_failover_active()));
                }
            }
        }
    }

    pub(super) fn sync_reverse_change(&mut self, now_ms: u64, out: &mut EngineStepOutput) {
        let rev_now = self.dual_rev.is_effective_reverse();
        if self.guest.take_reverse_change(rev_now) {
            self.flight.record(
                now_ms,
                "reverse",
                &format!(
                    "engaged={rev_now} source={:?}",
                    self.dual_rev.primary_source()
                ),
            );
            let prev_phase = self.power.power_phase();
            let prev_display_mode = self.power.display_power_mode();
            let was_quiescing = self.power.is_quiescing();
            if self.backlight.set_reverse(rev_now, now_ms) {
                out.desired_pwm = Some(self.effective_lvds_pwm());
                if rev_now
                    && (self.power.is_stealth_dark() || was_quiescing)
                    && self.is_display_modeset_ready()
                {
                    out.lvds_wake_requested = true;
                }
                out.hal_events
                    .push(self.backlight.to_hal_event(self.is_drm_failover_active()));
            }
            let p_acts = self.power.on_reverse_changed(rev_now, now_ms);
            if rev_now && was_quiescing {
                out.desired_pwm = Some(self.effective_lvds_pwm());
                if self.is_display_modeset_ready() {
                    out.lvds_wake_requested = true;
                }
            }
            let power_changed = !p_acts.is_empty()
                || self.power.power_phase() != prev_phase
                || self.power.display_power_mode() != prev_display_mode
                || self.power.is_quiescing() != was_quiescing;
            if !p_acts.is_empty() {
                self.apply_power_actions(p_acts, now_ms, out);
            }
            if power_changed {
                out.hal_events.push(self.power.to_hal_event(now_ms));
            }
            if rev_now {
                self.hud.clear_for_safety(
                    "reverse",
                    &mut self.oem,
                    &mut self.hud_tx,
                    now_ms,
                    &mut self.flight,
                    out,
                );
            }
            out.hal_events.push(HalEvent::Reverse {
                engaged: rev_now,
                source: self.dual_rev.primary_source(),
            });
            out.hal_events.push(self.lifecycle_event(now_ms));
            if !rev_now {
                self.drm.clear_guest_yielded();
            }
            self.sync_camera_power(now_ms, out);
            self.evaluate_drm_failover(now_ms, out);
        }
    }

    pub(super) fn sync_audio_and_display_on_acc_transition(
        &mut self,
        was_acc: bool,
        was_stealth_dark: bool,
        was_quiescing: bool,
        now_ms: u64,
        out: &mut EngineStepOutput,
    ) {
        if self.is_tau_audio_allowed() && (!was_acc || was_stealth_dark || was_quiescing) {
            // Reverse can defer quiesce before the rising ACC edge. Clear the
            // shutdown mute on a genuine wake even in that order. The driver's
            // own entertainment mute remains independent.
            let prev_hw = self.audio.hw_target();
            self.audio.set_stealth_muted(false);
            if was_quiescing || self.audio.hw_target() != prev_hw {
                out.audio_hw = Some(self.audio.hw_target());
            }
            if was_quiescing {
                self.flight
                    .record(now_ms, "power", "acc_on cancelled_shutdown rearm_tau=true");
                out.desired_pwm = Some(self.effective_lvds_pwm());
                if self.is_display_modeset_ready() {
                    out.lvds_wake_requested = true;
                }
            }
            // TAU & Bose external amp power down during Door-Open Stealth Pre-Wake,
            // ACC-OFF PowerHold, and Quiescing. Arm the post-ACC wake window instead of
            // firing CMUMEDIA at `T_acc + 0 ms` while the amp is still powered off.
            self.audio.on_acc_wake(now_ms);
            self.hud_tx.on_power_sleep();
            self.oem.settings.clear_pending_tx();
            self.audio_sync.reset_on_acc_wake();
            out.bus_tx.push(HwBusCommand::TauQueryStatus);
            out.bus_tx.push(HwBusCommand::TauGetPromptVolumes);
            if !was_acc && self.backlight.on_acc_on(now_ms) {
                out.desired_pwm = Some(self.effective_lvds_pwm());
                out.hal_events
                    .push(self.backlight.to_hal_event(self.is_drm_failover_active()));
            }
        } else if was_acc && !self.power.acc_on() {
            self.audio.tau_gate.on_acc_off();
            self.audio_sync.clear_deferred();
            self.oem.settings.clear_pending_tx();
            self.hud.clear_for_safety(
                "acc_off",
                &mut self.oem,
                &mut self.hud_tx,
                now_ms,
                &mut self.flight,
                out,
            );
            self.hud_tx.on_power_sleep();
        }
    }

    pub(super) fn apply_acc_changed(
        &mut self,
        on: bool,
        source: &str,
        from_gpio106: bool,
        now_ms: u64,
        out: &mut EngineStepOutput,
    ) {
        let was_acc = self.power.acc_on();
        let prev_phase = self.power.power_phase();
        let prev_acc_off_since = self.power.acc_off_since_ms();
        let was_ss_pending = self.power.is_safe_shutdown_pending();
        let was_stealth_dark = self.power.is_stealth_dark();
        let was_quiescing = self.power.is_quiescing();
        let rev = self.dual_rev.is_effective_reverse();
        let acts = if from_gpio106 {
            self.power.on_gpio106_acc(on, now_ms, rev)
        } else {
            self.power.on_acc_changed_with_reverse(on, now_ms, rev)
        };
        let new_phase = self.power.power_phase();
        self.record_power_diag(
            now_ms,
            format!(
                "acc_changed={on} src={source} phase={new_phase:?} batt_mv={:?}",
                self.power.battery_mv()
            ),
            out,
        );
        if prev_phase != PowerPhase::AccOffDebounce && new_phase == PowerPhase::AccOffDebounce {
            self.record_power_diag(
                now_ms,
                format!(
                    "acc_off_debounce_start debounce_ms={ACC_OFF_DEBOUNCE_MS} batt_mv={:?}",
                    self.power.battery_mv()
                ),
                out,
            );
        } else if prev_phase == PowerPhase::AccOffDebounce && new_phase == PowerPhase::Running {
            let elapsed = prev_acc_off_since
                .map(|t0| now_ms.saturating_sub(t0))
                .unwrap_or(0);
            self.record_power_diag(
                now_ms,
                format!(
                    "acc_off_debounce_cancel src={source} elapsed_ms={elapsed} batt_mv={:?}",
                    self.power.battery_mv()
                ),
                out,
            );
        }
        if was_ss_pending
            && !self.power.is_safe_shutdown_pending()
            && !self.power.is_quiescing()
            && !self.power.has_deferred_shutdown()
        {
            self.record_power_diag(
                now_ms,
                format!(
                    "safe_shutdown_cancelled reason=acc_recovery src={source} batt_mv={:?}",
                    self.power.battery_mv()
                ),
                out,
            );
        }
        self.apply_power_actions(acts, now_ms, out);
        self.sync_audio_and_display_on_acc_transition(
            was_acc,
            was_stealth_dark,
            was_quiescing,
            now_ms,
            out,
        );
        self.sync_camera_power(now_ms, out);
        out.hal_events.push(self.power.to_hal_event(now_ms));
        self.evaluate_drm_failover(now_ms, out);
        self.warnings
            .on_acc_changed(self.power.acc_on(), now_ms, &mut self.flight, out);
    }

    pub(super) fn handle_bus_ignition_changed(
        &mut self,
        ign: IgnitionState,
        now_ms: u64,
        out: &mut EngineStepOutput,
        need_lifecycle: &mut bool,
    ) {
        let prev_acc = self.power.acc_on();
        let prev_ign = self.power.ignition;
        let prev_phase = self.power.power_phase();
        let prev_display_mode = self.power.display_power_mode();
        let prev_acc_off_since = self.power.acc_off_since_ms();
        let was_stealth_dark = self.power.is_stealth_dark();
        let was_quiescing = self.power.is_quiescing();
        let acts = self.power.on_ignition(ign, now_ms);
        let had_actions = !acts.is_empty();
        let new_phase = self.power.power_phase();
        if prev_phase == PowerPhase::AccOffDebounce && new_phase == PowerPhase::Running {
            let elapsed = prev_acc_off_since
                .map(|t0| now_ms.saturating_sub(t0))
                .unwrap_or(0);
            self.record_power_diag(
                now_ms,
                format!(
                    "acc_off_debounce_cancel src=ign elapsed_ms={elapsed} batt_mv={:?}",
                    self.power.battery_mv()
                ),
                out,
            );
        }
        self.apply_power_actions(acts, now_ms, out);
        self.sync_audio_and_display_on_acc_transition(
            prev_acc,
            was_stealth_dark,
            was_quiescing,
            now_ms,
            out,
        );
        if self.power.ignition != prev_ign
            || self.power.acc_on() != prev_acc
            || self.power.power_phase() != prev_phase
            || self.power.display_power_mode() != prev_display_mode
            || had_actions
        {
            out.hal_events.push(self.power.to_hal_event(now_ms));
        }
        if self.power.acc_on() != prev_acc {
            self.sync_camera_power(now_ms, out);
            *need_lifecycle = true;
            self.evaluate_drm_failover(now_ms, out);
        }
        self.warnings
            .on_ignition_and_acc(self.power.acc_on(), ign, now_ms, &mut self.flight, out);
    }

    pub(super) fn handle_bus_safe_shutdown(&mut self, now_ms: u64, out: &mut EngineStepOutput) {
        let rev = self.dual_rev.is_effective_reverse();
        let prev_phase = self.power.power_phase();
        let was_pending = self.power.is_safe_shutdown_pending();
        let was_deferred = self.power.has_deferred_shutdown();
        let acts = self.power.on_safe_shutdown_with_reverse(now_ms, rev);
        let fired = acts
            .iter()
            .any(|a| matches!(a, PowerAction::EmitShutdown { .. }))
            || (!was_deferred && self.power.has_deferred_shutdown());
        if self.power.is_safe_shutdown_pending() && !was_pending {
            self.record_power_diag(
                now_ms,
                format!(
                    "safe_shutdown_armed debounce_ms={SAFE_SHUTDOWN_CRANK_DEBOUNCE_MS} phase={:?} acc={} batt_mv={:?}",
                    self.power.power_phase(),
                    self.power.acc_on(),
                    self.power.battery_mv()
                ),
                out,
            );
        } else if fired {
            self.record_power_diag(
                now_ms,
                format!(
                    "safe_shutdown_fired immediate=true phase={prev_phase:?} rev={rev} batt_mv={:?}",
                    self.power.battery_mv()
                ),
                out,
            );
        }
        self.apply_power_actions(acts, now_ms, out);
        out.hal_events.push(self.power.to_hal_event(now_ms));
        self.evaluate_drm_failover(now_ms, out);
    }

    pub(super) fn handle_bus_battery_mv(
        &mut self,
        mv: u16,
        now_ms: u64,
        out: &mut EngineStepOutput,
        need_lifecycle: &mut bool,
    ) {
        let rev = self.dual_rev.is_effective_reverse();
        let prev_phase = self.power.power_phase();
        let was_deferred = self.power.has_deferred_shutdown();
        let (accepted, acts) = self.power.on_battery_sample(mv, now_ms, rev);
        if accepted.is_some() {
            let tripped = acts.iter().any(|a| {
                matches!(
                    a,
                    PowerAction::EmitShutdown {
                        reason: ShutdownReason::LowVoltage,
                        ..
                    } | PowerAction::SignalPowerdownReady
                )
            }) || (!was_deferred && self.power.has_deferred_shutdown());
            if tripped {
                self.record_power_diag(
                    now_ms,
                    format!(
                        "low_voltage_trip mv={mv} phase={prev_phase:?}->{:?} rev={rev}",
                        self.power.power_phase()
                    ),
                    out,
                );
            }
            self.apply_power_actions(acts, now_ms, out);
            out.hal_events.push(self.power.to_hal_event(now_ms));
            *need_lifecycle = true;
        }
    }

    pub(super) fn tick_power(&mut self, now_ms: u64, rev: bool, out: &mut EngineStepOutput) {
        let prev_phase = self.power.power_phase();
        let prev_display_mode = self.power.display_power_mode();
        let was_quiescing = self.power.is_quiescing();
        let was_ss_pending = self.power.is_safe_shutdown_pending();
        let was_ss_seen = self.power.is_safe_shutdown_seen();
        let was_deferred = self.power.has_deferred_shutdown();
        let previous = self.power.lifecycle();
        let p_acts = self.power.tick(now_ms, rev);
        if let crate::power::PowerLifecycle::PreWake { started_ms } = previous {
            if self.power.is_quiescing() {
                self.flight.record(
                    now_ms,
                    "power",
                    &format!("quiesce prewake_ms={}", now_ms.saturating_sub(started_ms)),
                );
            }
        }
        let new_phase = self.power.power_phase();
        let emit_shutdown_reason = p_acts.iter().find_map(|a| match a {
            PowerAction::EmitShutdown { reason, .. } => Some(*reason),
            _ => None,
        });
        if was_ss_pending && !self.power.is_safe_shutdown_pending() {
            if emit_shutdown_reason.is_some()
                || (!was_deferred && self.power.has_deferred_shutdown())
            {
                self.record_power_diag(
                    now_ms,
                    format!(
                        "safe_shutdown_fired immediate=false acc={} rev={rev} batt_mv={:?}",
                        self.power.acc_on(),
                        self.power.battery_mv()
                    ),
                    out,
                );
            } else {
                self.record_power_diag(
                    now_ms,
                    format!(
                        "safe_shutdown_cancelled reason=debounce_cleared acc={} batt_mv={:?}",
                        self.power.acc_on(),
                        self.power.battery_mv()
                    ),
                    out,
                );
            }
        }
        if prev_phase == PowerPhase::AccOffDebounce {
            if let Some(reason) = emit_shutdown_reason {
                self.record_power_diag(
                    now_ms,
                    format!(
                        "acc_off_debounce_expire reason={reason:?} batt_mv={:?}",
                        self.power.battery_mv()
                    ),
                    out,
                );
            }
        } else if !was_ss_pending && emit_shutdown_reason == Some(ShutdownReason::LowVoltage) {
            self.record_power_diag(
                now_ms,
                format!(
                    "low_voltage_trip phase={prev_phase:?}->{new_phase:?} batt_mv={:?}",
                    self.power.battery_mv()
                ),
                out,
            );
        }
        let power_changed = !p_acts.is_empty()
            || new_phase != prev_phase
            || self.power.display_power_mode() != prev_display_mode
            || self.power.is_quiescing() != was_quiescing;
        if !p_acts.is_empty() {
            self.apply_power_actions(p_acts, now_ms, out);
        }
        if power_changed {
            out.hal_events.push(self.power.to_hal_event(now_ms));
        }
        if self.power.is_safe_shutdown_seen() != was_ss_seen {
            out.hal_events.push(self.lifecycle_event(now_ms));
        }
    }

    /// Apply a debounced edge from Mazda Gen-1 `GPIO106` (`DI_ACC_SENSE`, active-low).
    pub fn on_gpio106_acc(&mut self, acc_on: bool, now_ms: u64) -> EngineStepOutput {
        let mut out = EngineStepOutput::default();
        self.apply_acc_changed(acc_on, "gpio106", true, now_ms, &mut out);
        out.hal_events.push(self.lifecycle_event(now_ms));
        out
    }

    pub fn on_gpio43_edge(&mut self, engaged: bool, now_ms: u64) -> EngineStepOutput {
        let mut out = EngineStepOutput::default();
        self.dual_rev.set_gpio(engaged);
        self.sync_reverse_change(now_ms, &mut out);
        out
    }
}
