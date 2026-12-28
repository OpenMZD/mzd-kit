// SPDX-License-Identifier: GPL-3.0-or-later
//! DRM card discovery, KMS connector/mode selection, and GBM + EGL/GLES 2.0 initialization
//! for [`super::DrmEglDisplay`].

use super::super::util::cstr_to_string;
use super::super::GlConfig;
use super::atomic::discover_atomic_overlay;
use super::ffi::{
    drm_ioctl_noarg, load_platform_libs, DrmModeModeInfo, EglConfig, EglContext, EglDisplay,
    EglGetPlatformDisplayExtFn, EglSurface, GbmDevice, GbmSurface, PageFlipState, PlatformLibs,
    DRM_IOCTL_SET_MASTER, DRM_MODE_CONNECTED, DRM_MODE_CONNECTOR_LVDS, DRM_MODE_TYPE_PREFERRED,
    EGL_ALPHA_SIZE, EGL_BLUE_SIZE, EGL_CONTEXT_CLIENT_VERSION, EGL_DEPTH_SIZE, EGL_FALSE,
    EGL_GREEN_SIZE, EGL_NATIVE_VISUAL_ID, EGL_NONE, EGL_NO_CONTEXT, EGL_NO_DISPLAY, EGL_NO_SURFACE,
    EGL_OPENGL_ES2_BIT, EGL_OPENGL_ES_API, EGL_PLATFORM_GBM_KHR, EGL_RED_SIZE, EGL_RENDERABLE_TYPE,
    EGL_STENCIL_SIZE, EGL_SURFACE_TYPE, EGL_WINDOW_BIT, GBM_BO_USE_RENDERING, GBM_BO_USE_SCANOUT,
    GBM_FORMAT_XRGB8888, GL_RENDERER, GL_VENDOR, GL_VERSION,
};
use super::DrmEglDisplay;
use crate::drm_common::{
    env_drm_device, select_kms_card, DrmCardProbe, OverlayFlipState, PageFlipTracker,
    DRM_FORMAT_ARGB8888, KMS_DISCOVERY_POLL, KMS_DISCOVERY_TIMEOUT, MAX_DRM_CARD_SCAN,
};
use crate::error::DisplayError;
use core::ffi::{c_char, c_int, c_ulong};
use std::fs::{File, OpenOptions};
use std::os::unix::fs::OpenOptionsExt;
use std::os::unix::io::{AsRawFd, RawFd};
use std::path::{Path, PathBuf};
use std::ptr;
use std::thread;
use std::time::Instant;

struct DiscoveredCard {
    file: File,
    conn_id: u32,
    crtc_id: u32,
    crtc_idx: u32,
    mode: DrmModeModeInfo,
}

struct EglHandles {
    display: EglDisplay,
    context: EglContext,
    surface: EglSurface,
    renderer_info: String,
}

unsafe fn open_gbm_egl_display(
    libs: &PlatformLibs,
    gbm_device: *mut GbmDevice,
) -> Result<EglDisplay, DisplayError> {
    let egl_display = if let Some(get_plat) = libs.egl.get_platform_display {
        get_plat(EGL_PLATFORM_GBM_KHR, gbm_device, ptr::null())
    } else {
        let ext_ptr =
            (libs.egl.get_proc_address)(b"eglGetPlatformDisplayEXT\0".as_ptr() as *const c_char);
        if !ext_ptr.is_null() {
            let get_plat_ext: EglGetPlatformDisplayExtFn = core::mem::transmute(ext_ptr);
            get_plat_ext(EGL_PLATFORM_GBM_KHR, gbm_device, ptr::null())
        } else {
            (libs.egl.get_display)(gbm_device)
        }
    };
    if egl_display == EGL_NO_DISPLAY {
        return Err(DisplayError::Gl(format!(
            "eglGetPlatformDisplay(EGL_PLATFORM_GBM_KHR) failed (eglError=0x{:x})",
            (libs.egl.get_error)()
        )));
    }
    Ok(egl_display)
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
    if (libs.egl.choose_config)(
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
            (libs.egl.get_error)()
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
    let egl_display = open_gbm_egl_display(libs, gbm_device)?;

    let mut major: i32 = 0;
    let mut minor: i32 = 0;
    if (libs.egl.initialize)(egl_display, &mut major, &mut minor) == EGL_FALSE {
        return Err(DisplayError::Gl(format!(
            "eglInitialize failed (eglError=0x{:x})",
            (libs.egl.get_error)()
        )));
    }

    if (libs.egl.bind_api)(EGL_OPENGL_ES_API) == EGL_FALSE {
        (libs.egl.terminate)(egl_display);
        return Err(DisplayError::Gl(format!(
            "eglBindAPI(EGL_OPENGL_ES_API) failed (eglError=0x{:x})",
            (libs.egl.get_error)()
        )));
    }

    let chosen_cfg = match choose_gbm_egl_config(libs, egl_display, config) {
        Ok(c) => c,
        Err(err) => {
            (libs.egl.terminate)(egl_display);
            return Err(err);
        }
    };

    let ctx_attribs: [i32; 3] = [EGL_CONTEXT_CLIENT_VERSION, 2, EGL_NONE];
    let egl_context = (libs.egl.create_context)(
        egl_display,
        chosen_cfg,
        EGL_NO_CONTEXT,
        ctx_attribs.as_ptr(),
    );
    if egl_context == EGL_NO_CONTEXT {
        (libs.egl.terminate)(egl_display);
        return Err(DisplayError::Gl(format!(
            "eglCreateContext(GLES2) failed (eglError=0x{:x})",
            (libs.egl.get_error)()
        )));
    }

    let egl_surface = if let Some(create_plat) = libs.egl.create_platform_window_surface {
        create_plat(egl_display, chosen_cfg, gbm_surface, ptr::null())
    } else {
        (libs.egl.create_window_surface)(
            egl_display,
            chosen_cfg,
            gbm_surface as c_ulong,
            ptr::null(),
        )
    };
    if egl_surface == EGL_NO_SURFACE {
        (libs.egl.destroy_context)(egl_display, egl_context);
        (libs.egl.terminate)(egl_display);
        return Err(DisplayError::Gl(format!(
            "eglCreateWindowSurface(gbm_surface) failed (eglError=0x{:x})",
            (libs.egl.get_error)()
        )));
    }

    if (libs.egl.make_current)(egl_display, egl_surface, egl_surface, egl_context) == EGL_FALSE {
        (libs.egl.destroy_surface)(egl_display, egl_surface);
        (libs.egl.destroy_context)(egl_display, egl_context);
        (libs.egl.terminate)(egl_display);
        return Err(DisplayError::Gl(format!(
            "eglMakeCurrent failed (eglError=0x{:x})",
            (libs.egl.get_error)()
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

unsafe fn choose_crtc_for_connector(
    libs: &PlatformLibs,
    fd: RawFd,
    enc_id: u32,
    encs: &[u32],
    crtcs: &[u32],
) -> u32 {
    let pick_possible = |mask: u32| -> Option<u32> {
        crtcs
            .iter()
            .take(32)
            .enumerate()
            .find(|(idx, _)| (mask & (1u32 << idx)) != 0)
            .map(|(_, &cr)| cr)
    };

    if enc_id != 0 {
        let enc = (libs.drm.get_encoder)(fd, enc_id);
        if !enc.is_null() {
            let chosen = if (*enc).crtc_id != 0 {
                Some((*enc).crtc_id)
            } else {
                pick_possible((*enc).possible_crtcs)
            };
            (libs.drm.free_encoder)(enc);
            if let Some(cr) = chosen {
                return cr;
            }
        }
        return crtcs[0];
    }

    for &eid in encs {
        let enc = (libs.drm.get_encoder)(fd, eid);
        if enc.is_null() {
            continue;
        }
        let possible = (*enc).possible_crtcs;
        (libs.drm.free_encoder)(enc);
        if possible != 0 {
            return pick_possible(possible).unwrap_or(crtcs[0]);
        }
    }
    crtcs[0]
}

fn discover_mode(
    libs: &PlatformLibs,
    fd: RawFd,
) -> Result<(bool, u32, u32, u32, DrmModeModeInfo), DisplayError> {
    unsafe {
        let res = (libs.drm.get_resources)(fd);
        if res.is_null() {
            return Err(DisplayError::Drm(
                "drmModeGetResources returned NULL".to_string(),
            ));
        }
        let crtcs = if (*res).count_crtcs > 0 && !(*res).crtcs.is_null() {
            core::slice::from_raw_parts((*res).crtcs, (*res).count_crtcs as usize).to_vec()
        } else {
            Vec::new()
        };
        let connectors = if (*res).count_connectors > 0 && !(*res).connectors.is_null() {
            core::slice::from_raw_parts((*res).connectors, (*res).count_connectors as usize)
                .to_vec()
        } else {
            Vec::new()
        };
        (libs.drm.free_resources)(res);

        if crtcs.is_empty() || connectors.is_empty() {
            return Err(DisplayError::Drm(
                "DRM device exposes no CRTCs or connectors".to_string(),
            ));
        }

        let mut best: Option<(bool, u32, u32, u32, DrmModeModeInfo)> = None;
        for &cid in &connectors {
            let conn = (libs.drm.get_connector)(fd, cid);
            if conn.is_null() {
                continue;
            }
            let connected = (*conn).connection == DRM_MODE_CONNECTED && (*conn).count_modes > 0;
            if !connected || (*conn).modes.is_null() {
                (libs.drm.free_connector)(conn);
                continue;
            }

            let modes = core::slice::from_raw_parts((*conn).modes, (*conn).count_modes as usize);
            let chosen_mode = modes
                .iter()
                .find(|m| m.hdisplay == 800 && m.vdisplay == 480 && m.vrefresh >= 58)
                .or_else(|| {
                    modes
                        .iter()
                        .find(|m| m.hdisplay == 800 && m.vdisplay == 480)
                })
                .or_else(|| {
                    modes
                        .iter()
                        .find(|m| (m.type_ & DRM_MODE_TYPE_PREFERRED) != 0)
                })
                .copied()
                .unwrap_or(modes[0]);

            let encs = if (*conn).count_encoders > 0 && !(*conn).encoders.is_null() {
                core::slice::from_raw_parts((*conn).encoders, (*conn).count_encoders as usize)
            } else {
                &[]
            };
            let chosen_crtc = choose_crtc_for_connector(libs, fd, (*conn).encoder_id, encs, &crtcs);
            let is_lvds = (*conn).connector_type == DRM_MODE_CONNECTOR_LVDS;
            (libs.drm.free_connector)(conn);

            let crtc_idx = crtcs.iter().position(|&c| c == chosen_crtc).unwrap_or(0) as u32;
            let candidate = (is_lvds, cid, chosen_crtc, crtc_idx, chosen_mode);
            if is_lvds {
                best = Some(candidate);
                break;
            } else if best.is_none() {
                best = Some(candidate);
            }
        }

        best.ok_or_else(|| {
            DisplayError::Drm("no connected DRM display connector found".to_string())
        })
    }
}

impl DrmEglDisplay {
    pub(crate) fn open_auto(config: GlConfig) -> Result<Self, DisplayError> {
        let libs = load_platform_libs()?;
        if let Some(env_path) = env_drm_device() {
            if let Ok(disp) = Self::open_path_with_libs(libs, &env_path, config) {
                return Ok(disp);
            }
        }

        if !Path::new("/dev/dri").exists() {
            return Err(DisplayError::NoBackend(
                "neither $MZD_SIM_DISPLAY_SHM nor /dev/dri is present".to_string(),
            ));
        }

        let t0 = Instant::now();
        let mut last_err =
            String::from("no connected KMS DRM display card found (card indices 0..=7)");

        loop {
            let mut probes = Vec::with_capacity(MAX_DRM_CARD_SCAN);
            let mut details: [Option<DiscoveredCard>; MAX_DRM_CARD_SCAN] =
                std::array::from_fn(|_| None);

            for (idx, detail_slot) in details.iter_mut().enumerate() {
                let path = PathBuf::from(format!("/dev/dri/card{idx}"));
                let Ok(file) = OpenOptions::new()
                    .read(true)
                    .write(true)
                    .custom_flags(libc::O_CLOEXEC)
                    .open(&path)
                else {
                    continue;
                };
                match discover_mode(libs, file.as_raw_fd()) {
                    Ok((is_lvds, conn_id, crtc_id, crtc_idx, mode)) => {
                        probes.push(DrmCardProbe {
                            card_index: idx,
                            has_kms: true,
                            is_lvds,
                        });
                        *detail_slot = Some(DiscoveredCard {
                            file,
                            conn_id,
                            crtc_id,
                            crtc_idx,
                            mode,
                        });
                    }
                    Err(e) => {
                        probes.push(DrmCardProbe {
                            card_index: idx,
                            has_kms: false,
                            is_lvds: false,
                        });
                        last_err = format!("{}: {e}", path.display());
                    }
                }
            }

            if let Some(chosen_idx) = select_kms_card(&probes) {
                let path = PathBuf::from(format!("/dev/dri/card{chosen_idx}"));
                if let Some(card) = details[chosen_idx].take() {
                    // Close all other probed DRM fds before creating GBM/EGL on the selected card.
                    drop(details);
                    return Self::open_discovered(libs, path, card, config);
                }
                return Self::open_path_with_libs(libs, &path, config);
            }

            if t0.elapsed() >= KMS_DISCOVERY_TIMEOUT {
                return Err(DisplayError::NoBackend(format!(
                    "no connected KMS card across card0..={} after {} ms (last: {last_err})",
                    MAX_DRM_CARD_SCAN - 1,
                    t0.elapsed().as_millis()
                )));
            }
            thread::sleep(KMS_DISCOVERY_POLL);
        }
    }

    pub(crate) fn open_path(card_path: &Path, config: GlConfig) -> Result<Self, DisplayError> {
        let libs = load_platform_libs()?;
        Self::open_path_with_libs(libs, card_path, config)
    }

    fn open_path_with_libs(
        libs: &'static PlatformLibs,
        card_path: &Path,
        config: GlConfig,
    ) -> Result<Self, DisplayError> {
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .custom_flags(libc::O_CLOEXEC)
            .open(card_path)
            .map_err(|e| DisplayError::Drm(format!("open {} failed: {e}", card_path.display())))?;
        let (_is_lvds, conn_id, crtc_id, crtc_idx, mode) = discover_mode(libs, file.as_raw_fd())?;
        Self::open_discovered(
            libs,
            card_path.to_path_buf(),
            DiscoveredCard {
                file,
                conn_id,
                crtc_id,
                crtc_idx,
                mode,
            },
            config,
        )
    }

    fn open_discovered(
        libs: &'static PlatformLibs,
        card_path: PathBuf,
        card: DiscoveredCard,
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
                card_path.display()
            )));
        }

        // Probe kernel DRM master truthfully on open: `SET_MASTER` is a harmless no-op when
        // already held or acquires master if free, and returns EACCES/EBUSY without disturbing
        // Layer 1 when `mzdd` currently holds `DRM_FAILOVER` (e.g. cold-boot Reverse).
        let master_held = drm_ioctl_noarg(fd, DRM_IOCTL_SET_MASTER).is_ok();

        let saved_crtc = if master_held {
            unsafe { (libs.drm.get_crtc)(fd, card.crtc_id) }
        } else {
            ptr::null_mut()
        };

        let gbm_device = unsafe { (libs.gbm.create_device)(fd) };
        if gbm_device.is_null() {
            unsafe {
                if !saved_crtc.is_null() {
                    (libs.drm.free_crtc)(saved_crtc);
                }
            }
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
            unsafe {
                (libs.gbm.device_destroy)(gbm_device);
                if !saved_crtc.is_null() {
                    (libs.drm.free_crtc)(saved_crtc);
                }
            }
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
                    if !saved_crtc.is_null() {
                        (libs.drm.free_crtc)(saved_crtc);
                    }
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
            flip_state: Box::new(PageFlipState::default()),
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
            card_path,
            renderer_info: egl.renderer_info,
        })
    }
}
