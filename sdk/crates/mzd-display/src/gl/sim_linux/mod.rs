// SPDX-License-Identifier: GPL-3.0-or-later
//! Linux surfaceless EGL (strictly **ZERO X11 / XWayland!**) offscreen `800×480` Pbuffer backend
//! presenting into `mzd-vm` `$MZD_SIM_DISPLAY_SHM`.
//!
//! Uses `EGL_PLATFORM_SURFACELESS_MESA` (falling back to `EGL_PLATFORM_DEVICE_EXT`) via runtime
//! `dlopen("libEGL.so.1")` + `dlopen("libGLESv2.so.2")`. Never opens an X11 display even if
//! `$DISPLAY` is present in the environment. Zero build-time Mesa link deps and zero hot-loop
//! heap allocations.

mod egl_libs;

use super::egl_common::{
    EglConfig, EglContext, EglDisplay, EglSurface, EGL_ALPHA_SIZE, EGL_BLUE_SIZE,
    EGL_CONTEXT_CLIENT_VERSION, EGL_DEPTH_SIZE, EGL_FALSE, EGL_GREEN_SIZE, EGL_NONE,
    EGL_NO_CONTEXT, EGL_NO_SURFACE, EGL_OPENGL_ES2_BIT, EGL_OPENGL_ES_API, EGL_RED_SIZE,
    EGL_RENDERABLE_TYPE, EGL_STENCIL_SIZE, EGL_SURFACE_TYPE, GL_RENDERER, GL_VENDOR, GL_VERSION,
};
use super::util::{cstr_to_string, flip_rgba_rows_in_place, with_c_symbol};
use super::GlConfig;
use crate::drm_common::{
    compute_swap_telemetry, SwapTelemetry, DEFAULT_HEIGHT, DEFAULT_WIDTH, PIXEL_COUNT,
};
use crate::error::DisplayError;
use core::ffi::{c_int, c_void};
use egl_libs::{
    acquire_egl_display, load_sim_egl_libs, open_surfaceless_display, release_egl_display,
    EglDisplayGuard, SimEglLibs, EGL_HEIGHT, EGL_PBUFFER_BIT, EGL_WIDTH, GL_FRAMEBUFFER,
    GL_PACK_ALIGNMENT, GL_RGBA, GL_UNSIGNED_BYTE,
};
use mzd_protocol::DisplayShmGuest;
use std::path::{Path, PathBuf};
use std::ptr;
use std::time::Instant;

pub(super) struct SimLinuxGl {
    libs: &'static SimEglLibs,
    egl_display: EglDisplay,
    egl_context: EglContext,
    egl_surface: EglSurface,
    shm_guest: DisplayShmGuest,
    shm_path: PathBuf,
    readback_buf: Vec<u8>,
    renderer_info: String,
    last_swap_instant: Option<Instant>,
    master_held: bool,
}

// SAFETY: `SimLinuxGl` owns its private surfaceless EGL display/context/surface and
// `DisplayShmGuest`, pinned to the single UI compositor thread.
unsafe impl Send for SimLinuxGl {}

impl SimLinuxGl {
    pub(super) fn open(shm_path: &Path, config: GlConfig) -> Result<Self, DisplayError> {
        let shm_guest = DisplayShmGuest::open(shm_path)?;
        let libs = load_sim_egl_libs()?;

        // SAFETY: `libs` holds resolved EGL/GLES2 symbols; `EglDisplayGuard` ensures balanced
        // `release_egl_display` on any early error path.
        unsafe {
            let egl_display = open_surfaceless_display(libs)?;
            let (major, minor) = acquire_egl_display(libs, egl_display)?;
            let mut display_guard = EglDisplayGuard::new(libs, egl_display);

            if (libs.egl.bind_api)(EGL_OPENGL_ES_API) == EGL_FALSE {
                return Err(DisplayError::Gl(format!(
                    "eglBindAPI(EGL_OPENGL_ES_API) failed (eglError=0x{:x})",
                    (libs.egl.get_error)()
                )));
            }

            let (egl_context, egl_surface) =
                Self::create_pbuffer_context(libs, egl_display, config)?;
            (libs.gles2.viewport)(0, 0, DEFAULT_WIDTH as c_int, DEFAULT_HEIGHT as c_int);

            let renderer_info = format!(
                "EGL {major}.{minor} (surfaceless) | {} | {} | {}",
                cstr_to_string((libs.gles2.get_string)(GL_VENDOR)),
                cstr_to_string((libs.gles2.get_string)(GL_RENDERER)),
                cstr_to_string((libs.gles2.get_string)(GL_VERSION)),
            );

            display_guard.disarm();

            Ok(Self {
                libs,
                egl_display,
                egl_context,
                egl_surface,
                shm_guest,
                shm_path: shm_path.to_path_buf(),
                readback_buf: vec![0u8; PIXEL_COUNT * 4],
                renderer_info,
                last_swap_instant: None,
                master_held: true,
            })
        }
    }

    unsafe fn create_pbuffer_context(
        libs: &SimEglLibs,
        egl_display: EglDisplay,
        config: GlConfig,
    ) -> Result<(EglContext, EglSurface), DisplayError> {
        let cfg_attribs: [i32; 17] = [
            EGL_SURFACE_TYPE,
            EGL_PBUFFER_BIT,
            EGL_RENDERABLE_TYPE,
            EGL_OPENGL_ES2_BIT,
            EGL_RED_SIZE,
            8,
            EGL_GREEN_SIZE,
            8,
            EGL_BLUE_SIZE,
            8,
            EGL_ALPHA_SIZE,
            8,
            EGL_DEPTH_SIZE,
            i32::from(config.depth_bits),
            EGL_STENCIL_SIZE,
            i32::from(config.stencil_bits),
            EGL_NONE,
        ];
        let mut cfg: EglConfig = ptr::null_mut();
        let mut num: i32 = 0;
        if (libs.egl.choose_config)(egl_display, cfg_attribs.as_ptr(), &mut cfg, 1, &mut num)
            == EGL_FALSE
            || num <= 0
            || cfg.is_null()
        {
            return Err(DisplayError::Gl(format!(
                "eglChooseConfig(PBUFFER) returned 0 configs (eglError=0x{:x})",
                (libs.egl.get_error)()
            )));
        }

        let pbuf_attribs: [i32; 5] = [
            EGL_WIDTH,
            DEFAULT_WIDTH as i32,
            EGL_HEIGHT,
            DEFAULT_HEIGHT as i32,
            EGL_NONE,
        ];
        let surf = (libs.egl_create_pbuffer_surface)(egl_display, cfg, pbuf_attribs.as_ptr());
        if surf == EGL_NO_SURFACE {
            return Err(DisplayError::Gl(format!(
                "eglCreatePbufferSurface(800x480) failed (eglError=0x{:x})",
                (libs.egl.get_error)()
            )));
        }

        let ctx_attribs: [i32; 3] = [EGL_CONTEXT_CLIENT_VERSION, 2, EGL_NONE];
        let ctx = (libs.egl.create_context)(egl_display, cfg, EGL_NO_CONTEXT, ctx_attribs.as_ptr());
        if ctx == EGL_NO_CONTEXT {
            let _ = (libs.egl.destroy_surface)(egl_display, surf);
            return Err(DisplayError::Gl(format!(
                "eglCreateContext(GLES2) failed (eglError=0x{:x})",
                (libs.egl.get_error)()
            )));
        }

        if (libs.egl.make_current)(egl_display, surf, surf, ctx) == EGL_FALSE {
            let _ = (libs.egl.destroy_context)(egl_display, ctx);
            let _ = (libs.egl.destroy_surface)(egl_display, surf);
            return Err(DisplayError::Gl(format!(
                "eglMakeCurrent(pbuffer) failed (eglError=0x{:x})",
                (libs.egl.get_error)()
            )));
        }
        Ok((ctx, surf))
    }

    #[inline]
    pub(super) fn device_path(&self) -> &Path {
        &self.shm_path
    }

    #[inline]
    pub(super) fn renderer_info(&self) -> &str {
        &self.renderer_info
    }

    #[inline]
    pub(super) fn default_framebuffer(&self) -> u32 {
        0
    }

    #[inline]
    pub(super) fn egl_display(&self) -> *mut c_void {
        self.egl_display
    }

    #[inline]
    pub(super) fn is_master(&self) -> bool {
        self.master_held
    }

    pub(super) fn get_proc_address(&self, name: &str) -> *const c_void {
        with_c_symbol(name, |cname| unsafe {
            let p = (self.libs.egl.get_proc_address)(cname);
            if !p.is_null() {
                return p;
            }
            libc::dlsym(self.libs.gles2.handle, cname) as *const c_void
        })
    }

    pub(super) fn make_current(&mut self) -> Result<(), DisplayError> {
        let ok = unsafe {
            (self.libs.egl.make_current)(
                self.egl_display,
                self.egl_surface,
                self.egl_surface,
                self.egl_context,
            )
        };
        if ok == EGL_FALSE {
            return Err(DisplayError::Gl(format!(
                "eglMakeCurrent(surfaceless) failed (eglError=0x{:x})",
                unsafe { (self.libs.egl.get_error)() }
            )));
        }
        unsafe {
            (self.libs.gl_bind_framebuffer)(GL_FRAMEBUFFER, 0);
        }
        Ok(())
    }

    pub(super) fn present(&mut self) -> Result<SwapTelemetry, DisplayError> {
        if !self.master_held {
            return Err(DisplayError::MasterDropped);
        }
        let t0 = Instant::now();
        unsafe {
            (self.libs.gl_bind_framebuffer)(GL_FRAMEBUFFER, 0);
            let mut prev_pack: c_int = 4;
            (self.libs.gl_get_integerv)(GL_PACK_ALIGNMENT, &mut prev_pack);
            if prev_pack != 4 {
                (self.libs.gl_pixel_storei)(GL_PACK_ALIGNMENT, 4);
            }
            (self.libs.gl_finish)();
            (self.libs.gl_read_pixels)(
                0,
                0,
                DEFAULT_WIDTH as c_int,
                DEFAULT_HEIGHT as c_int,
                GL_RGBA,
                GL_UNSIGNED_BYTE,
                self.readback_buf.as_mut_ptr() as *mut c_void,
            );
            if prev_pack != 4 {
                (self.libs.gl_pixel_storei)(GL_PACK_ALIGNMENT, prev_pack);
            }
        }

        flip_rgba_rows_in_place(
            &mut self.readback_buf,
            DEFAULT_WIDTH as usize,
            DEFAULT_HEIGHT as usize,
        );
        self.shm_guest.present_rgba8888(&self.readback_buf)?;

        let now = Instant::now();
        let gpu_wait_us = now.saturating_duration_since(t0).as_micros() as u64;
        let frame_delta_us = self
            .last_swap_instant
            .map(|prev| now.saturating_duration_since(prev).as_micros() as u64)
            .unwrap_or(0);
        self.last_swap_instant = Some(now);
        Ok(compute_swap_telemetry(frame_delta_us, gpu_wait_us))
    }

    pub(super) fn drop_master(&mut self) {
        self.master_held = false;
        self.last_swap_instant = None;
    }

    pub(super) fn reclaim_master(&mut self) {
        self.master_held = true;
        self.last_swap_instant = None;
    }
}

impl Drop for SimLinuxGl {
    fn drop(&mut self) {
        unsafe {
            let _ = (self.libs.egl.make_current)(
                self.egl_display,
                EGL_NO_SURFACE,
                EGL_NO_SURFACE,
                EGL_NO_CONTEXT,
            );
            if self.egl_surface != EGL_NO_SURFACE {
                let _ = (self.libs.egl.destroy_surface)(self.egl_display, self.egl_surface);
                self.egl_surface = EGL_NO_SURFACE;
            }
            let _ = (self.libs.egl.destroy_context)(self.egl_display, self.egl_context);
            release_egl_display(self.libs, self.egl_display);
        }
    }
}
