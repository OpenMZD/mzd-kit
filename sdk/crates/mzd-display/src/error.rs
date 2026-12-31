// SPDX-License-Identifier: GPL-3.0-or-later
//! Error types for `mzd-display`.

use std::io;

/// Errors returned by [`crate::Display`] and [`crate::GlDisplay`] operations.
#[derive(Debug, thiserror::Error)]
pub enum DisplayError {
    /// No usable display backend was detected (`$MZD_SIM_DISPLAY_SHM` unset and no KMS DRM card).
    #[error("no display backend available: {0}")]
    NoBackend(String),
    /// Invalid caller input (wrong framebuffer dimensions, invalid configuration, etc.).
    #[error("invalid display input: {0}")]
    InvalidInput(String),
    /// Operating system I/O error (`open`, `ioctl`, `mmap`, `poll`).
    #[error("display I/O error: {0}")]
    Io(#[from] io::Error),
    /// Display master was relinquished via `drop_master()` and has not yet been reclaimed.
    #[error("DRM master is currently dropped (call reclaim_master() before presenting)")]
    MasterDropped,
    /// A previous non-blocking VSync page flip is still pending; drain it via `poll_flip()`.
    #[error("previous DRM page flip is still pending (drain via poll_flip() first)")]
    FlipPending,
    /// Runtime dynamic library or symbol resolution failure (`libdrm`, `libgbm`, `libEGL`,
    /// `libGLESv2`, or `OpenGL.framework`).
    #[error("graphics library load failed: {0}")]
    LibraryLoad(String),
    /// DRM/KMS discovery, modesetting, dumb-buffer, or page-flip failure.
    #[error("DRM/KMS error: {0}")]
    Drm(String),
    /// GBM, EGL, CGL, or OpenGL context / framebuffer setup or presentation failure.
    #[error("GL/EGL/CGL error: {0}")]
    Gl(String),
    /// Layer-1 `/run/mzd/hal.sock` protocol or socket error during cooperative DRM handover.
    #[error("HAL protocol error: {0}")]
    Protocol(#[from] mzd_protocol::ProtocolError),
}
