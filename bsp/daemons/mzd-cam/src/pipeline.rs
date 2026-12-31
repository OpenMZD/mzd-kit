// SPDX-License-Identifier: GPL-3.0-or-later
//! i.MX6Q IPU2 VDIC 60p vs weave 30i pipeline mode detection and fail-safe fallback policy.
//!
//! Pure platform-neutral logic matching the Linux V4L2 UAPI field constants (`linux/videodev2.h`).

/// Linux `V4L2_FIELD_*` enum values (`include/uapi/linux/videodev2.h`).
pub const V4L2_FIELD_ANY: u32 = 0;
pub const V4L2_FIELD_NONE: u32 = 1;
pub const V4L2_FIELD_TOP: u32 = 2;
pub const V4L2_FIELD_BOTTOM: u32 = 3;
pub const V4L2_FIELD_INTERLACED: u32 = 4;
pub const V4L2_FIELD_SEQ_TB: u32 = 5;
pub const V4L2_FIELD_SEQ_BT: u32 = 6;
pub const V4L2_FIELD_ALTERNATE: u32 = 7;
pub const V4L2_FIELD_INTERLACED_TB: u32 = 8;
pub const V4L2_FIELD_INTERLACED_BT: u32 = 9;

/// Linux UAPI `V4L2_CID_DEINTERLACING_MODE` (`V4L2_CID_IMAGE_PROC_CLASS_BASE + 4`).
pub const V4L2_CID_DEINTERLACING_MODE: u32 = 0x009f_0904;

/// `ipu2_vdic` High-Motion (single-field direct CSI -> VDIC) mode enum value.
pub const VDIC_MOTION_HIGH: i32 = 3;

/// Maximum time (`ms`) in VDIC 60p mode without a usable DMA frame before falling back to weave.
pub const VDIC_FRAME_TIMEOUT_MS: u64 = 2_500;

/// Active deinterlace pipeline mode negotiated from `ipu2_ic_prpvf` sink pad 0.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u32)]
pub enum CamPipelineMode {
    Weave30i = 0,
    Vdic60p = 1,
}

/// Complete capture geometry, ring sizing, and cadence configuration for a pipeline mode.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CamPipelineConfig {
    pub mode: CamPipelineMode,
    pub prpvf_src_field: u32,
    pub capture_field_primary: u32,
    pub capture_field_fallback: u32,
    pub num_mmap_bufs: u32,
    pub nominal_fps_x10: u32,
    pub post_restart_drop_frames: i32,
    pub log_frame_interval: u32,
    pub warm_dma_log_interval: u32,
    pub mode_name: &'static str,
}

impl CamPipelineConfig {
    /// Return the canonical pipeline parameters for `mode`.
    pub const fn for_mode(mode: CamPipelineMode) -> Self {
        match mode {
            CamPipelineMode::Vdic60p => Self {
                mode: CamPipelineMode::Vdic60p,
                prpvf_src_field: V4L2_FIELD_NONE,
                capture_field_primary: V4L2_FIELD_NONE,
                capture_field_fallback: V4L2_FIELD_NONE,
                num_mmap_bufs: 6,
                nominal_fps_x10: 600,
                post_restart_drop_frames: 4,
                log_frame_interval: 300,
                warm_dma_log_interval: 600,
                mode_name: "vdic_60p",
            },
            CamPipelineMode::Weave30i => Self {
                mode: CamPipelineMode::Weave30i,
                prpvf_src_field: V4L2_FIELD_SEQ_BT,
                capture_field_primary: V4L2_FIELD_INTERLACED_BT,
                capture_field_fallback: V4L2_FIELD_INTERLACED,
                num_mmap_bufs: 4,
                nominal_fps_x10: 300,
                post_restart_drop_frames: 2,
                log_frame_interval: 150,
                warm_dma_log_interval: 300,
                mode_name: "weave_30i",
            },
        }
    }
}

/// Detect pipeline mode from a read-only `VIDIOC_SUBDEV_G_FMT` query on `ipu2_ic_prpvf` pad 0.
///
/// Fails closed to [`CamPipelineMode::Weave30i`] whenever `no_vdic` is set, the query failed,
/// or pad 0 does not report progressive [`V4L2_FIELD_NONE`].
pub const fn detect_from_prpvf_sink(
    query_ok: bool,
    sink_field: u32,
    no_vdic: bool,
) -> CamPipelineMode {
    if no_vdic || !query_ok {
        return CamPipelineMode::Weave30i;
    }
    if sink_field == V4L2_FIELD_NONE {
        CamPipelineMode::Vdic60p
    } else {
        CamPipelineMode::Weave30i
    }
}

/// Validate the final capture field negotiated on `/dev/video6`.
///
/// `vdic_60p` strictly requires progressive [`V4L2_FIELD_NONE`]; `weave_30i` accepts all
/// existing interlaced and sequential layouts.
pub const fn capture_field_ok(mode: CamPipelineMode, negotiated_field: u32) -> bool {
    if matches!(mode, CamPipelineMode::Vdic60p) {
        return negotiated_field == V4L2_FIELD_NONE;
    }
    true
}

/// Return `true` when active VDIC 60p capture under demand has gone `>= 2500 ms` without a usable frame.
pub const fn vdic_frame_timed_out(
    mode: CamPipelineMode,
    demand: bool,
    streamon_ms: u64,
    now_ms: u64,
) -> bool {
    if !matches!(mode, CamPipelineMode::Vdic60p) || !demand || now_ms < streamon_ms {
        return false;
    }
    (now_ms - streamon_ms) >= VDIC_FRAME_TIMEOUT_MS
}

/// Return `true` when a fatal VDIC capture failure outside requested shutdown should fall back to weave.
pub const fn should_vdic_fallback_on_err(mode: CamPipelineMode, stop_requested: bool) -> bool {
    matches!(mode, CamPipelineMode::Vdic60p) && !stop_requested
}

pub const fn is_field_interlaced(field: u32) -> bool {
    matches!(
        field,
        V4L2_FIELD_INTERLACED | V4L2_FIELD_INTERLACED_TB | V4L2_FIELD_INTERLACED_BT
    )
}

pub const fn is_field_sequential(field: u32) -> bool {
    matches!(field, V4L2_FIELD_SEQ_TB | V4L2_FIELD_SEQ_BT)
}

/// Compute the capture mode status code published in `CamShmHeader::reserved_tail[0]`:
/// `0` = unknown/unconfirmed, `1` = confirmed `weave_30i`, `2` = confirmed `vdic_60p`.
pub const fn capture_mode_shm_code(
    mode: CamPipelineMode,
    prpvf_sink_ok: bool,
    prpvf_sink_field: u32,
    negotiated_field: u32,
) -> u32 {
    if prpvf_sink_ok && matches!(mode, CamPipelineMode::Vdic60p) {
        2
    } else if prpvf_sink_ok
        && prpvf_sink_field == V4L2_FIELD_SEQ_BT
        && (is_field_interlaced(negotiated_field) || is_field_sequential(negotiated_field))
    {
        1
    } else {
        0
    }
}

/// Human-readable name for a `V4L2_FIELD_*` constant used in diagnostic logs.
pub const fn field_name(field: u32) -> &'static str {
    match field {
        V4L2_FIELD_ANY => "any",
        V4L2_FIELD_NONE => "none",
        V4L2_FIELD_TOP => "top",
        V4L2_FIELD_BOTTOM => "bottom",
        V4L2_FIELD_INTERLACED => "interlaced",
        V4L2_FIELD_SEQ_TB => "seq_tb",
        V4L2_FIELD_SEQ_BT => "seq_bt",
        V4L2_FIELD_ALTERNATE => "alternate",
        V4L2_FIELD_INTERLACED_TB => "interlaced_tb",
        V4L2_FIELD_INTERLACED_BT => "interlaced_bt",
        _ => "unknown",
    }
}
