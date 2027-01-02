// SPDX-License-Identifier: GPL-3.0-or-later
//! Dynamic `libEGL`/`libGLESv2` loader, process-global surfaceless `EGLDisplay` refcounting,
//! and X11-free platform display discovery for [`super::SimLinuxGl`].

use super::super::egl_common::{
    load_core_egl_fns, load_core_gles2_fns, CoreEglFns, CoreGles2Fns, EglConfig, EglDisplay,
    EglSurface, EGL_FALSE, EGL_NO_DISPLAY,
};
use super::super::util::{dlopen_any, dlsym_req};
use crate::error::DisplayError;
use core::ffi::{c_char, c_int, c_uint, c_void, CStr};
use std::collections::BTreeMap;
use std::ffi::CString;
use std::ptr;
use std::sync::{Mutex, OnceLock};

pub(super) const EGL_EXTENSIONS: i32 = 0x3055;
pub(super) const EGL_PLATFORM_SURFACELESS_MESA: u32 = 0x31DD;
pub(super) const EGL_PLATFORM_DEVICE_EXT: u32 = 0x313F;
pub(super) const EGL_PBUFFER_BIT: i32 = 0x0001;
pub(super) const EGL_WIDTH: i32 = 0x3057;
pub(super) const EGL_HEIGHT: i32 = 0x3056;

pub(super) const GL_RGBA: c_uint = 0x1908;
pub(super) const GL_UNSIGNED_BYTE: c_uint = 0x1401;
pub(super) const GL_PACK_ALIGNMENT: c_uint = 0x0D05;
pub(super) const GL_FRAMEBUFFER: c_uint = 0x8D40;

type EglDeviceExt = *mut c_void;

type EglQueryDevicesExtFn = unsafe extern "C" fn(
    max_devices: i32,
    devices: *mut EglDeviceExt,
    num_devices: *mut i32,
) -> u32;

pub(super) struct SimEglLibs {
    pub(super) egl: CoreEglFns,
    pub(super) gles2: CoreGles2Fns,
    pub(super) egl_create_pbuffer_surface:
        unsafe extern "C" fn(EglDisplay, EglConfig, *const i32) -> EglSurface,
    pub(super) egl_query_string: unsafe extern "C" fn(EglDisplay, i32) -> *const c_char,
    pub(super) gl_get_integerv: unsafe extern "C" fn(c_uint, *mut c_int),
    pub(super) gl_pixel_storei: unsafe extern "C" fn(c_uint, c_int),
    pub(super) gl_read_pixels:
        unsafe extern "C" fn(c_int, c_int, c_int, c_int, c_uint, c_uint, *mut c_void),
    pub(super) gl_finish: unsafe extern "C" fn(),
    pub(super) gl_bind_framebuffer: unsafe extern "C" fn(c_uint, c_uint),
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
/// invalidates it for every thread in the process. Reference-counting under this mutex guarantees
/// `eglInitialize()` / `eglTerminate()` are balanced and serialized.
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
    if (libs.egl.initialize)(egl_display, &mut major, &mut minor) == EGL_FALSE {
        return Err(DisplayError::Gl(format!(
            "eglInitialize(surfaceless) failed (eglError=0x{:x})",
            (libs.egl.get_error)()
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
        let _ = (libs.egl.terminate)(egl_display);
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

/// Promote `libm.so.6` into the process global symbol table (`RTLD_GLOBAL`) on a best-effort
/// basis so Mesa `llvmpipe` LLVM ORCJIT shaders invoking GLSL transcendentals (`sin`/`cos`/...)
/// resolve `sinf` via `dlsym(RTLD_DEFAULT, ...)` even when `--as-needed` drops `DT_NEEDED: libm`.
fn dlopen_global_best_effort(candidates: &[&str]) {
    for &name in candidates {
        if let Ok(cname) = CString::new(name) {
            let handle =
                unsafe { libc::dlopen(cname.as_ptr(), libc::RTLD_NOW | libc::RTLD_GLOBAL) };
            if !handle.is_null() {
                return;
            }
        }
    }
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
            egl: load_core_egl_fns(egl_h)?,
            gles2: load_core_gles2_fns(gles2_h)?,
            egl_create_pbuffer_surface: dlsym_req(egl_h, "eglCreatePbufferSurface")?,
            egl_query_string: dlsym_req(egl_h, "eglQueryString")?,
            gl_get_integerv: dlsym_req(gles2_h, "glGetIntegerv")?,
            gl_pixel_storei: dlsym_req(gles2_h, "glPixelStorei")?,
            gl_read_pixels: dlsym_req(gles2_h, "glReadPixels")?,
            gl_finish: dlsym_req(gles2_h, "glFinish")?,
            gl_bind_framebuffer: dlsym_req(gles2_h, "glBindFramebuffer")?,
        })
    });

    res.as_ref()
        .map_err(|e| DisplayError::LibraryLoad(e.clone()))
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
        let dpy = (libs.egl.get_platform_display)(
            EGL_PLATFORM_SURFACELESS_MESA,
            ptr::null_mut(),
            ptr::null(),
        );
        if dpy != EGL_NO_DISPLAY {
            return Ok(dpy);
        }
    }

    if client_exts
        .split_whitespace()
        .any(|e| e == "EGL_EXT_platform_device")
    {
        let qptr = (libs.egl.get_proc_address)(b"eglQueryDevicesEXT\0".as_ptr() as *const c_char);
        if !qptr.is_null() {
            let query_devices: EglQueryDevicesExtFn = core::mem::transmute(qptr);
            let mut devices: [EglDeviceExt; 8] = [ptr::null_mut(); 8];
            let mut num: i32 = 0;
            if query_devices(devices.len() as i32, devices.as_mut_ptr(), &mut num) != EGL_FALSE
                && num > 0
            {
                let dev_count = (num as usize).min(devices.len());
                for &dev in &devices[..dev_count] {
                    let dpy =
                        (libs.egl.get_platform_display)(EGL_PLATFORM_DEVICE_EXT, dev, ptr::null());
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
