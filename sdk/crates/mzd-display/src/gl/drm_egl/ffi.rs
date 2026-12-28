// SPDX-License-Identifier: GPL-3.0-or-later
//! Runtime-loaded `libdrm`, `libgbm`, `libEGL`, and `libGLESv2` FFI bindings, ioctl helpers,
//! and C callbacks for [`super::DrmEglDisplay`].

use super::super::util::{dlopen_any, dlsym_opt, dlsym_req};
use crate::drm_common::DRM_FORMAT_XRGB8888;
use crate::error::DisplayError;
use core::ffi::{c_char, c_int, c_uint, c_ulong, c_void};
use std::io;
use std::os::unix::io::RawFd;
use std::ptr;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::OnceLock;

// Linux UAPI DRM ioctls (compiler-verified against ARMv7 & x86_64 <drm/drm.h> & <drm/drm_mode.h>).
pub(super) const DRM_IOCTL_GEM_CLOSE: libc::c_ulong = 0x4008_6409;
pub(super) const DRM_IOCTL_SET_CLIENT_CAP: libc::c_ulong = 0x4010_640d;
pub(super) const DRM_IOCTL_SET_MASTER: libc::c_ulong = 0x0000_641e;
pub(super) const DRM_IOCTL_DROP_MASTER: libc::c_ulong = 0x0000_641f;
pub(super) const DRM_IOCTL_PRIME_FD_TO_HANDLE: libc::c_ulong = 0xc00c_642e;
pub(super) const DRM_IOCTL_MODE_GETPROPERTY: libc::c_ulong = 0xc040_64aa;
pub(super) const DRM_IOCTL_MODE_GETPLANERESOURCES: libc::c_ulong = 0xc010_64b5;
pub(super) const DRM_IOCTL_MODE_GETPLANE: libc::c_ulong = 0xc020_64b6;
pub(super) const DRM_IOCTL_MODE_OBJ_GETPROPERTIES: libc::c_ulong = 0xc020_64b9;
pub(super) const DRM_IOCTL_MODE_ATOMIC: libc::c_ulong = 0xc038_64bc;

pub(super) const DRM_MODE_CONNECTED: u32 = 1;
pub(super) const DRM_MODE_CONNECTOR_LVDS: u32 = 7;
pub(super) const DRM_MODE_TYPE_PREFERRED: u32 = 1 << 3;
pub(super) const DRM_MODE_PAGE_FLIP_EVENT: u32 = 0x01;
pub(super) const DRM_MODE_ATOMIC_NONBLOCK: u32 = 0x0200;
pub(super) const DRM_EVENT_CONTEXT_VERSION: c_int = 2;

pub(super) const GBM_FORMAT_XRGB8888: u32 = DRM_FORMAT_XRGB8888;
pub(super) const GBM_BO_USE_SCANOUT: u32 = 1 << 0;
pub(super) const GBM_BO_USE_RENDERING: u32 = 1 << 2;

pub(super) const EGL_FALSE: u32 = 0;
pub(super) const EGL_NONE: i32 = 0x3038;
pub(super) const EGL_PLATFORM_GBM_KHR: u32 = 0x31D7;
pub(super) const EGL_OPENGL_ES_API: u32 = 0x30A0;
pub(super) const EGL_OPENGL_ES2_BIT: i32 = 0x0004;
pub(super) const EGL_WINDOW_BIT: i32 = 0x0004;
pub(super) const EGL_SURFACE_TYPE: i32 = 0x3033;
pub(super) const EGL_RED_SIZE: i32 = 0x3024;
pub(super) const EGL_GREEN_SIZE: i32 = 0x3023;
pub(super) const EGL_BLUE_SIZE: i32 = 0x3022;
pub(super) const EGL_ALPHA_SIZE: i32 = 0x3021;
pub(super) const EGL_DEPTH_SIZE: i32 = 0x3025;
pub(super) const EGL_STENCIL_SIZE: i32 = 0x3026;
pub(super) const EGL_NATIVE_VISUAL_ID: i32 = 0x302E;
pub(super) const EGL_RENDERABLE_TYPE: i32 = 0x3040;
pub(super) const EGL_CONTEXT_CLIENT_VERSION: i32 = 0x3098;

pub(super) const GL_VENDOR: u32 = 0x1F00;
pub(super) const GL_RENDERER: u32 = 0x1F01;
pub(super) const GL_VERSION: u32 = 0x1F02;

pub(super) type GbmDevice = c_void;
pub(super) type GbmSurface = c_void;
pub(super) type GbmBo = c_void;
pub(super) type EglDisplay = *mut c_void;
pub(super) type EglConfig = *mut c_void;
pub(super) type EglContext = *mut c_void;
pub(super) type EglSurface = *mut c_void;

pub(super) const EGL_NO_DISPLAY: EglDisplay = ptr::null_mut();
pub(super) const EGL_NO_CONTEXT: EglContext = ptr::null_mut();
pub(super) const EGL_NO_SURFACE: EglSurface = ptr::null_mut();

#[repr(C)]
pub(super) union GbmBoHandle {
    pub(super) ptr: *mut c_void,
    pub(super) s32: i32,
    pub(super) u32_: u32,
    pub(super) s64: i64,
    pub(super) u64_: u64,
}

#[repr(C)]
pub(super) struct DrmModeRes {
    pub(super) count_fbs: c_int,
    pub(super) fbs: *mut u32,
    pub(super) count_crtcs: c_int,
    pub(super) crtcs: *mut u32,
    pub(super) count_connectors: c_int,
    pub(super) connectors: *mut u32,
    pub(super) count_encoders: c_int,
    pub(super) encoders: *mut u32,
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
    pub(super) name: [c_char; 32],
}

#[repr(C)]
pub(super) struct DrmModeCrtc {
    pub(super) crtc_id: u32,
    pub(super) buffer_id: u32,
    pub(super) x: u32,
    pub(super) y: u32,
    pub(super) width: u32,
    pub(super) height: u32,
    pub(super) mode_valid: c_int,
    pub(super) mode: DrmModeModeInfo,
    pub(super) gamma_size: c_int,
}

#[repr(C)]
pub(super) struct DrmModeEncoder {
    pub(super) encoder_id: u32,
    pub(super) encoder_type: u32,
    pub(super) crtc_id: u32,
    pub(super) possible_crtcs: u32,
    pub(super) possible_clones: u32,
}

#[repr(C)]
pub(super) struct DrmModeConnector {
    pub(super) connector_id: u32,
    pub(super) encoder_id: u32,
    pub(super) connector_type: u32,
    pub(super) connector_type_id: u32,
    pub(super) connection: u32,
    pub(super) mm_width: u32,
    pub(super) mm_height: u32,
    pub(super) subpixel: u32,
    pub(super) count_modes: c_int,
    pub(super) modes: *mut DrmModeModeInfo,
    pub(super) count_props: c_int,
    pub(super) props: *mut u32,
    pub(super) prop_values: *mut u64,
    pub(super) count_encoders: c_int,
    pub(super) encoders: *mut u32,
}

#[repr(C)]
pub(super) struct DrmEventContext {
    pub(super) version: c_int,
    pub(super) vblank_handler: Option<
        unsafe extern "C" fn(
            fd: c_int,
            sequence: c_uint,
            tv_sec: c_uint,
            tv_usec: c_uint,
            user_data: *mut c_void,
        ),
    >,
    pub(super) page_flip_handler: Option<
        unsafe extern "C" fn(
            fd: c_int,
            sequence: c_uint,
            tv_sec: c_uint,
            tv_usec: c_uint,
            user_data: *mut c_void,
        ),
    >,
}

pub(super) type GbmBoDestroyFn = unsafe extern "C" fn(bo: *mut GbmBo, data: *mut c_void);

pub(super) type EglGetPlatformDisplayFn = unsafe extern "C" fn(
    platform: u32,
    native_display: *mut c_void,
    attrib_list: *const isize,
) -> EglDisplay;

pub(super) type EglGetPlatformDisplayExtFn = unsafe extern "C" fn(
    platform: u32,
    native_display: *mut c_void,
    attrib_list: *const i32,
) -> EglDisplay;

pub(super) type EglCreatePlatformWindowSurfaceFn = unsafe extern "C" fn(
    dpy: EglDisplay,
    config: EglConfig,
    native_window: *mut c_void,
    attrib_list: *const isize,
) -> EglSurface;

pub(super) struct DrmFns {
    pub(super) get_resources: unsafe extern "C" fn(fd: c_int) -> *mut DrmModeRes,
    pub(super) free_resources: unsafe extern "C" fn(ptr: *mut DrmModeRes),
    pub(super) get_connector:
        unsafe extern "C" fn(fd: c_int, connector_id: u32) -> *mut DrmModeConnector,
    pub(super) free_connector: unsafe extern "C" fn(ptr: *mut DrmModeConnector),
    pub(super) get_encoder: unsafe extern "C" fn(fd: c_int, encoder_id: u32) -> *mut DrmModeEncoder,
    pub(super) free_encoder: unsafe extern "C" fn(ptr: *mut DrmModeEncoder),
    pub(super) get_crtc: unsafe extern "C" fn(fd: c_int, crtc_id: u32) -> *mut DrmModeCrtc,
    pub(super) free_crtc: unsafe extern "C" fn(ptr: *mut DrmModeCrtc),
    pub(super) set_crtc: unsafe extern "C" fn(
        fd: c_int,
        crtc_id: u32,
        buffer_id: u32,
        x: u32,
        y: u32,
        connectors: *mut u32,
        count: c_int,
        mode: *mut DrmModeModeInfo,
    ) -> c_int,
    pub(super) add_fb: unsafe extern "C" fn(
        fd: c_int,
        width: u32,
        height: u32,
        depth: u8,
        bpp: u8,
        pitch: u32,
        bo_handle: u32,
        buf_id: *mut u32,
    ) -> c_int,
    pub(super) add_fb2: unsafe extern "C" fn(
        fd: c_int,
        width: u32,
        height: u32,
        pixel_format: u32,
        bo_handles: *const u32,
        pitches: *const u32,
        offsets: *const u32,
        buf_id: *mut u32,
        flags: u32,
    ) -> c_int,
    pub(super) rm_fb: unsafe extern "C" fn(fd: c_int, buffer_id: u32) -> c_int,
    pub(super) page_flip: unsafe extern "C" fn(
        fd: c_int,
        crtc_id: u32,
        fb_id: u32,
        flags: u32,
        user_data: *mut c_void,
    ) -> c_int,
    pub(super) handle_event: unsafe extern "C" fn(fd: c_int, evctx: *mut DrmEventContext) -> c_int,
}

pub(super) struct GbmFns {
    pub(super) create_device: unsafe extern "C" fn(fd: c_int) -> *mut GbmDevice,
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

pub(super) struct EglFns {
    pub(super) get_display: unsafe extern "C" fn(display_id: *mut c_void) -> EglDisplay,
    pub(super) get_platform_display: Option<EglGetPlatformDisplayFn>,
    pub(super) create_platform_window_surface: Option<EglCreatePlatformWindowSurfaceFn>,
    pub(super) initialize:
        unsafe extern "C" fn(dpy: EglDisplay, major: *mut i32, minor: *mut i32) -> u32,
    pub(super) terminate: unsafe extern "C" fn(dpy: EglDisplay) -> u32,
    pub(super) bind_api: unsafe extern "C" fn(api: u32) -> u32,
    pub(super) choose_config: unsafe extern "C" fn(
        dpy: EglDisplay,
        attrib_list: *const i32,
        configs: *mut EglConfig,
        config_size: i32,
        num_config: *mut i32,
    ) -> u32,
    pub(super) get_config_attrib: unsafe extern "C" fn(
        dpy: EglDisplay,
        config: EglConfig,
        attribute: i32,
        value: *mut i32,
    ) -> u32,
    pub(super) create_context: unsafe extern "C" fn(
        dpy: EglDisplay,
        config: EglConfig,
        share_context: EglContext,
        attrib_list: *const i32,
    ) -> EglContext,
    pub(super) destroy_context: unsafe extern "C" fn(dpy: EglDisplay, ctx: EglContext) -> u32,
    pub(super) create_window_surface: unsafe extern "C" fn(
        dpy: EglDisplay,
        config: EglConfig,
        win: c_ulong,
        attrib_list: *const i32,
    ) -> EglSurface,
    pub(super) destroy_surface: unsafe extern "C" fn(dpy: EglDisplay, surface: EglSurface) -> u32,
    pub(super) make_current: unsafe extern "C" fn(
        dpy: EglDisplay,
        draw: EglSurface,
        read: EglSurface,
        ctx: EglContext,
    ) -> u32,
    pub(super) swap_buffers: unsafe extern "C" fn(dpy: EglDisplay, surface: EglSurface) -> u32,
    pub(super) get_proc_address: unsafe extern "C" fn(procname: *const c_char) -> *const c_void,
    pub(super) get_error: unsafe extern "C" fn() -> i32,
}

pub(super) struct Gles2Fns {
    pub(super) handle: *mut c_void,
    pub(super) get_string: unsafe extern "C" fn(name: u32) -> *const u8,
    pub(super) viewport: unsafe extern "C" fn(x: c_int, y: c_int, w: c_int, h: c_int),
}

pub(super) struct PlatformLibs {
    pub(super) drm: DrmFns,
    pub(super) gbm: GbmFns,
    pub(super) egl: EglFns,
    pub(super) gles2: Gles2Fns,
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
        let drm_h = dlopen_any(&["libdrm.so.2", "libdrm.so"], flags)?;
        let gbm_h = dlopen_any(&["libgbm.so.1", "libgbm.so"], flags)?;
        let egl_h = dlopen_any(&["libEGL.so.1", "libEGL.so"], flags)?;
        let gles2_h = dlopen_any(&["libGLESv2.so.2", "libGLESv2.so"], flags)?;

        let drm = DrmFns {
            get_resources: dlsym_req(drm_h, "drmModeGetResources")?,
            free_resources: dlsym_req(drm_h, "drmModeFreeResources")?,
            get_connector: dlsym_req(drm_h, "drmModeGetConnector")?,
            free_connector: dlsym_req(drm_h, "drmModeFreeConnector")?,
            get_encoder: dlsym_req(drm_h, "drmModeGetEncoder")?,
            free_encoder: dlsym_req(drm_h, "drmModeFreeEncoder")?,
            get_crtc: dlsym_req(drm_h, "drmModeGetCrtc")?,
            free_crtc: dlsym_req(drm_h, "drmModeFreeCrtc")?,
            set_crtc: dlsym_req(drm_h, "drmModeSetCrtc")?,
            add_fb: dlsym_req(drm_h, "drmModeAddFB")?,
            add_fb2: dlsym_req(drm_h, "drmModeAddFB2")?,
            rm_fb: dlsym_req(drm_h, "drmModeRmFB")?,
            page_flip: dlsym_req(drm_h, "drmModePageFlip")?,
            handle_event: dlsym_req(drm_h, "drmHandleEvent")?,
        };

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

        let egl = EglFns {
            get_display: dlsym_req(egl_h, "eglGetDisplay")?,
            get_platform_display: dlsym_opt(egl_h, "eglGetPlatformDisplay"),
            create_platform_window_surface: dlsym_opt(egl_h, "eglCreatePlatformWindowSurface"),
            initialize: dlsym_req(egl_h, "eglInitialize")?,
            terminate: dlsym_req(egl_h, "eglTerminate")?,
            bind_api: dlsym_req(egl_h, "eglBindAPI")?,
            choose_config: dlsym_req(egl_h, "eglChooseConfig")?,
            get_config_attrib: dlsym_req(egl_h, "eglGetConfigAttrib")?,
            create_context: dlsym_req(egl_h, "eglCreateContext")?,
            destroy_context: dlsym_req(egl_h, "eglDestroyContext")?,
            create_window_surface: dlsym_req(egl_h, "eglCreateWindowSurface")?,
            destroy_surface: dlsym_req(egl_h, "eglDestroySurface")?,
            make_current: dlsym_req(egl_h, "eglMakeCurrent")?,
            swap_buffers: dlsym_req(egl_h, "eglSwapBuffers")?,
            get_proc_address: dlsym_req(egl_h, "eglGetProcAddress")?,
            get_error: dlsym_req(egl_h, "eglGetError")?,
        };

        let gles2 = Gles2Fns {
            handle: gles2_h,
            get_string: dlsym_req(gles2_h, "glGetString")?,
            viewport: dlsym_req(gles2_h, "glViewport")?,
        };

        Ok(PlatformLibs {
            drm,
            gbm,
            egl,
            gles2,
        })
    });

    res.as_ref()
        .map_err(|e| DisplayError::LibraryLoad(e.clone()))
}

pub(super) struct DrmFbData {
    pub(super) drm_fd: RawFd,
    pub(super) fb_id: u32,
    pub(super) rm_fb: unsafe extern "C" fn(fd: c_int, buffer_id: u32) -> c_int,
}

pub(super) unsafe extern "C" fn drm_fb_destroy_callback(_bo: *mut GbmBo, data: *mut c_void) {
    if data.is_null() {
        return;
    }
    let fb = Box::from_raw(data as *mut DrmFbData);
    if fb.fb_id != 0 {
        let _ = (fb.rm_fb)(fb.drm_fd, fb.fb_id);
    }
}

/// Heap-pinned VSync flip completion state passed as `user_data` to `drmModePageFlip`.
/// Stable heap address guarantees a delayed kernel flip event NEVER causes stack UAF.
#[derive(Default)]
pub(super) struct PageFlipState {
    pub(super) waiting: AtomicBool,
    pub(super) vsync_us: AtomicU64,
}

pub(super) unsafe extern "C" fn page_flip_handler(
    _fd: c_int,
    _sequence: c_uint,
    tv_sec: c_uint,
    tv_usec: c_uint,
    user_data: *mut c_void,
) {
    if !user_data.is_null() {
        let st = &*(user_data as *const PageFlipState);
        let ts = (tv_sec as u64)
            .saturating_mul(1_000_000)
            .saturating_add(tv_usec as u64);
        st.vsync_us.store(ts, Ordering::Release);
        st.waiting.store(false, Ordering::Release);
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

pub(super) fn drm_ioctl<T>(fd: RawFd, req: libc::c_ulong, arg: &mut T) -> io::Result<()> {
    loop {
        // SAFETY: `arg` points to a valid `#[repr(C)]` DRM ioctl payload matching `req`.
        if unsafe { libc::ioctl(fd, req as _, arg as *mut T) } == 0 {
            return Ok(());
        }
        let err = io::Error::last_os_error();
        if err.raw_os_error() == Some(libc::EINTR) {
            continue;
        }
        return Err(err);
    }
}
