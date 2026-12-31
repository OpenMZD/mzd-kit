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
pub mod coda_session;
pub mod ipc;
pub mod mmap;
pub mod pixel;
pub mod prewarm;
pub mod sps_policy;
pub mod stream_reader;
pub mod telemetry;
pub mod unix_sock;
pub mod v4l2;

use std::fmt;
use std::io::{self, Write};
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

/// Typed error surface for `mzd-vpu` OS, V4L2, mmap, and IPC operations.
#[derive(Debug, thiserror::Error)]
pub enum VpuError {
    #[error("{ctx}: {source}")]
    Io {
        ctx: &'static str,
        #[source]
        source: io::Error,
    },
    #[error("{0}")]
    Invalid(String),
}

impl VpuError {
    #[inline]
    pub fn last_os(ctx: &'static str) -> Self {
        Self::Io {
            ctx,
            source: io::Error::last_os_error(),
        }
    }
}

/// Monotonic timestamp in microseconds (`CLOCK_MONOTONIC`).
#[inline]
pub fn now_us() -> u64 {
    let mut ts = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: `ts` is a valid writable `timespec` for `CLOCK_MONOTONIC`.
    unsafe {
        libc::clock_gettime(libc::CLOCK_MONOTONIC, &raw mut ts);
    }
    let sec = u64::try_from(ts.tv_sec).unwrap_or(0);
    let nsec = u64::try_from(ts.tv_nsec).unwrap_or(0);
    sec.saturating_mul(1_000_000).saturating_add(nsec / 1_000)
}

/// Monotonic timestamp in milliseconds as `f64`.
#[inline]
pub fn now_ms() -> f64 {
    (now_us() as f64) / 1000.0
}

/// Monotonic `[<sec>.<ms>] ` prefixed diagnostic logger writing to stderr.
///
/// `BOOT_STAGE` lines stay unprefixed at column 0 via `eprintln!` so log
/// scrapers matching `^BOOT_STAGE ` continue to work unchanged.
pub fn vpu_log_args(args: fmt::Arguments<'_>) {
    let ms = now_us() / 1000;
    let mut err = io::stderr().lock();
    let _ = writeln!(err, "[{}.{:03}] {args}", ms / 1000, ms % 1000);
}

#[macro_export]
macro_rules! vpu_log {
    ($($arg:tt)*) => {
        $crate::vpu_log_args(format_args!($($arg)*))
    };
}
