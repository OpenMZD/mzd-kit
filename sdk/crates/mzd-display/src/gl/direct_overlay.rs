// SPDX-License-Identifier: GPL-3.0-or-later
//! Zero-GPU hardware KMS atomic overlay (`DP-FG`) methods on [`GlDisplay`].

use super::{GlDisplay, InnerGl};
use crate::drm_common::{DirectOverlaySlotDesc, FlipSubmission};
use crate::error::DisplayError;

impl GlDisplay {
    /// Returns `true` iff hardware zero-GPU atomic overlay scanout (e.g. i.MX6Q IPU1 `DP-FG`
    /// supporting linear `DRM_FORMAT_NV12`) is available on the active CRTC.
    ///
    /// Always `false` under `mzd-vm` (`SimShm`) or when the KMS driver lacks atomic overlay support.
    #[inline]
    pub fn supports_direct_overlay(&self) -> bool {
        match &self.inner {
            #[cfg(target_os = "linux")]
            InnerGl::DrmEgl(d) => d.supports_direct_overlay(),
            #[cfg(target_os = "linux")]
            InnerGl::SimLinux(_) => false,
            #[cfg(target_os = "macos")]
            InnerGl::SimMacos(_) => false,
        }
    }

    /// Returns `true` while the hardware overlay plane (`DP-FG`) is actively scanning out (or
    /// pending enable/disable). Calling [`Self::begin_flip`] while `true` performs a single
    /// tear-free atomic commit that flips the Primary GLES FB AND disables the overlay together.
    #[inline]
    pub fn is_direct_overlay_active(&self) -> bool {
        match &self.inner {
            #[cfg(target_os = "linux")]
            InnerGl::DrmEgl(d) => d.is_direct_overlay_active(),
            #[cfg(target_os = "linux")]
            InnerGl::SimLinux(_) => false,
            #[cfg(target_os = "macos")]
            InnerGl::SimMacos(_) => false,
        }
    }

    /// Import a pool of DMABUF slots ONCE (`DRM_IOCTL_PRIME_FD_TO_HANDLE` + `drmModeAddFB2`) for
    /// zero-GPU atomic overlay scanout via [`Self::begin_direct_overlay_flip`].
    ///
    /// - Clears any prior registered overlay pool safely before importing the new pool.
    /// - Returns `Ok(true)` if all slots were imported and bound to KMS framebuffers.
    /// - Returns `Ok(false)` if direct overlay is unsupported on this backend/CRTC or the slot
    ///   pixel format is not supported by the hardware overlay plane (caller keeps using GLES).
    /// - On any error, cleans up all partially imported FBs & GEM handles (zero leaks).
    pub fn register_direct_overlay_pool(
        &mut self,
        slots: &[DirectOverlaySlotDesc],
    ) -> Result<bool, DisplayError> {
        match &mut self.inner {
            #[cfg(target_os = "linux")]
            InnerGl::DrmEgl(d) => d.register_direct_overlay_pool(slots),
            #[cfg(target_os = "linux")]
            InnerGl::SimLinux(_) => {
                let _ = slots;
                Ok(false)
            }
            #[cfg(target_os = "macos")]
            InnerGl::SimMacos(_) => {
                let _ = slots;
                Ok(false)
            }
        }
    }

    /// Synchronously disable any active hardware overlay plane (`FB_ID = 0, CRTC_ID = 0`) and
    /// release all cached KMS framebuffers & deduplicated GEM handles.
    ///
    /// Also invoked automatically inside [`Self::drop_master`] (before relinquishing DRM master)
    /// and [`Drop`]. Callers re-entering direct scanout after `reclaim_master()` should call
    /// [`Self::register_direct_overlay_pool`] again when the video pool is active.
    pub fn clear_direct_overlay_pool(&mut self) {
        match &mut self.inner {
            #[cfg(target_os = "linux")]
            InnerGl::DrmEgl(d) => d.clear_direct_overlay_pool(),
            #[cfg(target_os = "linux")]
            InnerGl::SimLinux(_) => {}
            #[cfg(target_os = "macos")]
            InnerGl::SimMacos(_) => {}
        }
    }

    /// Submit a zero-GPU asynchronous atomic flip of the hardware overlay plane (`DP-FG`) to the
    /// registered DMABUF FB at `slot_index` (`DRM_MODE_ATOMIC_NONBLOCK | DRM_MODE_PAGE_FLIP_EVENT`).
    ///
    /// Performs zero `eglSwapBuffers` / GPU work and leaves the Primary plane's GBM `front_bo`
    /// pinned underneath so transitioning back to GLES via [`Self::begin_flip`] is a single
    /// blink-free atomic commit.
    pub fn begin_direct_overlay_flip(
        &mut self,
        slot_index: usize,
    ) -> Result<FlipSubmission, DisplayError> {
        match &mut self.inner {
            #[cfg(target_os = "linux")]
            InnerGl::DrmEgl(d) => d.begin_direct_overlay_flip(slot_index),
            #[cfg(target_os = "linux")]
            InnerGl::SimLinux(_) => {
                let _ = slot_index;
                Err(DisplayError::Drm(
                    "direct KMS overlay unsupported on SimLinux backend".to_string(),
                ))
            }
            #[cfg(target_os = "macos")]
            InnerGl::SimMacos(_) => {
                let _ = slot_index;
                Err(DisplayError::Drm(
                    "direct KMS overlay unsupported on SimMacos backend".to_string(),
                ))
            }
        }
    }
}
