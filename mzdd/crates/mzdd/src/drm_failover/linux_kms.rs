// SPDX-License-Identifier: GPL-3.0-or-later
//! Linux DRM/KMS dumb-buffer presentation and `camera.shm` read-only failover loop.

use super::drm_uapi::{
    drm_ioctl, mmap_drm_offset, DrmModeCardRes, DrmModeCreateDumb, DrmModeCrtc, DrmModeDestroyDumb,
    DrmModeFbCmd2, DrmModeGetConnector, DrmModeGetEncoder, DrmModeMapDumb, DrmModeModeInfo,
    DRM_FORMAT_XRGB8888, DRM_IOCTL_DROP_MASTER, DRM_IOCTL_MODE_ADDFB2, DRM_IOCTL_MODE_CREATE_DUMB,
    DRM_IOCTL_MODE_DESTROY_DUMB, DRM_IOCTL_MODE_GETCONNECTOR, DRM_IOCTL_MODE_GETENCODER,
    DRM_IOCTL_MODE_GETRESOURCES, DRM_IOCTL_MODE_MAP_DUMB, DRM_IOCTL_MODE_RMFB,
    DRM_IOCTL_MODE_SETCRTC, DRM_MODE_CONNECTED, DRM_MODE_CONNECTOR_LVDS,
};
use super::fb::{blit_cam_shm_to_xrgb8888, render_crash_recovery_banner, SCREEN_H, SCREEN_W};
use super::{decode_mode_byte, is_stopped, wait_stop, StopSignal};
use mzd_protocol::CAM_SHM_TOTAL_BYTES;
use mzdd_core::engine::DrmFailoverMode;
use std::fs::{self, File, OpenOptions};
use std::io;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::os::unix::io::{AsRawFd, RawFd};
use std::path::{Path, PathBuf};
use std::ptr;
use std::sync::atomic::{AtomicU32, AtomicU8, Ordering};
use std::time::Duration;

struct DumbBuf {
    handle: u32,
    fb_id: u32,
    pitch: usize,
    size: usize,
    map: *mut u32,
}

struct ProbedDrmCard {
    file: File,
    is_lvds: bool,
    conn_id: u32,
    crtc_id: u32,
    mode: DrmModeModeInfo,
}

struct ConnectorMatch {
    is_lvds: bool,
    conn_id: u32,
    crtc_id: u32,
    mode: DrmModeModeInfo,
}

struct FailoverKms {
    file: File,
    crtc_id: u32,
    conn_id: u32,
    mode: DrmModeModeInfo,
    bufs: [DumbBuf; 2],
    front: usize,
}

impl FailoverKms {
    fn open() -> Option<Self> {
        let mut found = None;
        let mut fallback = None;
        for idx in 0..8usize {
            let path = format!("/dev/dri/card{idx}");
            if let Some(card) = Self::probe_card(&path) {
                if card.is_lvds {
                    found = Some(card);
                    break;
                } else if fallback.is_none() {
                    fallback = Some(card);
                }
            }
        }
        let card = found.or(fallback)?;
        let fd = card.file.as_raw_fd();
        let b0 = Self::alloc_buf(fd)?;
        let Some(b1) = Self::alloc_buf(fd) else {
            Self::free_buf(fd, &b0);
            return None;
        };
        Some(Self {
            file: card.file,
            crtc_id: card.crtc_id,
            conn_id: card.conn_id,
            mode: card.mode,
            bufs: [b0, b1],
            front: 0,
        })
    }

    fn probe_card(path: &str) -> Option<ProbedDrmCard> {
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .custom_flags(libc::O_CLOEXEC | libc::O_NOFOLLOW)
            .open(path)
            .ok()?;
        let fd = file.as_raw_fd();
        let mut res = DrmModeCardRes::default();
        drm_ioctl(fd, DRM_IOCTL_MODE_GETRESOURCES, &mut res).ok()?;
        if res.count_connectors == 0 || res.count_crtcs == 0 {
            return None;
        }
        let mut crtcs = vec![0u32; res.count_crtcs as usize];
        let mut conns = vec![0u32; res.count_connectors as usize];
        let mut encs = vec![0u32; res.count_encoders.max(1) as usize];
        let mut fbs = vec![0u32; res.count_fbs.max(1) as usize];
        res.crtc_id_ptr = crtcs.as_mut_ptr() as u64;
        res.connector_id_ptr = conns.as_mut_ptr() as u64;
        res.encoder_id_ptr = encs.as_mut_ptr() as u64;
        res.fb_id_ptr = fbs.as_mut_ptr() as u64;
        drm_ioctl(fd, DRM_IOCTL_MODE_GETRESOURCES, &mut res).ok()?;

        let mut best = None;
        for &cid in &conns {
            let mut c = DrmModeGetConnector {
                connector_id: cid,
                ..Default::default()
            };
            if drm_ioctl(fd, DRM_IOCTL_MODE_GETCONNECTOR, &mut c).is_err()
                || c.connection != DRM_MODE_CONNECTED
                || c.count_modes == 0
            {
                continue;
            }
            let mut modes = vec![DrmModeModeInfo::default(); c.count_modes as usize];
            let mut c_encs = vec![0u32; c.count_encoders.max(1) as usize];
            let mut props = vec![0u32; c.count_props.max(1) as usize];
            let mut pvals = vec![0u64; c.count_props.max(1) as usize];
            c.modes_ptr = modes.as_mut_ptr() as u64;
            c.encoders_ptr = c_encs.as_mut_ptr() as u64;
            c.props_ptr = props.as_mut_ptr() as u64;
            c.prop_values_ptr = pvals.as_mut_ptr() as u64;
            if drm_ioctl(fd, DRM_IOCTL_MODE_GETCONNECTOR, &mut c).is_err() {
                continue;
            }
            let mut crtc_id = crtcs[0];
            if c.encoder_id != 0 {
                let mut e = DrmModeGetEncoder {
                    encoder_id: c.encoder_id,
                    ..Default::default()
                };
                if drm_ioctl(fd, DRM_IOCTL_MODE_GETENCODER, &mut e).is_ok() && e.crtc_id != 0 {
                    crtc_id = e.crtc_id;
                }
            }
            let is_lvds = c.connector_type == DRM_MODE_CONNECTOR_LVDS;
            best = Some(ConnectorMatch {
                is_lvds,
                conn_id: cid,
                crtc_id,
                mode: modes[0],
            });
            if is_lvds {
                break;
            }
        }
        let best = best?;
        Some(ProbedDrmCard {
            file,
            is_lvds: best.is_lvds,
            conn_id: best.conn_id,
            crtc_id: best.crtc_id,
            mode: best.mode,
        })
    }

    fn alloc_buf(fd: RawFd) -> Option<DumbBuf> {
        let mut create = DrmModeCreateDumb {
            width: SCREEN_W as u32,
            height: SCREEN_H as u32,
            bpp: 32,
            ..Default::default()
        };
        drm_ioctl(fd, DRM_IOCTL_MODE_CREATE_DUMB, &mut create).ok()?;
        let pitch = create.pitch as usize;
        let size = usize::try_from(create.size).ok()?;
        let min_size = pitch.checked_mul(SCREEN_H)?;
        if pitch < SCREEN_W * 4 || (pitch % 4) != 0 || size < min_size {
            let mut d = DrmModeDestroyDumb {
                handle: create.handle,
            };
            let _ = drm_ioctl(fd, DRM_IOCTL_MODE_DESTROY_DUMB, &mut d);
            return None;
        }

        let mut fb = DrmModeFbCmd2 {
            width: SCREEN_W as u32,
            height: SCREEN_H as u32,
            pixel_format: DRM_FORMAT_XRGB8888,
            handles: [create.handle, 0, 0, 0],
            pitches: [create.pitch, 0, 0, 0],
            ..Default::default()
        };
        if drm_ioctl(fd, DRM_IOCTL_MODE_ADDFB2, &mut fb).is_err() {
            let mut d = DrmModeDestroyDumb {
                handle: create.handle,
            };
            let _ = drm_ioctl(fd, DRM_IOCTL_MODE_DESTROY_DUMB, &mut d);
            return None;
        }
        let mut map_req = DrmModeMapDumb {
            handle: create.handle,
            ..Default::default()
        };
        if drm_ioctl(fd, DRM_IOCTL_MODE_MAP_DUMB, &mut map_req).is_err() {
            let mut rm = fb.fb_id;
            let _ = drm_ioctl(fd, DRM_IOCTL_MODE_RMFB, &mut rm);
            let mut d = DrmModeDestroyDumb {
                handle: create.handle,
            };
            let _ = drm_ioctl(fd, DRM_IOCTL_MODE_DESTROY_DUMB, &mut d);
            return None;
        }
        let ptr = unsafe { mmap_drm_offset(fd, size, map_req.offset) };
        if ptr == libc::MAP_FAILED {
            let mut rm = fb.fb_id;
            let _ = drm_ioctl(fd, DRM_IOCTL_MODE_RMFB, &mut rm);
            let mut d = DrmModeDestroyDumb {
                handle: create.handle,
            };
            let _ = drm_ioctl(fd, DRM_IOCTL_MODE_DESTROY_DUMB, &mut d);
            return None;
        }
        Some(DumbBuf {
            handle: create.handle,
            fb_id: fb.fb_id,
            pitch,
            size,
            map: ptr as *mut u32,
        })
    }

    fn free_buf(fd: RawFd, b: &DumbBuf) {
        unsafe {
            let _ = libc::munmap(b.map as *mut libc::c_void, b.size);
        }
        let mut rm = b.fb_id;
        let _ = drm_ioctl(fd, DRM_IOCTL_MODE_RMFB, &mut rm);
        let mut d = DrmModeDestroyDumb { handle: b.handle };
        let _ = drm_ioctl(fd, DRM_IOCTL_MODE_DESTROY_DUMB, &mut d);
    }

    fn present(&mut self, mode: DrmFailoverMode, cam_shm: Option<&[u8]>) -> io::Result<()> {
        let back = 1 - self.front;
        let buf = &self.bufs[back];
        let stride_px = buf.pitch / 4;
        let dst = unsafe { std::slice::from_raw_parts_mut(buf.map, stride_px * SCREEN_H) };

        match mode {
            DrmFailoverMode::ReverseCamera => {
                let painted =
                    cam_shm.is_some_and(|shm| blit_cam_shm_to_xrgb8888(shm, dst, stride_px));
                if !painted {
                    dst.fill(0);
                }
            }
            DrmFailoverMode::CrashLoopBanner { crashes } => {
                render_crash_recovery_banner(dst, stride_px, crashes);
            }
            DrmFailoverMode::Off | DrmFailoverMode::BootPrompt => {
                dst.fill(0);
            }
        }

        let conn = self.conn_id;
        let mut crtc = DrmModeCrtc {
            set_connectors_ptr: &conn as *const u32 as u64,
            count_connectors: 1,
            crtc_id: self.crtc_id,
            fb_id: buf.fb_id,
            mode_valid: 1,
            mode: self.mode,
            ..Default::default()
        };
        match drm_ioctl(self.file.as_raw_fd(), DRM_IOCTL_MODE_SETCRTC, &mut crtc) {
            Ok(()) => {
                self.front = back;
                Ok(())
            }
            Err(e) => Err(e),
        }
    }
}

impl Drop for FailoverKms {
    fn drop(&mut self) {
        let fd = self.file.as_raw_fd();
        Self::free_buf(fd, &self.bufs[0]);
        Self::free_buf(fd, &self.bufs[1]);
        unsafe {
            let _ = libc::ioctl(fd, DRM_IOCTL_DROP_MASTER as _);
        }
    }
}

struct CamShmMap {
    _file: File,
    path: PathBuf,
    ptr: *mut u8,
    dev: u64,
    ino: u64,
}

impl CamShmMap {
    /// Open `$MZD_RUN_DIR/camera.shm` read-only with `O_NOFOLLOW` + regular-file check.
    /// `CamShmHeader::demand` is driven solely by `mzdd`'s [`super::CamDemandDriver`] so
    /// `drm_failover` never clobbers `demand = 1` when handing DRM master back to a Guest.
    fn open(path: &Path) -> Option<Self> {
        let file = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
            .open(path)
            .ok()?;
        let meta = file.metadata().ok()?;
        if !meta.file_type().is_file() || (meta.len() as usize) < CAM_SHM_TOTAL_BYTES {
            return None;
        }
        let ptr = unsafe {
            libc::mmap(
                ptr::null_mut(),
                CAM_SHM_TOTAL_BYTES,
                libc::PROT_READ,
                libc::MAP_SHARED,
                file.as_raw_fd(),
                0,
            )
        };
        if ptr == libc::MAP_FAILED {
            eprintln!(
                "mzdd: WARNING: CamShmMap mmap({}) failed: {}",
                path.display(),
                io::Error::last_os_error()
            );
            return None;
        }
        Some(Self {
            _file: file,
            path: path.to_path_buf(),
            ptr: ptr as *mut u8,
            dev: meta.dev(),
            ino: meta.ino(),
        })
    }

    fn matches_current_inode(&self) -> bool {
        let Ok(meta) = fs::symlink_metadata(&self.path) else {
            return false;
        };
        meta.file_type().is_file()
            && (meta.len() as usize) >= CAM_SHM_TOTAL_BYTES
            && meta.dev() == self.dev
            && meta.ino() == self.ino
    }

    fn as_slice(&self) -> &[u8] {
        unsafe { std::slice::from_raw_parts(self.ptr as *const u8, CAM_SHM_TOTAL_BYTES) }
    }
}

impl Drop for CamShmMap {
    fn drop(&mut self) {
        unsafe {
            let _ = libc::munmap(self.ptr as *mut libc::c_void, CAM_SHM_TOTAL_BYTES);
        }
    }
}

pub(super) fn run_failover_loop(
    signal: &StopSignal,
    lvds_wake_gen: &AtomicU32,
    mode_atomic: &AtomicU8,
    cam_shm_path: &Path,
) {
    let mut kms: Option<FailoverKms> = None;
    let mut cam_map: Option<CamShmMap> = None;
    let mut tick: u32 = 0;
    let mut woke_this_kms = false;
    let mut open_fail_count: u64 = 0;
    let mut setcrtc_fail_count: u64 = 0;

    while !is_stopped(signal) {
        let mode = decode_mode_byte(mode_atomic.load(Ordering::Acquire));
        if mode == DrmFailoverMode::Off {
            break;
        }
        if kms.is_none() {
            kms = FailoverKms::open();
            woke_this_kms = false;
            if kms.is_none() {
                open_fail_count = open_fail_count.saturating_add(1);
                if open_fail_count == 1 || open_fail_count % 40 == 0 {
                    eprintln!(
                        "mzdd: WARNING: DRM failover KMS open failed (attempt={open_fail_count}, mode={mode:?}; retrying)"
                    );
                }
                if wait_stop(signal, Duration::from_millis(25)) {
                    break;
                }
                continue;
            }
            open_fail_count = 0;
        }

        let slice = if mode == DrmFailoverMode::ReverseCamera {
            // Re-open or refresh `/run/mzd/camera.shm` on late `mzd-cam` start or restart.
            if cam_map.is_none()
                || (tick % 15 == 0 && !cam_map.as_ref().unwrap().matches_current_inode())
            {
                cam_map = CamShmMap::open(cam_shm_path);
            }
            cam_map.as_ref().map(CamShmMap::as_slice)
        } else {
            None
        };
        tick = tick.wrapping_add(1);

        if let Some(ref mut k) = kms {
            match k.present(mode, slice) {
                Ok(()) => {
                    setcrtc_fail_count = 0;
                    if !woke_this_kms {
                        // First DRM_IOCTL_MODE_SETCRTC succeeded -> LVDS pixel clock is locked;
                        // signal `mzd-lvds` to send cold-wake + backlight PWM!
                        woke_this_kms = true;
                        lvds_wake_gen.fetch_add(1, Ordering::Release);
                    }
                }
                Err(e) => {
                    setcrtc_fail_count = setcrtc_fail_count.saturating_add(1);
                    if setcrtc_fail_count == 1 || setcrtc_fail_count % 30 == 0 {
                        eprintln!(
                            "mzdd: WARNING: DRM failover MODE_SETCRTC failed (attempt={setcrtc_fail_count}, mode={mode:?}): {e}"
                        );
                    }
                    // Lost DRM master transiently -> release & retry cleanly next tick.
                    kms = None;
                    woke_this_kms = false;
                }
            }
        }
        let sleep_ms = match mode {
            DrmFailoverMode::ReverseCamera => 33,
            DrmFailoverMode::CrashLoopBanner { .. }
            | DrmFailoverMode::BootPrompt
            | DrmFailoverMode::Off => 100,
        };
        if wait_stop(signal, Duration::from_millis(sleep_ms)) {
            break;
        }
    }
}
