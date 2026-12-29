// SPDX-License-Identifier: GPL-3.0-or-later
//! Unified `/run/mzd/*` virtual CMU server for `mzd-vm` (`PROTOCOL_V1`).
//!
//! Runs the exact same board-agnostic [`MzdCoreEngine`] and [`MzdRuntimeServer`] as real in-car
//! `mzdd` (with `EngineConfig::virtual_cmu`), plus a simulated `720×480` RGB565 `camera.shm`
//! ping-pong publisher (`30 fps` + `500 ms` post-Reverse warm coast).

mod parking_preview;
mod parking_scenes;
#[cfg(test)]
mod parking_tests;
#[cfg(test)]
mod tests;

#[cfg(feature = "gui")]
pub(crate) use parking_preview::CameraProfile;
#[cfg(feature = "gui")]
pub(crate) use parking_preview::CameraSelector;
use parking_preview::{CameraPreview, Layout, Trigger, Vehicle};

use crate::cam_shm::{CAM_SHM_SIM_FPS_X10, CAM_SHM_SIM_H, CAM_SHM_SIM_W, CameraShmPublisher};
use crate::render::cached_camera_shm_rgb565;
use mzd_protocol::{
    AckStatus, CAM_SHM_FILE, CAM_SHM_SIGNAL_LOCKED, CAM_SHM_SIGNAL_UNKNOWN, CameraSignalState,
    HalAck, HalEvent, IgnitionState, SimInject, endpoint_path,
};
use mzdd_core::engine::{EngineStepOutput, MzdCoreEngine};
use mzdd_core::server::{
    MAX_SIM_HAL_CLIENTS, MzdRuntimeServer, PreInjectSnapshot, SimCommandHook, WakeupHandle,
};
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
    #[cfg(feature = "gui")]
    pub(crate) camera_selector: Option<CameraSelector>,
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
        let mut engine = MzdCoreEngine::new_virtual_cmu(&guest_dir, opts.bose_amp);
        let preview = if std::env::var_os("MZD_VM_CAMERA_PREVIEW").as_deref() == Some("1".as_ref())
        {
            let mut caps = engine.vehicle_capabilities();
            let mut parking = engine.parking_sensors();
            let camera = CameraPreview::new(&mut caps, &mut parking)?;
            engine.sim_set_vehicle_capabilities(caps);
            engine.sim_set_parking_sensors(parking);
            engine.sim_set_lock_gear_in_reverse(true);
            Some(camera)
        } else {
            None
        };
        #[cfg(feature = "gui")]
        let camera_selector = preview.as_ref().map(|camera| camera.selector.clone());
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
            .spawn(move || run_sim_loop(server, cam_shm, preview, stop_bg))?;

        Ok(Self {
            #[cfg(feature = "gui")]
            camera_selector,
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
    prev_layout: Option<Layout>,
    prev_signal: CameraSignalState,
    publishing: bool,
    last_publish_ms: Option<u64>,
    coast_until_ms: Option<u64>,
}

impl CamShmDriverState {
    pub(crate) fn new(engine: &MzdCoreEngine) -> Self {
        Self {
            prev_reverse: engine.dual_rev.is_effective_reverse(),
            prev_layout: None,
            prev_signal: engine.camera_signal(),
            publishing: false,
            last_publish_ms: None,
            coast_until_ms: None,
        }
    }

    #[cfg(test)]
    pub(crate) fn sync(
        &mut self,
        engine: &MzdCoreEngine,
        cam_shm: &mut CameraShmPublisher,
        now_ms: u64,
    ) {
        self.sync_with_preview(engine, None, cam_shm, now_ms);
    }

    fn sync_with_preview(
        &mut self,
        engine: &MzdCoreEngine,
        preview: Option<&CameraPreview>,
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

        let parking = engine.parking_sensors();
        let ignition_on = engine.power.acc_on() && engine.power.ignition == IgnitionState::Run;
        let rhd = engine.vehicle_capabilities().is_lhd() == Some(false);
        let layout = preview.and_then(|camera| camera.layout(rev, ignition_on, &parking, rhd));
        if layout.is_some() {
            self.coast_until_ms = None;
        }
        let want_publish = if preview.is_some() {
            // Reflect the independent parking demand in the same header as Reverse.
            let demand = rev || layout.is_some();
            if (cam_shm.demand() != 0) != demand {
                cam_shm.set_demand(demand);
            }
            demand
        } else {
            rev || coasting || cam_shm.demand() != 0
        };
        if cam_signal == CameraSignalState::NoSignal {
            self.coast_until_ms = None;
            if self.publishing || self.prev_signal != CameraSignalState::NoSignal {
                cam_shm.set_no_signal();
                self.publishing = false;
                self.last_publish_ms = None;
            }
        } else if want_publish {
            let due = !self.publishing
                || layout != self.prev_layout
                || self
                    .last_publish_ms
                    .is_none_or(|prev| now_ms.saturating_sub(prev) >= CAM_SHM_FRAME_INTERVAL_MS);
            if due {
                let pixels = match (preview, layout) {
                    (Some(camera), Some(view)) => camera.frame(view),
                    _ => cached_camera_shm_rgb565(),
                };
                cam_shm.publish_rgb565_frame(
                    pixels,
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
        self.prev_layout = layout;
    }
}

struct SimLoopDriver {
    cam_driver: CamShmDriverState,
    cam_shm: CameraShmPublisher,
    preview: Option<CameraPreview>,
}

impl SimLoopDriver {
    fn update_camera_profile(&mut self, engine: &mut MzdCoreEngine, out: &mut EngineStepOutput) {
        let Some(camera) = self.preview.as_mut() else {
            return;
        };
        let profile = camera.selector.selected();
        if camera.profile == profile {
            return;
        }
        camera.profile = profile;
        let reverse = engine.dual_rev.is_effective_reverse();
        let mut caps = engine.vehicle_capabilities();
        let mut parking = engine.parking_sensors();
        profile.configure(&mut caps, &mut parking, reverse, false);
        engine.sim_set_vehicle_capabilities(caps);
        engine.sim_set_parking_sensors(parking);
        out.hal_events.push(HalEvent::VehicleCapabilities(caps));
        out.hal_events.push(HalEvent::ParkingSensors(parking));
    }

    fn update_monitor(
        &mut self,
        engine: &mut MzdCoreEngine,
        event: Trigger,
        now_ms: u64,
        out: &mut EngineStepOutput,
    ) {
        let Some(camera) = self.preview.as_mut() else {
            return;
        };
        let previous = engine.parking_sensors();
        let mut parking = previous;
        camera.update(
            Vehicle {
                reverse: engine.dual_rev.is_effective_reverse(),
                ignition_on: engine.power.acc_on() && engine.power.ignition == IgnitionState::Run,
                gear: engine.vehicle_gear(),
                speed: engine.vehicle_speed_kph_x10(),
                parking_brake: engine.vehicle_parking_brake(),
            },
            &mut parking,
            now_ms,
            event,
        );
        if parking != previous {
            engine.sim_set_parking_sensors(parking);
            out.hal_events.push(HalEvent::ParkingSensors(parking));
        }
    }

    fn sync_camera(&mut self, engine: &MzdCoreEngine, now_ms: u64) {
        self.cam_driver
            .sync_with_preview(engine, self.preview.as_ref(), &mut self.cam_shm, now_ms);
    }

    fn tick_preview(
        &mut self,
        engine: &mut MzdCoreEngine,
        now_ms: u64,
        out: &mut EngineStepOutput,
    ) {
        self.update_camera_profile(engine, out);
        self.update_monitor(engine, Trigger::Tick, now_ms, out);
        self.sync_camera(engine, now_ms);
    }
}

fn preview_err_ack(status: AckStatus, detail: &str) -> HalAck {
    HalAck {
        status,
        detail: detail.to_string(),
        persisted: false,
    }
}

impl SimCommandHook for SimLoopDriver {
    fn pre_sim_inject(&mut self, engine: &MzdCoreEngine, inj: &SimInject) -> Result<(), HalAck> {
        let (Some(camera), SimInject::ParkingSensors(ev)) = (self.preview.as_ref(), inj) else {
            return Ok(());
        };
        if !ev.has_view() {
            return Ok(());
        }
        match camera.profile {
            parking_preview::CameraProfile::Rear => Err(preview_err_ack(
                AckStatus::Unsupported,
                "view switching requires a 360 camera",
            )),
            parking_preview::CameraProfile::Surround => {
                // A combined telemetry snapshot can contain opaque system states.
                // Preserve them for replay, without treating them as control codes.
                let telemetry_only = ev.has_sonar() && ev.view_system_status > 1;
                let rev = engine.dual_rev.is_effective_reverse();
                let run = engine.power.acc_on() && engine.power.ignition == IgnitionState::Run;
                // A queued selection can cross a gear edge. Never acknowledge a
                // front view (or dismissal) in Reverse or a rear view outside R.
                match (ev.view_system_status, ev.camera_view_status) {
                    _ if telemetry_only => Ok(()),
                    (1, 1 | 2) if rev => Ok(()),
                    (0, 0) if !rev => Ok(()),
                    (1, 3..=5) if !rev && run => Ok(()),
                    (0, 0) | (1, 1..=5) => Err(preview_err_ack(
                        AckStatus::BlockedByInterlock,
                        "view unavailable in current gear or ignition",
                    )),
                    _ => Err(preview_err_ack(
                        AckStatus::InvalidValue,
                        "unknown simulated view",
                    )),
                }
            }
        }
    }

    fn post_sim_inject(
        &mut self,
        engine: &mut MzdCoreEngine,
        inj: &SimInject,
        pre: &PreInjectSnapshot,
        now_ms: u64,
        out: &mut EngineStepOutput,
    ) {
        if self.preview.is_none() {
            return;
        }
        match inj {
            SimInject::Reverse { .. } => {
                self.update_monitor(engine, Trigger::ReverseEdge, now_ms, out);
            }
            SimInject::Acc { on, ignition } => {
                let entered_run = !pre.was_run && *on && *ignition == IgnitionState::Run;
                let trigger = if entered_run {
                    Trigger::IgnitionOn
                } else {
                    Trigger::Tick
                };
                self.update_monitor(engine, trigger, now_ms, out);
            }
            SimInject::Vehicle { .. } => {
                let trigger = if pre.prev_gear != engine.vehicle_gear() {
                    Trigger::GearChange
                } else {
                    Trigger::Tick
                };
                self.update_monitor(engine, trigger, now_ms, out);
            }
            SimInject::SafetyAndAdas(ev) if ev.is_empty() => {
                out.hal_events
                    .push(HalEvent::SafetyAndAdas(engine.safety_adas()));
            }
            SimInject::VehicleCapabilities(ev) if ev.observed_blocks_mask == 0 => {
                out.hal_events
                    .push(HalEvent::VehicleCapabilities(engine.vehicle_capabilities()));
            }
            SimInject::ParkingSensors(ev) => {
                let trigger = if !ev.has_view()
                    && !pre.prev_parking_disp_req
                    && ev.is_display_requested()
                    && ev.is_active()
                    && !ev.is_error()
                {
                    Trigger::Obstruction
                } else {
                    Trigger::Selection
                };
                out.hal_events
                    .retain(|event| !matches!(event, HalEvent::ParkingSensors(_)));
                self.update_monitor(engine, trigger, now_ms, out);
                if !out
                    .hal_events
                    .iter()
                    .any(|event| matches!(event, HalEvent::ParkingSensors(_)))
                {
                    out.hal_events
                        .push(HalEvent::ParkingSensors(engine.parking_sensors()));
                }
            }
            _ => {}
        }
    }

    fn before_shm_publish(&mut self, engine: &MzdCoreEngine, now_ms: u64) {
        // Enter R only after the rear frame is ready. On exit, clear
        // R before publishing any front frame. Guests recheck the
        // gear after upload because the two rings are independent.
        if self.preview.is_some() && engine.dual_rev.is_effective_reverse() {
            self.sync_camera(engine, now_ms);
        }
    }

    fn after_shm_publish(&mut self, engine: &MzdCoreEngine, now_ms: u64) {
        if !(self.preview.is_some() && engine.dual_rev.is_effective_reverse()) {
            self.sync_camera(engine, now_ms);
        }
    }
}

fn run_sim_loop(
    mut server: MzdRuntimeServer,
    cam_shm: CameraShmPublisher,
    preview: Option<CameraPreview>,
    stop: Arc<AtomicBool>,
) {
    let mut driver = SimLoopDriver {
        cam_driver: CamShmDriverState::new(&server.engine),
        cam_shm,
        preview,
    };

    while !stop.load(Ordering::Acquire) {
        let now_before = server.monotonic_ms();
        let timeout_ms = server.engine.next_poll_timeout_ms(now_before).min(5);
        server.wait_readable(timeout_ms);

        let mut poll_agg = server.poll_sockets_with_sim_hook(|| {}, &mut driver);
        if let Some(pid) = poll_agg.evict_guest_pid.take() {
            server.drop_clients_by_pid(pid);
        }

        let tick_now = server.monotonic_ms();
        let mut tick_agg = server.engine.tick(tick_now);
        // Retire or replace the old image before advertising changed equipment.
        driver.tick_preview(&mut server.engine, tick_now, &mut tick_agg);
        if let Some(pid) = tick_agg.evict_guest_pid.take() {
            server.drop_clients_by_pid(pid);
        }
        if tick_agg.has_ipc_outputs() {
            server.dispatch_outputs_at(&mut tick_agg, tick_now);
        }
    }
}
