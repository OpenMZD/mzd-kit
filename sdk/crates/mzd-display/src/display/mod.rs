// SPDX-License-Identifier: GPL-3.0-or-later
//! Pure 2D / CPU framebuffer [`Display`] surface (zero EGL, zero Mesa, zero libdrm, zero X11).
//!
//! Auto-detects the runtime environment in [`Display::open`]:
//! - Inside `mzd-vm` (`$MZD_SIM_DISPLAY_SHM` set): writes directly into `mzd_protocol::DisplayShmGuest`.
//! - On Mazda Linux (`$MZD_DRM_DEVICE` or `/dev/dri/card0..=card7` KMS scan preferring LVDS):
//!   allocates double-buffered `XRGB8888` dumb buffers using pure `libc` DRM ioctls (`mmap64`-safe
//!   on 32-bit ARMv7) and presents via `DRM_IOCTL_MODE_SETCRTC` with clean `drop_master()` /
//!   `reclaim_master()` for `EvtYieldDrmMaster`.

#[cfg(target_os = "linux")]
mod linux_drm;
#[cfg(target_os = "linux")]
mod linux_uapi;

use crate::drm_common::{env_sim_display_shm, DisplayBackendKind, DEFAULT_HEIGHT, DEFAULT_WIDTH};
use crate::error::DisplayError;
use mzd_protocol::DisplayShmGuest;
use std::os::unix::io::RawFd;
use std::path::{Path, PathBuf};

enum InnerDisplay {
    SimShm(SimShmDisplay),
    #[cfg(target_os = "linux")]
    DrmKms(Box<linux_drm::DrmDumbDisplay>),
}

/// Pure 2D CPU framebuffer display surface (`800×480` on Mazda Connect Gen-1).
///
/// Zero EGL, Mesa, libdrm, or X11 dependencies — ideal for minimal 2D Guests, diagnostic tools,
/// and recovery UIs that render into a CPU pixel buffer.
pub struct Display {
    inner: InnerDisplay,
}

impl Display {
    /// Auto-detect and open the active display surface.
    ///
    /// - When `$MZD_SIM_DISPLAY_SHM` is set and non-empty (inside `mzd-vm`), opens the
    ///   ping-pong `display.shm` framebuffer.
    /// - Otherwise on Linux, opens `$MZD_DRM_DEVICE` (falling back to scanning
    ///   `/dev/dri/card0..=card7` for a connected KMS node, preferring LVDS).
    pub fn open() -> Result<Self, DisplayError> {
        if let Some(shm_path) = env_sim_display_shm() {
            return Self::open_sim_shm(&shm_path);
        }
        #[cfg(target_os = "linux")]
        {
            Ok(Self {
                inner: InnerDisplay::DrmKms(Box::new(linux_drm::DrmDumbDisplay::open_auto()?)),
            })
        }
        #[cfg(not(target_os = "linux"))]
        {
            Err(DisplayError::NoBackend(
                "set $MZD_SIM_DISPLAY_SHM (run inside mzd-vm) on non-Linux hosts".to_string(),
            ))
        }
    }

    /// Explicitly open a `mzd-vm` `$MZD_SIM_DISPLAY_SHM` framebuffer at `path`.
    pub fn open_sim_shm(path: &Path) -> Result<Self, DisplayError> {
        let guest = DisplayShmGuest::open(path)?;
        Ok(Self {
            inner: InnerDisplay::SimShm(SimShmDisplay {
                guest,
                path: path.to_path_buf(),
                master_held: true,
            }),
        })
    }

    /// Explicitly open a Linux DRM/KMS device node (e.g. `/dev/dri/card1`) using pure `libc`
    /// dumb-buffer ioctls.
    #[cfg(target_os = "linux")]
    pub fn open_drm_path(path: &Path) -> Result<Self, DisplayError> {
        Ok(Self {
            inner: InnerDisplay::DrmKms(Box::new(linux_drm::DrmDumbDisplay::open_path(path)?)),
        })
    }

    /// Active display width in pixels (`800` on Mazda Connect Gen-1 & `mzd-vm`).
    #[inline]
    pub fn width(&self) -> u32 {
        match &self.inner {
            InnerDisplay::SimShm(_) => DEFAULT_WIDTH,
            #[cfg(target_os = "linux")]
            InnerDisplay::DrmKms(d) => d.width(),
        }
    }

    /// Active display height in pixels (`480` on Mazda Connect Gen-1 & `mzd-vm`).
    #[inline]
    pub fn height(&self) -> u32 {
        match &self.inner {
            InnerDisplay::SimShm(_) => DEFAULT_HEIGHT,
            #[cfg(target_os = "linux")]
            InnerDisplay::DrmKms(d) => d.height(),
        }
    }

    /// Active transport backend ([`DisplayBackendKind::SimShm`] or [`DisplayBackendKind::DrmKms`]).
    #[inline]
    pub fn backend(&self) -> DisplayBackendKind {
        match &self.inner {
            InnerDisplay::SimShm(_) => DisplayBackendKind::SimShm,
            #[cfg(target_os = "linux")]
            InnerDisplay::DrmKms(_) => DisplayBackendKind::DrmKms,
        }
    }

    /// Underlying device or shared-memory file path.
    #[inline]
    pub fn device_path(&self) -> &Path {
        match &self.inner {
            InnerDisplay::SimShm(s) => &s.path,
            #[cfg(target_os = "linux")]
            InnerDisplay::DrmKms(d) => d.path(),
        }
    }

    /// Raw Linux DRM file descriptor, or `None` when running on `$MZD_SIM_DISPLAY_SHM`.
    #[inline]
    pub fn drm_fd(&self) -> Option<RawFd> {
        match &self.inner {
            InnerDisplay::SimShm(_) => None,
            #[cfg(target_os = "linux")]
            InnerDisplay::DrmKms(d) => Some(d.drm_fd()),
        }
    }

    /// Returns `true` while this display holds DRM master (i.e. not yielded via `drop_master()`).
    #[inline]
    pub fn is_master(&self) -> bool {
        match &self.inner {
            InnerDisplay::SimShm(s) => s.master_held,
            #[cfg(target_os = "linux")]
            InnerDisplay::DrmKms(d) => d.is_master(),
        }
    }

    /// Present a `width() * height()` slice of `XRGB8888` (`0x00RRGGBB`) pixels (accepts
    /// `&[u32; 800 * 480]` directly via array-to-slice coercion as well as `&[u32]`).
    ///
    /// Zero heap allocations in the hot loop.
    pub fn present_xrgb8888(&mut self, pixels: &[u32]) -> Result<(), DisplayError> {
        let expected = (self.width() as usize).saturating_mul(self.height() as usize);
        if pixels.len() != expected {
            return Err(DisplayError::InvalidInput(format!(
                "expected {expected} XRGB8888 pixels ({}x{}), got {}",
                self.width(),
                self.height(),
                pixels.len()
            )));
        }
        match &mut self.inner {
            InnerDisplay::SimShm(s) => s.present_xrgb8888(pixels),
            #[cfg(target_os = "linux")]
            InnerDisplay::DrmKms(d) => d.present_xrgb8888(pixels),
        }
    }

    /// Present a `width() * height() * 4` byte slice of packed `RGBA8888` (`[R, G, B, A]`) pixels.
    ///
    /// Zero heap allocations in the hot loop.
    pub fn present_rgba8888(&mut self, bytes: &[u8]) -> Result<(), DisplayError> {
        let expected = (self.width() as usize)
            .saturating_mul(self.height() as usize)
            .saturating_mul(4);
        if bytes.len() != expected {
            return Err(DisplayError::InvalidInput(format!(
                "expected {expected} RGBA8888 bytes ({}x{}x4), got {}",
                self.width(),
                self.height(),
                bytes.len()
            )));
        }
        match &mut self.inner {
            InnerDisplay::SimShm(s) => s.present_rgba8888(bytes),
            #[cfg(target_os = "linux")]
            InnerDisplay::DrmKms(d) => d.present_rgba8888(bytes),
        }
    }

    /// Relinquish DRM master cleanly (e.g. upon `EvtYieldDrmMaster` before replying
    /// `CmdDrmYielded` within `150 ms` for FMVSS 111 Reverse failover).
    ///
    /// Idempotent if already dropped. Subsequent `present_*` calls fail with
    /// [`DisplayError::MasterDropped`] until [`Self::reclaim_master`] succeeds.
    pub fn drop_master(&mut self) -> Result<(), DisplayError> {
        match &mut self.inner {
            InnerDisplay::SimShm(s) => {
                s.master_held = false;
                Ok(())
            }
            #[cfg(target_os = "linux")]
            InnerDisplay::DrmKms(d) => d.drop_master(),
        }
    }

    /// Reclaim DRM master after `mzdd` finishes Reverse failover and `CmdClaimDrmMaster`
    /// succeeds. Idempotent if already master; the next `present_*` restores CRTC scanout.
    pub fn reclaim_master(&mut self) -> Result<(), DisplayError> {
        match &mut self.inner {
            InnerDisplay::SimShm(s) => {
                s.master_held = true;
                Ok(())
            }
            #[cfg(target_os = "linux")]
            InnerDisplay::DrmKms(d) => d.reclaim_master(),
        }
    }
}

impl crate::DrmMasterControl for Display {
    #[inline]
    fn is_master(&self) -> bool {
        Display::is_master(self)
    }

    #[inline]
    fn drop_master(&mut self) -> Result<(), DisplayError> {
        Display::drop_master(self)
    }

    #[inline]
    fn reclaim_master(&mut self) -> Result<(), DisplayError> {
        Display::reclaim_master(self)
    }
}

struct SimShmDisplay {
    guest: DisplayShmGuest,
    path: PathBuf,
    master_held: bool,
}

impl SimShmDisplay {
    fn present_xrgb8888(&mut self, pixels: &[u32]) -> Result<(), DisplayError> {
        if !self.master_held {
            return Err(DisplayError::MasterDropped);
        }
        self.guest.present_xrgb8888(pixels)?;
        Ok(())
    }

    fn present_rgba8888(&mut self, bytes: &[u8]) -> Result<(), DisplayError> {
        if !self.master_held {
            return Err(DisplayError::MasterDropped);
        }
        self.guest.present_rgba8888(bytes)?;
        Ok(())
    }
}
