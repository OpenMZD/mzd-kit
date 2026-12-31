// SPDX-License-Identifier: GPL-3.0-or-later
//! Scoped RAII capture session setup, teardown, and per-session telemetry counters.

use super::CamRunner;
use crate::cli::CliConfig;
use crate::dmabuf_ipc::{CamDmabufRingState, fill_register_rg16};
use crate::ipc_server::CamIpcServer;
use crate::pipeline::{
    CamPipelineConfig, CamPipelineMode, capture_mode_shm_code, detect_from_prpvf_sink,
    should_vdic_fallback_on_err,
};
use crate::pixel::CamYuvLut;
use crate::resync::CamResyncState;
use crate::shm::{CamShmMap, ShmScratchRows, measure_fps_x10};
use crate::stream_gate::{CAM_STREAM_COOLDOWN_MS, CamStreamGate, LiveStateShm};
use crate::v4l2::{
    Adv7182I2c, V4l2BufferPool, cam_log, check_env_no_vdic_fallback, configure_vdic_high_motion,
    mono_ms, query_prpvf_sink_field, trigger_vdic_weave_fallback,
};
use mzd_protocol::dmabuf::{
    CAM_SHM_SIGNAL_UNKNOWN, CAM_SHM_SIGNAL_WARMING, CAM_SHM_SLOT_STRIDE_BYTES,
};
use std::sync::atomic::{AtomicBool, Ordering};

pub(super) struct RuntimeCounters {
    pub seq: u32,
    pub current_slot: u32,
    pub dma_frames: u64,
    pub rate_window_ms: u64,
    pub rate_window_dma: u64,
    pub last_fps_x10: u32,
    pub streamon_ms: u64,
    pub watchdog_since_ms: u64,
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
}

impl RuntimeCounters {
    pub(super) fn new(nominal_fps_x10: u32, initial_sig: u32, detail_enabled: bool) -> Self {
        Self {
            seq: 0,
            current_slot: 1, // First published frame lands in slot 0.
            dma_frames: 0,
            rate_window_ms: mono_ms(),
            rate_window_dma: 0,
            last_fps_x10: nominal_fps_x10,
            streamon_ms: 0,
            watchdog_since_ms: 0,
            next_detail_ms: 0,
            detail_prev_ms: 0,
            detail_prev_dma: 0,
            post_restart_drop: 0,
            last_i2c_poll_ms: 0,
            last_published_sig: initial_sig,
            last_s1: 0,
            last_s3: 0,
            bg_hw_locked: None,
            has_usable_dma: false,
            logged_locked: false,
            detail_enabled,
        }
    }

    pub(super) fn reset_after_restart(&mut self, post_restart_drop: i32) {
        let now = mono_ms();
        self.has_usable_dma = false;
        self.watchdog_since_ms = now;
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

struct SessionOutcome {
    exit_code: i32,
    allow_vdic_fallback: bool,
    vdic_fallback_reason: Option<&'static str>,
}

/// Top-level Linux runtime entrypoint. Runs one scoped RAII session so every FD, mmap, and socket
/// is guaranteed closed BEFORE any VDIC -> weave fallback re-exec.
pub fn run(cfg: &CliConfig, orig_argv: &[String], stop: &AtomicBool) -> i32 {
    let sink_field = query_prpvf_sink_field(stop);
    check_env_no_vdic_fallback(sink_field, cfg, orig_argv, stop);

    let mode = detect_from_prpvf_sink(
        sink_field.is_some(),
        sink_field.unwrap_or(0),
        cfg.flags.no_vdic(),
    );
    let pipe = CamPipelineConfig::for_mode(mode);
    cam_log!(
        "V4L2_CAM_START: dev={} sock={} shm={} deint={} bufs={} target_fps_x10={} fmt=rg16_dmabuf_or_rgb565_shm stride={CAM_SHM_SLOT_STRIDE_BYTES}",
        cfg.dev,
        cfg.cam_sock_path.display(),
        cfg.cam_shm_path.display(),
        pipe.mode_name,
        pipe.num_mmap_bufs,
        pipe.nominal_fps_x10,
    );
    cam_log!(
        "V4L2_CAM_PIPE: deint={} sink_ok={} sink_field={} no_vdic={}",
        pipe.mode_name,
        u8::from(sink_field.is_some()),
        sink_field.unwrap_or(0),
        u8::from(cfg.flags.no_vdic()),
    );

    let outcome = run_scoped_session(cfg, &pipe, sink_field, stop);
    if outcome.allow_vdic_fallback
        && should_vdic_fallback_on_err(pipe.mode, stop.load(Ordering::Relaxed))
    {
        trigger_vdic_weave_fallback(
            outcome.vdic_fallback_reason.unwrap_or("capture_failed"),
            cfg,
            orig_argv,
            stop,
        );
        return 1;
    }
    if stop.load(Ordering::Relaxed) {
        0
    } else {
        outcome.exit_code
    }
}

fn run_scoped_session(
    cfg: &CliConfig,
    pipe: &CamPipelineConfig,
    sink_field: Option<u32>,
    stop: &AtomicBool,
) -> SessionOutcome {
    if matches!(pipe.mode, CamPipelineMode::Vdic60p) {
        let _ = configure_vdic_high_motion(stop);
    }
    let shm = match CamShmMap::open_or_create(&cfg.cam_shm_path) {
        Ok(s) => s,
        Err(e) => {
            cam_log!(
                "V4L2_CAM_ERR: open camera.shm {} failed: {e}",
                cfg.cam_shm_path.display()
            );
            return SessionOutcome {
                exit_code: 1,
                allow_vdic_fallback: false,
                vdic_fallback_reason: None,
            };
        }
    };
    let i2c = Adv7182I2c::open();
    if i2c.is_some() {
        cam_log!(
            "V4L2_CAM_I2C: read-only ADV7182 lock monitor online (/dev/i2c-1 0x20; zero I2C writes)"
        );
    } else {
        cam_log!("V4L2_CAM_I2C: /dev/i2c-1 unavailable; running legacy unlocked mode");
    }
    let cap = match V4l2BufferPool::open_and_setup(&cfg.dev, pipe, cfg.flags.no_dmabuf(), stop) {
        Ok(c) => c,
        Err(reason) => {
            return SessionOutcome {
                exit_code: 1,
                allow_vdic_fallback: true,
                vdic_fallback_reason: Some(reason),
            };
        }
    };

    let initial_sig = if i2c.is_some() {
        CAM_SHM_SIGNAL_WARMING
    } else {
        CAM_SHM_SIGNAL_UNKNOWN
    };
    shm.init_metadata(
        cap.geom.shm_out_w as u32,
        cap.geom.src_h as u32,
        pipe.nominal_fps_x10,
        initial_sig,
    );
    shm.set_capture_mode(capture_mode_shm_code(
        pipe.mode,
        sink_field.is_some(),
        sink_field.unwrap_or(0),
        cap.geom.field,
    ));

    let reg_msg = fill_register_rg16(
        cap.nbufs(),
        cap.geom.src_w as u32,
        cap.geom.src_h as u32,
        cap.geom.bpl as u32,
        cap.bufs.first().map_or(0, |b| b.len() as u32),
    );
    let ipc = cap
        .dmabuf_ready()
        .then(|| CamIpcServer::new(cfg.cam_sock_path.clone()));
    let mut state_shm = LiveStateShm::new(&cfg.state_shm_path);
    state_shm.refresh();

    cam_log!(
        "V4L2_CAM_IDLE_STANDBY: bufs={} i2c={} fim={} rg16={} expbuf={} deint={} always_on={} cooldown_ms={CAM_STREAM_COOLDOWN_MS}",
        cap.nbufs(),
        if i2c.is_some() { "ok" } else { "absent" },
        u8::from(cap.fim_enabled),
        u8::from(cap.geom.rg16_capture),
        u8::from(cap.dmabuf_ready()),
        pipe.mode_name,
        u8::from(cfg.flags.always_on()),
    );

    let (nbufs, detail_enabled) = (
        cap.nbufs(),
        cfg.flags.diagnostics() && cap.geom.rg16_capture,
    );
    let mut runner = CamRunner {
        pipe: *pipe,
        cap,
        shm,
        state_shm,
        ipc,
        reg_msg,
        ring: CamDmabufRingState::new(nbufs),
        gate: CamStreamGate::new(CAM_STREAM_COOLDOWN_MS, cfg.flags.always_on()),
        resync: CamResyncState::new(),
        i2c,
        yuv_lut: CamYuvLut::new(),
        scratch: ShmScratchRows::new(),
        rt: RuntimeCounters::new(pipe.nominal_fps_x10, initial_sig, detail_enabled),
        stop,
    };
    let reason = runner.run_loop();
    runner.shutdown_log();
    SessionOutcome {
        exit_code: if stop.load(Ordering::Relaxed) { 0 } else { 1 },
        allow_vdic_fallback: true,
        vdic_fallback_reason: reason,
    }
}
