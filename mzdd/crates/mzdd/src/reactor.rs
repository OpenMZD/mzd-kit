// SPDX-License-Identifier: GPL-3.0-or-later
//! Persistent 1-syscall `epoll`/poll reactor loop for `mzdd`.

use crate::boot_prompt::BootPromptHost;
use crate::camera_diag::{CameraDiag, CameraDiagContext};
use crate::cli::CliArgs;
use crate::drm_failover::{CamDemandDriver, DrmFailoverController};
use crate::inbox::{should_log_drop, HwEvent, PriorityHwInbox, VIP_TX_QUEUE_CAP};
use crate::lvds_sync::{
    clear_runtime_marker_if_regular, compute_lvds_sleep_dark, post_dispatch_lvds_sync,
    write_runtime_marker_atomic, REVERSE_EARLY_MARKER_NAME,
};
use crate::path_a::{is_p3_persist_rw_ready, StagedUpdateWorker};
use crate::runtime_workers::{LinuxWorkers, WorkerSpawnContext};
use crate::startup::{
    build_engine_config, export_bt_alias_before_bind, init_engine_with_rtc, probe_boot_hardware,
    LvdsAtomics, PlatformInstallMode,
};
use crate::teardown::PowerTeardownController;
use mzd_hal_mazda_gen1::vip::{encode_hw_command, VipLinkState, VipMessage};
use mzdd_core::engine::{DrmFailoverMode, EngineStepOutput};
use mzdd_core::reverse::DualSourceReverse;
use mzdd_core::server::{merge_step, MzdRuntimeServer, WakeupHandle};
use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

pub(crate) struct ReactorCtx {
    pub(crate) cli: CliArgs,
    pub(crate) mode: PlatformInstallMode,
    pub(crate) dual_rev: Arc<DualSourceReverse>,
    pub(crate) server: MzdRuntimeServer,
    pub(crate) lvds: LvdsAtomics,
    pub(crate) hw_inbox: Arc<PriorityHwInbox>,
    pub(crate) vip_tx_queue: Arc<Mutex<VecDeque<VipMessage>>>,
    vip_tx_drops: u64,
    last_vip_rx_drops: u64,
    next_vip_rx_drop_log_ms: u64,
    vip_link: VipLinkState,
    camera_diag: Option<CameraDiag>,
    pub(crate) power_teardown: PowerTeardownController,
    pub(crate) p3_rw_ready: bool,
    pub(crate) last_rw_ready_check_ms: u64,
    reverse_early_marker_written: bool,
    pub(crate) stop_workers: Arc<AtomicBool>,
    pub(crate) wake: WakeupHandle,
    pub(crate) workers: LinuxWorkers,
    cam_demand: CamDemandDriver,
    pub(crate) drm_failover: DrmFailoverController,
    pub(crate) boot_prompt: BootPromptHost,
    pub(crate) staged_update_worker: StagedUpdateWorker,
}

impl ReactorCtx {
    fn init(cli: CliArgs, cam_shm_path: PathBuf) -> Self {
        let probe = probe_boot_hardware();
        let dual_rev = Arc::new(DualSourceReverse::new());
        if probe.init_rev {
            dual_rev.set_gpio(true);
        }
        let (cfg, mode) = build_engine_config(&cli, &probe);
        export_bt_alias_before_bind(&cli.bt_adapter_name);

        // Step 2 (< 5 ms): map state.shm (0640) + bind input.sock + hal.sock BEFORE VIP/LVDS settle!
        let mut engine = init_engine_with_rtc(cfg, Arc::clone(&dual_rev));
        // Keep LVDS dark (0) at boot until DRM modeset completes (`CmdGuestReady` or `DRM_FAILOVER`).
        if engine.power.is_prewake_active() {
            engine.flight.record(
                0,
                "power",
                &format!(
                    "prewake source=boot_acc_off timeout_ms={}",
                    cli.prewake.timeout_ms
                ),
            );
            eprintln!(
                "mzdd: Door-Open Stealth Pre-Wake active (GPIO106 ACC=OFF, timeout={}ms, LVDS sleep mode 6)",
                cli.prewake.timeout_ms
            );
        }
        if std::env::var("MZD_FM_LIVE_TX").as_deref() == Ok("1") {
            if engine.enable_live_fm() {
                eprintln!("mzdd: experimental FM transmission enabled (Live USB, NA grid)");
            } else {
                eprintln!(
                    "mzdd: FM transmission disabled: requires Bose Live USB Try and MZD_REGION=NA"
                );
            }
        }

        let lvds = LvdsAtomics::from_engine(&engine);
        let mut server = match MzdRuntimeServer::bind(&cli.run_dir, cli.guest_dir.clone(), engine) {
            Ok(s) => s,
            Err(e) => {
                eprintln!("mzdd: failed to bind runtime endpoints: {e}");
                std::process::exit(1);
            }
        };

        let hw_inbox = Arc::new(PriorityHwInbox::new());
        let vip_tx_queue: Arc<Mutex<VecDeque<VipMessage>>> =
            Arc::new(Mutex::new(VecDeque::with_capacity(VIP_TX_QUEUE_CAP)));
        let p3_rw_ready = !mode.p3_persist_active || is_p3_persist_rw_ready();
        server.set_defer_hw_prefs(!p3_rw_ready);
        server.set_defer_apply_staged_ack(true);
        // Note: `/run/mzd/guest-ready` is cleared in `MzdRuntimeServer::bind()` and stamped strictly
        // BEFORE `/run/mzd/healthy` inside `MzdRuntimeServer` on `CmdGuestReady`.
        clear_runtime_marker_if_regular(&cli.run_dir, REVERSE_EARLY_MARKER_NAME);
        let mut reverse_early_marker_written = false;
        if server.engine.dual_rev.is_effective_reverse() {
            reverse_early_marker_written = true;
            if let Err(e) = write_runtime_marker_atomic(&cli.run_dir, REVERSE_EARLY_MARKER_NAME) {
                eprintln!(
                    "mzdd: failed to stamp {}/{REVERSE_EARLY_MARKER_NAME}: {e}",
                    cli.run_dir.display()
                );
            }
        }
        let stop_workers = Arc::new(AtomicBool::new(false));
        let wake = server.wakeup_handle();

        // Step 3: spawn lean Linux hardware worker threads
        let spawn_ctx = WorkerSpawnContext {
            cli: &cli,
            mode: &mode,
            dual_rev: &dual_rev,
            lvds: &lvds,
            hw_inbox: &hw_inbox,
            vip_tx_queue: &vip_tx_queue,
            stop_workers: &stop_workers,
            wake: &wake,
        };
        let workers = LinuxWorkers::spawn(&probe, &spawn_ctx, &mut server);

        let mut cam_demand = CamDemandDriver::new(cam_shm_path.clone());
        let _ = cam_demand.sync(server.engine.dual_rev.is_effective_reverse());
        let drm_failover = DrmFailoverController::new(Arc::clone(&lvds.wake_gen), cam_shm_path);

        // Elevate the main epoll/poll reactor thread after spawning background workers so 100 Hz
        // LVDS touch & Commander frames never stall behind CPU0 background tasks while low-priority
        // threads (`mzd-rds`, `mzd-gnss`, `mzd-usb-probe`, `mzd-bt`) remain at nice 0.
        #[cfg(target_os = "linux")]
        crate::workers::set_current_thread_nice("mzdd-reactor", -10);

        Self {
            cli,
            mode,
            dual_rev,
            server,
            lvds,
            hw_inbox,
            vip_tx_queue,
            vip_tx_drops: 0,
            last_vip_rx_drops: 0,
            next_vip_rx_drop_log_ms: 0,
            vip_link: VipLinkState::new(),
            camera_diag: CameraDiag::from_env(),
            power_teardown: PowerTeardownController::new(),
            p3_rw_ready,
            last_rw_ready_check_ms: 0,
            reverse_early_marker_written,
            stop_workers,
            wake,
            workers,
            cam_demand,
            drm_failover,
            boot_prompt: BootPromptHost::default(),
            staged_update_worker: StagedUpdateWorker::default(),
        }
    }

    fn next_poll_timeout_ms(&self) -> i32 {
        let rev_now = self.server.engine.dual_rev.is_effective_reverse();
        let mut timeout_ms = self
            .server
            .engine
            .next_poll_timeout_ms(self.server.monotonic_ms());
        if (rev_now && !self.cam_demand.is_synced(true))
            || self.boot_prompt.is_running()
            || self.staged_update_worker.is_running()
            || (!self.p3_rw_ready
                && !self.power_teardown.is_p3_quiesced_ro()
                && self.server.has_deferred_hw_prefs())
        {
            // Wake promptly for late-boot `camera.shm`, hosted `mzd-boot usb-prompt` exit codes,
            // or flushing deferred `hw-prefs.cfg` as soon as `/run/mzd-init/p4-rw-ready` lands.
            timeout_ms = timeout_ms.min(25);
        }
        timeout_ms
    }

    fn step_once(&mut self, shutdown_flag: &AtomicBool) {
        self.server.wait_readable(self.next_poll_timeout_ms());

        // `poll_sockets_with()` drops DRM master (both hosted prompt and DRM failover)
        // synchronously BEFORE clearing `DRM_FAILOVER` in `state.shm` or sending `Ack::Ok`.
        let boot_prompt = &mut self.boot_prompt;
        let drm_failover = &mut self.drm_failover;
        let mut agg = self.server.poll_sockets_with(|| {
            boot_prompt.preempt_now();
            drm_failover.stop();
        });

        let now_ms = self.server.monotonic_ms();
        if agg
            .bus_tx
            .contains(&mzdd_core::bus::HwBusCommand::PowerdownReady)
        {
            self.server.engine.power.mark_powerdown_signaled_at(now_ms);
        }
        if let Some(outcome) = self.boot_prompt.poll_exit() {
            merge_step(
                &mut agg,
                self.server.engine.on_boot_prompt_finished(outcome, now_ms),
            );
        }

        let vip_direct_tx = self.drain_hw_inbox(&mut agg, now_ms);
        // Socket commands are polled before Lane 0. Only advance optional diagnostic flush
        // polling after this batch's ACC and Reverse edges have been applied.
        if self.server.engine.power.awaiting_quiesce_flush() {
            let done = self
                .power_teardown
                .poll_powerdown_diag(&mut self.server.engine.flight, now_ms);
            self.server.engine.power.poll_quiesce_flush(done);
        }
        let tick_out = self.server.engine.tick(now_ms);
        merge_step(&mut agg, tick_out);

        self.emit_step_diagnostics(&mut agg);
        self.sync_camera_and_reverse_marker(&mut agg, now_ms);
        self.handle_power_and_persistence(&mut agg, now_ms);
        self.flush_vip_tx_queue(&mut agg, vip_direct_tx, now_ms);
        self.workers
            .dispatch_outputs_and_coex(&mut self.server, &mut agg, now_ms);
        self.evict_guest_if_requested(&mut agg);

        // Preempt hosted `mzd-boot usb-prompt` BEFORE `drm_failover` claims DRM (Reverse
        // preemption) AND before publishing `DRM_FAILOVER -> 0` in `state.shm`!
        if self.server.engine.drm_failover_mode() != DrmFailoverMode::BootPrompt {
            self.boot_prompt.preempt_now();
        }
        if !self.server.engine.is_drm_failover_active() {
            self.drm_failover.stop();
        }

        // Dispatch HW/tick outputs once (dead clients evicted here also update DRM failover state).
        self.server.dispatch_outputs(&mut agg);

        // Re-sync post-DRM-gated PWM, display sleep-dark state (`PreWake`/`PowerHold`/`Quiescing`),
        // and `lvds_wake_gen` strictly AFTER `dispatch_outputs` so Guests receive `EvtPower` /
        // `EvtDisplay` ahead of backlight wake and sleep-dark never gets clobbered back to `false`.
        let post_lvds_sleep_dark = compute_lvds_sleep_dark(
            self.server.engine.power.display_power_mode(),
            self.server.engine.dual_rev.is_effective_reverse(),
            self.server.engine.backlight.is_power_sleep_fading_out(),
        );
        post_dispatch_lvds_sync(
            &self.lvds.stealth_dark,
            &self.lvds.desired_pwm,
            &self.lvds.wake_gen,
            post_lvds_sleep_dark,
            self.server.engine.effective_lvds_pwm(),
            agg.lvds_wake_requested,
        );

        self.sync_drm_failover_and_boot_prompt();

        if let Some(diag) = &mut self.camera_diag {
            diag.report(
                now_ms,
                CameraDiagContext {
                    snap: self.server.engine.snapshot(now_ms),
                    cam_power_en: self.server.engine.cam_pwr.last_enabled(),
                    cam_demand: self.cam_demand.last_written(),
                },
            );
        }

        self.poll_staged_update_worker(shutdown_flag);

        if let Some(req) = agg.lifecycle_request.take() {
            self.handle_lifecycle_request(req, shutdown_flag);
        }
        if self.server.has_pending_apply_staged_ack() && !self.staged_update_worker.is_running() {
            self.server.complete_apply_staged_ack(mzd_protocol::HalAck {
                status: mzd_protocol::AckStatus::Unsupported,
                detail: "staged update dispatch cancelled".to_owned(),
                persisted: false,
            });
        }
    }

    fn drain_hw_inbox(&mut self, agg: &mut EngineStepOutput, now_ms: u64) -> Vec<VipMessage> {
        let mut batch = Vec::new();
        let vip_rx_drops = self.hw_inbox.drain_prioritized(&mut batch);
        if let Some(diag) = &mut self.camera_diag {
            diag.begin_batch(vip_rx_drops);
        }
        if vip_rx_drops != self.last_vip_rx_drops && now_ms >= self.next_vip_rx_drop_log_ms {
            self.server.engine.flight.record(
                now_ms,
                "vip",
                &format!(
                    "vip_rx_total_drops={vip_rx_drops} batch={} power_before={:?}",
                    batch.len(),
                    self.server.engine.power.power_phase()
                ),
            );
            self.last_vip_rx_drops = vip_rx_drops;
            self.next_vip_rx_drop_log_ms = now_ms.saturating_add(1_000);
        }
        let mut vip_direct_tx = Vec::new();
        for ev in batch {
            match ev {
                HwEvent::Gpio43Reverse(engaged) => {
                    merge_step(agg, self.server.engine.on_gpio43_edge(engaged, now_ms));
                }
                HwEvent::Gpio106Acc(acc_on) => {
                    merge_step(agg, self.server.engine.on_gpio106_acc(acc_on, now_ms));
                }
                HwEvent::VipRx(msg) => {
                    if self.server.engine.input_client_count() == 0 {
                        self.server.sync_input_clients();
                    }
                    if let Some(diag) = &mut self.camera_diag {
                        diag.receive(&msg, now_ms);
                    }
                    let bus_events = self.vip_link.handle_rx(msg, now_ms);
                    while let Some(reply) = self.vip_link.next_tx_frame() {
                        vip_direct_tx.push(reply);
                    }
                    merge_step(agg, self.server.engine.on_bus_events(&bus_events, now_ms));
                }
                HwEvent::VipAlive => {
                    merge_step(agg, self.server.engine.on_bus_alive(now_ms));
                }
                HwEvent::VipBusReady => {
                    self.server.engine.set_hal_ready(true);
                }
                HwEvent::WdiTick(seq) => {
                    agg.hal_events
                        .push(self.server.engine.on_wdi_kick(seq, now_ms));
                }
                HwEvent::LvdsTouch(inp) => {
                    self.server.engine.process_input(inp, now_ms, agg);
                }
                HwEvent::RdsGroups(groups) => {
                    if let Some(evt) = self.server.engine.on_rds_groups(&groups) {
                        agg.hal_events.push(evt);
                    }
                }
                HwEvent::GnssEpoch(mut ep) => {
                    // Stamp monotonic RX using the reactor's unified clock base.
                    ep.fix.observed_mono_ms = now_ms;
                    if let Some(ref mut obs) = ep.time_obs {
                        obs.observed_mono_ms = now_ms;
                    }
                    merge_step(agg, self.server.engine.on_gnss_epoch(ep.fix, ep.time_obs));
                }
                HwEvent::UsbBundleChanged(verified) => {
                    if !self.mode.live_usb {
                        merge_step(
                            agg,
                            self.server
                                .engine
                                .on_usb_bundle_changed(verified.map(|v| v.info), now_ms),
                        );
                    }
                }
                HwEvent::BtUpdate(update) => {
                    merge_step(agg, self.server.engine.on_bt_backend_update(update, now_ms));
                }
                HwEvent::HwFault(tag, detail) => {
                    self.server.engine.flight.record(now_ms, tag, &detail);
                }
            }
        }
        vip_direct_tx
    }

    fn emit_step_diagnostics(&mut self, agg: &mut EngineStepOutput) {
        for line in agg.power_logs.drain(..) {
            eprintln!("mzdd: [power] {line}");
        }
        if let Some(rec) = agg.first_commander_rx.take() {
            eprintln!(
                "MZDD_FIRST_COMMANDER_RX: t_mono_ms={} {}",
                rec.mono_ms,
                rec.format_summary()
            );
        }
        if !agg.boot_prompt_keys.is_empty() {
            self.boot_prompt.send_keys(&agg.boot_prompt_keys);
            agg.boot_prompt_keys.clear();
        }
    }

    fn sync_camera_and_reverse_marker(&mut self, agg: &mut EngineStepOutput, now_ms: u64) {
        // Drive `/run/mzd/camera.shm` `demand` directly from fused `REVERSE_ACTIVE`, independent
        // of `drm_failover` mode, so `CAP_REVERSE_RENDER=1` Guests receive zero-copy DMABUF frames
        // immediately while `mzd-cam` stays at 0% idle outside Reverse. Also feed live ADV7182 lock
        // transitions back into `MzdCoreEngine` so `camera_ever_detected` latches & persists!
        let eff_reverse = self.server.engine.dual_rev.is_effective_reverse();
        let _ = self.cam_demand.sync(eff_reverse);
        if let Some(cam_sig) = self.cam_demand.poll_signal_state() {
            merge_step(
                agg,
                self.server.engine.on_camera_signal_state(cam_sig, now_ms),
            );
        }

        // One-shot `/init` cold-boot Reverse early gate release marker (`FMVSS 111`);
        // `guest-ready` is stamped synchronously inside `MzdRuntimeServer` strictly before `healthy`.
        if !self.reverse_early_marker_written && eff_reverse {
            self.reverse_early_marker_written = true;
            if let Err(e) =
                write_runtime_marker_atomic(&self.cli.run_dir, REVERSE_EARLY_MARKER_NAME)
            {
                eprintln!(
                    "mzdd: failed to stamp {}/{REVERSE_EARLY_MARKER_NAME}: {e}",
                    self.cli.run_dir.display()
                );
            }
        }
    }

    fn flush_vip_tx_queue(
        &mut self,
        agg: &mut EngineStepOutput,
        vip_direct_tx: Vec<VipMessage>,
        now_ms: u64,
    ) {
        if agg.bus_tx.is_empty() && vip_direct_tx.is_empty() {
            return;
        }
        let Ok(mut txq) = self.vip_tx_queue.lock() else {
            return;
        };
        for m in vip_direct_tx {
            Self::push_vip_frame(
                &mut txq,
                &mut self.vip_tx_drops,
                &mut self.server.engine.flight,
                m,
                "direct VIP reply",
                "msg",
                now_ms,
            );
        }
        for cmd in agg.bus_tx.drain(..) {
            let encoded = encode_hw_command(cmd);
            Self::push_vip_frame(
                &mut txq,
                &mut self.vip_tx_drops,
                &mut self.server.engine.flight,
                encoded,
                "VIP cmd",
                "cmd",
                now_ms,
            );
        }
    }

    fn push_vip_frame(
        txq: &mut VecDeque<VipMessage>,
        drops: &mut u64,
        flight: &mut mzdd_core::flight::FlightRecorder,
        msg: VipMessage,
        label: &str,
        key: &str,
        now_ms: u64,
    ) {
        if txq.len() < VIP_TX_QUEUE_CAP {
            txq.push_back(msg);
            return;
        }
        *drops = drops.saturating_add(1);
        if should_log_drop(*drops) {
            eprintln!(
                "mzdd: vip_tx_queue full (cap={VIP_TX_QUEUE_CAP}, drops={drops}); dropped {label} 0x{:04x}",
                msg.msg_id
            );
            flight.record(
                now_ms,
                "vip",
                &format!(
                    "vip_tx_queue overflow drops={drops} {key}=0x{:04x}",
                    msg.msg_id
                ),
            );
        }
    }

    fn shutdown(mut self) {
        self.cancel_staged_update_for_shutdown();
        if !self.power_teardown.is_p3_quiesced_ro() {
            if self.server.has_deferred_hw_prefs() && is_p3_persist_rw_ready() {
                self.server.set_defer_hw_prefs(false);
            }
            self.server.flush_hw_prefs_blocking();
        }
        self.stop_workers.store(true, Ordering::Release);
        self.workers.shutdown();
        let _ = self.cam_demand.sync(false);
        self.boot_prompt.preempt_now();
        self.drm_failover.stop();
    }
}

pub(crate) fn run(cli: CliArgs, cam_shm_path: PathBuf, shutdown_flag: &AtomicBool) {
    let mut ctx = ReactorCtx::init(cli, cam_shm_path);
    while !shutdown_flag.load(Ordering::Relaxed) {
        ctx.step_once(shutdown_flag);
    }
    ctx.shutdown();
}
