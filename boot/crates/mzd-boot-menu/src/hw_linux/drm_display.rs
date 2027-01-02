// SPDX-License-Identifier: GPL-3.0-or-later
//! Pure-libc Linux DRM KMS dumb-buffer scanout (`800×480 XRGB8888`) and standalone
//! DRM/`/dev/fb0` display lifecycle management.

use super::gpio_lvds::{
    release_lvds_pwrdwn_gpio_best_effort, wake_lvds_backlight_write_only, LVDS_GMSL_SETTLE_MS,
};
#[cfg(target_env = "musl")]
use super::linux_ffi::mmap;
#[cfg(not(target_env = "musl"))]
use super::linux_ffi::mmap64;
use super::linux_ffi::{
    ioctl, munmap, DrmModeCardRes, DrmModeCreateDumb, DrmModeCrtc, DrmModeDestroyDumb,
    DrmModeFbCmd2, DrmModeGetConnector, DrmModeGetEncoder, DrmModeMapDumb, DrmModeModeInfo,
    DRM_FORMAT_XRGB8888, DRM_IOCTL_DROP_MASTER, DRM_IOCTL_MODE_ADDFB2, DRM_IOCTL_MODE_CREATE_DUMB,
    DRM_IOCTL_MODE_DESTROY_DUMB, DRM_IOCTL_MODE_GETCONNECTOR, DRM_IOCTL_MODE_GETENCODER,
    DRM_IOCTL_MODE_GETRESOURCES, DRM_IOCTL_MODE_MAP_DUMB, DRM_IOCTL_MODE_RMFB,
    DRM_IOCTL_MODE_SETCRTC, DRM_IOCTL_SET_MASTER, DRM_MODE_CONNECTED, DRM_MODE_CONNECTOR_LVDS,
    MAP_FAILED, MAP_SHARED, O_CLOEXEC, O_NOFOLLOW, PROT_READ, PROT_WRITE,
};
use super::rcu_umount::umount2_detach_best_effort;
use super::{MenuDisplayBackend, StandaloneMenuConfig};
use crate::render::{Canvas, SCREEN_H, SCREEN_W};
use std::ffi::c_void;
use std::fs::{self, File, OpenOptions};
use std::os::unix::fs::OpenOptionsExt;
use std::os::unix::io::{AsRawFd, RawFd};
use std::path::{Path, PathBuf};
use std::ptr;
use std::thread;
use std::time::{Duration, Instant};

struct ProbedCard {
    file: File,
    is_lvds: bool,
    conn_id: u32,
    crtc_id: u32,
    mode: DrmModeModeInfo,
}

struct AllocatedDumbFb {
    handle: u32,
    fb_id: u32,
    pitch: usize,
    size: usize,
}

/// Minimal pure-libc KMS dumb-buffer scanout (`800×480 XRGB8888`).
pub(super) struct DrmDumbDisplay {
    file: File,
    crtc_id: u32,
    conn_id: u32,
    mode: DrmModeModeInfo,
    handle: u32,
    fb_id: u32,
    pitch: usize,
    size: usize,
    map_ptr: *mut u8,
    modeset_done: bool,
    modeset_at: Option<Instant>,
}

impl DrmDumbDisplay {
    pub(super) fn open(preferred: Option<&Path>) -> Result<Self, String> {
        let candidates = Self::discover_candidates(preferred);
        let mut best: Option<ProbedCard> = None;
        for path in candidates {
            if let Some(found) = Self::probe_card(&path) {
                let is_lvds = found.is_lvds;
                best = Some(found);
                if is_lvds {
                    break;
                }
            }
        }
        let card = best.ok_or_else(|| {
            "no connected DRM KMS display found (is imx-drm ready / DRM master free?)".to_string()
        })?;

        let fd = card.file.as_raw_fd();
        // SAFETY: Valid DRM fd; acquiring DRM master for dumb-buffer scanout.
        if unsafe { ioctl(fd, DRM_IOCTL_SET_MASTER) } != 0 {
            eprintln!(
                "MZD_BOOT_DRM_WARN: DRM_IOCTL_SET_MASTER failed: {}",
                std::io::Error::last_os_error()
            );
        }

        let dumb = Self::allocate_dumb_fb(fd)?;
        let map_ptr = Self::map_dumb_buffer(fd, dumb.handle, dumb.fb_id, dumb.size)?;

        Ok(Self {
            file: card.file,
            crtc_id: card.crtc_id,
            conn_id: card.conn_id,
            mode: card.mode,
            handle: dumb.handle,
            fb_id: dumb.fb_id,
            pitch: dumb.pitch,
            size: dumb.size,
            map_ptr,
            modeset_done: false,
            modeset_at: None,
        })
    }

    fn discover_candidates(preferred: Option<&Path>) -> Vec<PathBuf> {
        if let Some(p) = preferred {
            return vec![p.to_path_buf()];
        }
        // Dynamically discover KMS nodes (prefer `imx-drm`, never hardcode card0!)
        let mut imx_nodes = Vec::new();
        let mut other_nodes = Vec::new();
        for idx in 0..8u8 {
            let dev = PathBuf::from(format!("/dev/dri/card{idx}"));
            if !dev.exists() {
                continue;
            }
            let uevent = format!("/sys/class/drm/card{idx}/device/uevent");
            if fs::read_to_string(&uevent)
                .map(|s| s.contains("imx-drm"))
                .unwrap_or(false)
            {
                imx_nodes.push(dev);
            } else {
                other_nodes.push(dev);
            }
        }
        imx_nodes.extend(other_nodes);
        imx_nodes
    }

    fn allocate_dumb_fb(fd: RawFd) -> Result<AllocatedDumbFb, String> {
        let mut create = DrmModeCreateDumb {
            width: SCREEN_W as u32,
            height: SCREEN_H as u32,
            bpp: 32,
            ..Default::default()
        };
        // SAFETY: Valid DRM fd and correctly sized UAPI struct.
        if unsafe { ioctl(fd, DRM_IOCTL_MODE_CREATE_DUMB, &mut create) } != 0 {
            return Err("DRM_IOCTL_MODE_CREATE_DUMB failed".to_string());
        }

        let pitch = create.pitch as usize;
        let size = create.size as usize;
        if pitch < SCREEN_W * 4 || (pitch % 4) != 0 || size < pitch * SCREEN_H {
            Self::destroy_dumb(fd, create.handle);
            return Err(format!(
                "invalid DRM dumb buffer geometry (pitch={pitch}, size={size})"
            ));
        }

        let mut fb = DrmModeFbCmd2 {
            width: SCREEN_W as u32,
            height: SCREEN_H as u32,
            pixel_format: DRM_FORMAT_XRGB8888,
            handles: [create.handle, 0, 0, 0],
            pitches: [create.pitch, 0, 0, 0],
            ..Default::default()
        };
        // SAFETY: Valid DRM fd and initialized DrmModeFbCmd2.
        if unsafe { ioctl(fd, DRM_IOCTL_MODE_ADDFB2, &mut fb) } != 0 {
            Self::destroy_dumb(fd, create.handle);
            return Err("DRM_IOCTL_MODE_ADDFB2 failed".to_string());
        }

        Ok(AllocatedDumbFb {
            handle: create.handle,
            fb_id: fb.fb_id,
            pitch,
            size,
        })
    }

    fn map_dumb_buffer(fd: RawFd, handle: u32, fb_id: u32, size: usize) -> Result<*mut u8, String> {
        let mut map_req = DrmModeMapDumb {
            handle,
            pad: 0,
            offset: 0,
        };
        // SAFETY: Valid DRM fd and handle.
        if unsafe { ioctl(fd, DRM_IOCTL_MODE_MAP_DUMB, &mut map_req) } != 0 {
            Self::rmfb_and_destroy_dumb(fd, fb_id, handle);
            return Err("DRM_IOCTL_MODE_MAP_DUMB failed".to_string());
        }

        // SAFETY: Valid GEM dumb offset passed as 64-bit off_t (critical on 32-bit ARMv7!).
        #[cfg(target_env = "musl")]
        let ptr = unsafe {
            mmap(
                ptr::null_mut(),
                size,
                PROT_READ | PROT_WRITE,
                MAP_SHARED,
                fd,
                map_req.offset as i64,
            )
        };
        #[cfg(not(target_env = "musl"))]
        let ptr = unsafe {
            mmap64(
                ptr::null_mut(),
                size,
                PROT_READ | PROT_WRITE,
                MAP_SHARED,
                fd,
                map_req.offset as i64,
            )
        };
        if ptr == MAP_FAILED {
            Self::rmfb_and_destroy_dumb(fd, fb_id, handle);
            return Err("mmap64 DRM dumb buffer failed".to_string());
        }
        Ok(ptr as *mut u8)
    }

    fn destroy_dumb(fd: RawFd, handle: u32) {
        let mut d = DrmModeDestroyDumb { handle };
        // SAFETY: Valid DRM fd and dumb handle allocated by DRM_IOCTL_MODE_CREATE_DUMB.
        unsafe {
            let _ = ioctl(fd, DRM_IOCTL_MODE_DESTROY_DUMB, &mut d);
        }
    }

    fn rmfb_and_destroy_dumb(fd: RawFd, mut fb_id: u32, handle: u32) {
        // SAFETY: Valid DRM fd, fb_id, and dumb handle.
        unsafe {
            let _ = ioctl(fd, DRM_IOCTL_MODE_RMFB, &mut fb_id);
        }
        Self::destroy_dumb(fd, handle);
    }

    pub(super) fn modeset_at(&self) -> Option<Instant> {
        self.modeset_at
    }

    fn resolve_connector_crtc(
        fd: RawFd,
        c: &DrmModeGetConnector,
        c_encs: &[u32],
        crtcs: &[u32],
    ) -> u32 {
        let mut crtc_id = crtcs[0];
        let enc_id = if c.encoder_id != 0 {
            c.encoder_id
        } else {
            c_encs[0]
        };
        if enc_id != 0 {
            let mut e = DrmModeGetEncoder {
                encoder_id: enc_id,
                ..Default::default()
            };
            // SAFETY: Valid DRM fd and initialized DrmModeGetEncoder struct.
            if unsafe { ioctl(fd, DRM_IOCTL_MODE_GETENCODER, &mut e) } == 0 {
                if e.crtc_id != 0 {
                    crtc_id = e.crtc_id;
                } else if e.possible_crtcs != 0 {
                    for (idx, &cand) in crtcs.iter().enumerate() {
                        if (e.possible_crtcs & (1u32 << idx)) != 0 {
                            crtc_id = cand;
                            break;
                        }
                    }
                }
            }
        }
        crtc_id
    }

    fn probe_card(path: &Path) -> Option<ProbedCard> {
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .custom_flags(O_NOFOLLOW | O_CLOEXEC)
            .open(path)
            .ok()?;
        let fd = file.as_raw_fd();
        let mut res = DrmModeCardRes::default();
        // SAFETY: Valid DRM fd and zero-initialized DrmModeCardRes query.
        if unsafe { ioctl(fd, DRM_IOCTL_MODE_GETRESOURCES, &mut res) } != 0
            || res.count_connectors == 0
            || res.count_crtcs == 0
        {
            return None;
        }
        let mut conns = vec![0u32; res.count_connectors as usize];
        let mut crtcs = vec![0u32; res.count_crtcs as usize];
        let mut encs = vec![0u32; res.count_encoders.max(1) as usize];
        let mut fbs = vec![0u32; res.count_fbs.max(1) as usize];
        res.connector_id_ptr = conns.as_mut_ptr() as u64;
        res.crtc_id_ptr = crtcs.as_mut_ptr() as u64;
        res.encoder_id_ptr = encs.as_mut_ptr() as u64;
        res.fb_id_ptr = fbs.as_mut_ptr() as u64;
        // SAFETY: Valid DRM fd and buffers sized to the counts returned by GETRESOURCES.
        if unsafe { ioctl(fd, DRM_IOCTL_MODE_GETRESOURCES, &mut res) } != 0 {
            return None;
        }

        let mut best: Option<(bool, u32, u32, DrmModeModeInfo)> = None;
        for &cid in &conns {
            let mut c = DrmModeGetConnector {
                connector_id: cid,
                ..Default::default()
            };
            // SAFETY: Valid DRM fd and connector query struct.
            if unsafe { ioctl(fd, DRM_IOCTL_MODE_GETCONNECTOR, &mut c) } != 0
                || c.connection != DRM_MODE_CONNECTED
                || c.count_modes == 0
            {
                continue;
            }
            let mut modes = vec![DrmModeModeInfo::default(); c.count_modes as usize];
            let mut c_encs = vec![0u32; c.count_encoders.max(1) as usize];
            let mut props = vec![0u32; c.count_props.max(1) as usize];
            let mut prop_vals = vec![0u64; c.count_props.max(1) as usize];
            c.modes_ptr = modes.as_mut_ptr() as u64;
            c.encoders_ptr = c_encs.as_mut_ptr() as u64;
            c.props_ptr = props.as_mut_ptr() as u64;
            c.prop_values_ptr = prop_vals.as_mut_ptr() as u64;
            // SAFETY: Valid DRM fd and connector buffers matching returned counts.
            if unsafe { ioctl(fd, DRM_IOCTL_MODE_GETCONNECTOR, &mut c) } != 0 {
                continue;
            }

            let crtc_id = Self::resolve_connector_crtc(fd, &c, &c_encs, &crtcs);
            let is_lvds = c.connector_type == DRM_MODE_CONNECTOR_LVDS;
            best = Some((is_lvds, cid, crtc_id, modes[0]));
            if is_lvds {
                break;
            }
        }
        let (is_lvds, conn_id, crtc_id, mode) = best?;
        Some(ProbedCard {
            file,
            is_lvds,
            conn_id,
            crtc_id,
            mode,
        })
    }

    pub(super) fn present(
        &mut self,
        canvas: &Canvas,
        wake_lvds_brightness: Option<u16>,
    ) -> Result<(), String> {
        let row_bytes = SCREEN_W * 4;
        for y in 0..SCREEN_H {
            let src = &canvas.pixels[y * SCREEN_W..(y + 1) * SCREEN_W];
            // SAFETY: `self.map_ptr` covers `self.size >= self.pitch * SCREEN_H` bytes.
            unsafe {
                let dst = self.map_ptr.add(y * self.pitch);
                ptr::copy_nonoverlapping(src.as_ptr() as *const u8, dst, row_bytes);
            }
        }
        if !self.modeset_done {
            let conn = self.conn_id;
            let mut crtc = DrmModeCrtc {
                set_connectors_ptr: (&conn as *const u32) as u64,
                count_connectors: 1,
                crtc_id: self.crtc_id,
                fb_id: self.fb_id,
                x: 0,
                y: 0,
                gamma_size: 0,
                mode_valid: 1,
                mode: self.mode,
            };
            // SAFETY: Valid DRM fd, connector pointer, and mode info.
            if unsafe { ioctl(self.file.as_raw_fd(), DRM_IOCTL_MODE_SETCRTC, &mut crtc) } != 0 {
                return Err("DRM_IOCTL_MODE_SETCRTC failed".to_string());
            }
            self.modeset_done = true;
            self.modeset_at = Some(Instant::now());
            if let Some(brightness) = wake_lvds_brightness {
                // Wait 100 ms for MAX9259 GMSL pixel-clock lock after IPU/LDB modeset reset
                // before firing HDCP-off + wake (prevents warm-kexec RGB HDCP confetti snow).
                thread::sleep(Duration::from_millis(LVDS_GMSL_SETTLE_MS));
                wake_lvds_backlight_write_only(brightness);
            }
        }
        Ok(())
    }
}

impl Drop for DrmDumbDisplay {
    fn drop(&mut self) {
        let fd = self.file.as_raw_fd();
        // SAFETY: Valid mapped pointer, fb_id, and dumb handle owned by self.
        unsafe {
            let _ = munmap(self.map_ptr as *mut c_void, self.size);
            let mut fb_id = self.fb_id;
            let _ = ioctl(fd, DRM_IOCTL_MODE_RMFB, &mut fb_id);
            let mut d = DrmModeDestroyDumb {
                handle: self.handle,
            };
            let _ = ioctl(fd, DRM_IOCTL_MODE_DESTROY_DUMB, &mut d);
            let _ = ioctl(fd, DRM_IOCTL_DROP_MASTER);
        }
    }
}

pub(super) struct StandaloneMenuGuard {
    pub(super) usb_mount_dir: Option<PathBuf>,
    pub(super) _drm_display: Option<DrmDumbDisplay>,
    pub(super) fb0_display: Option<crate::fbdev::Fb0Display>,
}

impl Drop for StandaloneMenuGuard {
    fn drop(&mut self) {
        if let Some(ref dir) = self.usb_mount_dir {
            umount2_detach_best_effort(dir);
        }
    }
}

pub(super) enum StandaloneDisplay {
    Drm(DrmDumbDisplay),
    Fb0 {
        display: crate::fbdev::Fb0Display,
        modeset_at: Option<Instant>,
    },
}

impl StandaloneDisplay {
    pub(super) fn open(
        cfg: &StandaloneMenuConfig,
        existing_fb0: Option<crate::fbdev::Fb0Display>,
    ) -> Result<Self, String> {
        match cfg.display_backend {
            MenuDisplayBackend::Drm => {
                Ok(Self::Drm(DrmDumbDisplay::open(cfg.drm_device.as_deref())?))
            }
            MenuDisplayBackend::Fb0 => {
                let disp = match existing_fb0 {
                    Some(d) if d.is_active() => d,
                    _ if cfg.lvds_already_awake => {
                        crate::fbdev::Fb0Display::attach_active_best_effort()
                    }
                    _ => crate::fbdev::Fb0Display::open_best_effort(),
                };
                if !disp.is_active() {
                    return Err(
                        "failed to open /dev/fb0 for Stage 2 menu (device absent or unsupported geometry)"
                            .to_string(),
                    );
                }
                Ok(Self::Fb0 {
                    display: disp,
                    modeset_at: None,
                })
            }
        }
    }

    pub(super) fn modeset_at(&self) -> Option<Instant> {
        match self {
            Self::Drm(d) => d.modeset_at(),
            Self::Fb0 { modeset_at, .. } => *modeset_at,
        }
    }

    pub(super) fn present(
        &mut self,
        canvas: &Canvas,
        wake_lvds_brightness: Option<u16>,
    ) -> Result<(), String> {
        match self {
            Self::Drm(d) => d.present(canvas, wake_lvds_brightness),
            Self::Fb0 {
                display,
                modeset_at,
            } => {
                display.present_canvas(canvas);
                if let Some(brightness) = wake_lvds_brightness {
                    if modeset_at.is_none() {
                        // Match silicon-proven Stock 3.0.35 IPU1/LDB clock settle + MAX9259
                        // `LVDS Powerdown` (`gpio148`) HIGH release + 100 ms GMSL lock before
                        // Pass 1 37 B wake.
                        thread::sleep(Duration::from_millis(120));
                        release_lvds_pwrdwn_gpio_best_effort();
                        thread::sleep(Duration::from_millis(LVDS_GMSL_SETTLE_MS));
                        wake_lvds_backlight_write_only(brightness);
                        *modeset_at = Some(Instant::now());
                    }
                }
                Ok(())
            }
        }
    }
}
