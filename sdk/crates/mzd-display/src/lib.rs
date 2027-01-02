// SPDX-License-Identifier: GPL-3.0-or-later
//! `mzd-display` — Zero-opinion, zero-X11 display surface for `mzd-kit` Guests.
//!
//! Write **one** renderer that runs identically both on real Mazda Connect Gen-1 hardware
//! (`$MZD_DRM_DEVICE` / scanned `imx-drm` 7" LVDS `800×480 @ 60 Hz`) and on your development
//! machine inside `mzd-vm` (`$MZD_SIM_DISPLAY_SHM`, macOS CGL or Linux surfaceless EGL —
//! **strictly zero X11 / XWayland**):
//!
//! - [`Display`]: Pure 2D / CPU framebuffer (`present_xrgb8888`, `present_rgba8888`,
//!   `drop_master`, `reclaim_master`). Zero EGL, Mesa, or `libdrm` dependencies — pure `libc`
//!   DRM dumb-buffer ioctls on Linux and `DisplayShmGuest` under `mzd-vm`. Disable the `gl`
//!   feature (`default-features = false`) for minimal 2D-only binaries.
//! - [`GlDisplay`] *(feature `gl`, enabled by default)*: Direct 60 fps OpenGL ES 2.0 / offscreen
//!   GL surface exposing `width()`, `height()`, configurable [`GlConfig`] (`depth_bits` /
//!   `stencil_bits`), raw escape hatches (`drm_fd()`, `egl_display()`, `gbm_device()`,
//!   `get_proc_address()` for zero-copy `mzd-dmabuf-egl` & arbitrary GLSL ES 1.00 shaders/FBOs),
//!   **non-blocking VSync page-flip primitives** (`drm_fd()` + `begin_flip()` / `poll_flip()`),
//!   `swap_buffers()` convenience, `drop_master()` / `reclaim_master()`, and zero hot-loop
//!   allocations.
//!
//! # Pure 2D Example
//!
//! ```no_run
//! use mzd_display::{Display, PIXEL_COUNT};
//!
//! let mut display = Display::open()?;
//! let frame = vec![0x0013_1B29u32; PIXEL_COUNT];
//! display.present_xrgb8888(&frame)?;
//! # Ok::<(), mzd_display::DisplayError>(())
//! ```

pub mod display;
pub mod drm_common;
pub mod error;
#[cfg(feature = "gl")]
pub mod gl;
#[cfg(target_os = "linux")]
mod linux_drm_uapi;
pub mod yield_ctrl;

pub use display::Display;
pub use drm_common::{
    compute_swap_telemetry, select_kms_card, DirectOverlaySlotDesc, DisplayBackendKind,
    DrmCardProbe, FlipSubmission, PageFlipTracker, SwapTelemetry, DEFAULT_HEIGHT, DEFAULT_WIDTH,
    DRM_FORMAT_ARGB8888, DRM_FORMAT_NV12, DRM_FORMAT_XRGB8888, PIXEL_COUNT,
    VSYNC_MISS_THRESHOLD_US,
};
pub use error::DisplayError;
#[cfg(feature = "gl")]
pub use gl::{GlConfig, GlDisplay};
pub use yield_ctrl::{CooperativeDrmYield, DrmMasterControl};

#[cfg(test)]
mod tests;
