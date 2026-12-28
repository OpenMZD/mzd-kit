// SPDX-License-Identifier: GPL-3.0-or-later
//! Linux UAPI DRM/KMS ioctl numbers, `#[repr(C)]` ABI structs, and 64-bit-offset-safe `mmap`.

use std::io;
use std::os::unix::io::RawFd;
use std::ptr;

// Exact Linux UAPI DRM ioctl numbers (verified against mainline Linux 7 headers)
pub(super) const DRM_IOCTL_DROP_MASTER: libc::c_ulong = 0x0000_641f;
pub(super) const DRM_IOCTL_MODE_GETRESOURCES: libc::c_ulong = 0xc040_64a0;
pub(super) const DRM_IOCTL_MODE_SETCRTC: libc::c_ulong = 0xc068_64a2;
pub(super) const DRM_IOCTL_MODE_GETENCODER: libc::c_ulong = 0xc014_64a6;
pub(super) const DRM_IOCTL_MODE_GETCONNECTOR: libc::c_ulong = 0xc050_64a7;
pub(super) const DRM_IOCTL_MODE_RMFB: libc::c_ulong = 0xc004_64af;
pub(super) const DRM_IOCTL_MODE_CREATE_DUMB: libc::c_ulong = 0xc020_64b2;
pub(super) const DRM_IOCTL_MODE_MAP_DUMB: libc::c_ulong = 0xc010_64b3;
pub(super) const DRM_IOCTL_MODE_DESTROY_DUMB: libc::c_ulong = 0xc004_64b4;
pub(super) const DRM_IOCTL_MODE_ADDFB2: libc::c_ulong = 0xc068_64b8;

pub(super) const DRM_MODE_CONNECTED: u32 = 1;
pub(super) const DRM_MODE_CONNECTOR_LVDS: u32 = 7;
pub(super) const DRM_FORMAT_XRGB8888: u32 = 0x3432_5258; // 'XR24'

#[repr(C)]
#[derive(Default)]
pub(super) struct DrmModeCardRes {
    pub fb_id_ptr: u64,
    pub crtc_id_ptr: u64,
    pub connector_id_ptr: u64,
    pub encoder_id_ptr: u64,
    pub count_fbs: u32,
    pub count_crtcs: u32,
    pub count_connectors: u32,
    pub count_encoders: u32,
    pub min_width: u32,
    pub max_width: u32,
    pub min_height: u32,
    pub max_height: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub(super) struct DrmModeModeInfo {
    pub clock: u32,
    pub hdisplay: u16,
    pub hsync_start: u16,
    pub hsync_end: u16,
    pub htotal: u16,
    pub hskew: u16,
    pub vdisplay: u16,
    pub vsync_start: u16,
    pub vsync_end: u16,
    pub vtotal: u16,
    pub vscan: u16,
    pub vrefresh: u32,
    pub flags: u32,
    pub type_: u32,
    pub name: [u8; 32],
}

impl Default for DrmModeModeInfo {
    fn default() -> Self {
        unsafe { std::mem::zeroed() }
    }
}

#[repr(C)]
#[derive(Default)]
pub(super) struct DrmModeGetConnector {
    pub encoders_ptr: u64,
    pub modes_ptr: u64,
    pub props_ptr: u64,
    pub prop_values_ptr: u64,
    pub count_modes: u32,
    pub count_props: u32,
    pub count_encoders: u32,
    pub encoder_id: u32,
    pub connector_id: u32,
    pub connector_type: u32,
    pub connector_type_id: u32,
    pub connection: u32,
    pub mm_width: u32,
    pub mm_height: u32,
    pub subpixel: u32,
    pub pad: u32,
}

#[repr(C)]
#[derive(Default)]
pub(super) struct DrmModeGetEncoder {
    pub encoder_id: u32,
    pub encoder_type: u32,
    pub crtc_id: u32,
    pub possible_crtcs: u32,
    pub possible_clones: u32,
}

#[repr(C)]
#[derive(Default)]
pub(super) struct DrmModeCrtc {
    pub set_connectors_ptr: u64,
    pub count_connectors: u32,
    pub crtc_id: u32,
    pub fb_id: u32,
    pub x: u32,
    pub y: u32,
    pub gamma_size: u32,
    pub mode_valid: u32,
    pub mode: DrmModeModeInfo,
}

#[repr(C)]
#[derive(Default)]
pub(super) struct DrmModeCreateDumb {
    pub height: u32,
    pub width: u32,
    pub bpp: u32,
    pub flags: u32,
    pub handle: u32,
    pub pitch: u32,
    pub size: u64,
}

#[repr(C)]
#[derive(Default)]
pub(super) struct DrmModeMapDumb {
    pub handle: u32,
    pub pad: u32,
    pub offset: u64,
}

#[repr(C)]
#[derive(Default)]
pub(super) struct DrmModeDestroyDumb {
    pub handle: u32,
}

#[repr(C)]
#[derive(Default)]
pub(super) struct DrmModeFbCmd2 {
    pub fb_id: u32,
    pub width: u32,
    pub height: u32,
    pub pixel_format: u32,
    pub flags: u32,
    pub handles: [u32; 4],
    pub pitches: [u32; 4],
    pub offsets: [u32; 4],
    pub modifier: [u64; 4],
}

pub(super) fn drm_ioctl<T>(fd: RawFd, req: libc::c_ulong, arg: &mut T) -> io::Result<()> {
    loop {
        if unsafe { libc::ioctl(fd, req as _, arg as *mut T) } == 0 {
            return Ok(());
        }
        let err = io::Error::last_os_error();
        if matches!(err.raw_os_error(), Some(libc::EINTR | libc::EAGAIN)) {
            continue;
        }
        return Err(err);
    }
}

/// 64-bit-offset-safe `mmap` for DRM GEM dumb-buffer fake offsets (avoids 32-bit `off_t`
/// truncation on `armv7-unknown-linux-gnueabihf`!).
pub(super) unsafe fn mmap_drm_offset(fd: RawFd, size: usize, offset: u64) -> *mut libc::c_void {
    #[cfg(target_env = "gnu")]
    {
        libc::mmap64(
            ptr::null_mut(),
            size,
            libc::PROT_READ | libc::PROT_WRITE,
            libc::MAP_SHARED,
            fd,
            offset as libc::off64_t,
        )
    }
    #[cfg(not(target_env = "gnu"))]
    {
        libc::mmap(
            ptr::null_mut(),
            size,
            libc::PROT_READ | libc::PROT_WRITE,
            libc::MAP_SHARED,
            fd,
            offset as libc::off_t,
        )
    }
}
