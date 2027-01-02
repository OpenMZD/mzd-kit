// SPDX-License-Identifier: GPL-3.0-or-later
//! Pure `libc` Linux DRM/KMS double-buffered dumb-buffer display backend.

use crate::drm_common::DRM_FORMAT_XRGB8888;
use crate::error::DisplayError;
use crate::linux_drm_uapi::{
    discover_kms_auto, drm_ioctl, drm_ioctl_noarg, drm_mode_addfb2, drm_mode_getcrtc,
    drm_mode_rmfb, drm_mode_setcrtc, drm_restore_crtc, mmap_drm_offset, open_kms_path,
    DiscoveredKms, DrmModeCreateDumb, DrmModeCrtc, DrmModeDestroyDumb, DrmModeMapDumb,
    DrmModeModeInfo, DRM_IOCTL_DROP_MASTER, DRM_IOCTL_MODE_CREATE_DUMB,
    DRM_IOCTL_MODE_DESTROY_DUMB, DRM_IOCTL_MODE_MAP_DUMB, DRM_IOCTL_SET_MASTER,
};
use std::fs::File;
use std::io;
use std::os::unix::io::{AsRawFd, RawFd};
use std::path::{Path, PathBuf};

struct DumbBuf {
    handle: u32,
    fb_id: u32,
    pitch: usize,
    size: usize,
    map: *mut u32,
}

pub(super) struct DrmDumbDisplay {
    file: File,
    path: PathBuf,
    width: u32,
    height: u32,
    crtc_id: u32,
    conn_id: u32,
    mode: DrmModeModeInfo,
    saved_crtc: Option<DrmModeCrtc>,
    bufs: [DumbBuf; 2],
    front: usize,
    master_held: bool,
}

// SAFETY: `DrmDumbDisplay` owns its DRM master fd and private dumb-buffer mmap pointers.
unsafe impl Send for DrmDumbDisplay {}

impl DrmDumbDisplay {
    pub(super) fn open_auto() -> Result<Self, DisplayError> {
        Self::from_discovered(discover_kms_auto()?)
    }

    pub(super) fn open_path(path: &Path) -> Result<Self, DisplayError> {
        Self::from_discovered(open_kms_path(path)?)
    }

    fn from_discovered(card: DiscoveredKms) -> Result<Self, DisplayError> {
        let fd = card.file.as_raw_fd();
        let width = u32::from(card.mode.hdisplay);
        let height = u32::from(card.mode.vdisplay);
        if width == 0 || height == 0 {
            return Err(DisplayError::Drm(format!(
                "invalid KMS mode {}x{} on {}",
                width,
                height,
                card.path.display()
            )));
        }

        // Probe kernel DRM master truthfully on open: `SET_MASTER` is a harmless no-op when
        // already held or acquires master if free, and returns EACCES/EBUSY without disturbing
        // Layer 1 when `mzdd` currently holds `DRM_FAILOVER` (e.g. cold-boot Reverse).
        let master_held = drm_ioctl_noarg(fd, DRM_IOCTL_SET_MASTER).is_ok();
        let saved_crtc = if master_held {
            drm_mode_getcrtc(fd, card.crtc_id)
        } else {
            None
        };

        let b0 = Self::alloc_buf(fd, width, height)?;
        let b1 = match Self::alloc_buf(fd, width, height) {
            Ok(b) => b,
            Err(e) => {
                Self::free_buf(fd, &b0);
                return Err(e);
            }
        };

        Ok(Self {
            file: card.file,
            path: card.path,
            width,
            height,
            crtc_id: card.crtc_id,
            conn_id: card.conn_id,
            mode: card.mode,
            saved_crtc,
            bufs: [b0, b1],
            front: 0,
            master_held,
        })
    }

    fn alloc_buf(fd: RawFd, width: u32, height: u32) -> Result<DumbBuf, DisplayError> {
        let w = width as usize;
        let h = height as usize;
        let mut create = DrmModeCreateDumb {
            width,
            height,
            bpp: 32,
            ..Default::default()
        };
        drm_ioctl(fd, DRM_IOCTL_MODE_CREATE_DUMB, &mut create)
            .map_err(|e| DisplayError::Drm(format!("CREATE_DUMB({width}x{height}) failed: {e}")))?;

        let destroy_handle = |handle: u32| {
            let mut d = DrmModeDestroyDumb { handle };
            let _ = drm_ioctl(fd, DRM_IOCTL_MODE_DESTROY_DUMB, &mut d);
        };

        let pitch = create.pitch as usize;
        let size = usize::try_from(create.size).map_err(|_| {
            destroy_handle(create.handle);
            DisplayError::Drm("dumb buffer size overflows usize".to_string())
        })?;
        let Some(min_row) = w.checked_mul(4) else {
            destroy_handle(create.handle);
            return Err(DisplayError::Drm(
                "dumb buffer row width overflow".to_string(),
            ));
        };
        let Some(min_size) = pitch.checked_mul(h) else {
            destroy_handle(create.handle);
            return Err(DisplayError::Drm("dumb buffer size overflow".to_string()));
        };
        if pitch < min_row || (pitch % 4) != 0 || size < min_size {
            destroy_handle(create.handle);
            return Err(DisplayError::Drm(format!(
                "invalid dumb buffer geometry: pitch={pitch} size={size} for {width}x{height}"
            )));
        }

        let fb_id = match drm_mode_addfb2(
            fd,
            width,
            height,
            DRM_FORMAT_XRGB8888,
            [create.handle, 0, 0, 0],
            [create.pitch, 0, 0, 0],
            [0; 4],
        ) {
            Ok(id) => id,
            Err(e) => {
                destroy_handle(create.handle);
                return Err(DisplayError::Drm(format!("ADDFB2 failed: {e}")));
            }
        };

        let mut map_req = DrmModeMapDumb {
            handle: create.handle,
            ..Default::default()
        };
        if let Err(e) = drm_ioctl(fd, DRM_IOCTL_MODE_MAP_DUMB, &mut map_req) {
            let _ = drm_mode_rmfb(fd, fb_id);
            destroy_handle(create.handle);
            return Err(DisplayError::Drm(format!("MAP_DUMB failed: {e}")));
        }

        // SAFETY: `fd` is an open DRM device node and `map_req.offset`/`size` come from DRM.
        let ptr = unsafe { mmap_drm_offset(fd, size, map_req.offset) };
        if ptr == libc::MAP_FAILED {
            let err = io::Error::last_os_error();
            let _ = drm_mode_rmfb(fd, fb_id);
            destroy_handle(create.handle);
            return Err(DisplayError::Drm(format!("mmap dumb buffer failed: {err}")));
        }

        Ok(DumbBuf {
            handle: create.handle,
            fb_id,
            pitch,
            size,
            map: ptr as *mut u32,
        })
    }

    fn free_buf(fd: RawFd, b: &DumbBuf) {
        // SAFETY: `b.map` was returned by `mmap_drm_offset` with length `b.size`.
        unsafe {
            let _ = libc::munmap(b.map as *mut libc::c_void, b.size);
        }
        let _ = drm_mode_rmfb(fd, b.fb_id);
        let mut d = DrmModeDestroyDumb { handle: b.handle };
        let _ = drm_ioctl(fd, DRM_IOCTL_MODE_DESTROY_DUMB, &mut d);
    }

    #[inline]
    pub(super) fn width(&self) -> u32 {
        self.width
    }

    #[inline]
    pub(super) fn height(&self) -> u32 {
        self.height
    }

    #[inline]
    pub(super) fn path(&self) -> &Path {
        &self.path
    }

    #[inline]
    pub(super) fn is_master(&self) -> bool {
        self.master_held
    }

    #[inline]
    pub(super) fn drm_fd(&self) -> RawFd {
        self.file.as_raw_fd()
    }

    pub(super) fn present_xrgb8888(&mut self, pixels: &[u32]) -> Result<(), DisplayError> {
        if !self.master_held {
            return Err(DisplayError::MasterDropped);
        }
        let w = self.width as usize;
        let h = self.height as usize;
        let back = 1 - self.front;
        let buf = &self.bufs[back];
        let stride_px = buf.pitch / 4;
        // SAFETY: `buf.map` is mapped for at least `pitch * h` bytes and `pitch % 4 == 0`.
        let dst = unsafe { std::slice::from_raw_parts_mut(buf.map, stride_px * h) };
        if stride_px == w {
            dst[..w * h].copy_from_slice(pixels);
        } else {
            for y in 0..h {
                dst[y * stride_px..y * stride_px + w].copy_from_slice(&pixels[y * w..(y + 1) * w]);
            }
        }
        self.set_crtc_and_flip(back)
    }

    pub(super) fn present_rgba8888(&mut self, bytes: &[u8]) -> Result<(), DisplayError> {
        if !self.master_held {
            return Err(DisplayError::MasterDropped);
        }
        let w = self.width as usize;
        let h = self.height as usize;
        let back = 1 - self.front;
        let buf = &self.bufs[back];
        let stride_px = buf.pitch / 4;
        // SAFETY: `buf.map` is mapped for at least `pitch * h` bytes and `pitch % 4 == 0`.
        let dst = unsafe { std::slice::from_raw_parts_mut(buf.map, stride_px * h) };
        for y in 0..h {
            let src_row = &bytes[y * w * 4..(y + 1) * w * 4];
            let dst_row = &mut dst[y * stride_px..y * stride_px + w];
            for (px, rgba) in dst_row.iter_mut().zip(src_row.chunks_exact(4)) {
                *px = (u32::from(rgba[0]) << 16) | (u32::from(rgba[1]) << 8) | u32::from(rgba[2]);
            }
        }
        self.set_crtc_and_flip(back)
    }

    fn set_crtc_and_flip(&mut self, back: usize) -> Result<(), DisplayError> {
        drm_mode_setcrtc(
            self.file.as_raw_fd(),
            self.crtc_id,
            self.bufs[back].fb_id,
            0,
            0,
            self.conn_id,
            self.mode,
        )
        .map_err(|e| {
            DisplayError::Drm(format!(
                "DRM_IOCTL_MODE_SETCRTC(crtc={}, fb={}) failed: {e}",
                self.crtc_id, self.bufs[back].fb_id
            ))
        })?;
        self.front = back;
        Ok(())
    }

    pub(super) fn drop_master(&mut self) -> Result<(), DisplayError> {
        if !self.master_held {
            return Ok(());
        }
        drm_ioctl_noarg(self.file.as_raw_fd(), DRM_IOCTL_DROP_MASTER)
            .map_err(|e| DisplayError::Drm(format!("DRM_IOCTL_DROP_MASTER failed: {e}")))?;
        self.master_held = false;
        Ok(())
    }

    pub(super) fn reclaim_master(&mut self) -> Result<(), DisplayError> {
        if self.master_held {
            return Ok(());
        }
        drm_ioctl_noarg(self.file.as_raw_fd(), DRM_IOCTL_SET_MASTER)
            .map_err(|e| DisplayError::Drm(format!("DRM_IOCTL_SET_MASTER failed: {e}")))?;
        self.master_held = true;
        Ok(())
    }
}

impl Drop for DrmDumbDisplay {
    fn drop(&mut self) {
        let fd = self.file.as_raw_fd();
        if self.master_held {
            if let Some(saved) = self.saved_crtc.take() {
                drm_restore_crtc(fd, self.conn_id, saved);
            }
        }
        Self::free_buf(fd, &self.bufs[0]);
        Self::free_buf(fd, &self.bufs[1]);
        if self.master_held {
            let _ = drm_ioctl_noarg(fd, DRM_IOCTL_DROP_MASTER);
        }
    }
}
