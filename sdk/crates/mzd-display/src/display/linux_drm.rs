// SPDX-License-Identifier: GPL-3.0-or-later
//! Pure `libc` Linux DRM/KMS double-buffered dumb-buffer display backend.

use super::linux_uapi::{
    drm_ioctl, drm_ioctl_noarg, mmap_drm_offset, DrmModeCardRes, DrmModeCreateDumb, DrmModeCrtc,
    DrmModeDestroyDumb, DrmModeFbCmd, DrmModeFbCmd2, DrmModeGetConnector, DrmModeGetEncoder,
    DrmModeMapDumb, DrmModeModeInfo, DRM_IOCTL_DROP_MASTER, DRM_IOCTL_MODE_ADDFB,
    DRM_IOCTL_MODE_ADDFB2, DRM_IOCTL_MODE_CREATE_DUMB, DRM_IOCTL_MODE_DESTROY_DUMB,
    DRM_IOCTL_MODE_GETCONNECTOR, DRM_IOCTL_MODE_GETCRTC, DRM_IOCTL_MODE_GETENCODER,
    DRM_IOCTL_MODE_GETRESOURCES, DRM_IOCTL_MODE_MAP_DUMB, DRM_IOCTL_MODE_RMFB,
    DRM_IOCTL_MODE_SETCRTC, DRM_IOCTL_SET_MASTER, DRM_MODE_CONNECTED, DRM_MODE_CONNECTOR_LVDS,
    DRM_MODE_TYPE_PREFERRED,
};
use crate::drm_common::{
    env_drm_device, select_kms_card, DrmCardProbe, DRM_FORMAT_XRGB8888, KMS_DISCOVERY_POLL,
    KMS_DISCOVERY_TIMEOUT, MAX_DRM_CARD_SCAN,
};
use crate::error::DisplayError;
use std::fs::{File, OpenOptions};
use std::io;
use std::os::unix::fs::OpenOptionsExt;
use std::os::unix::io::{AsRawFd, RawFd};
use std::path::{Path, PathBuf};
use std::thread;
use std::time::Instant;

struct DumbBuf {
    handle: u32,
    fb_id: u32,
    pitch: usize,
    size: usize,
    map: *mut u32,
}

struct DiscoveredCard {
    file: File,
    conn_id: u32,
    crtc_id: u32,
    mode: DrmModeModeInfo,
}

pub(super) struct DrmDumbDisplay {
    file: File,
    path: PathBuf,
    width: u32,
    height: u32,
    crtc_id: u32,
    conn_id: u32,
    mode: DrmModeModeInfo,
    saved_crtc: Option<DrmModeCrtc>,
    bufs: [DumbBuf; 2],
    front: usize,
    master_held: bool,
}

// SAFETY: `DrmDumbDisplay` owns its DRM master fd and private dumb-buffer mmap pointers.
unsafe impl Send for DrmDumbDisplay {}

impl DrmDumbDisplay {
    pub(super) fn open_auto() -> Result<Self, DisplayError> {
        if let Some(env_path) = env_drm_device() {
            if let Ok(disp) = Self::open_path(&env_path) {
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
                match Self::probe_kms_fd(file.as_raw_fd()) {
                    Ok((is_lvds, conn_id, crtc_id, mode)) => {
                        probes.push(DrmCardProbe {
                            card_index: idx,
                            has_kms: true,
                            is_lvds,
                        });
                        *detail_slot = Some(DiscoveredCard {
                            file,
                            conn_id,
                            crtc_id,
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
                    drop(details);
                    return Self::from_discovered(path, card);
                }
                return Self::open_path(&path);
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

    pub(super) fn open_path(path: &Path) -> Result<Self, DisplayError> {
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .custom_flags(libc::O_CLOEXEC)
            .open(path)
            .map_err(|e| DisplayError::Drm(format!("open {} failed: {e}", path.display())))?;
        let (_is_lvds, conn_id, crtc_id, mode) = Self::probe_kms_fd(file.as_raw_fd())?;
        Self::from_discovered(
            path.to_path_buf(),
            DiscoveredCard {
                file,
                conn_id,
                crtc_id,
                mode,
            },
        )
    }

    fn from_discovered(path: PathBuf, card: DiscoveredCard) -> Result<Self, DisplayError> {
        let fd = card.file.as_raw_fd();
        let width = u32::from(card.mode.hdisplay);
        let height = u32::from(card.mode.vdisplay);
        if width == 0 || height == 0 {
            return Err(DisplayError::Drm(format!(
                "invalid KMS mode {}x{} on {}",
                width,
                height,
                path.display()
            )));
        }

        // Probe kernel DRM master truthfully on open: `SET_MASTER` is a harmless no-op when
        // already held or acquires master if free, and returns EACCES/EBUSY without disturbing
        // Layer 1 when `mzdd` currently holds `DRM_FAILOVER` (e.g. cold-boot Reverse).
        let master_held = drm_ioctl_noarg(fd, DRM_IOCTL_SET_MASTER).is_ok();

        let mut saved = DrmModeCrtc {
            crtc_id: card.crtc_id,
            ..Default::default()
        };
        let saved_crtc = if master_held
            && drm_ioctl(fd, DRM_IOCTL_MODE_GETCRTC, &mut saved).is_ok()
            && saved.mode_valid != 0
            && saved.fb_id != 0
        {
            Some(saved)
        } else {
            None
        };

        let b0 = Self::alloc_buf(fd, width, height)?;
        let b1 = match Self::alloc_buf(fd, width, height) {
            Ok(b) => b,
            Err(e) => {
                Self::free_buf(fd, &b0);
                return Err(e);
            }
        };

        Ok(Self {
            file: card.file,
            path,
            width,
            height,
            crtc_id: card.crtc_id,
            conn_id: card.conn_id,
            mode: card.mode,
            saved_crtc,
            bufs: [b0, b1],
            front: 0,
            master_held,
        })
    }

    fn probe_kms_fd(fd: RawFd) -> Result<(bool, u32, u32, DrmModeModeInfo), DisplayError> {
        let mut res = DrmModeCardRes::default();
        drm_ioctl(fd, DRM_IOCTL_MODE_GETRESOURCES, &mut res)
            .map_err(|e| DisplayError::Drm(format!("GETRESOURCES failed: {e}")))?;
        if res.count_connectors == 0 || res.count_crtcs == 0 {
            return Err(DisplayError::Drm(
                "DRM device exposes no connectors or CRTCs".to_string(),
            ));
        }
        let mut crtcs = vec![0u32; res.count_crtcs as usize];
        let mut conns = vec![0u32; res.count_connectors as usize];
        let mut encs = vec![0u32; res.count_encoders.max(1) as usize];
        let mut fbs = vec![0u32; res.count_fbs.max(1) as usize];
        res.crtc_id_ptr = crtcs.as_mut_ptr() as u64;
        res.connector_id_ptr = conns.as_mut_ptr() as u64;
        res.encoder_id_ptr = encs.as_mut_ptr() as u64;
        res.fb_id_ptr = fbs.as_mut_ptr() as u64;
        drm_ioctl(fd, DRM_IOCTL_MODE_GETRESOURCES, &mut res)
            .map_err(|e| DisplayError::Drm(format!("GETRESOURCES(arrays) failed: {e}")))?;

        let n_crtcs = (res.count_crtcs as usize).min(crtcs.len());
        let n_conns = (res.count_connectors as usize).min(conns.len());
        let crtcs = &crtcs[..n_crtcs];
        let conns = &conns[..n_conns];
        if crtcs.is_empty() || conns.is_empty() {
            return Err(DisplayError::Drm(
                "DRM device returned empty CRTCs or connectors".to_string(),
            ));
        }

        let mut best: Option<(bool, u32, u32, DrmModeModeInfo)> = None;
        for &cid in conns {
            let Some(candidate) = Self::probe_connector(fd, cid, crtcs) else {
                continue;
            };
            if candidate.0 {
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

    fn probe_connector(
        fd: RawFd,
        cid: u32,
        crtcs: &[u32],
    ) -> Option<(bool, u32, u32, DrmModeModeInfo)> {
        let mut c = DrmModeGetConnector {
            connector_id: cid,
            ..Default::default()
        };
        if drm_ioctl(fd, DRM_IOCTL_MODE_GETCONNECTOR, &mut c).is_err()
            || c.connection != DRM_MODE_CONNECTED
            || c.count_modes == 0
        {
            return None;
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
            return None;
        }
        let n_modes = (c.count_modes as usize).min(modes.len());
        if n_modes == 0 {
            return None;
        }
        let modes = &modes[..n_modes];

        // Prefer native 800x480@60 LVDS mode, then 800x480, then preferred flag, else first.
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

        let n_encs = (c.count_encoders as usize).min(c_encs.len());
        let crtc_id = Self::choose_crtc_for_connector(fd, c.encoder_id, &c_encs[..n_encs], crtcs);
        let is_lvds = c.connector_type == DRM_MODE_CONNECTOR_LVDS;
        Some((is_lvds, cid, crtc_id, chosen_mode))
    }

    fn choose_crtc_for_connector(fd: RawFd, encoder_id: u32, c_encs: &[u32], crtcs: &[u32]) -> u32 {
        let pick_possible = |mask: u32| -> Option<u32> {
            crtcs
                .iter()
                .take(32)
                .enumerate()
                .find(|(idx, _)| (mask & (1u32 << idx)) != 0)
                .map(|(_, &cr)| cr)
        };

        if encoder_id != 0 {
            let mut e = DrmModeGetEncoder {
                encoder_id,
                ..Default::default()
            };
            if drm_ioctl(fd, DRM_IOCTL_MODE_GETENCODER, &mut e).is_ok() {
                if e.crtc_id != 0 {
                    return e.crtc_id;
                }
                if let Some(cr) = pick_possible(e.possible_crtcs) {
                    return cr;
                }
            }
            return crtcs[0];
        }

        for &eid in c_encs {
            let mut e = DrmModeGetEncoder {
                encoder_id: eid,
                ..Default::default()
            };
            if drm_ioctl(fd, DRM_IOCTL_MODE_GETENCODER, &mut e).is_ok() && e.possible_crtcs != 0 {
                return pick_possible(e.possible_crtcs).unwrap_or(crtcs[0]);
            }
        }
        crtcs[0]
    }

    fn alloc_buf(fd: RawFd, width: u32, height: u32) -> Result<DumbBuf, DisplayError> {
        let w = width as usize;
        let h = height as usize;
        let mut create = DrmModeCreateDumb {
            width,
            height,
            bpp: 32,
            ..Default::default()
        };
        drm_ioctl(fd, DRM_IOCTL_MODE_CREATE_DUMB, &mut create)
            .map_err(|e| DisplayError::Drm(format!("CREATE_DUMB({width}x{height}) failed: {e}")))?;

        let destroy_handle = |handle: u32| {
            let mut d = DrmModeDestroyDumb { handle };
            let _ = drm_ioctl(fd, DRM_IOCTL_MODE_DESTROY_DUMB, &mut d);
        };

        let pitch = create.pitch as usize;
        let size = usize::try_from(create.size).map_err(|_| {
            destroy_handle(create.handle);
            DisplayError::Drm("dumb buffer size overflows usize".to_string())
        })?;
        let Some(min_row) = w.checked_mul(4) else {
            destroy_handle(create.handle);
            return Err(DisplayError::Drm(
                "dumb buffer row width overflow".to_string(),
            ));
        };
        let Some(min_size) = pitch.checked_mul(h) else {
            destroy_handle(create.handle);
            return Err(DisplayError::Drm("dumb buffer size overflow".to_string()));
        };
        if pitch < min_row || (pitch % 4) != 0 || size < min_size {
            destroy_handle(create.handle);
            return Err(DisplayError::Drm(format!(
                "invalid dumb buffer geometry: pitch={pitch} size={size} for {width}x{height}"
            )));
        }

        let mut fb2 = DrmModeFbCmd2 {
            width,
            height,
            pixel_format: DRM_FORMAT_XRGB8888,
            handles: [create.handle, 0, 0, 0],
            pitches: [create.pitch, 0, 0, 0],
            ..Default::default()
        };
        let fb_id = if drm_ioctl(fd, DRM_IOCTL_MODE_ADDFB2, &mut fb2).is_ok() {
            fb2.fb_id
        } else {
            let mut fb1 = DrmModeFbCmd {
                width,
                height,
                pitch: create.pitch,
                bpp: 32,
                depth: 24,
                handle: create.handle,
                ..Default::default()
            };
            if let Err(e) = drm_ioctl(fd, DRM_IOCTL_MODE_ADDFB, &mut fb1) {
                destroy_handle(create.handle);
                return Err(DisplayError::Drm(format!("ADDFB2 and ADDFB failed: {e}")));
            }
            fb1.fb_id
        };

        let mut map_req = DrmModeMapDumb {
            handle: create.handle,
            ..Default::default()
        };
        if let Err(e) = drm_ioctl(fd, DRM_IOCTL_MODE_MAP_DUMB, &mut map_req) {
            let mut rm = fb_id;
            let _ = drm_ioctl(fd, DRM_IOCTL_MODE_RMFB, &mut rm);
            destroy_handle(create.handle);
            return Err(DisplayError::Drm(format!("MAP_DUMB failed: {e}")));
        }

        // SAFETY: `fd` is an open DRM device node and `map_req.offset`/`size` come from DRM.
        let ptr = unsafe { mmap_drm_offset(fd, size, map_req.offset) };
        if ptr == libc::MAP_FAILED {
            let err = io::Error::last_os_error();
            let mut rm = fb_id;
            let _ = drm_ioctl(fd, DRM_IOCTL_MODE_RMFB, &mut rm);
            destroy_handle(create.handle);
            return Err(DisplayError::Drm(format!("mmap dumb buffer failed: {err}")));
        }

        Ok(DumbBuf {
            handle: create.handle,
            fb_id,
            pitch,
            size,
            map: ptr as *mut u32,
        })
    }

    fn free_buf(fd: RawFd, b: &DumbBuf) {
        // SAFETY: `b.map` was returned by `mmap_drm_offset` with length `b.size`.
        unsafe {
            let _ = libc::munmap(b.map as *mut libc::c_void, b.size);
        }
        let mut rm = b.fb_id;
        let _ = drm_ioctl(fd, DRM_IOCTL_MODE_RMFB, &mut rm);
        let mut d = DrmModeDestroyDumb { handle: b.handle };
        let _ = drm_ioctl(fd, DRM_IOCTL_MODE_DESTROY_DUMB, &mut d);
    }

    #[inline]
    pub(super) fn width(&self) -> u32 {
        self.width
    }

    #[inline]
    pub(super) fn height(&self) -> u32 {
        self.height
    }

    #[inline]
    pub(super) fn path(&self) -> &Path {
        &self.path
    }

    #[inline]
    pub(super) fn is_master(&self) -> bool {
        self.master_held
    }

    #[inline]
    pub(super) fn drm_fd(&self) -> RawFd {
        self.file.as_raw_fd()
    }

    pub(super) fn present_xrgb8888(&mut self, pixels: &[u32]) -> Result<(), DisplayError> {
        if !self.master_held {
            return Err(DisplayError::MasterDropped);
        }
        let w = self.width as usize;
        let h = self.height as usize;
        let back = 1 - self.front;
        let buf = &self.bufs[back];
        let stride_px = buf.pitch / 4;
        // SAFETY: `buf.map` is mapped for at least `pitch * h` bytes and `pitch % 4 == 0`.
        let dst = unsafe { std::slice::from_raw_parts_mut(buf.map, stride_px * h) };
        if stride_px == w {
            dst[..w * h].copy_from_slice(pixels);
        } else {
            for y in 0..h {
                dst[y * stride_px..y * stride_px + w].copy_from_slice(&pixels[y * w..(y + 1) * w]);
            }
        }
        self.set_crtc_and_flip(back)
    }

    pub(super) fn present_rgba8888(&mut self, bytes: &[u8]) -> Result<(), DisplayError> {
        if !self.master_held {
            return Err(DisplayError::MasterDropped);
        }
        let w = self.width as usize;
        let h = self.height as usize;
        let back = 1 - self.front;
        let buf = &self.bufs[back];
        let stride_px = buf.pitch / 4;
        // SAFETY: `buf.map` is mapped for at least `pitch * h` bytes and `pitch % 4 == 0`.
        let dst = unsafe { std::slice::from_raw_parts_mut(buf.map, stride_px * h) };
        for y in 0..h {
            let src_row = &bytes[y * w * 4..(y + 1) * w * 4];
            let dst_row = &mut dst[y * stride_px..y * stride_px + w];
            for (px, rgba) in dst_row.iter_mut().zip(src_row.chunks_exact(4)) {
                *px = (u32::from(rgba[0]) << 16) | (u32::from(rgba[1]) << 8) | u32::from(rgba[2]);
            }
        }
        self.set_crtc_and_flip(back)
    }

    fn set_crtc_and_flip(&mut self, back: usize) -> Result<(), DisplayError> {
        let conn = self.conn_id;
        let mut crtc = DrmModeCrtc {
            set_connectors_ptr: &conn as *const u32 as u64,
            count_connectors: 1,
            crtc_id: self.crtc_id,
            fb_id: self.bufs[back].fb_id,
            mode_valid: 1,
            mode: self.mode,
            ..Default::default()
        };
        drm_ioctl(self.file.as_raw_fd(), DRM_IOCTL_MODE_SETCRTC, &mut crtc).map_err(|e| {
            DisplayError::Drm(format!(
                "DRM_IOCTL_MODE_SETCRTC(crtc={}, fb={}) failed: {e}",
                self.crtc_id, self.bufs[back].fb_id
            ))
        })?;
        self.front = back;
        Ok(())
    }

    pub(super) fn drop_master(&mut self) -> Result<(), DisplayError> {
        if !self.master_held {
            return Ok(());
        }
        drm_ioctl_noarg(self.file.as_raw_fd(), DRM_IOCTL_DROP_MASTER)
            .map_err(|e| DisplayError::Drm(format!("DRM_IOCTL_DROP_MASTER failed: {e}")))?;
        self.master_held = false;
        Ok(())
    }

    pub(super) fn reclaim_master(&mut self) -> Result<(), DisplayError> {
        if self.master_held {
            return Ok(());
        }
        drm_ioctl_noarg(self.file.as_raw_fd(), DRM_IOCTL_SET_MASTER)
            .map_err(|e| DisplayError::Drm(format!("DRM_IOCTL_SET_MASTER failed: {e}")))?;
        self.master_held = true;
        Ok(())
    }
}

impl Drop for DrmDumbDisplay {
    fn drop(&mut self) {
        let fd = self.file.as_raw_fd();
        if self.master_held {
            if let Some(mut saved) = self.saved_crtc.take() {
                let conn = self.conn_id;
                saved.set_connectors_ptr = &conn as *const u32 as u64;
                saved.count_connectors = 1;
                let _ = drm_ioctl(fd, DRM_IOCTL_MODE_SETCRTC, &mut saved);
            }
        }
        Self::free_buf(fd, &self.bufs[0]);
        Self::free_buf(fd, &self.bufs[1]);
        if self.master_held {
            let _ = drm_ioctl_noarg(fd, DRM_IOCTL_DROP_MASTER);
        }
    }
}
