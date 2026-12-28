// SPDX-License-Identifier: GPL-3.0-or-later
//! Zero-GPU hardware KMS atomic overlay (`DP-FG`) pool registration and scanout submission
//! on [`super::DrmEglDisplay`].

use super::atomic::{drm_gem_close, AtomicCommitBuilder, DrmPrimeHandle, RegisteredOverlaySlot};
use super::ffi::{
    drm_ioctl, PageFlipState, DRM_IOCTL_PRIME_FD_TO_HANDLE, DRM_MODE_ATOMIC_NONBLOCK,
    DRM_MODE_PAGE_FLIP_EVENT,
};
use super::DrmEglDisplay;
use crate::drm_common::{
    dedup_overlay_gem_handles, validate_direct_overlay_slot, DirectOverlaySlotDesc, FlipSubmission,
};
use crate::error::DisplayError;
use std::io;
use std::os::unix::io::AsRawFd;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

impl DrmEglDisplay {
    fn active_gbm_gem_handles(&self) -> [u32; 2] {
        let (front_bo, pending_bo) = self.flip_tracker.active_handles();
        let h0 = front_bo
            .map(|bo| unsafe { (self.libs.gbm.bo_get_handle)(bo).u32_ })
            .unwrap_or(0);
        let h1 = pending_bo
            .map(|bo| unsafe { (self.libs.gbm.bo_get_handle)(bo).u32_ })
            .unwrap_or(0);
        [h0, h1]
    }

    fn cleanup_overlay_resources(&self, slots: Vec<RegisteredOverlaySlot>, handles: &[u32]) {
        let fd = self.drm_file.as_raw_fd();
        let gbm_handles = self.active_gbm_gem_handles();
        for s in slots {
            if s.fb_id != 0 {
                // SAFETY: `s.fb_id` was created by `drmModeAddFB2` on `fd`.
                unsafe {
                    let _ = (self.libs.drm.rm_fb)(fd, s.fb_id);
                }
            }
        }
        for h in dedup_overlay_gem_handles(handles, &gbm_handles) {
            drm_gem_close(fd, h);
        }
    }

    pub(super) fn disable_direct_overlay_sync(&mut self) {
        if !self.overlay_flip.is_overlay_active() {
            return;
        }
        if self.master_held {
            if let Some(ref caps) = self.atomic_overlay {
                let mut builder = AtomicCommitBuilder::new();
                builder.push_plane_disable(&caps.overlay);
                let _ = builder.commit(self.drm_file.as_raw_fd(), 0, 0);
            }
        }
        self.overlay_flip.on_overlay_disabled_sync();
    }

    pub(crate) fn clear_direct_overlay_pool(&mut self) {
        if self.is_flip_pending() {
            let _ = self.wait_flip(Duration::from_millis(100));
        }
        self.disable_direct_overlay_sync();

        let slots = core::mem::take(&mut self.overlay_slots);
        let raw_handles = core::mem::take(&mut self.overlay_gem_handles);
        self.cleanup_overlay_resources(slots, &raw_handles);
    }

    pub(crate) fn register_direct_overlay_pool(
        &mut self,
        slots: &[DirectOverlaySlotDesc],
    ) -> Result<bool, DisplayError> {
        self.clear_direct_overlay_pool();

        if slots.is_empty() {
            return Ok(false);
        }
        let Some(ref caps) = self.atomic_overlay else {
            return Ok(false);
        };
        for desc in slots {
            if !caps.overlay_formats.contains(&desc.fourcc) {
                return Ok(false);
            }
        }

        let fd = self.drm_file.as_raw_fd();
        let mut created_slots: Vec<RegisteredOverlaySlot> = Vec::with_capacity(slots.len());
        let mut created_handles: Vec<u32> = Vec::with_capacity(slots.len());

        for desc in slots {
            let (plane_count, pitches, offsets) = match validate_direct_overlay_slot(desc) {
                Ok(v) => v,
                Err(msg) => {
                    self.cleanup_overlay_resources(created_slots, &created_handles);
                    return Err(DisplayError::InvalidInput(msg.to_string()));
                }
            };

            let mut prime = DrmPrimeHandle {
                handle: 0,
                flags: 0,
                fd: desc.dmabuf_fd,
            };
            if let Err(e) = drm_ioctl(fd, DRM_IOCTL_PRIME_FD_TO_HANDLE, &mut prime) {
                self.cleanup_overlay_resources(created_slots, &created_handles);
                return Err(DisplayError::Drm(format!(
                    "DRM_IOCTL_PRIME_FD_TO_HANDLE(fd={}) failed: {e}",
                    desc.dmabuf_fd
                )));
            }
            created_handles.push(prime.handle);

            let handles = if plane_count == 2 {
                [prime.handle, prime.handle, 0, 0]
            } else {
                [prime.handle, 0, 0, 0]
            };
            let mut fb_id: u32 = 0;
            let rc = unsafe {
                (self.libs.drm.add_fb2)(
                    fd,
                    desc.width,
                    desc.height,
                    desc.fourcc,
                    handles.as_ptr(),
                    pitches.as_ptr(),
                    offsets.as_ptr(),
                    &mut fb_id,
                    0,
                )
            };
            if rc != 0 {
                let err = io::Error::last_os_error();
                self.cleanup_overlay_resources(created_slots, &created_handles);
                return Err(DisplayError::Drm(format!(
                    "drmModeAddFB2(fourcc=0x{:08x} {}x{} strides={:?} offsets={:?}) failed: {err}",
                    desc.fourcc, desc.width, desc.height, pitches, offsets
                )));
            }

            created_slots.push(RegisteredOverlaySlot {
                fb_id,
                width: desc.width,
                height: desc.height,
            });
        }

        self.overlay_slots = created_slots;
        self.overlay_gem_handles = created_handles;
        Ok(true)
    }

    pub(crate) fn begin_direct_overlay_flip(
        &mut self,
        slot_index: usize,
    ) -> Result<FlipSubmission, DisplayError> {
        if !self.master_held {
            return Err(DisplayError::MasterDropped);
        }
        if self.is_flip_pending() {
            return Err(DisplayError::FlipPending);
        }
        if !self.modeset_done {
            return Err(DisplayError::Drm(
                "direct overlay requires completed initial modeset".to_string(),
            ));
        }
        let Some(ref caps) = self.atomic_overlay else {
            return Err(DisplayError::Drm(
                "atomic overlay unsupported on active DRM card".to_string(),
            ));
        };
        let Some(slot) = self.overlay_slots.get(slot_index) else {
            return Err(DisplayError::InvalidInput(format!(
                "direct overlay slot_index={slot_index} out of bounds (pool={})",
                self.overlay_slots.len()
            )));
        };

        let t_submit = Instant::now();
        let fd = self.drm_file.as_raw_fd();
        let mut builder = AtomicCommitBuilder::new();
        builder.push_plane_enable(
            &caps.overlay,
            self.crtc_id,
            slot.fb_id,
            (slot.width, slot.height),
            (self.width, self.height),
            true,
        );

        self.flip_state.waiting.store(true, Ordering::Release);
        self.flip_state.vsync_us.store(0, Ordering::Release);
        self.pending_submit_instant = Some(t_submit);
        let user_data = (&*self.flip_state) as *const PageFlipState as usize as u64;

        match builder.commit(
            fd,
            DRM_MODE_ATOMIC_NONBLOCK | DRM_MODE_PAGE_FLIP_EVENT,
            user_data,
        ) {
            Ok(()) => {
                self.overlay_flip.on_overlay_flip_submitted();
                Ok(FlipSubmission::Pending)
            }
            Err(e) => {
                self.flip_state.waiting.store(false, Ordering::Release);
                self.pending_submit_instant = None;
                Err(DisplayError::Drm(format!(
                    "atomic DP-FG overlay flip(plane={}, fb={}) failed: {e}",
                    caps.overlay.plane_id, slot.fb_id
                )))
            }
        }
    }
}
