// SPDX-License-Identifier: GPL-3.0-or-later
//! Hardware CODA960 VPU H.264 decoder daemon (`mzd-vpu`).
//!
//! Runs a single non-blocking `poll` event loop across `/run/mzd/vpu-stream.sock`
//! (`AF_UNIX` `SOCK_STREAM` length-prefixed Annex-B ingress), `/dev/videoN`
//! (CODA960 stateful V4L2 M2M), and `/run/mzd/video.sock` (`AF_UNIX`
//! `SOCK_SEQPACKET` + `SCM_RIGHTS` single-consumer DMABUF server), with a
//! `/run/mzd/video.shm` BGRA8888 fallback surface.

pub mod coda;
pub mod coda_dev;
pub mod coda_io;
pub mod ipc;
pub mod mmap;
pub mod pixel;
pub mod prewarm;
pub mod sps_policy;
pub mod stream_reader;
pub mod telemetry;

pub use mzd_media_sys::{log_mono as vpu_log_args, mono_ms_f64 as now_ms, mono_us as now_us};

use std::sync::atomic::{AtomicBool, Ordering};

/// Magic word for `/run/mzd/video.shm` (`"GLPR"` little-endian).
pub const SHM_MAGIC: u32 = 0x474C_5052;
/// Display width in pixels.
pub const DST_W: usize = 800;
/// Display height in pixels.
pub const DST_H: usize = 480;
/// Header byte size at the start of `/run/mzd/video.shm`.
pub const SHM_HEADER_BYTES: usize = 64;
/// BGRA8888 framebuffer byte size (`800 * 480 * 4`).
pub const SHM_FRAME_BYTES: usize = DST_W * DST_H * 4;
/// Total mapped byte size of `/run/mzd/video.shm`.
pub const SHM_TOTAL_BYTES: usize = SHM_HEADER_BYTES + SHM_FRAME_BYTES;

/// Default L1 zero-copy DMABUF IPC socket path.
pub const VIDEO_SOCK_PATH: &str = "/run/mzd/video.sock";
/// Default H.264 Annex-B length-prefixed producer stream socket path.
pub const STREAM_SOCK_PATH: &str = "/run/mzd/vpu-stream.sock";
/// Default flight recorder Unix datagram socket path.
pub const FLIGHTREC_SOCK_PATH: &str = "/run/mzd/flightrec.sock";
/// Default SHM fallback file path.
pub const DEFAULT_SHM_PATH: &str = "/run/mzd/video.shm";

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
