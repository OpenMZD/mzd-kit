// SPDX-License-Identifier: GPL-3.0-or-later
//! Guest eviction, DRM failover / boot-prompt arbitration, and Two-Stage reboot/update handover
//! methods for the `mzdd` reactor.

use crate::lvds_sync::{compute_lvds_sleep_dark, pre_dispatch_lvds_blank};
use crate::path_a::{
    commit_verified_staged_update, invoke_boot_menu, invoke_reboot_stock, invoke_uninstall,
    invoke_usb_update, is_p3_persist_rw_ready, prepare_and_hardware_reboot,
    prepare_and_quarantine_staged_update, restore_staged_update_file_to_src,
    rollback_committed_staged_update, StagedUpdateError, PATH_A_P4_RW_READY_MARKER,
};
use crate::reactor::ReactorCtx;
use crate::runtime_workers::WorkerSpawnContext;
use crate::usb_probe::VerifiedUsbBundle;
use mzd_protocol::{AckStatus, HalAck, InterlockBlock, UsbUpdateMode};
use mzdd_core::bus::HwBusCommand;
use mzdd_core::engine::{BootPromptOutcome, DrmFailoverMode, EngineStepOutput, LifecycleRequest};
use mzdd_core::power::PowerAction;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};

const P3_DEFERRED_HW_PREFS_TIMEOUT_MS: u64 = 10_000;

pub(crate) fn is_power_release(cmd: &HwBusCommand) -> bool {
    matches!(
        cmd,
        HwBusCommand::PowerdownReady | HwBusCommand::PowerHold(false)
    )
}

/// Discard stale shutdown/release outputs produced earlier in the same reactor tick once a
/// subsequent Lane-0 ACC-ON or Reverse edge in the same batch has already exited `Quiescing`.
pub(crate) fn sanitize_cancelled_quiesce_outputs(is_quiescing: bool, agg: &mut EngineStepOutput) {
    if is_quiescing {
        return;
    }
    agg.hal_events.retain(|e| {
        !matches!(
            e,
            mzd_protocol::HalEvent::ShutdownRequested { .. }
                | mzd_protocol::HalEvent::Power {
                    quiescing: true,
                    ..
                }
        )
    });
    agg.bus_tx.retain(|c| !is_power_release(c));
}

impl ReactorCtx {
    pub(crate) fn handle_power_and_persistence(&mut self, agg: &mut EngineStepOutput, now_ms: u64) {
        // Apply immediate LVDS blanking (`PWM=0 + SleepMode 6`) BEFORE `power_teardown`
        // (`enter_quiesce` / `prepare_powerdown_diag`), while deferring non-zero wake PWM and
        // `lvds_wake_gen` bumps until strictly AFTER `server.dispatch_outputs(&mut agg)` so
        // Guests receive `EvtPower` / `EvtDisplay` ahead of Display MCU backlight wake!
        let eff_reverse = self.server.engine.dual_rev.is_effective_reverse();
        let pre_lvds_sleep_dark = compute_lvds_sleep_dark(
            self.server.engine.power.display_power_mode(),
            eff_reverse,
            self.server.engine.backlight.is_power_sleep_fading_out(),
        );
        pre_dispatch_lvds_blank(
            &self.lvds.stealth_dark,
            &self.lvds.desired_pwm,
            pre_lvds_sleep_dark,
            self.server.engine.effective_lvds_pwm(),
        );

        sanitize_cancelled_quiesce_outputs(self.server.engine.power.is_quiescing(), agg);

        let shutdown_requested = agg
            .hal_events
            .iter()
            .any(|e| matches!(e, mzd_protocol::HalEvent::ShutdownRequested { .. }));
        let mut powerdown_pending = agg.bus_tx.iter().any(is_power_release);
        let power_hold_resumed = agg.bus_tx.iter().any(|c| {
            matches!(
                c,
                HwBusCommand::PowerHold(true) | HwBusCommand::ClearPowerdownReady
            )
        });
        let not_quiescing = !self.server.engine.power.is_quiescing();
        let acc_active = not_quiescing && self.server.engine.power.acc_on();
        if !powerdown_pending {
            if not_quiescing {
                self.power_teardown.reset_shutdown_tail_staged();
            }
            self.power_teardown.recover_on_acc_on(
                acc_active,
                not_quiescing || power_hold_resumed,
                &mut self.server.engine.flight,
                now_ms,
            );
            self.sync_p3_hw_prefs_deferral();
        }
        if shutdown_requested {
            self.server.engine.power.begin_quiesce_flush();
            let _ = self
                .power_teardown
                .enter_quiesce(&mut self.server.engine.flight, now_ms);
        }
        self.poll_p3_rw_ready(agg, powerdown_pending, now_ms);

        if powerdown_pending && self.hw_wake_or_reverse_pending() {
            self.retract_pending_powerdown(agg, "release_deferred gpio_edge_before_storage=true");
            powerdown_pending = false;
        }

        if powerdown_pending
            && (agg.bus_tx.contains(&HwBusCommand::PowerdownReady)
                || (!self.mode.live_usb && !self.power_teardown.is_p3_quiesced_ro()))
        {
            self.run_powerdown_storage_barrier(agg, now_ms);
        } else if self.power_teardown.is_p3_quiesced_ro() {
            // `p3` is mounted RO (between `0x0051='1'` and `0x0043='0'` or while `PoweringDown`).
            // Consume `agg.persistence` here so `server.dispatch_outputs()` cannot write `-EROFS`:
            // `submit_hw_prefs_async` latches `hw_prefs` in RAM (since `defer_hw_prefs == true`),
            // and `guest_storage_sync` was already satisfied by the `PowerdownReady` barrier.
            agg.persistence.guest_storage_sync = false;
            self.server.submit_hw_prefs_async(agg);
        } else if powerdown_pending || agg.persistence.guest_storage_sync {
            // Live-USB `PowerHold(false)` (where `PowerdownReady` already ran the storage barrier)
            // or explicit `guest_storage_sync`: flush synchronously so `dispatch_outputs()` cannot
            // queue an unawaited async `hw-prefs.cfg` write behind `PowerHold(false)`.
            self.server.flush_persistence(agg);
        } else if agg.persistence.hw_prefs {
            self.server.submit_hw_prefs_async(agg);
        }
    }

    fn sync_p3_hw_prefs_deferral(&mut self) {
        self.server
            .set_defer_hw_prefs(self.power_teardown.is_p3_quiesced_ro() || !self.p3_rw_ready);
    }

    fn hw_wake_or_reverse_pending(&self) -> bool {
        self.server.engine.dual_rev.is_effective_reverse()
            || self.hw_inbox.reverse_pending()
            || self.hw_inbox.acc_on_pending()
    }

    fn run_powerdown_storage_barrier(&mut self, agg: &mut EngineStepOutput, now_ms: u64) {
        let started = self.server.monotonic_ms();
        let flushed = self
            .power_teardown
            .finish_powerdown_diag(&mut self.server.engine.flight, now_ms);
        self.server.engine.flight.record(
            now_ms,
            "power",
            &format!("acc_off_diag_flush done={flushed}"),
        );
        if !flushed {
            eprintln!(
                "mzdd: USB diagnostic flush still pending at powerdown, continuing storage barrier"
            );
        }
        // Flush critical user/guest storage + hw-prefs.cfg FIRST (user durability beats diag logs).
        self.server.flush_persistence(agg);
        // Check BEFORE staging p4 diag tail or remounting RO so an ACC-ON or Reverse edge arriving
        // during `flush_persistence()` skips diagnostic I/O and RO remount altogether.
        if self.hw_wake_or_reverse_pending() {
            self.retract_pending_powerdown(agg, "release_deferred gpio_edge_before_p3_ro=true");
            return;
        }
        let reason = self.server.engine.power.quiesce_reason();
        let guest_acked = self.server.engine.power.guest_powerdown_acked();
        let acc_ever_on = self.server.engine.power.acc_ever_on();
        self.power_teardown.stage_p4_shutdown_tail_for_powerdown(
            self.mode.live_usb,
            acc_ever_on,
            &mut self.server.engine.flight,
            now_ms,
            reason,
            guest_acked,
        );
        self.power_teardown
            .quiesce_p3_for_powerdown(self.mode.live_usb);
        self.sync_p3_hw_prefs_deferral();
        let finished = self.server.monotonic_ms();
        self.server.engine.flight.record(
            finished,
            "power",
            &format!(
                "powerdown_storage_barrier_ms={}",
                finished.saturating_sub(started)
            ),
        );
        // Re-check AFTER `quiesce_p3_for_powerdown()` before release frames enter `vip_tx_queue`
        // so a mid-remount GPIO wake or Reverse edge never races behind `PowerdownReady` / `PowerHold(0)`.
        if self.hw_wake_or_reverse_pending() {
            self.retract_pending_powerdown(agg, "release_deferred gpio_edge_during_storage=true");
        } else if agg.bus_tx.contains(&HwBusCommand::PowerdownReady) {
            self.server
                .engine
                .power
                .mark_powerdown_signaled_at(self.server.monotonic_ms());
        }
    }

    fn retract_pending_powerdown(&mut self, agg: &mut EngineStepOutput, log_msg: &str) {
        let retracted_powerdown_ready = agg.bus_tx.contains(&HwBusCommand::PowerdownReady);
        let held = self.server.engine.power.is_power_hold_active()
            || agg.bus_tx.contains(&HwBusCommand::PowerHold(false));
        let now = self.server.monotonic_ms();
        self.server
            .engine
            .power
            .retract_unqueued_powerdown(retracted_powerdown_ready, held, now);
        agg.bus_tx.retain(|c| !is_power_release(c));
        if self.server.engine.dual_rev.is_effective_reverse() && !self.hw_inbox.reverse_pending() {
            for act in self.server.engine.power.on_reverse_changed(true, now) {
                match act {
                    PowerAction::SetPowerHold(h) => agg.bus_tx.push(HwBusCommand::PowerHold(h)),
                    PowerAction::ClearPowerdownReady => {
                        agg.bus_tx.push(HwBusCommand::ClearPowerdownReady);
                    }
                    _ => {}
                }
            }
        }
        let not_quiescing = !self.server.engine.power.is_quiescing();
        if retracted_powerdown_ready || not_quiescing {
            self.power_teardown.reset_shutdown_tail_staged();
            if self.power_teardown.is_p3_quiesced_ro() {
                let acc_active = not_quiescing && self.server.engine.power.acc_on();
                self.power_teardown.recover_on_acc_on(
                    acc_active,
                    true,
                    &mut self.server.engine.flight,
                    now,
                );
                self.sync_p3_hw_prefs_deferral();
            }
        }
        agg.hal_events
            .retain(|e| !matches!(e, mzd_protocol::HalEvent::Power { .. }));
        agg.hal_events
            .push(self.server.engine.power.to_hal_event(now));
        self.server.engine.flight.record(now, "power", log_msg);
    }

    fn poll_p3_rw_ready(&mut self, agg: &EngineStepOutput, powerdown_pending: bool, now_ms: u64) {
        if self.p3_rw_ready || self.power_teardown.is_p3_quiesced_ro() {
            return;
        }
        // On steady-state Path A RO-boot, `MzdRuntimeServer` defers early `hw-prefs.cfg` writes in
        // RAM while `/init` finishes background `p4` RO -> RW promotion, then flushes the single
        // coalesced snapshot once `/run/mzd-init/p4-rw-ready` appears (10 s fail-loud ceiling).
        let check_due = self.server.has_deferred_hw_prefs()
            && now_ms.saturating_sub(self.last_rw_ready_check_ms) >= 50;
        if !(agg.persistence.any() || check_due || powerdown_pending) {
            return;
        }
        self.last_rw_ready_check_ms = now_ms;
        if is_p3_persist_rw_ready() {
            self.p3_rw_ready = true;
            self.server.set_defer_hw_prefs(false);
        } else if now_ms >= P3_DEFERRED_HW_PREFS_TIMEOUT_MS
            || agg.persistence.guest_storage_sync
            || powerdown_pending
        {
            self.p3_rw_ready = true;
            eprintln!(
                "mzdd: WARNING: {PATH_A_P4_RW_READY_MARKER} not present at {now_ms}ms; attempting hw-prefs write without deferral"
            );
            self.server.set_defer_hw_prefs(false);
        }
    }

    pub(crate) fn evict_guest_if_requested(&mut self, agg: &mut EngineStepOutput) {
        let Some(pid) = agg.evict_guest_pid.take() else {
            return;
        };
        if matches!(agg.lifecycle_request, Some(LifecycleRequest::BootMenu))
            && !crate::path_a::path_a_p4_has_os_meta()
            && !self.mode.live_usb
        {
            // Never SIGKILL the running Guest when BootMenu is unavailable (no Two-Stage p4 and
            // not Live-USB Try; interactive Linux 7 menu is retired).
            return;
        }
        let own_pid = unsafe { libc::getpid() };
        if pid <= 1 || pid == own_pid {
            return;
        }
        unsafe {
            let _ = libc::kill(pid, libc::SIGKILL);
        }
        self.server.drop_clients_by_pid(pid);
    }

    pub(crate) fn sync_drm_failover_and_boot_prompt(&mut self) {
        // Level-triggered sync guarantees zero DRM master contention between `DrmFailoverController`
        // (`ReverseCamera`/`CrashLoopBanner`) and `BootPromptHost` (`mzd-boot usb-prompt`).
        let final_mode = self.server.engine.drm_failover_mode();
        if final_mode == DrmFailoverMode::BootPrompt {
            self.drm_failover.stop();
            if !self.boot_prompt.is_running() {
                if let Some(bundle) = self.server.engine.current_usb_bundle().cloned() {
                    let allow_install = self.server.engine.can_install_active_bundle();
                    if let Err(e) = self.boot_prompt.start(&bundle, allow_install) {
                        eprintln!("mzdd: failed to start mzd-boot usb-prompt: {e}");
                        let mut err_out = self.server.engine.on_boot_prompt_finished(
                            BootPromptOutcome::Error,
                            self.server.monotonic_ms(),
                        );
                        self.server.dispatch_outputs(&mut err_out);
                    } else {
                        self.lvds.wake_gen.fetch_add(1, Ordering::Release);
                    }
                }
            }
        } else {
            self.boot_prompt.preempt_now();
            self.drm_failover.set_mode(final_mode);
        }
    }

    pub(crate) fn handle_lifecycle_request(
        &mut self,
        req: LifecycleRequest,
        shutdown_flag: &AtomicBool,
    ) {
        if let LifecycleRequest::UsbUpdate(ref usb_req) = req {
            if usb_req.mode == UsbUpdateMode::ApplyStaged {
                self.start_apply_staged_update_request();
                return;
            }
        }
        let _ = self.staged_update_worker.cancel_and_restore();
        if self.server.has_pending_apply_staged_ack() {
            self.server.complete_apply_staged_ack(HalAck {
                status: AckStatus::BlockedByInterlock,
                detail: "staged update superseded by higher-priority lifecycle action".to_owned(),
                persisted: false,
            });
        }

        if !self.power_teardown.is_p3_quiesced_ro()
            && self.server.has_deferred_hw_prefs()
            && is_p3_persist_rw_ready()
        {
            self.p3_rw_ready = true;
            self.server.set_defer_hw_prefs(false);
        }
        self.server.flush_hw_prefs_blocking();
        self.boot_prompt.preempt_now();
        self.drm_failover.stop();

        // Helper invoked strictly after reboot prep succeeds and immediately before
        // `libc::reboot(LINUX_REBOOT_CMD_RESTART)`: puts the Display MCU into Stock SleepMode
        // (`PWM=0` + 8 ms + mode 6) and cleanly joins `mzd-lvds` + all workers so warm reboots
        // enter Stock / Stage 2 cleanly dark with zero restart static!
        let lvds = &self.lvds;
        let stop_workers = &self.stop_workers;
        let workers = &mut self.workers;
        let mut sleep_lvds_before_reboot = || {
            lvds.stealth_dark.store(true, Ordering::Release);
            lvds.desired_pwm.store(0, Ordering::Release);
            lvds.sleep_on_stop.store(true, Ordering::Release);
            stop_workers.store(true, Ordering::Release);
            workers.join_core_workers();
        };

        let ts_ms = self.server.monotonic_ms();
        match req {
            LifecycleRequest::BootMenu => {
                invoke_boot_menu(
                    self.mode.live_usb,
                    &mut self.server.engine.flight,
                    ts_ms,
                    &mut sleep_lvds_before_reboot,
                );
                let mut done_out = self
                    .server
                    .engine
                    .finish_boot_menu_handover(self.server.monotonic_ms());
                self.server.dispatch_outputs(&mut done_out);
            }
            LifecycleRequest::RebootStock => {
                invoke_reboot_stock(
                    self.mode.live_usb,
                    &mut self.server.engine.flight,
                    ts_ms,
                    &mut sleep_lvds_before_reboot,
                );
            }
            LifecycleRequest::Uninstall => {
                invoke_uninstall(
                    &mut self.server.engine.flight,
                    ts_ms,
                    &mut sleep_lvds_before_reboot,
                );
            }
            LifecycleRequest::UsbUpdate(ref usb_req) => {
                invoke_usb_update(
                    usb_req,
                    &self.cli.stock_backup,
                    &mut self.server.engine.flight,
                    ts_ms,
                    &mut sleep_lvds_before_reboot,
                );
            }
        }

        self.restore_workers_and_lvds_after_lifecycle(shutdown_flag);
    }

    /// Re-verify live flash safety interlocks after `drain_hw_inbox()` (strictly checking live
    /// `hw_inbox.reverse_pending()`, `dual_rev`, Two-Stage capability, and full flash interlocks).
    pub(crate) fn is_staged_update_interlock_clear(&self, now_ms: u64) -> bool {
        !self.hw_inbox.reverse_pending()
            && !self.server.engine.dual_rev.is_effective_reverse()
            && self.server.engine.can_two_stage_flash()
            && self.server.engine.flash_interlock_block(now_ms) == InterlockBlock::None
    }

    pub(crate) fn cancel_staged_update_for_shutdown(&mut self) {
        let _ = self.staged_update_worker.cancel_and_restore();
        if self.server.has_pending_apply_staged_ack() {
            self.server.complete_apply_staged_ack(
                StagedUpdateError::unsupported("mzdd shutting down").into_ack(),
            );
        }
    }

    pub(crate) fn poll_staged_update_worker(&mut self, shutdown_flag: &AtomicBool) {
        if !self.staged_update_worker.is_running() {
            return;
        }
        if shutdown_flag.load(Ordering::Relaxed) {
            self.cancel_staged_update_for_shutdown();
            return;
        }
        let now_ms = self.server.monotonic_ms();
        if !self.is_staged_update_interlock_clear(now_ms) {
            self.staged_update_worker.cancel_and_restore();
            self.server.engine.flight.record(
                now_ms,
                "lifecycle",
                "staged_update preempted by safety interlock during verification",
            );
            self.server.complete_apply_staged_ack(
                StagedUpdateError::blocked("staged update preempted by safety interlock")
                    .into_ack(),
            );
            return;
        }
        let Some(outcome) = self.staged_update_worker.poll_completed() else {
            return;
        };
        let done_ms = self.server.monotonic_ms();
        if !self.is_staged_update_interlock_clear(done_ms) {
            restore_staged_update_file_to_src(&outcome.p4_root, &outcome.verifying_file);
            self.server.engine.flight.record(
                done_ms,
                "lifecycle",
                "staged_update preempted by safety interlock after verification",
            );
            self.server.complete_apply_staged_ack(
                StagedUpdateError::blocked("staged update preempted by safety interlock")
                    .into_ack(),
            );
            return;
        }
        match outcome.result {
            Ok(verified) => {
                self.finish_verified_staged_update(
                    &outcome.p4_root,
                    &outcome.verifying_file,
                    &verified,
                    shutdown_flag,
                );
            }
            Err(err) => {
                restore_staged_update_file_to_src(&outcome.p4_root, &outcome.verifying_file);
                eprintln!("mzdd: ApplyStaged rejected before reboot: {err}");
                self.server.engine.flight.record(
                    done_ms,
                    "lifecycle",
                    &format!("staged_update rejected ({err})"),
                );
                self.server.complete_apply_staged_ack(err.into_ack());
            }
        }
    }

    fn start_apply_staged_update_request(&mut self) {
        let ts_ms = self.server.monotonic_ms();
        if !self.is_staged_update_interlock_clear(ts_ms) {
            self.server.engine.flight.record(
                ts_ms,
                "lifecycle",
                "staged_update preempted by safety interlock before launch",
            );
            self.server.complete_apply_staged_ack(
                StagedUpdateError::blocked("staged update blocked by safety interlock").into_ack(),
            );
            return;
        }
        let quarantined = match prepare_and_quarantine_staged_update() {
            Ok(q) => q,
            Err(err) => {
                eprintln!("mzdd: ApplyStaged quarantine rejected: {err}");
                self.server.engine.flight.record(
                    ts_ms,
                    "lifecycle",
                    &format!("staged_update rejected ({err})"),
                );
                self.server.complete_apply_staged_ack(err.into_ack());
                return;
            }
        };
        if let Err(err) = self
            .staged_update_worker
            .start_linux(quarantined, self.wake.clone())
        {
            eprintln!("mzdd: ApplyStaged worker launch failed: {err}");
            self.server.engine.flight.record(
                ts_ms,
                "lifecycle",
                &format!("staged_update worker launch failed ({err})"),
            );
            self.server.complete_apply_staged_ack(err.into_ack());
            return;
        }
        self.server.engine.flight.record(
            ts_ms,
            "lifecycle",
            "staged_update quarantined and async verification started",
        );
    }

    fn finish_verified_staged_update(
        &mut self,
        p4_root: &Path,
        verifying_file: &Path,
        verified: &VerifiedUsbBundle,
        shutdown_flag: &AtomicBool,
    ) {
        let ts_ms = self.server.monotonic_ms();
        let promoted = match commit_verified_staged_update(
            p4_root,
            verifying_file,
            verified,
            &mut self.server.engine.flight,
            ts_ms,
        ) {
            Ok(p) => p,
            Err(err) => {
                eprintln!("mzdd: ApplyStaged commit failed before reboot: {err}");
                self.server.engine.flight.record(
                    ts_ms,
                    "lifecycle",
                    &format!("staged_update commit failed ({err})"),
                );
                self.server.complete_apply_staged_ack(err.into_ack());
                return;
            }
        };

        if !self.is_staged_update_interlock_clear(self.server.monotonic_ms()) {
            rollback_committed_staged_update(p4_root, &promoted);
            self.server.engine.flight.record(
                ts_ms,
                "lifecycle",
                "staged_update rolled back (preempted right before reboot)",
            );
            self.server.complete_apply_staged_ack(
                StagedUpdateError::blocked("staged update preempted by safety interlock")
                    .into_ack(),
            );
            return;
        }

        if !self.power_teardown.is_p3_quiesced_ro()
            && self.server.has_deferred_hw_prefs()
            && is_p3_persist_rw_ready()
        {
            self.p3_rw_ready = true;
            self.server.set_defer_hw_prefs(false);
        }
        self.server.flush_hw_prefs_blocking();
        self.server.complete_apply_staged_ack(HalAck {
            status: AckStatus::Ok,
            detail: "staged update verified and armed; rebooting".to_owned(),
            persisted: true,
        });
        self.boot_prompt.preempt_now();
        self.drm_failover.stop();

        let lvds = &self.lvds;
        let stop_workers = &self.stop_workers;
        let workers = &mut self.workers;
        let mut sleep_lvds_before_reboot = || {
            lvds.stealth_dark.store(true, Ordering::Release);
            lvds.desired_pwm.store(0, Ordering::Release);
            lvds.sleep_on_stop.store(true, Ordering::Release);
            stop_workers.store(true, Ordering::Release);
            workers.join_core_workers();
        };

        if let Err(e) = prepare_and_hardware_reboot(
            "apply-staged-update",
            &mut self.server.engine.flight,
            ts_ms,
            &mut sleep_lvds_before_reboot,
        ) {
            eprintln!("mzdd: staged update hardware reboot failed: {e}");
            self.server.engine.flight.record(
                ts_ms,
                "lifecycle",
                &format!("staged_update reboot failed ({e})"),
            );
        }
        self.restore_workers_and_lvds_after_lifecycle(shutdown_flag);
    }

    fn restore_workers_and_lvds_after_lifecycle(&mut self, shutdown_flag: &AtomicBool) {
        // If a reboot returned (e.g. error or inline non-Path-A boot menu), restore worker
        // threads & LVDS brightness state cleanly so the UI never stays stranded dark.
        self.lvds.sleep_on_stop.store(false, Ordering::Release);
        self.lvds.stealth_dark.store(
            compute_lvds_sleep_dark(
                self.server.engine.power.display_power_mode(),
                self.server.engine.dual_rev.is_effective_reverse(),
                self.server.engine.backlight.is_power_sleep_fading_out(),
            ),
            Ordering::Release,
        );
        self.lvds
            .desired_pwm
            .store(self.server.engine.effective_lvds_pwm(), Ordering::Release);
        if !shutdown_flag.load(Ordering::Relaxed) {
            let spawn_ctx = WorkerSpawnContext {
                cli: &self.cli,
                mode: &self.mode,
                dual_rev: &self.dual_rev,
                lvds: &self.lvds,
                hw_inbox: &self.hw_inbox,
                vip_tx_queue: &self.vip_tx_queue,
                stop_workers: &self.stop_workers,
                wake: &self.wake,
            };
            self.workers
                .respawn_core_if_stopped(self.server.engine.power.acc_on(), &spawn_ctx);
        }
    }
}
