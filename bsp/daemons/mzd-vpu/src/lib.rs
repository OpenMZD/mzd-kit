// SPDX-License-Identifier: GPL-3.0-or-later
//! Hardware CODA960 VPU H.264 decoder daemon (`mzd-vpu`).
//!
//! Runs a single non-blocking `poll` event loop across `/run/mzd/vpu-stream.sock`
//! (`AF_UNIX` `SOCK_STREAM` length-prefixed Annex-B ingress), `/dev/videoN`
//! (CODA960 stateful V4L2 M2M), and `/run/mzd/video.sock` (`AF_UNIX`
//! `SOCK_SEQPACKET` + `SCM_RIGHTS` single-consumer DMABUF server).

pub mod coda;
pub mod coda_dev;
pub mod coda_io;
pub mod ipc;
pub mod pixel;
pub mod prewarm;
pub mod sps_policy;
pub mod stream_reader;

pub use mzd_media_sys::{log_mono as vpu_log_args, mono_ms_f64 as now_ms, mono_us as now_us};

use std::sync::atomic::{AtomicBool, Ordering};

/// Display width in pixels.
pub const DST_W: usize = 800;
/// Display height in pixels.
pub const DST_H: usize = 480;

/// Default L1 zero-copy DMABUF IPC socket path.
pub const VIDEO_SOCK_PATH: &str = "/run/mzd/video.sock";
/// Default H.264 Annex-B length-prefixed producer stream socket path.
pub const STREAM_SOCK_PATH: &str = "/run/mzd/vpu-stream.sock";

/// Sentinel `v4l2_buffer.timestamp.tv_usec` tag identifying synthetic pre-warm frames.
pub const PREWARM_TAG_SEQ: u32 = 0x7FFF_FFFE;

/// Global async-signal-safe stop flag driven by `SIGINT` / `SIGTERM`.
pub static STOP_REQUESTED: AtomicBool = AtomicBool::new(false);

/// Return whether a shutdown signal has been received.
#[inline]
pub fn stop_requested() -> bool {
    STOP_REQUESTED.load(Ordering::Relaxed)
}

#[macro_export]
macro_rules! vpu_log {
    ($($arg:tt)*) => {
        $crate::vpu_log_args(format_args!($($arg)*))
    };
}
