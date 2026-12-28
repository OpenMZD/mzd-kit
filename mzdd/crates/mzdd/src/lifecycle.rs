// SPDX-License-Identifier: GPL-3.0-or-later
//! Guest eviction, DRM failover / boot-prompt arbitration, and Two-Stage reboot/update handover
//! methods for the `mzdd` reactor.

use crate::lvds_sync::{compute_lvds_sleep_dark, pre_dispatch_lvds_blank};
use crate::path_a::{
    invoke_boot_menu, invoke_reboot_stock, invoke_uninstall, invoke_usb_update,
    is_p3_persist_rw_ready, wait_pid_gone, PATH_A_P4_RW_READY_MARKER,
};
use crate::reactor::ReactorCtx;
use crate::runtime_workers::WorkerSpawnContext;
use mzdd_core::bus::HwBusCommand;
use mzdd_core::engine::{BootPromptOutcome, DrmFailoverMode, EngineStepOutput, LifecycleRequest};
use std::sync::atomic::{AtomicBool, Ordering};

const P3_DEFERRED_HW_PREFS_TIMEOUT_MS: u64 = 10_000;

fn is_power_release(cmd: &HwBusCommand) -> bool {
    matches!(
        cmd,
        HwBusCommand::PowerdownReady | HwBusCommand::PowerHold(false)
    )
}

impl ReactorCtx {
    pub(crate) fn handle_power_and_persistence(&mut self, agg: &mut EngineStepOutput, now_ms: u64) {
        // Apply immediate LVDS blanking (`PWM=0 + SleepMode 6`) BEFORE `power_teardown`
        // (`enter_quiesce` / `prepare_powerdown_diag`), while deferring non-zero wake PWM and
        // `lvds_wake_gen` bumps until strictly AFTER `server.dispatch_outputs(&mut agg)` so
        // Guests receive `EvtPower` / `EvtDisplay` ahead of Display MCU backlight wake!
        let eff_reverse = self.server.engine.dual_rev.is_effective_reverse();
        let pre_lvds_sleep_dark = compute_lvds_sleep_dark(
            self.server.engine.power.is_stealth_dark(),
            self.server.engine.power.is_quiescing(),
            eff_reverse,
        );
        pre_dispatch_lvds_blank(
            &self.lvds.stealth_dark,
            &self.lvds.desired_pwm,
            pre_lvds_sleep_dark,
            self.server.engine.effective_lvds_pwm(),
        );

        // A later wake or Reverse edge in the same batch cancels the release.
        if !self.server.engine.power.is_quiescing() {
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

        let shutdown_requested = agg
            .hal_events
            .iter()
            .any(|e| matches!(e, mzd_protocol::HalEvent::ShutdownRequested { .. }));
        let powerdown_pending = agg.bus_tx.iter().any(is_power_release);
        let power_hold_resumed = agg.bus_tx.contains(&HwBusCommand::PowerHold(true));
        let acc_active =
            !self.server.engine.power.is_quiescing() && self.server.engine.power.acc_on();
        if !powerdown_pending {
            self.power_teardown.recover_on_acc_on(
                acc_active,
                power_hold_resumed || agg.persistence.any(),
                &mut self.server.engine.flight,
                now_ms,
            );
        }
        let quiesced_this_tick = if shutdown_requested {
            self.server.engine.power.begin_quiesce_flush();
            self.power_teardown
                .enter_quiesce(&mut self.server.engine.flight, now_ms)
        } else {
            false
        };
        self.poll_p3_rw_ready(agg, powerdown_pending, now_ms);

        if powerdown_pending {
            self.finish_storage_barrier(agg, quiesced_this_tick, now_ms);
        } else if agg.persistence.guest_storage_sync {
            self.server.flush_persistence(agg);
        } else if agg.persistence.hw_prefs {
            self.server.submit_hw_prefs_async(agg);
        }
    }

    fn finish_storage_barrier(
        &mut self,
        agg: &mut EngineStepOutput,
        just_quiesced: bool,
        now_ms: u64,
    ) {
        let flushed = self.power_teardown.prepare_powerdown_diag(
            just_quiesced,
            &mut self.server.engine.flight,
            now_ms,
        );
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
        let started = self.server.monotonic_ms();
        self.server.flush_persistence(agg);
        self.power_teardown
            .quiesce_p3_for_powerdown(self.mode.live_usb);
        let now = self.server.monotonic_ms();
        self.server.engine.flight.record(
            now,
            "power",
            &format!(
                "powerdown_storage_barrier_ms={}",
                now.saturating_sub(started)
            ),
        );

        // A GPIO edge can arrive while syncfs/remount is blocking.
        if self.server.engine.dual_rev.is_effective_reverse() || self.hw_inbox.acc_on_pending() {
            let held = agg.bus_tx.contains(&HwBusCommand::PowerHold(false));
            self.server.engine.power.retract_unqueued_powerdown(held);
            agg.bus_tx.retain(|c| !is_power_release(c));
            agg.hal_events
                .retain(|e| !matches!(e, mzd_protocol::HalEvent::Power { .. }));
            agg.hal_events
                .push(self.server.engine.power.to_hal_event(now));
            self.server.engine.flight.record(
                now,
                "power",
                "release_deferred gpio_edge_during_storage=true",
            );
        }
    }

    fn poll_p3_rw_ready(&mut self, agg: &EngineStepOutput, powerdown_pending: bool, now_ms: u64) {
        if self.p3_rw_ready {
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
        let own_pid = unsafe { libc::getpid() };
        if pid <= 1 || pid == own_pid {
            return;
        }
        unsafe {
            let _ = libc::kill(pid, libc::SIGKILL);
        }
        self.server.drop_clients_by_pid(pid);
        if matches!(agg.lifecycle_request, Some(LifecycleRequest::BootMenu)) {
            // Ensure kernel finishes closing the evicted Guest's DRM FD before
            // `/bin/mzd-boot menu` opens KMS and calls `drmModeSetCrtc`.
            wait_pid_gone(pid, 100);
        }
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
        if self.server.has_deferred_hw_prefs() && is_p3_persist_rw_ready() {
            self.p3_rw_ready = true;
            self.server.set_defer_hw_prefs(false);
        }
        self.server.flush_hw_prefs_blocking();
        self.boot_prompt.preempt_now();
        self.drm_failover.stop();

        // Inline non-Path-A boot menu hands DRM/LVDS directly to `mzd-boot menu` without a
        // hardware reboot, so stop workers cleanly WITHOUT sleeping the Display MCU first.
        #[cfg(target_os = "linux")]
        if matches!(req, LifecycleRequest::BootMenu) && !crate::path_a::path_a_p4_has_os_meta() {
            self.lvds.sleep_on_stop.store(false, Ordering::Release);
            self.stop_workers.store(true, Ordering::Release);
            self.workers.join_core_workers();
        }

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
                    &self.cli.stock_backup,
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

        // If a reboot returned (e.g. error or inline non-Path-A boot menu), restore worker
        // threads & LVDS brightness state cleanly so the UI never stays stranded dark.
        self.lvds.sleep_on_stop.store(false, Ordering::Release);
        self.lvds.stealth_dark.store(
            compute_lvds_sleep_dark(
                self.server.engine.power.is_stealth_dark(),
                self.server.engine.power.is_quiescing(),
                self.server.engine.dual_rev.is_effective_reverse(),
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
