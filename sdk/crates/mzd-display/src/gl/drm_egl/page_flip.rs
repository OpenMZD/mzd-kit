// SPDX-License-Identifier: GPL-3.0-or-later
//! Non-blocking DRM/KMS VSync page-flip (pure UAPI ioctl + `drm_event_vblank` read),
//! GBM BO framebuffer caching, and atomic overlay exit.

use super::super::egl_common::EGL_FALSE;
use super::atomic::AtomicCommitBuilder;
use super::ffi::{
    drm_fb_destroy_callback, DrmFbData, GbmBo, DRM_MODE_ATOMIC_NONBLOCK, GBM_FORMAT_XRGB8888,
};
use super::DrmEglDisplay;
use crate::drm_common::{compute_swap_telemetry, FlipSubmission, SwapTelemetry};
use crate::error::DisplayError;
use crate::linux_drm_uapi::{
    drm_mode_addfb2, drm_mode_page_flip, drm_mode_setcrtc, DrmEventHeader, DrmEventVblank,
    DRM_EVENT_FLIP_COMPLETE, DRM_MODE_PAGE_FLIP_EVENT,
};
use core::ffi::{c_int, c_void};
use std::io;
use std::mem::size_of;
use std::os::unix::io::AsRawFd;
use std::time::{Duration, Instant};

impl DrmEglDisplay {
    fn get_or_create_fb(&self, bo: *mut GbmBo) -> Result<u32, DisplayError> {
        unsafe {
            let existing = (self.libs.gbm.bo_get_user_data)(bo);
            if !existing.is_null() {
                let fb = &*(existing as *const DrmFbData);
                return Ok(fb.fb_id);
            }

            let w = (self.libs.gbm.bo_get_width)(bo);
            let h = (self.libs.gbm.bo_get_height)(bo);
            let stride = (self.libs.gbm.bo_get_stride)(bo);
            let handle = (self.libs.gbm.bo_get_handle)(bo).u32_;
            let fd = self.drm_file.as_raw_fd();

            let fb_id = drm_mode_addfb2(
                fd,
                w,
                h,
                GBM_FORMAT_XRGB8888,
                [handle, 0, 0, 0],
                [stride, 0, 0, 0],
                [0; 4],
            )
            .map_err(|e| {
                DisplayError::Drm(format!(
                    "DRM_IOCTL_MODE_ADDFB2 failed for GBM BO ({w}x{h} stride={stride} handle={handle}): {e}"
                ))
            })?;

            let fb_data = Box::new(DrmFbData { drm_fd: fd, fb_id });
            (self.libs.gbm.bo_set_user_data)(
                bo,
                Box::into_raw(fb_data) as *mut c_void,
                Some(drm_fb_destroy_callback),
            );
            Ok(fb_id)
        }
    }

    fn submit_initial_modeset(
        &mut self,
        next_bo: *mut GbmBo,
        fb_id: u32,
        t_submit: Instant,
    ) -> Result<FlipSubmission, DisplayError> {
        self.disable_direct_overlay_sync();
        if let Err(e) = drm_mode_setcrtc(
            self.drm_file.as_raw_fd(),
            self.crtc_id,
            fb_id,
            0,
            0,
            self.connector_id,
            self.mode,
        ) {
            unsafe {
                (self.libs.gbm.surface_release_buffer)(self.gbm_surface, next_bo);
            }
            return Err(DisplayError::Drm(format!(
                "initial DRM_IOCTL_MODE_SETCRTC(crtc={}, fb={}) failed: {e}",
                self.crtc_id, fb_id
            )));
        }
        if let Some(old_front) = self.flip_tracker.on_initial_modeset(next_bo) {
            unsafe {
                (self.libs.gbm.surface_release_buffer)(self.gbm_surface, old_front);
            }
        }
        self.modeset_done = true;
        Ok(FlipSubmission::Completed(
            self.record_sync_completion(t_submit),
        ))
    }

    fn try_atomic_overlay_exit(
        &mut self,
        next_bo: *mut GbmBo,
        fb_id: u32,
        t_submit: Instant,
    ) -> bool {
        let Some(ref caps) = self.atomic_overlay else {
            return false;
        };
        let mut builder = AtomicCommitBuilder::new();
        builder.push_plane_enable(
            &caps.primary,
            self.crtc_id,
            fb_id,
            (self.width, self.height),
            (self.width, self.height),
            false,
        );
        builder.push_plane_disable(&caps.overlay);

        let cookie = self.next_flip_cookie();
        match builder.commit(
            self.drm_file.as_raw_fd(),
            DRM_MODE_ATOMIC_NONBLOCK | DRM_MODE_PAGE_FLIP_EVENT,
            cookie,
        ) {
            Ok(()) => {
                self.pending_flip_cookie = Some(cookie);
                self.pending_vsync_us = None;
                self.pending_submit_instant = Some(t_submit);
                self.flip_tracker.on_flip_submitted(next_bo);
                self.overlay_flip.on_gles_exit_flip_submitted();
                true
            }
            Err(e) => {
                eprintln!(
                    "mzd-display: atomic DP-FG overlay exit failed (falling back to sync disable): {e}"
                );
                false
            }
        }
    }

    fn submit_page_flip_or_recover(
        &mut self,
        next_bo: *mut GbmBo,
        fb_id: u32,
        t_submit: Instant,
    ) -> Result<FlipSubmission, DisplayError> {
        let fd = self.drm_file.as_raw_fd();
        let cookie = self.next_flip_cookie();
        if drm_mode_page_flip(fd, self.crtc_id, fb_id, DRM_MODE_PAGE_FLIP_EVENT, cookie).is_ok() {
            self.pending_flip_cookie = Some(cookie);
            self.pending_vsync_us = None;
            self.pending_submit_instant = Some(t_submit);
            self.flip_tracker.on_flip_submitted(next_bo);
            self.overlay_flip.on_gles_flip_submitted();
            return Ok(FlipSubmission::Pending);
        }

        // CRTC lost mode (e.g., external preemption) — recover cleanly via SetCrtc.
        match drm_mode_setcrtc(fd, self.crtc_id, fb_id, 0, 0, self.connector_id, self.mode) {
            Ok(()) => {
                if let Some(old_front) = self.flip_tracker.on_set_crtc_recovery(next_bo) {
                    unsafe {
                        (self.libs.gbm.surface_release_buffer)(self.gbm_surface, old_front);
                    }
                }
                Ok(FlipSubmission::Completed(
                    self.record_sync_completion(t_submit),
                ))
            }
            Err(e) => {
                unsafe {
                    (self.libs.gbm.surface_release_buffer)(self.gbm_surface, next_bo);
                }
                Err(DisplayError::Drm(format!(
                    "DRM_IOCTL_MODE_PAGE_FLIP and fallback SETCRTC both failed (crtc={}, fb={}): {e}",
                    self.crtc_id, fb_id
                )))
            }
        }
    }

    pub(in crate::gl) fn begin_flip(&mut self) -> Result<FlipSubmission, DisplayError> {
        if !self.master_held {
            return Err(DisplayError::MasterDropped);
        }
        if self.is_flip_pending() {
            return Err(DisplayError::FlipPending);
        }

        let t_submit = Instant::now();
        let ok = unsafe { (self.libs.egl.swap_buffers)(self.egl_display, self.egl_surface) };
        if ok == EGL_FALSE {
            return Err(DisplayError::Gl(format!(
                "eglSwapBuffers failed (eglError=0x{:x})",
                unsafe { (self.libs.egl.core.get_error)() }
            )));
        }

        let next_bo = unsafe { (self.libs.gbm.surface_lock_front_buffer)(self.gbm_surface) };
        if next_bo.is_null() {
            return Err(DisplayError::Gl(
                "gbm_surface_lock_front_buffer returned NULL".to_string(),
            ));
        }

        let fb_id = match self.get_or_create_fb(next_bo) {
            Ok(id) => id,
            Err(e) => {
                unsafe {
                    (self.libs.gbm.surface_release_buffer)(self.gbm_surface, next_bo);
                }
                return Err(e);
            }
        };

        if !self.modeset_done {
            return self.submit_initial_modeset(next_bo, fb_id, t_submit);
        }

        // Atomic 0-seam exit from DP-FG overlay back to GLES Primary: in ONE single atomic commit,
        // flip Primary to `fb_id` AND disable Overlay (`FB_ID=0, CRTC_ID=0`) -> zero blink/gap!
        if self.overlay_flip.is_overlay_active() {
            if self.try_atomic_overlay_exit(next_bo, fb_id, t_submit) {
                return Ok(FlipSubmission::Pending);
            }
            self.disable_direct_overlay_sync();
        }

        self.submit_page_flip_or_recover(next_bo, fb_id, t_submit)
    }

    fn read_drm_flip_events(&mut self) -> Result<(), DisplayError> {
        let fd = self.drm_file.as_raw_fd();
        let mut buf = [0u8; 1024];
        let n = unsafe { libc::read(fd, buf.as_mut_ptr() as *mut c_void, buf.len()) };
        if n < 0 {
            let err = io::Error::last_os_error();
            if matches!(
                err.kind(),
                io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
            ) {
                return Ok(());
            }
            return Err(DisplayError::Io(err));
        }
        let total = n as usize;
        let mut off = 0usize;
        while off + size_of::<DrmEventHeader>() <= total {
            // SAFETY: `buf` has at least `size_of::<DrmEventHeader>()` bytes at `off`.
            let hdr: DrmEventHeader = unsafe {
                core::ptr::read_unaligned(buf.as_ptr().add(off) as *const DrmEventHeader)
            };
            let ev_len = hdr.length as usize;
            let Some(next_off) = off.checked_add(ev_len) else {
                break;
            };
            if ev_len < size_of::<DrmEventHeader>() || next_off > total {
                break;
            }
            if hdr.type_ == DRM_EVENT_FLIP_COMPLETE && ev_len >= size_of::<DrmEventVblank>() {
                // SAFETY: `ev_len >= size_of::<DrmEventVblank>()` and `next_off <= total`.
                let ev: DrmEventVblank = unsafe {
                    core::ptr::read_unaligned(buf.as_ptr().add(off) as *const DrmEventVblank)
                };
                if self.pending_flip_cookie == Some(ev.user_data) {
                    self.pending_vsync_us = Some(
                        u64::from(ev.tv_sec)
                            .saturating_mul(1_000_000)
                            .saturating_add(u64::from(ev.tv_usec)),
                    );
                    self.pending_flip_cookie = None;
                }
            }
            off = next_off;
        }
        Ok(())
    }

    fn drain_flip_events(
        &mut self,
        timeout: Option<Duration>,
    ) -> Result<Option<SwapTelemetry>, DisplayError> {
        if !self.is_flip_pending() {
            return Ok(None);
        }
        let fd = self.drm_file.as_raw_fd();
        let mut pfd = libc::pollfd {
            fd,
            events: libc::POLLIN,
            revents: 0,
        };
        let deadline = timeout.and_then(|t| Instant::now().checked_add(t));
        let mut nonblocking_reads = 0usize;

        while self.is_flip_pending() {
            let poll_ms: c_int = match timeout {
                None => {
                    if nonblocking_reads >= 8 {
                        break;
                    }
                    nonblocking_reads += 1;
                    0
                }
                Some(_) => match deadline {
                    Some(dl) => match dl.checked_duration_since(Instant::now()) {
                        Some(rem) if !rem.is_zero() => {
                            rem.as_millis().clamp(1, i32::MAX as u128) as c_int
                        }
                        _ => break,
                    },
                    None => i32::MAX,
                },
            };

            pfd.revents = 0;
            let prc = unsafe { libc::poll(&mut pfd, 1, poll_ms) };
            if prc < 0 {
                let err = io::Error::last_os_error();
                if err.raw_os_error() == Some(libc::EINTR) {
                    continue;
                }
                return Err(DisplayError::Io(err));
            }
            if prc == 0 {
                break;
            }
            if (pfd.revents & libc::POLLIN) != 0 {
                self.read_drm_flip_events()?;
            } else if (pfd.revents & (libc::POLLERR | libc::POLLHUP | libc::POLLNVAL)) != 0 {
                return Err(DisplayError::Drm(
                    "DRM fd reported POLLERR/POLLHUP while waiting for VSync flip".to_string(),
                ));
            } else {
                break;
            }
        }

        if !self.is_flip_pending() {
            Ok(Some(self.finish_completed_flip()))
        } else {
            Ok(None)
        }
    }

    pub(in crate::gl) fn poll_flip(&mut self) -> Result<Option<SwapTelemetry>, DisplayError> {
        self.drain_flip_events(None)
    }

    pub(in crate::gl) fn wait_flip(
        &mut self,
        timeout: Duration,
    ) -> Result<Option<SwapTelemetry>, DisplayError> {
        self.drain_flip_events(Some(timeout))
    }

    pub(in crate::gl) fn swap_buffers(&mut self) -> Result<SwapTelemetry, DisplayError> {
        if self.is_flip_pending() {
            let _ = self.wait_flip(Duration::from_millis(100))?;
            if self.is_flip_pending() {
                return Err(DisplayError::FlipPending);
            }
        }

        match self.begin_flip()? {
            FlipSubmission::Completed(telem) => Ok(telem),
            FlipSubmission::Pending => {
                if let Some(telem) = self.wait_flip(Duration::from_millis(100))? {
                    Ok(telem)
                } else {
                    // Watchdog timeout: keep both BOs pinned safely so scanout is never corrupted.
                    let now = Instant::now();
                    let gpu_wait_us = self
                        .pending_submit_instant
                        .map(|t0| now.saturating_duration_since(t0).as_micros() as u64)
                        .unwrap_or(100_000);
                    let frame_delta_us = self
                        .last_swap_instant
                        .map(|prev| now.saturating_duration_since(prev).as_micros() as u64)
                        .unwrap_or(gpu_wait_us);
                    self.last_swap_instant = Some(now);
                    Ok(compute_swap_telemetry(frame_delta_us, gpu_wait_us))
                }
            }
        }
    }

    fn finish_completed_flip(&mut self) -> SwapTelemetry {
        // Pure DP-FG overlay flips leave Primary's `front_bo` pinned underneath; only release
        // the superseded Primary BO when a GLES Primary (or atomic exit) flip completes!
        if self.overlay_flip.on_flip_completed() {
            if let Some(old_front) = self.flip_tracker.on_flip_completed() {
                unsafe {
                    (self.libs.gbm.surface_release_buffer)(self.gbm_surface, old_front);
                }
            }
        }
        let now = Instant::now();
        let gpu_wait_us = self
            .pending_submit_instant
            .take()
            .map(|t0| now.saturating_duration_since(t0).as_micros() as u64)
            .unwrap_or(0);
        let kernel_vsync_us = self.pending_vsync_us.take().filter(|&ts| ts != 0);

        let frame_delta_us = match (kernel_vsync_us, self.last_vsync_us) {
            (Some(cur), Some(prev)) if cur >= prev => cur - prev,
            _ => self
                .last_swap_instant
                .map(|prev| now.saturating_duration_since(prev).as_micros() as u64)
                .unwrap_or(0),
        };
        if let Some(vsync) = kernel_vsync_us {
            self.last_vsync_us = Some(vsync);
        }
        self.last_swap_instant = Some(now);
        compute_swap_telemetry(frame_delta_us, gpu_wait_us)
    }

    fn record_sync_completion(&mut self, submit_t0: Instant) -> SwapTelemetry {
        let now = Instant::now();
        let gpu_wait_us = now.saturating_duration_since(submit_t0).as_micros() as u64;
        let frame_delta_us = self
            .last_swap_instant
            .map(|prev| now.saturating_duration_since(prev).as_micros() as u64)
            .unwrap_or(0);
        self.last_swap_instant = Some(now);
        compute_swap_telemetry(frame_delta_us, gpu_wait_us)
    }
}
