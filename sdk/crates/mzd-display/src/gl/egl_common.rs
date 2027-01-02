// SPDX-License-Identifier: GPL-3.0-or-later
//! Shared EGL 1.5 / GLES 2.0 constants, opaque handle types, and dynamic loader shared by
//! `gl::drm_egl` and `gl::sim_linux`.

use super::util::dlsym_req;
use core::ffi::{c_char, c_int, c_uint, c_void};
use std::ptr;

pub(super) const EGL_FALSE: u32 = 0;
pub(super) const EGL_NONE: i32 = 0x3038;
pub(super) const EGL_OPENGL_ES_API: u32 = 0x30A0;
pub(super) const EGL_OPENGL_ES2_BIT: i32 = 0x0004;
pub(super) const EGL_SURFACE_TYPE: i32 = 0x3033;
pub(super) const EGL_RENDERABLE_TYPE: i32 = 0x3040;
pub(super) const EGL_RED_SIZE: i32 = 0x3024;
pub(super) const EGL_GREEN_SIZE: i32 = 0x3023;
pub(super) const EGL_BLUE_SIZE: i32 = 0x3022;
pub(super) const EGL_ALPHA_SIZE: i32 = 0x3021;
pub(super) const EGL_DEPTH_SIZE: i32 = 0x3025;
pub(super) const EGL_STENCIL_SIZE: i32 = 0x3026;
pub(super) const EGL_CONTEXT_CLIENT_VERSION: i32 = 0x3098;

pub(super) const GL_VENDOR: c_uint = 0x1F00;
pub(super) const GL_RENDERER: c_uint = 0x1F01;
pub(super) const GL_VERSION: c_uint = 0x1F02;

pub(super) type EglDisplay = *mut c_void;
pub(super) type EglConfig = *mut c_void;
pub(super) type EglContext = *mut c_void;
pub(super) type EglSurface = *mut c_void;

pub(super) const EGL_NO_DISPLAY: EglDisplay = ptr::null_mut();
pub(super) const EGL_NO_CONTEXT: EglContext = ptr::null_mut();
pub(super) const EGL_NO_SURFACE: EglSurface = ptr::null_mut();

pub(super) type EglGetPlatformDisplayFn = unsafe extern "C" fn(
    platform: u32,
    native_display: *mut c_void,
    attrib_list: *const isize,
) -> EglDisplay;

/// Core EGL 1.5 symbols common to both DRM/GBM and Linux surfaceless backends.
pub(super) struct CoreEglFns {
    pub(super) get_platform_display: EglGetPlatformDisplayFn,
    pub(super) initialize: unsafe extern "C" fn(EglDisplay, *mut i32, *mut i32) -> u32,
    pub(super) terminate: unsafe extern "C" fn(EglDisplay) -> u32,
    pub(super) bind_api: unsafe extern "C" fn(u32) -> u32,
    pub(super) choose_config:
        unsafe extern "C" fn(EglDisplay, *const i32, *mut EglConfig, i32, *mut i32) -> u32,
    pub(super) create_context:
        unsafe extern "C" fn(EglDisplay, EglConfig, EglContext, *const i32) -> EglContext,
    pub(super) destroy_context: unsafe extern "C" fn(EglDisplay, EglContext) -> u32,
    pub(super) destroy_surface: unsafe extern "C" fn(EglDisplay, EglSurface) -> u32,
    pub(super) make_current:
        unsafe extern "C" fn(EglDisplay, EglSurface, EglSurface, EglContext) -> u32,
    pub(super) get_proc_address: unsafe extern "C" fn(*const c_char) -> *const c_void,
    pub(super) get_error: unsafe extern "C" fn() -> i32,
}

/// Core GLES 2.0 handle & symbols common to both Linux GL backends.
pub(super) struct CoreGles2Fns {
    pub(super) handle: *mut c_void,
    pub(super) get_string: unsafe extern "C" fn(c_uint) -> *const u8,
    pub(super) viewport: unsafe extern "C" fn(c_int, c_int, c_int, c_int),
}

pub(super) unsafe fn load_core_egl_fns(egl_h: *mut c_void) -> Result<CoreEglFns, String> {
    Ok(CoreEglFns {
        get_platform_display: dlsym_req(egl_h, "eglGetPlatformDisplay")?,
        initialize: dlsym_req(egl_h, "eglInitialize")?,
        terminate: dlsym_req(egl_h, "eglTerminate")?,
        bind_api: dlsym_req(egl_h, "eglBindAPI")?,
        choose_config: dlsym_req(egl_h, "eglChooseConfig")?,
        create_context: dlsym_req(egl_h, "eglCreateContext")?,
        destroy_context: dlsym_req(egl_h, "eglDestroyContext")?,
        destroy_surface: dlsym_req(egl_h, "eglDestroySurface")?,
        make_current: dlsym_req(egl_h, "eglMakeCurrent")?,
        get_proc_address: dlsym_req(egl_h, "eglGetProcAddress")?,
        get_error: dlsym_req(egl_h, "eglGetError")?,
    })
}

pub(super) unsafe fn load_core_gles2_fns(gles2_h: *mut c_void) -> Result<CoreGles2Fns, String> {
    Ok(CoreGles2Fns {
        handle: gles2_h,
        get_string: dlsym_req(gles2_h, "glGetString")?,
        viewport: dlsym_req(gles2_h, "glViewport")?,
    })
}
