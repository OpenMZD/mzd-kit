// SPDX-License-Identifier: GPL-3.0-or-later
//! Linux background hardware worker supervision (ALSA, BlueZ BT worker, `wl12xx` BT/Wi-Fi coex,
//! displaced idle `wlan0` STA cleanup, and VIP/LVDS/GPIO/RDS/GNSS worker lifecycle).

use crate::cli::CliArgs;
use crate::inbox::PriorityHwInbox;
use crate::startup::{HardwareProbe, LvdsAtomics, PlatformInstallMode};
use mzd_hal_mazda_gen1::vip::VipMessage;
use mzdd_core::engine::EngineStepOutput;
use mzdd_core::reverse::DualSourceReverse;
use mzdd_core::server::{MzdRuntimeServer, WakeupHandle};
use std::collections::VecDeque;
use std::sync::atomic::AtomicBool;
#[cfg(target_os = "linux")]
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};

pub(crate) struct WorkerSpawnContext<'a> {
    pub(crate) cli: &'a CliArgs,
    pub(crate) mode: &'a PlatformInstallMode,
    pub(crate) dual_rev: &'a Arc<DualSourceReverse>,
    pub(crate) lvds: &'a LvdsAtomics,
    pub(crate) hw_inbox: &'a Arc<PriorityHwInbox>,
    pub(crate) vip_tx_queue: &'a Arc<Mutex<VecDeque<VipMessage>>>,
    pub(crate) stop_workers: &'a Arc<AtomicBool>,
    pub(crate) wake: &'a WakeupHandle,
}

#[cfg(target_os = "linux")]
pub(crate) struct LinuxWorkers {
    alsa_worker: mzd_hal_mazda_gen1::linux_hw::AsyncAlsaWorker,
    stop_bt: Arc<AtomicBool>,
    bt_worker: Option<crate::bt_worker::linux::BtWorkerHandle>,
    bt_thread: Option<std::thread::JoinHandle<()>>,
    worker_handles: Vec<std::thread::JoinHandle<()>>,
    bt_coex_synced: bool,
    bt_coex_last_retry_ms: u64,
    bt_coex_missing_logged: bool,
    wifi_sta_cleaner: mzd_hal_mazda_gen1::linux_hw::AsyncWifiStaCleaner,
    wifi_sta_next_sweep_ms: Option<u64>,
}

#[cfg(not(target_os = "linux"))]
pub(crate) struct LinuxWorkers;

impl LinuxWorkers {
    pub(crate) fn spawn(
        probe: &HardwareProbe,
        ctx: &WorkerSpawnContext<'_>,
        server: &mut MzdRuntimeServer,
    ) -> Self {
        #[cfg(target_os = "linux")]
        {
            let wifi_sta_cleaner =
                mzd_hal_mazda_gen1::linux_hw::AsyncWifiStaCleaner::spawn_default();
            let alsa_worker = mzd_hal_mazda_gen1::linux_hw::AsyncAlsaWorker::spawn();
            let stop_bt = Arc::new(AtomicBool::new(false));
            let (bt_worker, bt_thread) = {
                let inbox_bt = Arc::clone(ctx.hw_inbox);
                let wake_bt = ctx.wake.clone();
                match crate::bt_worker::linux::spawn_bt_worker(
                    ctx.cli.bt_adapter_name.clone(),
                    !ctx.mode.live_usb,
                    Arc::clone(&stop_bt),
                    move |update| {
                        crate::inbox::push_hw_event(
                            &inbox_bt,
                            &wake_bt,
                            crate::inbox::HwEvent::BtUpdate(update),
                        )
                    },
                ) {
                    Ok((handle, thread)) => (Some(handle), Some(thread)),
                    Err(e) => {
                        eprintln!("mzdd: failed to spawn mzd-bt worker: {e}");
                        server
                            .engine
                            .flight
                            .record(0, "bt", &format!("spawn mzd-bt failed: {e}"));
                        server.engine.mark_bt_worker_unavailable(&format!(
                            "Bluetooth worker unavailable: {e}"
                        ));
                        (None, None)
                    }
                }
            };
            let worker_handles = Self::spawn_core_threads(probe.init_acc, ctx);
            Self {
                alsa_worker,
                stop_bt,
                bt_worker,
                bt_thread,
                worker_handles,
                bt_coex_synced: probe.bt_coex_synced,
                bt_coex_last_retry_ms: 0,
                bt_coex_missing_logged: false,
                wifi_sta_cleaner,
                wifi_sta_next_sweep_ms: None,
            }
        }
        #[cfg(not(target_os = "linux"))]
        {
            let _ = (
                probe,
                ctx.mode.path_a_installed,
                ctx.dual_rev,
                ctx.hw_inbox,
                ctx.stop_workers,
                ctx.wake,
                ctx.vip_tx_queue,
                &ctx.cli.vip_capture,
                &ctx.cli.gnss_dev,
                &ctx.lvds.sleep_on_stop,
            );
            server.engine.set_hal_ready(true);
            server.publish_shm();
            Self
        }
    }

    #[cfg(target_os = "linux")]
    fn spawn_core_threads(
        init_acc: bool,
        ctx: &WorkerSpawnContext<'_>,
    ) -> Vec<std::thread::JoinHandle<()>> {
        crate::workers::spawn_linux_workers(crate::workers::LinuxWorkerArgs {
            dual_rev: Arc::clone(ctx.dual_rev),
            init_acc,
            desired_pwm: Arc::clone(&ctx.lvds.desired_pwm),
            stealth_dark: Arc::clone(&ctx.lvds.stealth_dark),
            lvds_wake_gen: Arc::clone(&ctx.lvds.wake_gen),
            lvds_sleep_on_stop: Arc::clone(&ctx.lvds.sleep_on_stop),
            inbox: Arc::clone(ctx.hw_inbox),
            vip_tx_queue: Arc::clone(ctx.vip_tx_queue),
            vip_capture: ctx.cli.vip_capture.clone(),
            stock_backup: ctx.cli.stock_backup.clone(),
            gnss_dev: ctx.cli.gnss_dev.clone(),
            path_a_installed: ctx.mode.path_a_installed,
            live_usb: ctx.mode.live_usb,
            stop: Arc::clone(ctx.stop_workers),
            wake: ctx.wake.clone(),
        })
    }

    pub(crate) fn join_core_workers(&mut self) {
        #[cfg(target_os = "linux")]
        for h in self.worker_handles.drain(..) {
            let _ = h.join();
        }
    }

    pub(crate) fn respawn_core_if_stopped(&mut self, init_acc: bool, ctx: &WorkerSpawnContext<'_>) {
        #[cfg(target_os = "linux")]
        if self.worker_handles.is_empty() {
            ctx.stop_workers.store(false, Ordering::Release);
            self.worker_handles = Self::spawn_core_threads(init_acc, ctx);
        }
        #[cfg(not(target_os = "linux"))]
        let _ = (init_acc, ctx);
    }

    pub(crate) fn dispatch_outputs_and_coex(
        &mut self,
        server: &mut MzdRuntimeServer,
        agg: &mut EngineStepOutput,
        now_ms: u64,
    ) {
        #[cfg(target_os = "linux")]
        {
            if let Some(hw) = agg.audio_hw {
                self.alsa_worker.submit(hw);
            }
            self.dispatch_bt_commands(server, agg, now_ms);
            self.sync_wl12xx_coex(server, agg, now_ms);
            self.sweep_idle_wifi_sta(server, now_ms);
        }
        #[cfg(not(target_os = "linux"))]
        let _ = (server, agg, now_ms);
    }

    #[cfg(target_os = "linux")]
    fn dispatch_bt_commands(
        &mut self,
        server: &mut MzdRuntimeServer,
        agg: &mut EngineStepOutput,
        now_ms: u64,
    ) {
        if agg.bt_commands.is_empty() {
            return;
        }
        if let Some(ref bt) = self.bt_worker {
            for cmd in agg.bt_commands.drain(..) {
                bt.submit(cmd);
            }
            return;
        }
        let had_start_pairing = agg
            .bt_commands
            .iter()
            .any(|c| matches!(c, mzdd_core::engine::BtHwCommand::StartPairing { .. }));
        eprintln!(
            "mzdd: dropping {} BT command(s) because mzd-bt worker is unavailable",
            agg.bt_commands.len()
        );
        agg.bt_commands.clear();
        if had_start_pairing {
            mzdd_core::server::merge_step(
                agg,
                server.engine.on_bt_backend_update(
                    mzdd_core::engine::BtBackendUpdate::Fault(Some(
                        "Bluetooth worker unavailable".to_string(),
                    )),
                    now_ms,
                ),
            );
        }
    }

    #[cfg(target_os = "linux")]
    fn sync_wl12xx_coex(
        &mut self,
        server: &mut MzdRuntimeServer,
        agg: &mut EngineStepOutput,
        now_ms: u64,
    ) {
        if let Some(wifi_priority) = agg.radio_coex_wifi_priority.take() {
            if wifi_priority {
                // Schedule displaced/idle dual-STA cleanup on `wlan0` (+5 s after Wi-Fi priority
                // asserts, then every 10 s while active) so switching phones never leaves a
                // sleeping second STA holding `wl1285q` in dual-STA PS arbitration (`0x0c`).
                self.wifi_sta_next_sweep_ms = Some(now_ms.saturating_add(5_000));
            } else {
                self.wifi_sta_next_sweep_ms = None;
            }
            if mzd_hal_mazda_gen1::linux_hw::write_wl12xx_bt_coex(wifi_priority) {
                self.bt_coex_synced = true;
                self.bt_coex_missing_logged = false;
            } else {
                self.bt_coex_synced = false;
                self.bt_coex_last_retry_ms = now_ms;
                eprintln!(
                    "mzdd: deferred wl12xx bt_coex_state={} (wifi_priority={wifi_priority}; node unavailable, will retry)",
                    u8::from(!wifi_priority)
                );
                server.engine.flight.record(
                    now_ms,
                    "coex",
                    &format!("deferred bt_coex_state write wifi_priority={wifi_priority}"),
                );
            }
        } else if !self.bt_coex_synced && now_ms.saturating_sub(self.bt_coex_last_retry_ms) >= 500 {
            self.bt_coex_last_retry_ms = now_ms;
            let want_wifi_priority = server.engine.effective_wifi_priority();
            if mzd_hal_mazda_gen1::linux_hw::write_wl12xx_bt_coex(want_wifi_priority) {
                self.bt_coex_synced = true;
                self.bt_coex_missing_logged = false;
                eprintln!(
                    "mzdd: lazy wl12xx bt_coex_state={} synced (wifi_priority={want_wifi_priority})",
                    u8::from(!want_wifi_priority)
                );
                server.engine.flight.record(
                    now_ms,
                    "coex",
                    &format!(
                        "lazy synced bt_coex_state={} wifi_priority={want_wifi_priority}",
                        u8::from(!want_wifi_priority)
                    ),
                );
            } else if !self.bt_coex_missing_logged && now_ms >= 15_000 {
                self.bt_coex_missing_logged = true;
                eprintln!(
                    "mzdd: wl12xx bt_coex_state node still unavailable after 15s (wifi_priority={want_wifi_priority})"
                );
                server.engine.flight.record(
                    now_ms,
                    "coex",
                    "wl12xx bt_coex_state node unavailable after 15s",
                );
            }
        }
    }

    #[cfg(target_os = "linux")]
    fn sweep_idle_wifi_sta(&mut self, server: &mut MzdRuntimeServer, now_ms: u64) {
        if server.engine.effective_wifi_priority() {
            if self.wifi_sta_next_sweep_ms.is_some_and(|due| now_ms >= due) {
                self.wifi_sta_cleaner.request_sweep();
                self.wifi_sta_next_sweep_ms = Some(now_ms.saturating_add(10_000));
            }
        } else {
            self.wifi_sta_next_sweep_ms = None;
        }
        for mac in self.wifi_sta_cleaner.drain_evicted() {
            server
                .engine
                .flight
                .record(now_ms, "coex", &format!("evicted idle wlan0 STA {mac}"));
        }
    }

    pub(crate) fn shutdown(self) {
        #[cfg(target_os = "linux")]
        {
            self.stop_bt.store(true, Ordering::Release);
            drop(self.bt_worker);
            if let Some(h) = self.bt_thread {
                let _ = h.join();
            }
            for h in self.worker_handles {
                let _ = h.join();
            }
        }
    }
}
