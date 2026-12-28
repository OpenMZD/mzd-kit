// SPDX-License-Identifier: GPL-3.0-or-later
//! Dynamic `libEGL`/`libGLESv2` loader, process-global surfaceless `EGLDisplay` refcounting,
//! and X11-free platform display discovery for [`super::SimLinuxGl`].

use super::super::util::{dlopen_any, dlsym_opt, dlsym_req};
use crate::error::DisplayError;
use core::ffi::{c_char, c_int, c_uint, c_void, CStr};
use std::collections::BTreeMap;
use std::ffi::CString;
use std::ptr;
use std::sync::{Mutex, OnceLock};

pub(super) const EGL_FALSE: u32 = 0;
pub(super) const EGL_NONE: i32 = 0x3038;
pub(super) const EGL_EXTENSIONS: i32 = 0x3055;
pub(super) const EGL_PLATFORM_SURFACELESS_MESA: u32 = 0x31DD;
pub(super) const EGL_PLATFORM_DEVICE_EXT: u32 = 0x313F;
pub(super) const EGL_OPENGL_ES_API: u32 = 0x30A0;
pub(super) const EGL_OPENGL_ES2_BIT: i32 = 0x0004;
pub(super) const EGL_PBUFFER_BIT: i32 = 0x0001;
pub(super) const EGL_SURFACE_TYPE: i32 = 0x3033;
pub(super) const EGL_RENDERABLE_TYPE: i32 = 0x3040;
pub(super) const EGL_RED_SIZE: i32 = 0x3024;
pub(super) const EGL_GREEN_SIZE: i32 = 0x3023;
pub(super) const EGL_BLUE_SIZE: i32 = 0x3022;
pub(super) const EGL_ALPHA_SIZE: i32 = 0x3021;
pub(super) const EGL_DEPTH_SIZE: i32 = 0x3025;
pub(super) const EGL_STENCIL_SIZE: i32 = 0x3026;
pub(super) const EGL_WIDTH: i32 = 0x3057;
pub(super) const EGL_HEIGHT: i32 = 0x3056;
pub(super) const EGL_CONTEXT_CLIENT_VERSION: i32 = 0x3098;

pub(super) const GL_VENDOR: c_uint = 0x1F00;
pub(super) const GL_RENDERER: c_uint = 0x1F01;
pub(super) const GL_VERSION: c_uint = 0x1F02;
pub(super) const GL_TEXTURE_2D: c_uint = 0x0DE1;
pub(super) const GL_TEXTURE_MAG_FILTER: c_uint = 0x2800;
pub(super) const GL_TEXTURE_MIN_FILTER: c_uint = 0x2801;
pub(super) const GL_TEXTURE_WRAP_S: c_uint = 0x2802;
pub(super) const GL_TEXTURE_WRAP_T: c_uint = 0x2803;
pub(super) const GL_LINEAR: c_int = 0x2601;
pub(super) const GL_CLAMP_TO_EDGE: c_int = 0x812F;
pub(super) const GL_RGBA: c_uint = 0x1908;
pub(super) const GL_UNSIGNED_BYTE: c_uint = 0x1401;
pub(super) const GL_PACK_ALIGNMENT: c_uint = 0x0D05;
pub(super) const GL_FRAMEBUFFER: c_uint = 0x8D40;
pub(super) const GL_RENDERBUFFER: c_uint = 0x8D41;
pub(super) const GL_COLOR_ATTACHMENT0: c_uint = 0x8CE0;
pub(super) const GL_DEPTH_ATTACHMENT: c_uint = 0x8D00;
pub(super) const GL_STENCIL_ATTACHMENT: c_uint = 0x8D20;
pub(super) const GL_FRAMEBUFFER_COMPLETE: c_uint = 0x8CD5;
pub(super) const GL_DEPTH_COMPONENT16: c_uint = 0x81A5;
pub(super) const GL_DEPTH_COMPONENT24_OES: c_uint = 0x81A6;
pub(super) const GL_STENCIL_INDEX8: c_uint = 0x8D48;
pub(super) const GL_DEPTH24_STENCIL8_OES: c_uint = 0x88F0;

pub(super) type EglDisplay = *mut c_void;
pub(super) type EglConfig = *mut c_void;
pub(super) type EglContext = *mut c_void;
pub(super) type EglSurface = *mut c_void;
pub(super) type EglDeviceExt = *mut c_void;

pub(super) const EGL_NO_DISPLAY: EglDisplay = ptr::null_mut();
pub(super) const EGL_NO_CONTEXT: EglContext = ptr::null_mut();
pub(super) const EGL_NO_SURFACE: EglSurface = ptr::null_mut();

type EglGetPlatformDisplayFn = unsafe extern "C" fn(
    platform: u32,
    native_display: *mut c_void,
    attrib_list: *const isize,
) -> EglDisplay;

type EglGetPlatformDisplayExtFn = unsafe extern "C" fn(
    platform: u32,
    native_display: *mut c_void,
    attrib_list: *const i32,
) -> EglDisplay;

type EglQueryDevicesExtFn = unsafe extern "C" fn(
    max_devices: i32,
    devices: *mut EglDeviceExt,
    num_devices: *mut i32,
) -> u32;

pub(super) struct SimEglLibs {
    pub(super) egl_get_platform_display: Option<EglGetPlatformDisplayFn>,
    pub(super) egl_initialize: unsafe extern "C" fn(EglDisplay, *mut i32, *mut i32) -> u32,
    pub(super) egl_terminate: unsafe extern "C" fn(EglDisplay) -> u32,
    pub(super) egl_bind_api: unsafe extern "C" fn(u32) -> u32,
    pub(super) egl_choose_config:
        unsafe extern "C" fn(EglDisplay, *const i32, *mut EglConfig, i32, *mut i32) -> u32,
    pub(super) egl_create_context:
        unsafe extern "C" fn(EglDisplay, EglConfig, EglContext, *const i32) -> EglContext,
    pub(super) egl_destroy_context: unsafe extern "C" fn(EglDisplay, EglContext) -> u32,
    pub(super) egl_create_pbuffer_surface:
        unsafe extern "C" fn(EglDisplay, EglConfig, *const i32) -> EglSurface,
    pub(super) egl_destroy_surface: unsafe extern "C" fn(EglDisplay, EglSurface) -> u32,
    pub(super) egl_make_current:
        unsafe extern "C" fn(EglDisplay, EglSurface, EglSurface, EglContext) -> u32,
    pub(super) egl_query_string: unsafe extern "C" fn(EglDisplay, i32) -> *const c_char,
    pub(super) egl_get_proc_address: unsafe extern "C" fn(*const c_char) -> *const c_void,
    pub(super) egl_get_error: unsafe extern "C" fn() -> i32,

    pub(super) gles2_handle: *mut c_void,
    pub(super) gl_get_string: unsafe extern "C" fn(c_uint) -> *const u8,
    pub(super) gl_get_error: unsafe extern "C" fn() -> c_uint,
    pub(super) gl_get_integerv: unsafe extern "C" fn(c_uint, *mut c_int),
    pub(super) gl_pixel_storei: unsafe extern "C" fn(c_uint, c_int),
    pub(super) gl_read_pixels:
        unsafe extern "C" fn(c_int, c_int, c_int, c_int, c_uint, c_uint, *mut c_void),
    pub(super) gl_finish: unsafe extern "C" fn(),
    pub(super) gl_viewport: unsafe extern "C" fn(c_int, c_int, c_int, c_int),
    pub(super) gl_gen_textures: unsafe extern "C" fn(c_int, *mut c_uint),
    pub(super) gl_bind_texture: unsafe extern "C" fn(c_uint, c_uint),
    pub(super) gl_tex_parameteri: unsafe extern "C" fn(c_uint, c_uint, c_int),
    pub(super) gl_tex_image_2d: unsafe extern "C" fn(
        c_uint,
        c_int,
        c_int,
        c_int,
        c_int,
        c_int,
        c_uint,
        c_uint,
        *const c_void,
    ),
    pub(super) gl_delete_textures: unsafe extern "C" fn(c_int, *const c_uint),
    pub(super) gl_gen_framebuffers: unsafe extern "C" fn(c_int, *mut c_uint),
    pub(super) gl_bind_framebuffer: unsafe extern "C" fn(c_uint, c_uint),
    pub(super) gl_framebuffer_texture_2d:
        unsafe extern "C" fn(c_uint, c_uint, c_uint, c_uint, c_int),
    pub(super) gl_check_framebuffer_status: unsafe extern "C" fn(c_uint) -> c_uint,
    pub(super) gl_delete_framebuffers: unsafe extern "C" fn(c_int, *const c_uint),
    pub(super) gl_gen_renderbuffers: unsafe extern "C" fn(c_int, *mut c_uint),
    pub(super) gl_bind_renderbuffer: unsafe extern "C" fn(c_uint, c_uint),
    pub(super) gl_renderbuffer_storage: unsafe extern "C" fn(c_uint, c_uint, c_int, c_int),
    pub(super) gl_framebuffer_renderbuffer: unsafe extern "C" fn(c_uint, c_uint, c_uint, c_uint),
    pub(super) gl_delete_renderbuffers: unsafe extern "C" fn(c_int, *const c_uint),
}

// SAFETY: Resolved dynamic symbols and `dlopen` handles are immutable process-wide entries
// kept alive for the lifetime of the process via `OnceLock`.
unsafe impl Send for SimEglLibs {}
unsafe impl Sync for SimEglLibs {}

static SIM_EGL_LIBS: OnceLock<Result<SimEglLibs, String>> = OnceLock::new();

struct EglDisplayRef {
    count: usize,
    major: i32,
    minor: i32,
}

/// Process-wide reference counts for shared `EGLDisplay` handles.
///
/// Per EGL 1.5 §3.2, `eglGetPlatformDisplay(EGL_PLATFORM_SURFACELESS_MESA, NULL, NULL)` returns
/// the same process-global `EGLDisplay` across all threads, and `eglTerminate()` immediately
/// invalidates it (`EGL_NOT_INITIALIZED = 0x3001`) for every thread in the process — even if
/// other `SimLinuxGl` instances still hold active contexts on that display. Reference-counting
/// under this mutex guarantees `eglInitialize()` / `eglTerminate()` are balanced and serialized.
static EGL_DISPLAY_REFS: OnceLock<Mutex<BTreeMap<usize, EglDisplayRef>>> = OnceLock::new();

fn egl_display_refs() -> &'static Mutex<BTreeMap<usize, EglDisplayRef>> {
    EGL_DISPLAY_REFS.get_or_init(|| Mutex::new(BTreeMap::new()))
}

pub(super) unsafe fn acquire_egl_display(
    libs: &'static SimEglLibs,
    egl_display: EglDisplay,
) -> Result<(i32, i32), DisplayError> {
    let mut guard = egl_display_refs()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let key = egl_display as usize;
    if let Some(entry) = guard.get_mut(&key) {
        entry.count += 1;
        return Ok((entry.major, entry.minor));
    }
    let mut major: i32 = 0;
    let mut minor: i32 = 0;
    if (libs.egl_initialize)(egl_display, &mut major, &mut minor) == EGL_FALSE {
        return Err(DisplayError::Gl(format!(
            "eglInitialize(surfaceless) failed (eglError=0x{:x})",
            (libs.egl_get_error)()
        )));
    }
    guard.insert(
        key,
        EglDisplayRef {
            count: 1,
            major,
            minor,
        },
    );
    Ok((major, minor))
}

pub(super) unsafe fn release_egl_display(libs: &'static SimEglLibs, egl_display: EglDisplay) {
    let mut guard = egl_display_refs()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let key = egl_display as usize;
    let should_terminate = match guard.get_mut(&key) {
        Some(entry) if entry.count > 1 => {
            entry.count -= 1;
            false
        }
        Some(_) => {
            guard.remove(&key);
            true
        }
        None => false,
    };
    if should_terminate {
        // Hold the mutex across `eglTerminate` so a concurrent `acquire_egl_display` on another
        // thread cannot interleave `eglInitialize` while teardown is in flight.
        let _ = (libs.egl_terminate)(egl_display);
    }
}

/// RAII rollback guard for `SimLinuxGl::open()` error paths so failed initialization releases
/// only this instance's refcount instead of terminating a display shared by sibling threads.
pub(super) struct EglDisplayGuard {
    libs: &'static SimEglLibs,
    egl_display: EglDisplay,
    armed: bool,
}

impl EglDisplayGuard {
    pub(super) fn new(libs: &'static SimEglLibs, egl_display: EglDisplay) -> Self {
        Self {
            libs,
            egl_display,
            armed: true,
        }
    }

    pub(super) fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for EglDisplayGuard {
    fn drop(&mut self) {
        if self.armed {
            // SAFETY: `self.egl_display` was acquired by `acquire_egl_display` in `open`.
            unsafe { release_egl_display(self.libs, self.egl_display) };
        }
    }
}

/// Promote a shared library into the process global symbol table (`RTLD_GLOBAL`) on a best-effort
/// basis. Used for `libm.so.6` so Mesa `llvmpipe` LLVM ORCJIT shaders invoking GLSL
/// transcendentals (`sin`/`cos`/`pow`/...) can resolve `sinf` etc. via `dlsym(RTLD_DEFAULT, ...)`
/// even in Rust binaries whose linker dropped `DT_NEEDED: libm.so.6` via `--as-needed` while
/// GLVND loads `libEGL_mesa.so.0` with `RTLD_LOCAL`.
fn dlopen_global_best_effort(candidates: &[&str]) {
    for &name in candidates {
        if let Ok(cname) = CString::new(name) {
            // SAFETY: `cname` is a valid NUL-terminated library name.
            let handle =
                unsafe { libc::dlopen(cname.as_ptr(), libc::RTLD_NOW | libc::RTLD_GLOBAL) };
            if !handle.is_null() {
                return;
            }
        }
    }
    // Clear any leftover dlerror from best-effort probe.
    unsafe {
        let _ = libc::dlerror();
    }
}

pub(super) fn load_sim_egl_libs() -> Result<&'static SimEglLibs, DisplayError> {
    let res = SIM_EGL_LIBS.get_or_init(|| unsafe {
        let flags = libc::RTLD_NOW | libc::RTLD_LOCAL;
        let egl_h = dlopen_any(&["libEGL.so.1", "libEGL.so"], flags)?;
        let gles2_h = dlopen_any(&["libGLESv2.so.2", "libGLESv2.so"], flags)?;
        dlopen_global_best_effort(&["libm.so.6", "libm.so"]);

        Ok(SimEglLibs {
            egl_get_platform_display: dlsym_opt(egl_h, "eglGetPlatformDisplay"),
            egl_initialize: dlsym_req(egl_h, "eglInitialize")?,
            egl_terminate: dlsym_req(egl_h, "eglTerminate")?,
            egl_bind_api: dlsym_req(egl_h, "eglBindAPI")?,
            egl_choose_config: dlsym_req(egl_h, "eglChooseConfig")?,
            egl_create_context: dlsym_req(egl_h, "eglCreateContext")?,
            egl_destroy_context: dlsym_req(egl_h, "eglDestroyContext")?,
            egl_create_pbuffer_surface: dlsym_req(egl_h, "eglCreatePbufferSurface")?,
            egl_destroy_surface: dlsym_req(egl_h, "eglDestroySurface")?,
            egl_make_current: dlsym_req(egl_h, "eglMakeCurrent")?,
            egl_query_string: dlsym_req(egl_h, "eglQueryString")?,
            egl_get_proc_address: dlsym_req(egl_h, "eglGetProcAddress")?,
            egl_get_error: dlsym_req(egl_h, "eglGetError")?,

            gles2_handle: gles2_h,
            gl_get_string: dlsym_req(gles2_h, "glGetString")?,
            gl_get_error: dlsym_req(gles2_h, "glGetError")?,
            gl_get_integerv: dlsym_req(gles2_h, "glGetIntegerv")?,
            gl_pixel_storei: dlsym_req(gles2_h, "glPixelStorei")?,
            gl_read_pixels: dlsym_req(gles2_h, "glReadPixels")?,
            gl_finish: dlsym_req(gles2_h, "glFinish")?,
            gl_viewport: dlsym_req(gles2_h, "glViewport")?,
            gl_gen_textures: dlsym_req(gles2_h, "glGenTextures")?,
            gl_bind_texture: dlsym_req(gles2_h, "glBindTexture")?,
            gl_tex_parameteri: dlsym_req(gles2_h, "glTexParameteri")?,
            gl_tex_image_2d: dlsym_req(gles2_h, "glTexImage2D")?,
            gl_delete_textures: dlsym_req(gles2_h, "glDeleteTextures")?,
            gl_gen_framebuffers: dlsym_req(gles2_h, "glGenFramebuffers")?,
            gl_bind_framebuffer: dlsym_req(gles2_h, "glBindFramebuffer")?,
            gl_framebuffer_texture_2d: dlsym_req(gles2_h, "glFramebufferTexture2D")?,
            gl_check_framebuffer_status: dlsym_req(gles2_h, "glCheckFramebufferStatus")?,
            gl_delete_framebuffers: dlsym_req(gles2_h, "glDeleteFramebuffers")?,
            gl_gen_renderbuffers: dlsym_req(gles2_h, "glGenRenderbuffers")?,
            gl_bind_renderbuffer: dlsym_req(gles2_h, "glBindRenderbuffer")?,
            gl_renderbuffer_storage: dlsym_req(gles2_h, "glRenderbufferStorage")?,
            gl_framebuffer_renderbuffer: dlsym_req(gles2_h, "glFramebufferRenderbuffer")?,
            gl_delete_renderbuffers: dlsym_req(gles2_h, "glDeleteRenderbuffers")?,
        })
    });

    res.as_ref()
        .map_err(|e| DisplayError::LibraryLoad(e.clone()))
}

unsafe fn get_platform_display(
    libs: &SimEglLibs,
    platform: u32,
    native_display: *mut c_void,
) -> EglDisplay {
    if let Some(get_plat) = libs.egl_get_platform_display {
        get_plat(platform, native_display, ptr::null())
    } else {
        let ext_ptr =
            (libs.egl_get_proc_address)(b"eglGetPlatformDisplayEXT\0".as_ptr() as *const c_char);
        if !ext_ptr.is_null() {
            let get_plat_ext: EglGetPlatformDisplayExtFn = core::mem::transmute(ext_ptr);
            get_plat_ext(platform, native_display, ptr::null())
        } else {
            EGL_NO_DISPLAY
        }
    }
}

/// Open a strictly X11-free offscreen EGL display (`EGL_PLATFORM_SURFACELESS_MESA`, falling
/// back to `EGL_PLATFORM_DEVICE_EXT`). Never invokes X11 even if `$DISPLAY` is set.
pub(super) unsafe fn open_surfaceless_display(
    libs: &SimEglLibs,
) -> Result<EglDisplay, DisplayError> {
    let client_exts_ptr = (libs.egl_query_string)(EGL_NO_DISPLAY, EGL_EXTENSIONS);
    let client_exts = if client_exts_ptr.is_null() {
        String::new()
    } else {
        CStr::from_ptr(client_exts_ptr)
            .to_string_lossy()
            .into_owned()
    };

    if client_exts
        .split_whitespace()
        .any(|e| e == "EGL_MESA_platform_surfaceless")
    {
        let dpy = get_platform_display(libs, EGL_PLATFORM_SURFACELESS_MESA, ptr::null_mut());
        if dpy != EGL_NO_DISPLAY {
            return Ok(dpy);
        }
    }

    if client_exts
        .split_whitespace()
        .any(|e| e == "EGL_EXT_platform_device")
    {
        let qptr = (libs.egl_get_proc_address)(b"eglQueryDevicesEXT\0".as_ptr() as *const c_char);
        if !qptr.is_null() {
            let query_devices: EglQueryDevicesExtFn = core::mem::transmute(qptr);
            let mut devices: [EglDeviceExt; 8] = [ptr::null_mut(); 8];
            let mut num: i32 = 0;
            if query_devices(devices.len() as i32, devices.as_mut_ptr(), &mut num) != EGL_FALSE
                && num > 0
            {
                let dev_count = (num as usize).min(devices.len());
                for &dev in &devices[..dev_count] {
                    let dpy = get_platform_display(libs, EGL_PLATFORM_DEVICE_EXT, dev);
                    if dpy != EGL_NO_DISPLAY {
                        return Ok(dpy);
                    }
                }
            }
        }
    }

    Err(DisplayError::Gl(format!(
        "no X11-free surfaceless/device EGL platform available (client extensions: {client_exts})"
    )))
}
