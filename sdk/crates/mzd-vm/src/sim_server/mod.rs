// SPDX-License-Identifier: GPL-3.0-or-later
//! Unified `/run/mzd/*` virtual CMU server for `mzd-vm` (`PROTOCOL_V1`).
//!
//! Runs the exact same board-agnostic [`MzdCoreEngine`] and [`MzdRuntimeServer`] as real in-car
//! `mzdd` (with `EngineConfig::virtual_cmu`), plus a simulated `720×480` RGB565 `camera.shm`
//! ping-pong publisher (`30 fps` + `500 ms` post-Reverse warm coast).

#[cfg(test)]
mod tests;

use crate::cam_shm::{CAM_SHM_SIM_FPS_X10, CAM_SHM_SIM_H, CAM_SHM_SIM_W, CameraShmPublisher};
use crate::render::cached_camera_shm_rgb565;
use mzd_protocol::{
    CAM_SHM_FILE, CAM_SHM_SIGNAL_LOCKED, CAM_SHM_SIGNAL_UNKNOWN, CameraSignalState, endpoint_path,
};
use mzdd_core::engine::MzdCoreEngine;
use mzdd_core::server::{MAX_SIM_HAL_CLIENTS, MzdRuntimeServer, SimCommandHook, WakeupHandle};
use std::fs;
use std::io;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::thread::{self, JoinHandle};

/// Simulated NTSC Backup Camera publish cadence (`33 ms` ≈ `30 fps`) into `/run/mzd/camera.shm`.
const CAM_SHM_FRAME_INTERVAL_MS: u64 = 33;
/// Post-Reverse warm camera coast window (`500 ms`): mirrors real `mzd-cam` warm camera power so
/// `camera.shm` keeps publishing smoothly across a Guest's ~250 ms Reverse -> Home exit crossfade
/// instead of flashing black (`active = 0`) on the exact millisecond Reverse toggles off.
pub const CAM_SHM_POST_REVERSE_COAST_MS: u64 = 500;

/// Startup configuration for [`SimServerHandle::start_with_options`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SimServerOptions {
    /// Initial amplifier trim advertised in `HalHello` / `EvtAudio` (`true` = Bose, `false` = Standard).
    pub bose_amp: bool,
    /// Optional persistent Guest data directory advertised in `HalHello` and flushed on
    /// `CmdSyncGuestStorage` (defaults to `<run_dir>/guest` when `None`).
    pub guest_dir: Option<PathBuf>,
}

impl Default for SimServerOptions {
    fn default() -> Self {
        Self {
            bose_amp: true,
            guest_dir: None,
        }
    }
}

/// Handle to a running virtual CMU `PROTOCOL_V1` server thread backed directly by [`MzdCoreEngine`]
/// and [`MzdRuntimeServer`]. Automatically signals clean stop and joins on `Drop`.
pub struct SimServerHandle {
    run_dir: PathBuf,
    stop: Arc<AtomicBool>,
    wakeup: WakeupHandle,
    join: Option<JoinHandle<()>>,
}

impl SimServerHandle {
    /// Start the virtual CMU server bound to `run_dir` (`state.shm`, `camera.shm`, `hal.sock`, `input.sock`).
    pub fn start(run_dir: &Path) -> io::Result<Self> {
        Self::start_with_options(
            run_dir,
            Arc::new(AtomicU64::new(0)),
            SimServerOptions::default(),
        )
    }

    /// Start the virtual CMU server with an injectable monotonic clock offset (for deterministic
    /// conformance testing of watchdog and sticky-latch deadlines without wall-clock sleeps).
    pub fn start_with_clock(run_dir: &Path, clock_offset_ms: Arc<AtomicU64>) -> io::Result<Self> {
        Self::start_with_options(run_dir, clock_offset_ms, SimServerOptions::default())
    }

    /// Start the virtual CMU server with explicit clock offset and [`SimServerOptions`].
    pub fn start_with_options(
        run_dir: &Path,
        clock_offset_ms: Arc<AtomicU64>,
        opts: SimServerOptions,
    ) -> io::Result<Self> {
        fs::create_dir_all(run_dir)?;
        let _ = fs::set_permissions(run_dir, fs::Permissions::from_mode(0o750));

        let guest_dir = opts.guest_dir.unwrap_or_else(|| run_dir.join("guest"));
        let engine = MzdCoreEngine::new_virtual_cmu(&guest_dir, opts.bose_amp);
        let mut server = MzdRuntimeServer::bind_with_options(
            run_dir,
            guest_dir,
            engine,
            MAX_SIM_HAL_CLIENTS,
            clock_offset_ms,
        )?;
        server.publish_shm();

        let cam_shm = CameraShmPublisher::create(&endpoint_path(run_dir, CAM_SHM_FILE))?;
        let wakeup = server.wakeup_handle();
        let stop = Arc::new(AtomicBool::new(false));
        let stop_bg = Arc::clone(&stop);

        let join = thread::Builder::new()
            .name("mzd-vm-sim".to_string())
            .spawn(move || run_sim_loop(server, cam_shm, stop_bg))?;

        Ok(Self {
            run_dir: run_dir.to_path_buf(),
            stop,
            wakeup,
            join: Some(join),
        })
    }

    pub fn run_dir(&self) -> &Path {
        &self.run_dir
    }

    pub fn stop(&mut self) {
        self.stop.store(true, Ordering::Release);
        self.wakeup.wake();
        if let Some(j) = self.join.take() {
            let _ = j.join();
        }
    }
}

impl Drop for SimServerHandle {
    fn drop(&mut self) {
        self.stop();
    }
}

pub(crate) struct CamShmDriverState {
    prev_reverse: bool,
    prev_signal: CameraSignalState,
    publishing: bool,
    last_publish_ms: Option<u64>,
    coast_until_ms: Option<u64>,
}

impl CamShmDriverState {
    pub(crate) fn new(engine: &MzdCoreEngine) -> Self {
        Self {
            prev_reverse: engine.dual_rev.is_effective_reverse(),
            prev_signal: engine.camera_signal(),
            publishing: false,
            last_publish_ms: None,
            coast_until_ms: None,
        }
    }

    pub(crate) fn sync(
        &mut self,
        engine: &MzdCoreEngine,
        cam_shm: &mut CameraShmPublisher,
        now_ms: u64,
    ) {
        let rev = engine.dual_rev.is_effective_reverse();
        let cam_signal = engine.camera_signal();
        if rev != self.prev_reverse {
            cam_shm.set_demand(rev);
            self.prev_reverse = rev;
            if rev {
                self.coast_until_ms = None;
            } else if self.publishing && cam_signal != CameraSignalState::NoSignal {
                self.coast_until_ms = Some(now_ms.saturating_add(CAM_SHM_POST_REVERSE_COAST_MS));
            } else {
                self.coast_until_ms = None;
            }
        }

        let coasting = match self.coast_until_ms {
            Some(until) if now_ms < until => true,
            Some(_) => {
                self.coast_until_ms = None;
                false
            }
            None => false,
        };

        let want_publish = rev || coasting || cam_shm.demand() != 0;
        if cam_signal == CameraSignalState::NoSignal {
            self.coast_until_ms = None;
            if self.publishing || self.prev_signal != CameraSignalState::NoSignal {
                cam_shm.set_no_signal();
                self.publishing = false;
                self.last_publish_ms = None;
            }
        } else if want_publish {
            let due = !self.publishing
                || self
                    .last_publish_ms
                    .is_none_or(|prev| now_ms.saturating_sub(prev) >= CAM_SHM_FRAME_INTERVAL_MS);
            if due {
                cam_shm.publish_rgb565_frame(
                    cached_camera_shm_rgb565(),
                    CAM_SHM_SIM_W,
                    CAM_SHM_SIM_H,
                    CAM_SHM_SIM_FPS_X10,
                    CAM_SHM_SIGNAL_LOCKED,
                );
                self.publishing = true;
                self.last_publish_ms = Some(now_ms);
            }
        } else if self.publishing || self.prev_signal == CameraSignalState::NoSignal {
            cam_shm.set_idle(CAM_SHM_SIGNAL_UNKNOWN);
            self.publishing = false;
            self.last_publish_ms = None;
        }
        self.prev_signal = cam_signal;
    }
}

struct CamSyncHook<'a> {
    driver: &'a mut CamShmDriverState,
    cam_shm: &'a mut CameraShmPublisher,
}

impl SimCommandHook for CamSyncHook<'_> {
    fn after_shm_publish(&mut self, engine: &MzdCoreEngine, now_ms: u64) {
        self.driver.sync(engine, self.cam_shm, now_ms);
    }
}

fn run_sim_loop(
    mut server: MzdRuntimeServer,
    mut cam_shm: CameraShmPublisher,
    stop: Arc<AtomicBool>,
) {
    let mut cam_driver = CamShmDriverState::new(&server.engine);

    while !stop.load(Ordering::Acquire) {
        let now_before = server.monotonic_ms();
        let timeout_ms = server.engine.next_poll_timeout_ms(now_before).min(5);
        server.wait_readable(timeout_ms);

        let mut poll_agg = {
            let mut cam_hook = CamSyncHook {
                driver: &mut cam_driver,
                cam_shm: &mut cam_shm,
            };
            server.poll_sockets_with_sim_hook(|| {}, &mut cam_hook)
        };
        if let Some(pid) = poll_agg.evict_guest_pid.take() {
            server.drop_clients_by_pid(pid);
        }

        let tick_now = server.monotonic_ms();
        let mut tick_agg = server.engine.tick(tick_now);
        cam_driver.sync(&server.engine, &mut cam_shm, tick_now);
        if let Some(pid) = tick_agg.evict_guest_pid.take() {
            server.drop_clients_by_pid(pid);
        }
        if tick_agg.has_ipc_outputs() {
            server.dispatch_outputs_at(&mut tick_agg, tick_now);
        }
    }
}
