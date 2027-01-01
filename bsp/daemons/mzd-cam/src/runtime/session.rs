// SPDX-License-Identifier: GPL-3.0-or-later
//! Scoped RAII capture session setup, teardown, and per-session telemetry counters.

use super::CamRunner;
use crate::cli::CliConfig;
use crate::dmabuf_ipc::{CamDmabufRingState, fill_register_rg16};
use crate::ipc_server::CamIpcServer;
use crate::resync::CamResyncState;
use crate::shm::{CamShmMap, ShmScratchRows, measure_fps_x10};
use crate::stream_gate::{CAM_STREAM_COOLDOWN_MS, CamStreamGate, LiveStateShm};
use crate::v4l2::{Adv7182I2c, NOMINAL_FPS_X10, V4l2Pipeline, cam_log, mono_ms};
use mzd_protocol::dmabuf::{
    CAM_SHM_SIGNAL_UNKNOWN, CAM_SHM_SIGNAL_WARMING, CAM_SHM_SLOT_STRIDE_BYTES,
};
use std::sync::atomic::{AtomicBool, Ordering};

#[derive(Default)]
pub(super) struct RuntimeCounters {
    pub seq: u32,
    pub current_slot: u32,
    pub dma_frames: u64,
    pub rate_window_ms: u64,
    pub rate_window_dma: u64,
    pub last_fps_x10: u32,
    pub streamon_ms: u64,
    pub next_detail_ms: u64,
    pub detail_prev_ms: u64,
    pub detail_prev_dma: u64,
    pub post_restart_drop: i32,
    pub last_i2c_poll_ms: u64,
    pub last_published_sig: u32,
    pub last_s1: u8,
    pub last_s3: u8,
    pub bg_hw_locked: Option<bool>,
    pub has_usable_dma: bool,
    pub logged_locked: bool,
    pub detail_enabled: bool,
    pub vdic_backpressure_drops: u64,
    pub last_backpressure_log_ms: u64,
    pub vdic_err_frames: u64,
    pub last_vdic_err_log_ms: u64,
}

impl RuntimeCounters {
    pub(super) fn new(initial_sig: u32, detail_enabled: bool) -> Self {
        Self {
            current_slot: 1, // First published frame lands in slot 0.
            rate_window_ms: mono_ms(),
            last_fps_x10: NOMINAL_FPS_X10,
            last_published_sig: initial_sig,
            detail_enabled,
            ..Default::default()
        }
    }

    pub(super) fn reset_after_restart(&mut self, post_restart_drop: i32) {
        let now = mono_ms();
        self.has_usable_dma = false;
        self.rate_window_ms = now;
        self.rate_window_dma = self.dma_frames;
        self.detail_prev_ms = 0;
        self.detail_prev_dma = 0;
        self.post_restart_drop = post_restart_drop;
        self.logged_locked = false;
    }

    pub(super) fn update_fps_window(&mut self, now_ms: u64, force_zero_first: bool) -> u32 {
        let fps_x10 = if force_zero_first {
            0
        } else {
            measure_fps_x10(
                self.dma_frames.saturating_sub(self.rate_window_dma) as u32,
                now_ms.saturating_sub(self.rate_window_ms),
            )
        };
        if fps_x10 > 0 {
            self.last_fps_x10 = fps_x10;
        }
        self.rate_window_ms = now_ms;
        self.rate_window_dma = self.dma_frames;
        fps_x10
    }
}

/// Top-level Linux runtime entrypoint. Runs one scoped RAII session.
pub fn run(cfg: &CliConfig, stop: &AtomicBool) -> i32 {
    let cap = match V4l2Pipeline::open_and_setup(
        cfg.dev.as_deref(),
        cfg.vdic_dev.as_deref(),
        cfg.flags.no_dmabuf(),
        stop,
    ) {
        Ok(c) => c,
        Err(reason) => {
            cam_log!("V4L2_CAM_ERR: pipeline setup failed: {reason}");
            return 1;
        }
    };
    cam_log!(
        "V4L2_CAM_START: csi={} vdic={} sock={} shm={} raw_bufs={} out_bufs={} target_fps_x10={NOMINAL_FPS_X10} fmt=rg16_dmabuf_or_rgb565_shm stride={CAM_SHM_SLOT_STRIDE_BYTES}",
        cap.csi_dev,
        cap.vdic_dev,
        cfg.cam_sock_path.display(),
        cfg.cam_shm_path.display(),
        cap.raw_nbufs(),
        cap.out_nbufs(),
    );

    let shm = match CamShmMap::open_or_create(&cfg.cam_shm_path) {
        Ok(s) => s,
        Err(e) => {
            cam_log!(
                "V4L2_CAM_ERR: open camera.shm {} failed: {e}",
                cfg.cam_shm_path.display()
            );
            return 1;
        }
    };
    let i2c = Adv7182I2c::open();
    if i2c.is_some() {
        cam_log!(
            "V4L2_CAM_I2C: read-only ADV7182 lock monitor online (/dev/i2c-1 0x20; zero I2C writes)"
        );
    } else {
        cam_log!("V4L2_CAM_I2C: /dev/i2c-1 unavailable; running unlocked mode");
    }

    let initial_sig = if i2c.is_some() {
        CAM_SHM_SIGNAL_WARMING
    } else {
        CAM_SHM_SIGNAL_UNKNOWN
    };
    shm.init_metadata(
        cap.out_geom.shm_out_w as u32,
        cap.out_geom.height as u32,
        NOMINAL_FPS_X10,
        initial_sig,
    );

    let reg_msg = fill_register_rg16(
        cap.out_nbufs(),
        cap.out_geom.width as u32,
        cap.out_geom.height as u32,
        cap.out_geom.bpl as u32,
        cap.out_bufs.first().map_or(0, |b| b.len() as u32),
    );
    let ipc = cap
        .dmabuf_ready()
        .then(|| CamIpcServer::new(cfg.cam_sock_path.clone()));
    let mut state_shm = LiveStateShm::new(&cfg.state_shm_path);
    state_shm.refresh();

    cam_log!(
        "V4L2_CAM_IDLE_STANDBY: raw_bufs={} out_bufs={} i2c={} fim={} expbuf={} always_on={} cooldown_ms={CAM_STREAM_COOLDOWN_MS}",
        cap.raw_nbufs(),
        cap.out_nbufs(),
        if i2c.is_some() { "ok" } else { "absent" },
        u8::from(cap.fim_enabled),
        u8::from(cap.dmabuf_ready()),
        u8::from(cfg.flags.always_on()),
    );

    let (nbufs, detail_enabled) = (cap.out_nbufs(), cfg.flags.diagnostics());
    let mut runner = CamRunner {
        cap,
        shm,
        state_shm,
        ipc,
        reg_msg,
        ring: CamDmabufRingState::new(nbufs),
        gate: CamStreamGate::new(CAM_STREAM_COOLDOWN_MS, cfg.flags.always_on()),
        resync: CamResyncState::new(),
        i2c,
        scratch: ShmScratchRows::new(),
        rt: RuntimeCounters::new(initial_sig, detail_enabled),
        stop,
    };
    let exit_reason = runner.run_loop();
    runner.shutdown_log();
    if stop.load(Ordering::Relaxed) {
        0
    } else {
        if let Some(reason) = exit_reason {
            cam_log!("V4L2_CAM_EXIT: reason={reason}");
        }
        1
    }
}
