// SPDX-License-Identifier: GPL-3.0-or-later
//! Runtime-loaded `libgbm`, `libEGL`, and `libGLESv2` FFI bindings and GBM BO destruction
//! callback for [`super::DrmEglDisplay`]. All DRM/KMS operations use pure kernel UAPI ioctls
//! in [`crate::linux_drm_uapi`] with zero `libdrm.so.2` dependency.

use super::super::egl_common::{
    load_core_egl_fns, load_core_gles2_fns, CoreEglFns, CoreGles2Fns, EglConfig, EglDisplay,
    EglSurface,
};
use super::super::util::{dlopen_any, dlsym_req};
use crate::drm_common::DRM_FORMAT_XRGB8888;
use crate::error::DisplayError;
use crate::linux_drm_uapi::drm_mode_rmfb;
use core::ffi::c_void;
use std::os::unix::io::RawFd;
use std::sync::OnceLock;

// Linux UAPI atomic/PRIME/GEM DRM ioctls (verified against ARMv7 & x86_64 <drm/drm.h>).
pub(super) const DRM_IOCTL_GEM_CLOSE: libc::c_ulong = 0x4008_6409;
pub(super) const DRM_IOCTL_SET_CLIENT_CAP: libc::c_ulong = 0x4010_640d;
pub(super) const DRM_IOCTL_PRIME_FD_TO_HANDLE: libc::c_ulong = 0xc00c_642e;
pub(super) const DRM_IOCTL_MODE_GETPROPERTY: libc::c_ulong = 0xc040_64aa;
pub(super) const DRM_IOCTL_MODE_GETPLANERESOURCES: libc::c_ulong = 0xc010_64b5;
pub(super) const DRM_IOCTL_MODE_GETPLANE: libc::c_ulong = 0xc020_64b6;
pub(super) const DRM_IOCTL_MODE_OBJ_GETPROPERTIES: libc::c_ulong = 0xc020_64b9;
pub(super) const DRM_IOCTL_MODE_ATOMIC: libc::c_ulong = 0xc038_64bc;

pub(super) const DRM_MODE_ATOMIC_NONBLOCK: u32 = 0x0200;

pub(super) const GBM_FORMAT_XRGB8888: u32 = DRM_FORMAT_XRGB8888;
pub(super) const GBM_BO_USE_SCANOUT: u32 = 1 << 0;
pub(super) const GBM_BO_USE_RENDERING: u32 = 1 << 2;

pub(super) const EGL_PLATFORM_GBM_KHR: u32 = 0x31D7;
pub(super) const EGL_WINDOW_BIT: i32 = 0x0004;
pub(super) const EGL_NATIVE_VISUAL_ID: i32 = 0x302E;

pub(super) type GbmDevice = c_void;
pub(super) type GbmSurface = c_void;
pub(super) type GbmBo = c_void;

#[repr(C)]
pub(super) union GbmBoHandle {
    pub(super) ptr: *mut c_void,
    pub(super) s32: i32,
    pub(super) u32_: u32,
    pub(super) s64: i64,
    pub(super) u64_: u64,
}

pub(super) type GbmBoDestroyFn = unsafe extern "C" fn(bo: *mut GbmBo, data: *mut c_void);

pub(super) struct GbmFns {
    pub(super) create_device: unsafe extern "C" fn(fd: core::ffi::c_int) -> *mut GbmDevice,
    pub(super) device_destroy: unsafe extern "C" fn(gbm: *mut GbmDevice),
    pub(super) surface_create: unsafe extern "C" fn(
        gbm: *mut GbmDevice,
        width: u32,
        height: u32,
        format: u32,
        flags: u32,
    ) -> *mut GbmSurface,
    pub(super) surface_destroy: unsafe extern "C" fn(surface: *mut GbmSurface),
    pub(super) surface_lock_front_buffer:
        unsafe extern "C" fn(surface: *mut GbmSurface) -> *mut GbmBo,
    pub(super) surface_release_buffer:
        unsafe extern "C" fn(surface: *mut GbmSurface, bo: *mut GbmBo),
    pub(super) bo_get_width: unsafe extern "C" fn(bo: *mut GbmBo) -> u32,
    pub(super) bo_get_height: unsafe extern "C" fn(bo: *mut GbmBo) -> u32,
    pub(super) bo_get_stride: unsafe extern "C" fn(bo: *mut GbmBo) -> u32,
    pub(super) bo_get_handle: unsafe extern "C" fn(bo: *mut GbmBo) -> GbmBoHandle,
    pub(super) bo_set_user_data:
        unsafe extern "C" fn(bo: *mut GbmBo, data: *mut c_void, destroy_cb: Option<GbmBoDestroyFn>),
    pub(super) bo_get_user_data: unsafe extern "C" fn(bo: *mut GbmBo) -> *mut c_void,
}

pub(super) struct EglGbmFns {
    pub(super) core: CoreEglFns,
    pub(super) create_platform_window_surface: unsafe extern "C" fn(
        dpy: EglDisplay,
        config: EglConfig,
        native_window: *mut c_void,
        attrib_list: *const isize,
    ) -> EglSurface,
    pub(super) get_config_attrib: unsafe extern "C" fn(
        dpy: EglDisplay,
        config: EglConfig,
        attribute: i32,
        value: *mut i32,
    ) -> u32,
    pub(super) swap_buffers: unsafe extern "C" fn(dpy: EglDisplay, surface: EglSurface) -> u32,
}

pub(super) struct PlatformLibs {
    pub(super) gbm: GbmFns,
    pub(super) egl: EglGbmFns,
    pub(super) gles2: CoreGles2Fns,
}

// SAFETY: Resolved dynamic symbols and `dlopen` handles are immutable process-wide entries
// kept alive for the lifetime of the process via `OnceLock`.
unsafe impl Send for PlatformLibs {}
unsafe impl Sync for PlatformLibs {}

static PLATFORM_LIBS: OnceLock<Result<PlatformLibs, String>> = OnceLock::new();

pub(super) fn load_platform_libs() -> Result<&'static PlatformLibs, DisplayError> {
    let res = PLATFORM_LIBS.get_or_init(|| unsafe {
        // Use RTLD_LAZY to avoid eagerly paging in unused Mesa/etnaviv PLT relocations from
        // cold eMMC during boot; required symbols are validated eagerly via `dlsym_req()`.
        let flags = libc::RTLD_LAZY | libc::RTLD_LOCAL;
        let gbm_h = dlopen_any(&["libgbm.so.1", "libgbm.so"], flags)?;
        let egl_h = dlopen_any(&["libEGL.so.1", "libEGL.so"], flags)?;
        let gles2_h = dlopen_any(&["libGLESv2.so.2", "libGLESv2.so"], flags)?;

        let gbm = GbmFns {
            create_device: dlsym_req(gbm_h, "gbm_create_device")?,
            device_destroy: dlsym_req(gbm_h, "gbm_device_destroy")?,
            surface_create: dlsym_req(gbm_h, "gbm_surface_create")?,
            surface_destroy: dlsym_req(gbm_h, "gbm_surface_destroy")?,
            surface_lock_front_buffer: dlsym_req(gbm_h, "gbm_surface_lock_front_buffer")?,
            surface_release_buffer: dlsym_req(gbm_h, "gbm_surface_release_buffer")?,
            bo_get_width: dlsym_req(gbm_h, "gbm_bo_get_width")?,
            bo_get_height: dlsym_req(gbm_h, "gbm_bo_get_height")?,
            bo_get_stride: dlsym_req(gbm_h, "gbm_bo_get_stride")?,
            bo_get_handle: dlsym_req(gbm_h, "gbm_bo_get_handle")?,
            bo_set_user_data: dlsym_req(gbm_h, "gbm_bo_set_user_data")?,
            bo_get_user_data: dlsym_req(gbm_h, "gbm_bo_get_user_data")?,
        };

        let egl = EglGbmFns {
            core: load_core_egl_fns(egl_h)?,
            create_platform_window_surface: dlsym_req(egl_h, "eglCreatePlatformWindowSurface")?,
            get_config_attrib: dlsym_req(egl_h, "eglGetConfigAttrib")?,
            swap_buffers: dlsym_req(egl_h, "eglSwapBuffers")?,
        };

        Ok(PlatformLibs {
            gbm,
            egl,
            gles2: load_core_gles2_fns(gles2_h)?,
        })
    });

    res.as_ref()
        .map_err(|e| DisplayError::LibraryLoad(e.clone()))
}

pub(super) struct DrmFbData {
    pub(super) drm_fd: RawFd,
    pub(super) fb_id: u32,
}

pub(super) unsafe extern "C" fn drm_fb_destroy_callback(_bo: *mut GbmBo, data: *mut c_void) {
    if data.is_null() {
        return;
    }
    let fb = Box::from_raw(data as *mut DrmFbData);
    let _ = drm_mode_rmfb(fb.drm_fd, fb.fb_id);
}
