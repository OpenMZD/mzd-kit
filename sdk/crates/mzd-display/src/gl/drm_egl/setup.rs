// SPDX-License-Identifier: GPL-3.0-or-later
//! DRM card discovery (shared pure-ioctl KMS probe) and GBM + EGL/GLES 2.0 initialization
//! for [`super::DrmEglDisplay`].

use super::super::egl_common::{
    EglConfig, EglContext, EglDisplay, EglSurface, EGL_ALPHA_SIZE, EGL_BLUE_SIZE,
    EGL_CONTEXT_CLIENT_VERSION, EGL_DEPTH_SIZE, EGL_FALSE, EGL_GREEN_SIZE, EGL_NONE,
    EGL_NO_CONTEXT, EGL_NO_DISPLAY, EGL_NO_SURFACE, EGL_OPENGL_ES2_BIT, EGL_OPENGL_ES_API,
    EGL_RED_SIZE, EGL_RENDERABLE_TYPE, EGL_STENCIL_SIZE, EGL_SURFACE_TYPE, GL_RENDERER, GL_VENDOR,
    GL_VERSION,
};
use super::super::util::cstr_to_string;
use super::super::GlConfig;
use super::atomic::discover_atomic_overlay;
use super::ffi::{
    load_platform_libs, GbmDevice, GbmSurface, PlatformLibs, EGL_NATIVE_VISUAL_ID,
    EGL_PLATFORM_GBM_KHR, EGL_WINDOW_BIT, GBM_BO_USE_RENDERING, GBM_BO_USE_SCANOUT,
    GBM_FORMAT_XRGB8888,
};
use super::DrmEglDisplay;
use crate::drm_common::{OverlayFlipState, PageFlipTracker, DRM_FORMAT_ARGB8888};
use crate::error::DisplayError;
use crate::linux_drm_uapi::{
    discover_kms_auto, drm_ioctl_noarg, drm_mode_getcrtc, open_kms_path, DiscoveredKms,
    DRM_IOCTL_SET_MASTER,
};
use core::ffi::c_int;
use std::os::unix::io::AsRawFd;
use std::path::Path;
use std::ptr;

struct EglHandles {
    display: EglDisplay,
    context: EglContext,
    surface: EglSurface,
    renderer_info: String,
}

unsafe fn choose_gbm_egl_config(
    libs: &PlatformLibs,
    egl_display: EglDisplay,
    config: GlConfig,
) -> Result<EglConfig, DisplayError> {
    let cfg_attribs: [i32; 17] = [
        EGL_SURFACE_TYPE,
        EGL_WINDOW_BIT,
        EGL_RENDERABLE_TYPE,
        EGL_OPENGL_ES2_BIT,
        EGL_RED_SIZE,
        8,
        EGL_GREEN_SIZE,
        8,
        EGL_BLUE_SIZE,
        8,
        EGL_ALPHA_SIZE,
        0,
        EGL_DEPTH_SIZE,
        i32::from(config.depth_bits),
        EGL_STENCIL_SIZE,
        i32::from(config.stencil_bits),
        EGL_NONE,
    ];

    let mut configs: [EglConfig; 128] = [ptr::null_mut(); 128];
    let mut num_configs: i32 = 0;
    if (libs.egl.core.choose_config)(
        egl_display,
        cfg_attribs.as_ptr(),
        configs.as_mut_ptr(),
        configs.len() as i32,
        &mut num_configs,
    ) == EGL_FALSE
        || num_configs <= 0
    {
        return Err(DisplayError::Gl(format!(
            "eglChooseConfig(GLES2 depth={} stencil={}) returned 0 configs (eglError=0x{:x})",
            config.depth_bits,
            config.stencil_bits,
            (libs.egl.core.get_error)()
        )));
    }

    let mut chosen_cfg = configs[0];
    let mut found_argb = None;
    let cfg_count = (num_configs as usize).min(configs.len());
    for &cfg in &configs[..cfg_count] {
        let mut visual_id: i32 = 0;
        if (libs.egl.get_config_attrib)(egl_display, cfg, EGL_NATIVE_VISUAL_ID, &mut visual_id)
            != EGL_FALSE
        {
            if visual_id as u32 == GBM_FORMAT_XRGB8888 {
                chosen_cfg = cfg;
                found_argb = None;
                break;
            } else if visual_id as u32 == DRM_FORMAT_ARGB8888 && found_argb.is_none() {
                found_argb = Some(cfg);
            }
        }
    }
    if let Some(argb_cfg) = found_argb {
        chosen_cfg = argb_cfg;
    }
    Ok(chosen_cfg)
}

unsafe fn init_egl_context(
    libs: &PlatformLibs,
    gbm_device: *mut GbmDevice,
    gbm_surface: *mut GbmSurface,
    config: GlConfig,
) -> Result<EglHandles, DisplayError> {
    let egl_display =
        (libs.egl.core.get_platform_display)(EGL_PLATFORM_GBM_KHR, gbm_device, ptr::null());
    if egl_display == EGL_NO_DISPLAY {
        return Err(DisplayError::Gl(format!(
            "eglGetPlatformDisplay(EGL_PLATFORM_GBM_KHR) failed (eglError=0x{:x})",
            (libs.egl.core.get_error)()
        )));
    }

    let mut major: i32 = 0;
    let mut minor: i32 = 0;
    if (libs.egl.core.initialize)(egl_display, &mut major, &mut minor) == EGL_FALSE {
        return Err(DisplayError::Gl(format!(
            "eglInitialize failed (eglError=0x{:x})",
            (libs.egl.core.get_error)()
        )));
    }

    if (libs.egl.core.bind_api)(EGL_OPENGL_ES_API) == EGL_FALSE {
        (libs.egl.core.terminate)(egl_display);
        return Err(DisplayError::Gl(format!(
            "eglBindAPI(EGL_OPENGL_ES_API) failed (eglError=0x{:x})",
            (libs.egl.core.get_error)()
        )));
    }

    let chosen_cfg = match choose_gbm_egl_config(libs, egl_display, config) {
        Ok(c) => c,
        Err(err) => {
            (libs.egl.core.terminate)(egl_display);
            return Err(err);
        }
    };

    let ctx_attribs: [i32; 3] = [EGL_CONTEXT_CLIENT_VERSION, 2, EGL_NONE];
    let egl_context = (libs.egl.core.create_context)(
        egl_display,
        chosen_cfg,
        EGL_NO_CONTEXT,
        ctx_attribs.as_ptr(),
    );
    if egl_context == EGL_NO_CONTEXT {
        (libs.egl.core.terminate)(egl_display);
        return Err(DisplayError::Gl(format!(
            "eglCreateContext(GLES2) failed (eglError=0x{:x})",
            (libs.egl.core.get_error)()
        )));
    }

    let egl_surface = (libs.egl.create_platform_window_surface)(
        egl_display,
        chosen_cfg,
        gbm_surface,
        ptr::null(),
    );
    if egl_surface == EGL_NO_SURFACE {
        (libs.egl.core.destroy_context)(egl_display, egl_context);
        (libs.egl.core.terminate)(egl_display);
        return Err(DisplayError::Gl(format!(
            "eglCreatePlatformWindowSurface(gbm_surface) failed (eglError=0x{:x})",
            (libs.egl.core.get_error)()
        )));
    }

    if (libs.egl.core.make_current)(egl_display, egl_surface, egl_surface, egl_context) == EGL_FALSE
    {
        (libs.egl.core.destroy_surface)(egl_display, egl_surface);
        (libs.egl.core.destroy_context)(egl_display, egl_context);
        (libs.egl.core.terminate)(egl_display);
        return Err(DisplayError::Gl(format!(
            "eglMakeCurrent failed (eglError=0x{:x})",
            (libs.egl.core.get_error)()
        )));
    }

    let renderer_info = format!(
        "EGL {major}.{minor} | {} | {} | {}",
        cstr_to_string((libs.gles2.get_string)(GL_VENDOR)),
        cstr_to_string((libs.gles2.get_string)(GL_RENDERER)),
        cstr_to_string((libs.gles2.get_string)(GL_VERSION)),
    );

    Ok(EglHandles {
        display: egl_display,
        context: egl_context,
        surface: egl_surface,
        renderer_info,
    })
}

impl DrmEglDisplay {
    pub(crate) fn open_auto(config: GlConfig) -> Result<Self, DisplayError> {
        let libs = load_platform_libs()?;
        Self::open_discovered(libs, discover_kms_auto()?, config)
    }

    pub(crate) fn open_path(card_path: &Path, config: GlConfig) -> Result<Self, DisplayError> {
        let libs = load_platform_libs()?;
        Self::open_discovered(libs, open_kms_path(card_path)?, config)
    }

    fn open_discovered(
        libs: &'static PlatformLibs,
        card: DiscoveredKms,
        config: GlConfig,
    ) -> Result<Self, DisplayError> {
        let fd = card.file.as_raw_fd();
        let width = u32::from(card.mode.hdisplay);
        let height = u32::from(card.mode.vdisplay);
        if width == 0 || height == 0 {
            return Err(DisplayError::Drm(format!(
                "invalid KMS mode {}x{} on {}",
                width,
                height,
                card.path.display()
            )));
        }

        // Probe kernel DRM master truthfully on open: `SET_MASTER` is a harmless no-op when
        // already held or acquires master if free, and returns EACCES/EBUSY without disturbing
        // Layer 1 when `mzdd` currently holds `DRM_FAILOVER` (e.g. cold-boot Reverse).
        let master_held = drm_ioctl_noarg(fd, DRM_IOCTL_SET_MASTER).is_ok();
        let saved_crtc = if master_held {
            drm_mode_getcrtc(fd, card.crtc_id)
        } else {
            None
        };

        let gbm_device = unsafe { (libs.gbm.create_device)(fd) };
        if gbm_device.is_null() {
            return Err(DisplayError::Gl(
                "gbm_create_device failed on DRM KMS fd".to_string(),
            ));
        }

        let gbm_surface = unsafe {
            (libs.gbm.surface_create)(
                gbm_device,
                width,
                height,
                GBM_FORMAT_XRGB8888,
                GBM_BO_USE_SCANOUT | GBM_BO_USE_RENDERING,
            )
        };
        if gbm_surface.is_null() {
            unsafe { (libs.gbm.device_destroy)(gbm_device) };
            return Err(DisplayError::Gl(format!(
                "gbm_surface_create({width}x{height}, XRGB8888, SCANOUT|RENDERING) failed"
            )));
        }

        let egl = match unsafe { init_egl_context(libs, gbm_device, gbm_surface, config) } {
            Ok(v) => v,
            Err(err) => {
                unsafe {
                    (libs.gbm.surface_destroy)(gbm_surface);
                    (libs.gbm.device_destroy)(gbm_device);
                }
                return Err(err);
            }
        };

        unsafe {
            (libs.gles2.viewport)(0, 0, width as c_int, height as c_int);
        }

        let atomic_overlay = discover_atomic_overlay(fd, card.crtc_idx);

        Ok(Self {
            libs,
            drm_file: card.file,
            gbm_device,
            gbm_surface,
            egl_display: egl.display,
            egl_context: egl.context,
            egl_surface: egl.surface,
            crtc_id: card.crtc_id,
            connector_id: card.conn_id,
            mode: card.mode,
            saved_crtc,
            flip_seq: 0,
            pending_flip_cookie: None,
            pending_vsync_us: None,
            flip_tracker: PageFlipTracker::new(),
            atomic_overlay,
            overlay_slots: Vec::new(),
            overlay_gem_handles: Vec::new(),
            overlay_flip: OverlayFlipState::new(),
            pending_submit_instant: None,
            last_vsync_us: None,
            last_swap_instant: None,
            modeset_done: false,
            master_held,
            width,
            height,
            card_path: card.path,
            renderer_info: egl.renderer_info,
        })
    }
}
