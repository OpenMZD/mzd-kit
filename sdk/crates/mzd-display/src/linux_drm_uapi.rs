// SPDX-License-Identifier: GPL-3.0-or-later
//! Shared pure-`libc` Linux DRM/KMS UAPI ioctl constants, `#[repr(C)]` structs, KMS card/mode
//! discovery (`card0..=card7`, preferring LVDS `800×480 @ 60 Hz`), and page-flip event helpers.

use crate::drm_common::{
    env_drm_device, select_kms_card, DrmCardProbe, KMS_DISCOVERY_POLL, KMS_DISCOVERY_TIMEOUT,
    MAX_DRM_CARD_SCAN,
};
use crate::error::DisplayError;
use std::fs::{File, OpenOptions};
use std::io;
use std::mem::size_of;
use std::os::unix::fs::OpenOptionsExt;
use std::os::unix::io::{AsRawFd, RawFd};
use std::path::{Path, PathBuf};
use std::ptr;
use std::thread;
use std::time::Instant;

// Exact Linux UAPI DRM ioctl numbers (verified against armhf & aarch64 <drm/drm.h> & <drm/drm_mode.h>).
pub(crate) const DRM_IOCTL_SET_MASTER: libc::c_ulong = 0x0000_641e;
pub(crate) const DRM_IOCTL_DROP_MASTER: libc::c_ulong = 0x0000_641f;
pub(crate) const DRM_IOCTL_MODE_GETRESOURCES: libc::c_ulong = 0xc040_64a0;
pub(crate) const DRM_IOCTL_MODE_GETCRTC: libc::c_ulong = 0xc068_64a1;
pub(crate) const DRM_IOCTL_MODE_SETCRTC: libc::c_ulong = 0xc068_64a2;
pub(crate) const DRM_IOCTL_MODE_GETENCODER: libc::c_ulong = 0xc014_64a6;
pub(crate) const DRM_IOCTL_MODE_GETCONNECTOR: libc::c_ulong = 0xc050_64a7;
pub(crate) const DRM_IOCTL_MODE_RMFB: libc::c_ulong = 0xc004_64af;
#[cfg(feature = "gl")]
pub(crate) const DRM_IOCTL_MODE_PAGE_FLIP: libc::c_ulong = 0xc018_64b0;
pub(crate) const DRM_IOCTL_MODE_CREATE_DUMB: libc::c_ulong = 0xc020_64b2;
pub(crate) const DRM_IOCTL_MODE_MAP_DUMB: libc::c_ulong = 0xc010_64b3;
pub(crate) const DRM_IOCTL_MODE_DESTROY_DUMB: libc::c_ulong = 0xc004_64b4;
pub(crate) const DRM_IOCTL_MODE_ADDFB2: libc::c_ulong = 0xc068_64b8;

pub(crate) const DRM_MODE_CONNECTED: u32 = 1;
pub(crate) const DRM_MODE_CONNECTOR_LVDS: u32 = 7;
pub(crate) const DRM_MODE_TYPE_PREFERRED: u32 = 1 << 3;
#[cfg(feature = "gl")]
pub(crate) const DRM_MODE_PAGE_FLIP_EVENT: u32 = 0x01;
#[cfg(feature = "gl")]
pub(crate) const DRM_EVENT_FLIP_COMPLETE: u32 = 0x02;

#[repr(C)]
#[derive(Default)]
pub(crate) struct DrmModeCardRes {
    pub(crate) fb_id_ptr: u64,
    pub(crate) crtc_id_ptr: u64,
    pub(crate) connector_id_ptr: u64,
    pub(crate) encoder_id_ptr: u64,
    pub(crate) count_fbs: u32,
    pub(crate) count_crtcs: u32,
    pub(crate) count_connectors: u32,
    pub(crate) count_encoders: u32,
    pub(crate) min_width: u32,
    pub(crate) max_width: u32,
    pub(crate) min_height: u32,
    pub(crate) max_height: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub(crate) struct DrmModeModeInfo {
    pub(crate) clock: u32,
    pub(crate) hdisplay: u16,
    pub(crate) hsync_start: u16,
    pub(crate) hsync_end: u16,
    pub(crate) htotal: u16,
    pub(crate) hskew: u16,
    pub(crate) vdisplay: u16,
    pub(crate) vsync_start: u16,
    pub(crate) vsync_end: u16,
    pub(crate) vtotal: u16,
    pub(crate) vscan: u16,
    pub(crate) vrefresh: u32,
    pub(crate) flags: u32,
    pub(crate) type_: u32,
    pub(crate) name: [u8; 32],
}

impl Default for DrmModeModeInfo {
    fn default() -> Self {
        // SAFETY: `DrmModeModeInfo` is a plain `#[repr(C)]` POD struct of integer fields.
        unsafe { std::mem::zeroed() }
    }
}

#[repr(C)]
#[derive(Default)]
pub(crate) struct DrmModeGetConnector {
    pub(crate) encoders_ptr: u64,
    pub(crate) modes_ptr: u64,
    pub(crate) props_ptr: u64,
    pub(crate) prop_values_ptr: u64,
    pub(crate) count_modes: u32,
    pub(crate) count_props: u32,
    pub(crate) count_encoders: u32,
    pub(crate) encoder_id: u32,
    pub(crate) connector_id: u32,
    pub(crate) connector_type: u32,
    pub(crate) connector_type_id: u32,
    pub(crate) connection: u32,
    pub(crate) mm_width: u32,
    pub(crate) mm_height: u32,
    pub(crate) subpixel: u32,
    pub(crate) pad: u32,
}

#[repr(C)]
#[derive(Default)]
pub(crate) struct DrmModeGetEncoder {
    pub(crate) encoder_id: u32,
    pub(crate) encoder_type: u32,
    pub(crate) crtc_id: u32,
    pub(crate) possible_crtcs: u32,
    pub(crate) possible_clones: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub(crate) struct DrmModeCrtc {
    pub(crate) set_connectors_ptr: u64,
    pub(crate) count_connectors: u32,
    pub(crate) crtc_id: u32,
    pub(crate) fb_id: u32,
    pub(crate) x: u32,
    pub(crate) y: u32,
    pub(crate) gamma_size: u32,
    pub(crate) mode_valid: u32,
    pub(crate) mode: DrmModeModeInfo,
}

#[repr(C)]
#[derive(Default)]
pub(crate) struct DrmModeCreateDumb {
    pub(crate) height: u32,
    pub(crate) width: u32,
    pub(crate) bpp: u32,
    pub(crate) flags: u32,
    pub(crate) handle: u32,
    pub(crate) pitch: u32,
    pub(crate) size: u64,
}

#[repr(C)]
#[derive(Default)]
pub(crate) struct DrmModeMapDumb {
    pub(crate) handle: u32,
    pub(crate) pad: u32,
    pub(crate) offset: u64,
}

#[repr(C)]
#[derive(Default)]
pub(crate) struct DrmModeDestroyDumb {
    pub(crate) handle: u32,
}

#[repr(C)]
#[derive(Default)]
pub(crate) struct DrmModeFbCmd2 {
    pub(crate) fb_id: u32,
    pub(crate) width: u32,
    pub(crate) height: u32,
    pub(crate) pixel_format: u32,
    pub(crate) flags: u32,
    pub(crate) handles: [u32; 4],
    pub(crate) pitches: [u32; 4],
    pub(crate) offsets: [u32; 4],
    pub(crate) modifier: [u64; 4],
}

#[cfg(feature = "gl")]
#[repr(C)]
#[derive(Default)]
pub(crate) struct DrmModeCrtcPageFlip {
    pub(crate) crtc_id: u32,
    pub(crate) fb_id: u32,
    pub(crate) flags: u32,
    pub(crate) reserved: u32,
    pub(crate) user_data: u64,
}

#[cfg(feature = "gl")]
#[repr(C)]
#[derive(Clone, Copy, Default)]
pub(crate) struct DrmEventHeader {
    pub(crate) type_: u32,
    pub(crate) length: u32,
}

#[cfg(feature = "gl")]
#[repr(C)]
#[derive(Clone, Copy, Default)]
pub(crate) struct DrmEventVblank {
    pub(crate) base: DrmEventHeader,
    pub(crate) user_data: u64,
    pub(crate) tv_sec: u32,
    pub(crate) tv_usec: u32,
    pub(crate) sequence: u32,
    pub(crate) crtc_id: u32,
}

// Compile-time Linux UAPI ABI size proofs (identical across ARMv7 and x86_64/aarch64).
const _: () = {
    assert!(size_of::<DrmModeCardRes>() == 64);
    assert!(size_of::<DrmModeModeInfo>() == 68);
    assert!(size_of::<DrmModeGetConnector>() == 80);
    assert!(size_of::<DrmModeGetEncoder>() == 20);
    assert!(size_of::<DrmModeCrtc>() == 104);
    assert!(size_of::<DrmModeCreateDumb>() == 32);
    assert!(size_of::<DrmModeMapDumb>() == 16);
    assert!(size_of::<DrmModeDestroyDumb>() == 4);
    assert!(size_of::<DrmModeFbCmd2>() == 104);
};

#[cfg(feature = "gl")]
const _: () = {
    assert!(size_of::<DrmModeCrtcPageFlip>() == 24);
    assert!(size_of::<DrmEventHeader>() == 8);
    assert!(size_of::<DrmEventVblank>() == 32);
};

pub(crate) fn drm_ioctl<T>(fd: RawFd, req: libc::c_ulong, arg: &mut T) -> io::Result<()> {
    loop {
        // SAFETY: `arg` points to a valid `#[repr(C)]` ioctl payload matching `req`.
        if unsafe { libc::ioctl(fd, req as _, arg as *mut T) } == 0 {
            return Ok(());
        }
        let err = io::Error::last_os_error();
        if err.raw_os_error() == Some(libc::EINTR) {
            continue;
        }
        return Err(err);
    }
}

pub(crate) fn drm_ioctl_noarg(fd: RawFd, req: libc::c_ulong) -> io::Result<()> {
    loop {
        // SAFETY: `req` is a zero-argument DRM ioctl (`SET_MASTER`/`DROP_MASTER`).
        if unsafe { libc::ioctl(fd, req as _) } == 0 {
            return Ok(());
        }
        let err = io::Error::last_os_error();
        if err.raw_os_error() == Some(libc::EINTR) {
            continue;
        }
        return Err(err);
    }
}

pub(crate) fn drm_mode_addfb2(
    fd: RawFd,
    width: u32,
    height: u32,
    pixel_format: u32,
    handles: [u32; 4],
    pitches: [u32; 4],
    offsets: [u32; 4],
) -> io::Result<u32> {
    let mut fb2 = DrmModeFbCmd2 {
        width,
        height,
        pixel_format,
        handles,
        pitches,
        offsets,
        ..Default::default()
    };
    drm_ioctl(fd, DRM_IOCTL_MODE_ADDFB2, &mut fb2)?;
    Ok(fb2.fb_id)
}

pub(crate) fn drm_mode_rmfb(fd: RawFd, mut fb_id: u32) -> io::Result<()> {
    if fb_id == 0 {
        return Ok(());
    }
    drm_ioctl(fd, DRM_IOCTL_MODE_RMFB, &mut fb_id)
}

pub(crate) fn drm_mode_getcrtc(fd: RawFd, crtc_id: u32) -> Option<DrmModeCrtc> {
    let mut crtc = DrmModeCrtc {
        crtc_id,
        ..Default::default()
    };
    if drm_ioctl(fd, DRM_IOCTL_MODE_GETCRTC, &mut crtc).is_ok()
        && crtc.mode_valid != 0
        && crtc.fb_id != 0
    {
        Some(crtc)
    } else {
        None
    }
}

pub(crate) fn drm_mode_setcrtc(
    fd: RawFd,
    crtc_id: u32,
    fb_id: u32,
    x: u32,
    y: u32,
    conn_id: u32,
    mode: DrmModeModeInfo,
) -> io::Result<()> {
    let conn = conn_id;
    let mut crtc = DrmModeCrtc {
        set_connectors_ptr: &conn as *const u32 as u64,
        count_connectors: 1,
        crtc_id,
        fb_id,
        x,
        y,
        mode_valid: 1,
        mode,
        ..Default::default()
    };
    drm_ioctl(fd, DRM_IOCTL_MODE_SETCRTC, &mut crtc)
}

pub(crate) fn drm_restore_crtc(fd: RawFd, conn_id: u32, mut saved: DrmModeCrtc) {
    let conn = conn_id;
    saved.set_connectors_ptr = &conn as *const u32 as u64;
    saved.count_connectors = 1;
    let _ = drm_ioctl(fd, DRM_IOCTL_MODE_SETCRTC, &mut saved);
}

#[cfg(feature = "gl")]
pub(crate) fn drm_mode_page_flip(
    fd: RawFd,
    crtc_id: u32,
    fb_id: u32,
    flags: u32,
    user_data: u64,
) -> io::Result<()> {
    let mut req = DrmModeCrtcPageFlip {
        crtc_id,
        fb_id,
        flags,
        reserved: 0,
        user_data,
    };
    drm_ioctl(fd, DRM_IOCTL_MODE_PAGE_FLIP, &mut req)
}

/// 64-bit-offset-safe `mmap` for DRM GEM dumb-buffer fake offsets (avoids 32-bit `off_t`
/// truncation on `armv7-unknown-linux-gnueabihf`).
pub(crate) unsafe fn mmap_drm_offset(fd: RawFd, size: usize, offset: u64) -> *mut libc::c_void {
    #[cfg(target_env = "gnu")]
    {
        libc::mmap64(
            ptr::null_mut(),
            size,
            libc::PROT_READ | libc::PROT_WRITE,
            libc::MAP_SHARED,
            fd,
            offset as libc::off64_t,
        )
    }
    #[cfg(not(target_env = "gnu"))]
    {
        libc::mmap(
            ptr::null_mut(),
            size,
            libc::PROT_READ | libc::PROT_WRITE,
            libc::MAP_SHARED,
            fd,
            offset as libc::off_t,
        )
    }
}

pub(crate) struct DiscoveredKms {
    pub(crate) file: File,
    pub(crate) path: PathBuf,
    pub(crate) conn_id: u32,
    pub(crate) crtc_id: u32,
    #[cfg(feature = "gl")]
    pub(crate) crtc_idx: u32,
    pub(crate) mode: DrmModeModeInfo,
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

struct ProbedKms {
    is_lvds: bool,
    conn_id: u32,
    crtc_id: u32,
    #[cfg(feature = "gl")]
    crtc_idx: u32,
    mode: DrmModeModeInfo,
}

fn probe_connector(fd: RawFd, cid: u32, crtcs: &[u32]) -> Option<ProbedKms> {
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

    let mode = modes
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
    let crtc_id = choose_crtc_for_connector(fd, c.encoder_id, &c_encs[..n_encs], crtcs);
    #[cfg(feature = "gl")]
    let crtc_idx = crtcs.iter().position(|&cr| cr == crtc_id).unwrap_or(0) as u32;
    Some(ProbedKms {
        is_lvds: c.connector_type == DRM_MODE_CONNECTOR_LVDS,
        conn_id: cid,
        crtc_id,
        #[cfg(feature = "gl")]
        crtc_idx,
        mode,
    })
}

fn probe_kms_fd(fd: RawFd) -> Result<ProbedKms, DisplayError> {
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

    let mut best: Option<ProbedKms> = None;
    for &cid in conns {
        let Some(candidate) = probe_connector(fd, cid, crtcs) else {
            continue;
        };
        if candidate.is_lvds {
            best = Some(candidate);
            break;
        } else if best.is_none() {
            best = Some(candidate);
        }
    }

    best.ok_or_else(|| DisplayError::Drm("no connected DRM display connector found".to_string()))
}

fn open_drm_node(path: &Path) -> io::Result<File> {
    OpenOptions::new()
        .read(true)
        .write(true)
        .custom_flags(libc::O_CLOEXEC)
        .open(path)
}

pub(crate) fn open_kms_path(path: &Path) -> Result<DiscoveredKms, DisplayError> {
    let file = open_drm_node(path)
        .map_err(|e| DisplayError::Drm(format!("open {} failed: {e}", path.display())))?;
    let probed = probe_kms_fd(file.as_raw_fd())?;
    Ok(DiscoveredKms {
        file,
        path: path.to_path_buf(),
        conn_id: probed.conn_id,
        crtc_id: probed.crtc_id,
        #[cfg(feature = "gl")]
        crtc_idx: probed.crtc_idx,
        mode: probed.mode,
    })
}

pub(crate) fn discover_kms_auto() -> Result<DiscoveredKms, DisplayError> {
    if let Some(env_path) = env_drm_device() {
        if let Ok(card) = open_kms_path(&env_path) {
            return Ok(card);
        }
    }

    if !Path::new("/dev/dri").exists() {
        return Err(DisplayError::NoBackend(
            "neither $MZD_SIM_DISPLAY_SHM nor /dev/dri is present".to_string(),
        ));
    }

    let t0 = Instant::now();
    let mut last_err = String::from("no connected KMS DRM display card found (card indices 0..=7)");

    loop {
        let mut probes = Vec::with_capacity(MAX_DRM_CARD_SCAN);
        let mut details: [Option<DiscoveredKms>; MAX_DRM_CARD_SCAN] = std::array::from_fn(|_| None);

        for (idx, detail_slot) in details.iter_mut().enumerate() {
            let path = PathBuf::from(format!("/dev/dri/card{idx}"));
            let Ok(file) = open_drm_node(&path) else {
                continue;
            };
            match probe_kms_fd(file.as_raw_fd()) {
                Ok(probed) => {
                    probes.push(DrmCardProbe {
                        card_index: idx,
                        has_kms: true,
                        is_lvds: probed.is_lvds,
                    });
                    *detail_slot = Some(DiscoveredKms {
                        file,
                        path,
                        conn_id: probed.conn_id,
                        crtc_id: probed.crtc_id,
                        #[cfg(feature = "gl")]
                        crtc_idx: probed.crtc_idx,
                        mode: probed.mode,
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
            if let Some(card) = details[chosen_idx].take() {
                drop(details);
                return Ok(card);
            }
            return open_kms_path(&PathBuf::from(format!("/dev/dri/card{chosen_idx}")));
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
