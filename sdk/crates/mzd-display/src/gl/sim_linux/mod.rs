// SPDX-License-Identifier: GPL-3.0-or-later
//! Linux surfaceless EGL (strictly **ZERO X11 / XWayland!**) offscreen `800×480` backend
//! presenting into `mzd-vm` `$MZD_SIM_DISPLAY_SHM`.
//!
//! Uses `EGL_PLATFORM_SURFACELESS_MESA` (falling back to `EGL_PLATFORM_DEVICE_EXT`) via runtime
//! `dlopen("libEGL.so.1")` + `dlopen("libGLESv2.so.2")`. Never opens an X11 display even if
//! `$DISPLAY` is present in the environment. Zero build-time Mesa link deps and zero hot-loop
//! heap allocations.

mod egl_libs;

use super::util::{cstr_to_string, flip_rgba_rows_in_place, with_c_symbol};
use super::GlConfig;
use crate::drm_common::{
    compute_swap_telemetry, SwapTelemetry, DEFAULT_HEIGHT, DEFAULT_WIDTH, PIXEL_COUNT,
};
use crate::error::DisplayError;
use core::ffi::{c_int, c_uint, c_void};
use egl_libs::{
    acquire_egl_display, load_sim_egl_libs, open_surfaceless_display, release_egl_display,
    EglConfig, EglContext, EglDisplay, EglDisplayGuard, EglSurface, SimEglLibs, EGL_ALPHA_SIZE,
    EGL_BLUE_SIZE, EGL_CONTEXT_CLIENT_VERSION, EGL_DEPTH_SIZE, EGL_FALSE, EGL_GREEN_SIZE,
    EGL_HEIGHT, EGL_NONE, EGL_NO_CONTEXT, EGL_NO_SURFACE, EGL_OPENGL_ES2_BIT, EGL_OPENGL_ES_API,
    EGL_PBUFFER_BIT, EGL_RED_SIZE, EGL_RENDERABLE_TYPE, EGL_STENCIL_SIZE, EGL_SURFACE_TYPE,
    EGL_WIDTH, GL_CLAMP_TO_EDGE, GL_COLOR_ATTACHMENT0, GL_DEPTH24_STENCIL8_OES,
    GL_DEPTH_ATTACHMENT, GL_DEPTH_COMPONENT16, GL_DEPTH_COMPONENT24_OES, GL_FRAMEBUFFER,
    GL_FRAMEBUFFER_COMPLETE, GL_LINEAR, GL_PACK_ALIGNMENT, GL_RENDERBUFFER, GL_RENDERER, GL_RGBA,
    GL_STENCIL_ATTACHMENT, GL_STENCIL_INDEX8, GL_TEXTURE_2D, GL_TEXTURE_MAG_FILTER,
    GL_TEXTURE_MIN_FILTER, GL_TEXTURE_WRAP_S, GL_TEXTURE_WRAP_T, GL_UNSIGNED_BYTE, GL_VENDOR,
    GL_VERSION,
};
use mzd_protocol::DisplayShmGuest;
use std::path::{Path, PathBuf};
use std::ptr;
use std::time::Instant;

struct OffscreenTarget {
    egl_context: EglContext,
    egl_surface: EglSurface,
    default_fbo: c_uint,
    color_tex: c_uint,
    depth_rbo: c_uint,
    stencil_rbo: c_uint,
}

unsafe fn attach_rbo(libs: &SimEglLibs, fmt: c_uint, attachment: c_uint) -> c_uint {
    let mut rbo: c_uint = 0;
    (libs.gl_gen_renderbuffers)(1, &mut rbo);
    (libs.gl_bind_renderbuffer)(GL_RENDERBUFFER, rbo);
    (libs.gl_renderbuffer_storage)(
        GL_RENDERBUFFER,
        fmt,
        DEFAULT_WIDTH as c_int,
        DEFAULT_HEIGHT as c_int,
    );
    (libs.gl_framebuffer_renderbuffer)(GL_FRAMEBUFFER, attachment, GL_RENDERBUFFER, rbo);
    rbo
}

unsafe fn attach_fbo_depth_stencil(libs: &SimEglLibs, config: GlConfig) -> (c_uint, c_uint) {
    let mut depth_rbo: c_uint = 0;
    let mut stencil_rbo: c_uint = 0;

    if config.depth_bits > 0 && config.stencil_bits > 0 {
        depth_rbo = attach_rbo(libs, GL_DEPTH24_STENCIL8_OES, GL_DEPTH_ATTACHMENT);
        (libs.gl_framebuffer_renderbuffer)(
            GL_FRAMEBUFFER,
            GL_STENCIL_ATTACHMENT,
            GL_RENDERBUFFER,
            depth_rbo,
        );
        if (libs.gl_check_framebuffer_status)(GL_FRAMEBUFFER) != GL_FRAMEBUFFER_COMPLETE {
            (libs.gl_framebuffer_renderbuffer)(
                GL_FRAMEBUFFER,
                GL_DEPTH_ATTACHMENT,
                GL_RENDERBUFFER,
                0,
            );
            (libs.gl_framebuffer_renderbuffer)(
                GL_FRAMEBUFFER,
                GL_STENCIL_ATTACHMENT,
                GL_RENDERBUFFER,
                0,
            );
            (libs.gl_delete_renderbuffers)(1, &depth_rbo);
            let _ = (libs.gl_get_error)();
            depth_rbo = attach_rbo(libs, GL_DEPTH_COMPONENT16, GL_DEPTH_ATTACHMENT);
            stencil_rbo = attach_rbo(libs, GL_STENCIL_INDEX8, GL_STENCIL_ATTACHMENT);
        }
    } else if config.depth_bits > 0 {
        let fmt = if config.depth_bits <= 16 {
            GL_DEPTH_COMPONENT16
        } else {
            GL_DEPTH_COMPONENT24_OES
        };
        depth_rbo = attach_rbo(libs, fmt, GL_DEPTH_ATTACHMENT);
        if fmt != GL_DEPTH_COMPONENT16
            && (libs.gl_check_framebuffer_status)(GL_FRAMEBUFFER) != GL_FRAMEBUFFER_COMPLETE
        {
            (libs.gl_framebuffer_renderbuffer)(
                GL_FRAMEBUFFER,
                GL_DEPTH_ATTACHMENT,
                GL_RENDERBUFFER,
                0,
            );
            (libs.gl_delete_renderbuffers)(1, &depth_rbo);
            let _ = (libs.gl_get_error)();
            depth_rbo = attach_rbo(libs, GL_DEPTH_COMPONENT16, GL_DEPTH_ATTACHMENT);
        }
    } else if config.stencil_bits > 0 {
        stencil_rbo = attach_rbo(libs, GL_STENCIL_INDEX8, GL_STENCIL_ATTACHMENT);
    }

    (libs.gl_bind_renderbuffer)(GL_RENDERBUFFER, 0);
    let _ = (libs.gl_get_error)();
    (depth_rbo, stencil_rbo)
}

unsafe fn create_fbo_color_target(libs: &SimEglLibs) -> (c_uint, c_uint) {
    let mut color_tex: c_uint = 0;
    let mut fbo: c_uint = 0;
    (libs.gl_gen_textures)(1, &mut color_tex);
    (libs.gl_bind_texture)(GL_TEXTURE_2D, color_tex);
    (libs.gl_tex_parameteri)(GL_TEXTURE_2D, GL_TEXTURE_MIN_FILTER, GL_LINEAR);
    (libs.gl_tex_parameteri)(GL_TEXTURE_2D, GL_TEXTURE_MAG_FILTER, GL_LINEAR);
    (libs.gl_tex_parameteri)(GL_TEXTURE_2D, GL_TEXTURE_WRAP_S, GL_CLAMP_TO_EDGE);
    (libs.gl_tex_parameteri)(GL_TEXTURE_2D, GL_TEXTURE_WRAP_T, GL_CLAMP_TO_EDGE);
    (libs.gl_tex_image_2d)(
        GL_TEXTURE_2D,
        0,
        GL_RGBA as c_int,
        DEFAULT_WIDTH as c_int,
        DEFAULT_HEIGHT as c_int,
        0,
        GL_RGBA,
        GL_UNSIGNED_BYTE,
        ptr::null(),
    );
    (libs.gl_bind_texture)(GL_TEXTURE_2D, 0);

    (libs.gl_gen_framebuffers)(1, &mut fbo);
    (libs.gl_bind_framebuffer)(GL_FRAMEBUFFER, fbo);
    (libs.gl_framebuffer_texture_2d)(
        GL_FRAMEBUFFER,
        GL_COLOR_ATTACHMENT0,
        GL_TEXTURE_2D,
        color_tex,
        0,
    );
    (fbo, color_tex)
}

pub(super) struct SimLinuxGl {
    libs: &'static SimEglLibs,
    egl_display: EglDisplay,
    egl_context: EglContext,
    egl_surface: EglSurface,
    default_fbo: c_uint,
    color_tex: c_uint,
    depth_rbo: c_uint,
    stencil_rbo: c_uint,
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

            if (libs.egl_bind_api)(EGL_OPENGL_ES_API) == EGL_FALSE {
                return Err(DisplayError::Gl(format!(
                    "eglBindAPI(EGL_OPENGL_ES_API) failed (eglError=0x{:x})",
                    (libs.egl_get_error)()
                )));
            }

            // Path A (preferred): 800x480 EGL Pbuffer surface (default_framebuffer == 0!).
            // Path B (fallback): EGL_KHR_surfaceless_context (EGL_NO_SURFACE) + 800x480 FBO.
            let target = match Self::try_pbuffer_context(libs, egl_display, config) {
                Ok(t) => t,
                Err(pbuf_err) => Self::try_surfaceless_fbo_context(libs, egl_display, config)
                    .map_err(|fbo_err| {
                        DisplayError::Gl(format!(
                            "surfaceless EGL init failed (pbuffer: {pbuf_err}; fbo: {fbo_err})"
                        ))
                    })?,
            };

            (libs.gl_viewport)(0, 0, DEFAULT_WIDTH as c_int, DEFAULT_HEIGHT as c_int);

            let renderer_info = format!(
                "EGL {major}.{minor} (surfaceless) | {} | {} | {}",
                cstr_to_string((libs.gl_get_string)(GL_VENDOR)),
                cstr_to_string((libs.gl_get_string)(GL_RENDERER)),
                cstr_to_string((libs.gl_get_string)(GL_VERSION)),
            );

            display_guard.disarm();

            Ok(Self {
                libs,
                egl_display,
                egl_context: target.egl_context,
                egl_surface: target.egl_surface,
                default_fbo: target.default_fbo,
                color_tex: target.color_tex,
                depth_rbo: target.depth_rbo,
                stencil_rbo: target.stencil_rbo,
                shm_guest,
                shm_path: shm_path.to_path_buf(),
                readback_buf: vec![0u8; PIXEL_COUNT * 4],
                renderer_info,
                last_swap_instant: None,
                master_held: true,
            })
        }
    }

    unsafe fn try_pbuffer_context(
        libs: &SimEglLibs,
        egl_display: EglDisplay,
        config: GlConfig,
    ) -> Result<OffscreenTarget, String> {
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
        if (libs.egl_choose_config)(egl_display, cfg_attribs.as_ptr(), &mut cfg, 1, &mut num)
            == EGL_FALSE
            || num <= 0
            || cfg.is_null()
        {
            return Err(format!(
                "eglChooseConfig(PBUFFER) returned 0 configs (eglError=0x{:x})",
                (libs.egl_get_error)()
            ));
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
            return Err(format!(
                "eglCreatePbufferSurface(800x480) failed (eglError=0x{:x})",
                (libs.egl_get_error)()
            ));
        }

        let ctx_attribs: [i32; 3] = [EGL_CONTEXT_CLIENT_VERSION, 2, EGL_NONE];
        let ctx = (libs.egl_create_context)(egl_display, cfg, EGL_NO_CONTEXT, ctx_attribs.as_ptr());
        if ctx == EGL_NO_CONTEXT {
            let _ = (libs.egl_destroy_surface)(egl_display, surf);
            return Err(format!(
                "eglCreateContext(GLES2) failed (eglError=0x{:x})",
                (libs.egl_get_error)()
            ));
        }

        if (libs.egl_make_current)(egl_display, surf, surf, ctx) == EGL_FALSE {
            let _ = (libs.egl_destroy_context)(egl_display, ctx);
            let _ = (libs.egl_destroy_surface)(egl_display, surf);
            return Err(format!(
                "eglMakeCurrent(pbuffer) failed (eglError=0x{:x})",
                (libs.egl_get_error)()
            ));
        }
        Ok(OffscreenTarget {
            egl_context: ctx,
            egl_surface: surf,
            default_fbo: 0,
            color_tex: 0,
            depth_rbo: 0,
            stencil_rbo: 0,
        })
    }

    unsafe fn try_surfaceless_fbo_context(
        libs: &SimEglLibs,
        egl_display: EglDisplay,
        config: GlConfig,
    ) -> Result<OffscreenTarget, String> {
        let cfg_attribs: [i32; 11] = [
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
            EGL_NONE,
        ];
        let mut cfg: EglConfig = ptr::null_mut();
        let mut num: i32 = 0;
        if (libs.egl_choose_config)(egl_display, cfg_attribs.as_ptr(), &mut cfg, 1, &mut num)
            == EGL_FALSE
            || num <= 0
            || cfg.is_null()
        {
            return Err(format!(
                "eglChooseConfig(surfaceless) returned 0 configs (eglError=0x{:x})",
                (libs.egl_get_error)()
            ));
        }

        let ctx_attribs: [i32; 3] = [EGL_CONTEXT_CLIENT_VERSION, 2, EGL_NONE];
        let ctx = (libs.egl_create_context)(egl_display, cfg, EGL_NO_CONTEXT, ctx_attribs.as_ptr());
        if ctx == EGL_NO_CONTEXT {
            return Err(format!(
                "eglCreateContext(GLES2 surfaceless) failed (eglError=0x{:x})",
                (libs.egl_get_error)()
            ));
        }

        if (libs.egl_make_current)(egl_display, EGL_NO_SURFACE, EGL_NO_SURFACE, ctx) == EGL_FALSE {
            let _ = (libs.egl_destroy_context)(egl_display, ctx);
            return Err(format!(
                "eglMakeCurrent(EGL_NO_SURFACE) failed (eglError=0x{:x})",
                (libs.egl_get_error)()
            ));
        }

        let (fbo, color_tex) = create_fbo_color_target(libs);
        let (depth_rbo, stencil_rbo) = attach_fbo_depth_stencil(libs, config);

        let status = (libs.gl_check_framebuffer_status)(GL_FRAMEBUFFER);
        if status != GL_FRAMEBUFFER_COMPLETE {
            if stencil_rbo != 0 {
                (libs.gl_delete_renderbuffers)(1, &stencil_rbo);
            }
            if depth_rbo != 0 {
                (libs.gl_delete_renderbuffers)(1, &depth_rbo);
            }
            (libs.gl_delete_framebuffers)(1, &fbo);
            (libs.gl_delete_textures)(1, &color_tex);
            let _ = (libs.egl_make_current)(
                egl_display,
                EGL_NO_SURFACE,
                EGL_NO_SURFACE,
                EGL_NO_CONTEXT,
            );
            let _ = (libs.egl_destroy_context)(egl_display, ctx);
            return Err(format!(
                "surfaceless 800x480 FBO incomplete (status=0x{status:x})"
            ));
        }

        Ok(OffscreenTarget {
            egl_context: ctx,
            egl_surface: EGL_NO_SURFACE,
            default_fbo: fbo,
            color_tex,
            depth_rbo,
            stencil_rbo,
        })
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
        self.default_fbo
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
            let p = (self.libs.egl_get_proc_address)(cname);
            if !p.is_null() {
                return p;
            }
            libc::dlsym(self.libs.gles2_handle, cname) as *const c_void
        })
    }

    pub(super) fn make_current(&mut self) -> Result<(), DisplayError> {
        let ok = unsafe {
            (self.libs.egl_make_current)(
                self.egl_display,
                self.egl_surface,
                self.egl_surface,
                self.egl_context,
            )
        };
        if ok == EGL_FALSE {
            return Err(DisplayError::Gl(format!(
                "eglMakeCurrent(surfaceless) failed (eglError=0x{:x})",
                unsafe { (self.libs.egl_get_error)() }
            )));
        }
        unsafe {
            (self.libs.gl_bind_framebuffer)(GL_FRAMEBUFFER, self.default_fbo);
        }
        Ok(())
    }

    pub(super) fn present(&mut self) -> Result<SwapTelemetry, DisplayError> {
        if !self.master_held {
            return Err(DisplayError::MasterDropped);
        }
        let t0 = Instant::now();
        unsafe {
            (self.libs.gl_bind_framebuffer)(GL_FRAMEBUFFER, self.default_fbo);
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
            let _ = (self.libs.egl_make_current)(
                self.egl_display,
                self.egl_surface,
                self.egl_surface,
                self.egl_context,
            );
            if self.stencil_rbo != 0 {
                (self.libs.gl_delete_renderbuffers)(1, &self.stencil_rbo);
                self.stencil_rbo = 0;
            }
            if self.depth_rbo != 0 {
                (self.libs.gl_delete_renderbuffers)(1, &self.depth_rbo);
                self.depth_rbo = 0;
            }
            if self.default_fbo != 0 {
                (self.libs.gl_delete_framebuffers)(1, &self.default_fbo);
                self.default_fbo = 0;
            }
            if self.color_tex != 0 {
                (self.libs.gl_delete_textures)(1, &self.color_tex);
                self.color_tex = 0;
            }
            let _ = (self.libs.egl_make_current)(
                self.egl_display,
                EGL_NO_SURFACE,
                EGL_NO_SURFACE,
                EGL_NO_CONTEXT,
            );
            if self.egl_surface != EGL_NO_SURFACE {
                let _ = (self.libs.egl_destroy_surface)(self.egl_display, self.egl_surface);
                self.egl_surface = EGL_NO_SURFACE;
            }
            let _ = (self.libs.egl_destroy_context)(self.egl_display, self.egl_context);
            release_egl_display(self.libs, self.egl_display);
        }
    }
}
