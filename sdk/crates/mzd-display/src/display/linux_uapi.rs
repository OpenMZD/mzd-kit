// SPDX-License-Identifier: GPL-3.0-or-later
//! Linux DRM dumb-buffer UAPI ioctl constants, `#[repr(C)]` structs, and safe ioctl/mmap wrappers.

use std::io;
use std::mem::size_of;
use std::os::unix::io::RawFd;
use std::ptr;

// Exact Linux UAPI DRM ioctl numbers (verified against armhf & aarch64 <drm/drm.h>).
pub(super) const DRM_IOCTL_SET_MASTER: libc::c_ulong = 0x0000_641e;
pub(super) const DRM_IOCTL_DROP_MASTER: libc::c_ulong = 0x0000_641f;
pub(super) const DRM_IOCTL_MODE_GETRESOURCES: libc::c_ulong = 0xc040_64a0;
pub(super) const DRM_IOCTL_MODE_GETCRTC: libc::c_ulong = 0xc068_64a1;
pub(super) const DRM_IOCTL_MODE_SETCRTC: libc::c_ulong = 0xc068_64a2;
pub(super) const DRM_IOCTL_MODE_GETENCODER: libc::c_ulong = 0xc014_64a6;
pub(super) const DRM_IOCTL_MODE_GETCONNECTOR: libc::c_ulong = 0xc050_64a7;
pub(super) const DRM_IOCTL_MODE_ADDFB: libc::c_ulong = 0xc01c_64ae;
pub(super) const DRM_IOCTL_MODE_RMFB: libc::c_ulong = 0xc004_64af;
pub(super) const DRM_IOCTL_MODE_CREATE_DUMB: libc::c_ulong = 0xc020_64b2;
pub(super) const DRM_IOCTL_MODE_MAP_DUMB: libc::c_ulong = 0xc010_64b3;
pub(super) const DRM_IOCTL_MODE_DESTROY_DUMB: libc::c_ulong = 0xc004_64b4;
pub(super) const DRM_IOCTL_MODE_ADDFB2: libc::c_ulong = 0xc068_64b8;

pub(super) const DRM_MODE_CONNECTED: u32 = 1;
pub(super) const DRM_MODE_CONNECTOR_LVDS: u32 = 7;
pub(super) const DRM_MODE_TYPE_PREFERRED: u32 = 1 << 3;

#[repr(C)]
#[derive(Default)]
pub(super) struct DrmModeCardRes {
    pub(super) fb_id_ptr: u64,
    pub(super) crtc_id_ptr: u64,
    pub(super) connector_id_ptr: u64,
    pub(super) encoder_id_ptr: u64,
    pub(super) count_fbs: u32,
    pub(super) count_crtcs: u32,
    pub(super) count_connectors: u32,
    pub(super) count_encoders: u32,
    pub(super) min_width: u32,
    pub(super) max_width: u32,
    pub(super) min_height: u32,
    pub(super) max_height: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub(super) struct DrmModeModeInfo {
    pub(super) clock: u32,
    pub(super) hdisplay: u16,
    pub(super) hsync_start: u16,
    pub(super) hsync_end: u16,
    pub(super) htotal: u16,
    pub(super) hskew: u16,
    pub(super) vdisplay: u16,
    pub(super) vsync_start: u16,
    pub(super) vsync_end: u16,
    pub(super) vtotal: u16,
    pub(super) vscan: u16,
    pub(super) vrefresh: u32,
    pub(super) flags: u32,
    pub(super) type_: u32,
    pub(super) name: [u8; 32],
}

impl Default for DrmModeModeInfo {
    fn default() -> Self {
        // SAFETY: `DrmModeModeInfo` is a plain `#[repr(C)]` POD struct of integer fields.
        unsafe { std::mem::zeroed() }
    }
}

#[repr(C)]
#[derive(Default)]
pub(super) struct DrmModeGetConnector {
    pub(super) encoders_ptr: u64,
    pub(super) modes_ptr: u64,
    pub(super) props_ptr: u64,
    pub(super) prop_values_ptr: u64,
    pub(super) count_modes: u32,
    pub(super) count_props: u32,
    pub(super) count_encoders: u32,
    pub(super) encoder_id: u32,
    pub(super) connector_id: u32,
    pub(super) connector_type: u32,
    pub(super) connector_type_id: u32,
    pub(super) connection: u32,
    pub(super) mm_width: u32,
    pub(super) mm_height: u32,
    pub(super) subpixel: u32,
    pub(super) pad: u32,
}

#[repr(C)]
#[derive(Default)]
pub(super) struct DrmModeGetEncoder {
    pub(super) encoder_id: u32,
    pub(super) encoder_type: u32,
    pub(super) crtc_id: u32,
    pub(super) possible_crtcs: u32,
    pub(super) possible_clones: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub(super) struct DrmModeCrtc {
    pub(super) set_connectors_ptr: u64,
    pub(super) count_connectors: u32,
    pub(super) crtc_id: u32,
    pub(super) fb_id: u32,
    pub(super) x: u32,
    pub(super) y: u32,
    pub(super) gamma_size: u32,
    pub(super) mode_valid: u32,
    pub(super) mode: DrmModeModeInfo,
}

#[repr(C)]
#[derive(Default)]
pub(super) struct DrmModeCreateDumb {
    pub(super) height: u32,
    pub(super) width: u32,
    pub(super) bpp: u32,
    pub(super) flags: u32,
    pub(super) handle: u32,
    pub(super) pitch: u32,
    pub(super) size: u64,
}

#[repr(C)]
#[derive(Default)]
pub(super) struct DrmModeMapDumb {
    pub(super) handle: u32,
    pub(super) pad: u32,
    pub(super) offset: u64,
}

#[repr(C)]
#[derive(Default)]
pub(super) struct DrmModeDestroyDumb {
    pub(super) handle: u32,
}

#[repr(C)]
#[derive(Default)]
pub(super) struct DrmModeFbCmd {
    pub(super) fb_id: u32,
    pub(super) width: u32,
    pub(super) height: u32,
    pub(super) pitch: u32,
    pub(super) bpp: u32,
    pub(super) depth: u32,
    pub(super) handle: u32,
}

#[repr(C)]
#[derive(Default)]
pub(super) struct DrmModeFbCmd2 {
    pub(super) fb_id: u32,
    pub(super) width: u32,
    pub(super) height: u32,
    pub(super) pixel_format: u32,
    pub(super) flags: u32,
    pub(super) handles: [u32; 4],
    pub(super) pitches: [u32; 4],
    pub(super) offsets: [u32; 4],
    pub(super) modifier: [u64; 4],
}

// Compile-time Linux UAPI ABI size proofs (identical across ARMv7 and x86_64/aarch64).
const _: () = {
    assert!(size_of::<DrmModeCardRes>() == 64);
    assert!(size_of::<DrmModeModeInfo>() == 68);
    assert!(size_of::<DrmModeGetConnector>() == 80);
    assert!(size_of::<DrmModeGetEncoder>() == 20);
    assert!(size_of::<DrmModeCrtc>() == 104);
    assert!(size_of::<DrmModeCreateDumb>() == 32);
    assert!(size_of::<DrmModeMapDumb>() == 16);
    assert!(size_of::<DrmModeDestroyDumb>() == 4);
    assert!(size_of::<DrmModeFbCmd>() == 28);
    assert!(size_of::<DrmModeFbCmd2>() == 104);
};

pub(super) fn drm_ioctl<T>(fd: RawFd, req: libc::c_ulong, arg: &mut T) -> io::Result<()> {
    loop {
        // SAFETY: `arg` points to a valid `#[repr(C)]` ioctl payload matching `req`.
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

pub(super) fn drm_ioctl_noarg(fd: RawFd, req: libc::c_ulong) -> io::Result<()> {
    loop {
        // SAFETY: `req` is a zero-argument DRM ioctl (`SET_MASTER`/`DROP_MASTER`).
        if unsafe { libc::ioctl(fd, req as _) } == 0 {
            return Ok(());
        }
        let err = io::Error::last_os_error();
        if err.raw_os_error() == Some(libc::EINTR) {
            continue;
        }
        return Err(err);
    }
}

/// 64-bit-offset-safe `mmap` for DRM GEM dumb-buffer fake offsets (avoids 32-bit `off_t`
/// truncation on `armv7-unknown-linux-gnueabihf`).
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
