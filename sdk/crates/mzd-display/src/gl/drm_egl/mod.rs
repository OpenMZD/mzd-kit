// SPDX-License-Identifier: GPL-3.0-or-later
//! Linux DRM/KMS + GBM + EGL/GLES 2.0 backend (`imx-drm` + Vivante GC2000 `etnaviv` kmsro).
//!
//! Pure kernel UAPI ioctls for DRM/KMS (zero `libdrm.so.2` dependency) plus runtime-loaded
//! `libgbm.so.1`, `libEGL.so.1`, and `libGLESv2.so.2`. Exposes non-blocking VSync page-flip
//! primitives (`drm_fd()` + `begin_flip()` / `poll_flip()`) and clean `drop_master()` /
//! `reclaim_master()` with zero hot-loop heap allocations.

mod atomic;
mod ffi;
mod overlay;
mod page_flip;
mod setup;

use super::egl_common::{
    EglContext, EglDisplay, EglSurface, EGL_FALSE, EGL_NO_CONTEXT, EGL_NO_SURFACE,
};
use super::util::with_c_symbol;
use crate::drm_common::{OverlayFlipState, PageFlipTracker};
use crate::error::DisplayError;
use crate::linux_drm_uapi::{
    drm_ioctl_noarg, drm_restore_crtc, DrmModeCrtc, DrmModeModeInfo, DRM_IOCTL_DROP_MASTER,
    DRM_IOCTL_SET_MASTER,
};
use atomic::{AtomicOverlayCaps, RegisteredOverlaySlot};
use core::ffi::c_void;
use ffi::{GbmBo, GbmDevice, GbmSurface, PlatformLibs};
use std::fs::File;
use std::os::unix::io::{AsRawFd, RawFd};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

pub(super) struct DrmEglDisplay {
    libs: &'static PlatformLibs,
    drm_file: File,
    gbm_device: *mut GbmDevice,
    gbm_surface: *mut GbmSurface,
    egl_display: EglDisplay,
    egl_context: EglContext,
    egl_surface: EglSurface,
    crtc_id: u32,
    connector_id: u32,
    mode: DrmModeModeInfo,
    saved_crtc: Option<DrmModeCrtc>,
    flip_seq: u64,
    pending_flip_cookie: Option<u64>,
    pending_vsync_us: Option<u64>,
    flip_tracker: PageFlipTracker<*mut GbmBo>,
    atomic_overlay: Option<AtomicOverlayCaps>,
    overlay_slots: Vec<RegisteredOverlaySlot>,
    overlay_gem_handles: Vec<u32>,
    overlay_flip: OverlayFlipState,
    pending_submit_instant: Option<Instant>,
    last_vsync_us: Option<u64>,
    last_swap_instant: Option<Instant>,
    modeset_done: bool,
    master_held: bool,
    width: u32,
    height: u32,
    card_path: PathBuf,
    renderer_info: String,
}

// SAFETY: `DrmEglDisplay` owns its DRM master fd, GBM device/surface, and EGL handles
// exclusively and stays pinned to the caller's UI compositor thread.
unsafe impl Send for DrmEglDisplay {}

impl DrmEglDisplay {
    #[inline]
    pub(super) fn width(&self) -> u32 {
        self.width
    }

    #[inline]
    pub(super) fn height(&self) -> u32 {
        self.height
    }

    #[inline]
    pub(super) fn device_path(&self) -> &Path {
        &self.card_path
    }

    #[inline]
    pub(super) fn renderer_info(&self) -> &str {
        &self.renderer_info
    }

    #[inline]
    pub(super) fn is_master(&self) -> bool {
        self.master_held
    }

    #[inline]
    pub(super) fn is_flip_pending(&self) -> bool {
        self.pending_flip_cookie.is_some()
    }

    #[inline]
    pub(super) fn next_flip_cookie(&mut self) -> u64 {
        self.flip_seq = self.flip_seq.wrapping_add(1).max(1);
        self.flip_seq
    }

    #[inline]
    pub(super) fn drm_fd(&self) -> RawFd {
        self.drm_file.as_raw_fd()
    }

    #[inline]
    pub(super) fn egl_display(&self) -> *mut c_void {
        self.egl_display
    }

    #[inline]
    pub(super) fn gbm_device(&self) -> *mut c_void {
        self.gbm_device
    }

    #[inline]
    pub(super) fn supports_direct_overlay(&self) -> bool {
        self.atomic_overlay.is_some()
    }

    #[inline]
    pub(super) fn is_direct_overlay_active(&self) -> bool {
        self.overlay_flip.is_overlay_active()
    }

    pub(super) fn get_proc_address(&self, name: &str) -> *const c_void {
        with_c_symbol(name, |cname| unsafe {
            let p = (self.libs.egl.core.get_proc_address)(cname);
            if !p.is_null() {
                return p;
            }
            libc::dlsym(self.libs.gles2.handle, cname) as *const c_void
        })
    }

    pub(super) fn make_current(&mut self) -> Result<(), DisplayError> {
        let ok = unsafe {
            (self.libs.egl.core.make_current)(
                self.egl_display,
                self.egl_surface,
                self.egl_surface,
                self.egl_context,
            )
        };
        if ok == EGL_FALSE {
            Err(DisplayError::Gl(format!(
                "eglMakeCurrent failed (eglError=0x{:x})",
                unsafe { (self.libs.egl.core.get_error)() }
            )))
        } else {
            Ok(())
        }
    }

    pub(super) fn drop_master(&mut self) -> Result<(), DisplayError> {
        if !self.master_held {
            return Ok(());
        }
        // Synchronously disable any active DP-FG overlay and destroy cached overlay FBs/handles
        // strictly BEFORE relinquishing DRM master so Reverse failover is never obscured.
        self.clear_direct_overlay_pool();
        drm_ioctl_noarg(self.drm_file.as_raw_fd(), DRM_IOCTL_DROP_MASTER)
            .map_err(|e| DisplayError::Drm(format!("DRM_IOCTL_DROP_MASTER failed: {e}")))?;
        self.master_held = false;
        self.modeset_done = false;
        self.overlay_flip.reset();
        self.last_vsync_us = None;
        self.last_swap_instant = None;
        Ok(())
    }

    pub(super) fn reclaim_master(&mut self) -> Result<(), DisplayError> {
        if self.master_held {
            return Ok(());
        }
        drm_ioctl_noarg(self.drm_file.as_raw_fd(), DRM_IOCTL_SET_MASTER)
            .map_err(|e| DisplayError::Drm(format!("DRM_IOCTL_SET_MASTER failed: {e}")))?;
        self.master_held = true;
        self.modeset_done = false;
        self.overlay_flip.reset();
        self.last_vsync_us = None;
        self.last_swap_instant = None;
        Ok(())
    }
}

impl Drop for DrmEglDisplay {
    fn drop(&mut self) {
        if self.is_flip_pending() {
            let _ = self.wait_flip(Duration::from_millis(250));
        }
        // Disable DP-FG overlay and destroy cached overlay FBs + deduplicated GEM handles
        // strictly BEFORE restoring saved CRTC or dropping GBM/DRM master.
        self.clear_direct_overlay_pool();
        let fd = self.drm_file.as_raw_fd();

        if self.master_held {
            if let Some(saved) = self.saved_crtc.take() {
                drm_restore_crtc(fd, self.connector_id, saved);
            }
        }

        unsafe {
            let (front_bo, pending_bo) = self.flip_tracker.take_all();
            if let Some(bo) = front_bo {
                (self.libs.gbm.surface_release_buffer)(self.gbm_surface, bo);
            }
            if let Some(bo) = pending_bo {
                (self.libs.gbm.surface_release_buffer)(self.gbm_surface, bo);
            }

            let _ = (self.libs.egl.core.make_current)(
                self.egl_display,
                EGL_NO_SURFACE,
                EGL_NO_SURFACE,
                EGL_NO_CONTEXT,
            );
            let _ = (self.libs.egl.core.destroy_surface)(self.egl_display, self.egl_surface);
            let _ = (self.libs.egl.core.destroy_context)(self.egl_display, self.egl_context);
            // Destroy GBM surface BEFORE eglTerminate/gbm_device_destroy/drm_file close so
            // per-BO `drm_fb_destroy_callback` invokes `DRM_IOCTL_MODE_RMFB` on a live DRM fd.
            (self.libs.gbm.surface_destroy)(self.gbm_surface);
            let _ = (self.libs.egl.core.terminate)(self.egl_display);
            (self.libs.gbm.device_destroy)(self.gbm_device);
        }

        if self.master_held {
            let _ = drm_ioctl_noarg(fd, DRM_IOCTL_DROP_MASTER);
        }
    }
}
