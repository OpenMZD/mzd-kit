// SPDX-License-Identifier: GPL-3.0-or-later
//! Crash-Proof FMVSS 111 DRM-Master Reverse Camera Failover & Crash-Loop Recovery Banner
//! (Pure `libc`, Zero Mesa/EGL/libdrm).
//!
//! Safety invariants:
//! - Dormant at `0% CPU` whenever a healthy Guest holds DRM Master.
//! - Uses `libc::mmap64(..., offset as libc::off64_t)` on 32-bit ARMv7 glibc so 64-bit DRM GEM
//!   fake offsets (`>= 4 GiB`) NEVER truncate to `0` / `EINVAL`!
//! - Validates dumb-buffer `pitch >= SCREEN_W * 4`, `pitch % 4 == 0`, and `size >= pitch * SCREEN_H`.
//! - Opens `$MZD_RUN_DIR/camera.shm` (default `/run/mzd/camera.shm`, `0640`) with `O_NOFOLLOW` +
//!   regular-file verification, retries both KMS and SHM open cleanly while active (tracking
//!   `(dev, ino)` to follow `mzd-cam` restarts), reads pixel slots read-only while `mzdd`'s
//!   [`CamDemandDriver`] acts as the sole writer of `CamShmHeader::demand` for all fused
//!   `REVERSE_ACTIVE` transitions (both `CAP_REVERSE_RENDER=1` Guests and `DRM_FAILOVER`),
//!   matches `mzd_protocol::CamShmHeader` byte-for-byte, and paints pure `#000000` black whenever
//!   camera signal is unlocked/warming!
//! - When a Guest crashes repeatedly without `CmdGuestReady` (outside Reverse), renders a calm,
//!   zero-dependency crash-loop recovery banner so bad updates never leave a silent black screen,
//!   switching seamlessly to live Reverse camera (`< 33 ms`) without tearing down KMS if Reverse
//!   is engaged.

#[cfg(target_os = "linux")]
mod drm_uapi;
mod fb;
#[cfg(target_os = "linux")]
mod linux_kms;
#[cfg(test)]
mod tests;

use mzd_protocol::{
    default_camera_shm_path, CamShmHeader, CameraSignalState, CAM_SHM_HEADER_SIZE, CAM_SHM_MAGIC,
    CAM_SHM_SIGNAL_LOCKED,
};
use mzdd_core::engine::DrmFailoverMode;
use std::fs::{self, File, OpenOptions};
use std::mem::offset_of;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::os::unix::io::AsRawFd;
use std::path::{Path, PathBuf};
use std::ptr;
use std::sync::atomic::{AtomicU32, AtomicU8, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

const CAM_SHM_MAGIC_BYTE_OFFSET: usize = offset_of!(CamShmHeader, magic);
const CAM_SHM_DEMAND_BYTE_OFFSET: usize = offset_of!(CamShmHeader, demand);
const CAM_SHM_SIGNAL_STATE_BYTE_OFFSET: usize = offset_of!(CamShmHeader, camera_signal_state);
const CAM_SHM_CAPTURE_MODE_BYTE_OFFSET: usize = offset_of!(CamShmHeader, reserved_tail);

struct CamDemandMap {
    _file: File,
    ptr: *mut u8,
    dev: u64,
    ino: u64,
}

impl CamDemandMap {
    fn open(path: &Path) -> Option<Self> {
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
            .open(path)
            .ok()?;
        let meta = file.metadata().ok()?;
        if !meta.file_type().is_file() || (meta.len() as usize) < CAM_SHM_HEADER_SIZE {
            return None;
        }
        let ptr = unsafe {
            libc::mmap(
                ptr::null_mut(),
                CAM_SHM_HEADER_SIZE,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_SHARED,
                file.as_raw_fd(),
                0,
            )
        };
        if ptr == libc::MAP_FAILED {
            eprintln!(
                "mzdd: WARNING: CamDemandMap mmap({}) failed: {}",
                path.display(),
                std::io::Error::last_os_error()
            );
            return None;
        }
        let raw = ptr as *mut u8;
        // SAFETY: `raw` is a page-aligned RW mmap >= CAM_SHM_HEADER_SIZE; magic at offset 0 is 4-byte aligned.
        let magic = unsafe { &*(raw.add(CAM_SHM_MAGIC_BYTE_OFFSET) as *const AtomicU32) }
            .load(Ordering::Acquire);
        if magic != CAM_SHM_MAGIC {
            unsafe {
                let _ = libc::munmap(ptr, CAM_SHM_HEADER_SIZE);
            }
            return None;
        }
        Some(Self {
            _file: file,
            ptr: raw,
            dev: meta.dev(),
            ino: meta.ino(),
        })
    }

    fn matches_current_inode(&self, path: &Path) -> bool {
        let Ok(meta) = fs::symlink_metadata(path) else {
            return false;
        };
        meta.file_type().is_file()
            && (meta.len() as usize) >= CAM_SHM_HEADER_SIZE
            && meta.dev() == self.dev
            && meta.ino() == self.ino
    }

    fn set_demand(&self, on: bool) -> bool {
        // SAFETY: `self.ptr` is a page-aligned RW mmap >= CAM_SHM_HEADER_SIZE; magic(0) and demand(28) are 4-byte aligned.
        let magic = unsafe { &*(self.ptr.add(CAM_SHM_MAGIC_BYTE_OFFSET) as *const AtomicU32) }
            .load(Ordering::Acquire);
        if magic != CAM_SHM_MAGIC {
            return false;
        }
        let demand = unsafe { &*(self.ptr.add(CAM_SHM_DEMAND_BYTE_OFFSET) as *const AtomicU32) };
        demand.store(u32::from(on), Ordering::Release);
        true
    }

    fn read_signal_state(&self) -> Option<CameraSignalState> {
        // SAFETY: `self.ptr` is a page-aligned RW mmap >= CAM_SHM_HEADER_SIZE; magic(0) and
        // camera_signal_state(36) are 4-byte aligned.
        let magic = unsafe { &*(self.ptr.add(CAM_SHM_MAGIC_BYTE_OFFSET) as *const AtomicU32) }
            .load(Ordering::Acquire);
        if magic != CAM_SHM_MAGIC {
            return None;
        }
        let raw = unsafe { &*(self.ptr.add(CAM_SHM_SIGNAL_STATE_BYTE_OFFSET) as *const AtomicU32) }
            .load(Ordering::Acquire);
        // Map locked (2) -> Locked and idle/warming/legacy (0|1) -> Unknown so IDLE_STREAMOFF
        // warming state in camera.shm never poisons Frame-0 Reverse signal state in Guests while
        // still propagating real ADV7182 hardware locks to MzdCoreEngine.
        Some(if raw == CAM_SHM_SIGNAL_LOCKED {
            CameraSignalState::Locked
        } else {
            CameraSignalState::Unknown
        })
    }

    fn read_capture_mode(&self) -> Option<u32> {
        // SAFETY: `self.ptr` is a page-aligned RW mmap >= CAM_SHM_HEADER_SIZE; magic(0) and
        // reserved_tail[0] (reserved[6], offset 52) are 4-byte aligned.
        let magic = unsafe { &*(self.ptr.add(CAM_SHM_MAGIC_BYTE_OFFSET) as *const AtomicU32) }
            .load(Ordering::Acquire);
        if magic != CAM_SHM_MAGIC {
            return None;
        }
        let raw = unsafe { &*(self.ptr.add(CAM_SHM_CAPTURE_MODE_BYTE_OFFSET) as *const AtomicU32) }
            .load(Ordering::Acquire);
        Some(raw)
    }
}

impl Drop for CamDemandMap {
    fn drop(&mut self) {
        unsafe {
            let _ = libc::munmap(self.ptr as *mut libc::c_void, CAM_SHM_HEADER_SIZE);
        }
    }
}

/// Sole Layer-1 writer of `CamShmHeader::demand` in `$MZD_RUN_DIR/camera.shm`.
///
/// Under Fork A, `/run/mzd/camera.shm` is `0640` (read-only to Guests) while `mzd-cam` gates
/// zero-copy DMABUF `PRESENT` frames on `demand != 0`. Driving `demand` directly from `mzdd`'s
/// fused `REVERSE_ACTIVE` state guarantees BOTH `CAP_REVERSE_RENDER=1` Guests and `DRM_FAILOVER`
/// receive live camera frames immediately without clobbering `demand` during DRM handoff.
pub struct CamDemandDriver {
    path: PathBuf,
    map: Option<CamDemandMap>,
    last_written: Option<bool>,
    last_signal: Option<CameraSignalState>,
}

impl CamDemandDriver {
    pub fn new(path: PathBuf) -> Self {
        Self {
            path,
            map: None,
            last_written: None,
            last_signal: None,
        }
    }

    /// The first reserved tail word reports negotiated layout even when the
    /// producer is idling with no frames. Unknown values include older daemons.
    pub fn capture_mode(&self) -> Option<mzd_protocol::CameraMode> {
        let map = self.map.as_ref()?;
        // SAFETY: mapped header is 64 bytes, the reserved tail begins on a 4-byte boundary.
        let value = unsafe {
            &*map
                .ptr
                .add(offset_of!(CamShmHeader, reserved_tail))
                .cast::<AtomicU32>()
        }
        .load(Ordering::Acquire);
        match value {
            1 => Some(mzd_protocol::CameraMode::Standard),
            2 => Some(mzd_protocol::CameraMode::Progressive),
            _ => None,
        }
    }

    /// Poll `CamShmHeader::camera_signal_state` from the currently mapped `/run/mzd/camera.shm`,
    /// returning `Some(signal)` strictly on state transitions (`Locked` <-> `Unknown`) so `mzdd`
    /// can latch `camera_ever_detected` and broadcast live camera lock state with zero syscalls.
    pub fn poll_signal_state(&mut self) -> Option<CameraSignalState> {
        let sig = self.map.as_ref()?.read_signal_state()?;
        if self.last_signal != Some(sig) {
            self.last_signal = Some(sig);
            Some(sig)
        } else {
            None
        }
    }

    /// True when `camera.shm` has been updated to match `want_demand` (or no demand is needed).
    pub fn is_synced(&self, want_demand: bool) -> bool {
        if want_demand {
            self.map.is_some() && self.last_written == Some(true)
        } else {
            self.last_written != Some(true)
        }
    }

    /// Last `CamShmHeader::demand` state written to `/run/mzd/camera.shm`, if mapped and synced.
    pub fn last_written(&self) -> Option<bool> {
        self.last_written
    }

    /// Read optional `CamShmHeader::reserved_tail[0]` (`reserved[6]`) active capture mode code
    /// (`0` when unset/unknown on standalone `main`, `1=weave_30i`, `2=vdic_60p` when populated).
    pub fn read_capture_mode(&self) -> Option<u32> {
        self.map.as_ref()?.read_capture_mode()
    }

    /// Synchronize `CamShmHeader::demand` to `want_demand`, validating `O_NOFOLLOW`, regular file,
    /// size `>= 64 B`, `CAM_SHM_MAGIC`, and `(dev, ino)` continuity across `mzd-cam` restarts.
    pub fn sync(&mut self, want_demand: bool) -> bool {
        if self
            .map
            .as_ref()
            .is_some_and(|m| !m.matches_current_inode(&self.path))
        {
            self.map = None;
            self.last_written = None;
        }
        if self.map.is_none() {
            self.map = CamDemandMap::open(&self.path);
        }
        if let Some(ref map) = self.map {
            if self.last_written != Some(want_demand) {
                if map.set_demand(want_demand) {
                    self.last_written = Some(want_demand);
                    true
                } else {
                    self.map = None;
                    self.last_written = None;
                    false
                }
            } else {
                true
            }
        } else if !want_demand {
            self.last_written = None;
            true
        } else {
            false
        }
    }
}

impl Drop for CamDemandDriver {
    fn drop(&mut self) {
        if self.last_written == Some(true) {
            if let Some(ref map) = self.map {
                if map.matches_current_inode(&self.path) {
                    let _ = map.set_demand(false);
                }
            }
        }
    }
}

#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
const MODE_OFF: u8 = 0;
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
const MODE_REVERSE_CAMERA: u8 = 1;
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
const MODE_CRASH_BANNER_BASE: u8 = 2;

fn encode_mode_byte(mode: DrmFailoverMode) -> u8 {
    match mode {
        // BootPrompt DRM master is owned exclusively by `BootPromptHost` (`/bin/mzd-boot usb-prompt`);
        // keep `DrmFailoverController` dormant (`MODE_OFF`) so there is zero KMS contention.
        DrmFailoverMode::Off | DrmFailoverMode::BootPrompt => MODE_OFF,
        DrmFailoverMode::ReverseCamera => MODE_REVERSE_CAMERA,
        DrmFailoverMode::CrashLoopBanner { crashes } => {
            MODE_CRASH_BANNER_BASE.saturating_add(crashes.min(250))
        }
    }
}

#[cfg(target_os = "linux")]
pub(super) fn decode_mode_byte(raw: u8) -> DrmFailoverMode {
    match raw {
        MODE_OFF => DrmFailoverMode::Off,
        MODE_REVERSE_CAMERA => DrmFailoverMode::ReverseCamera,
        v => DrmFailoverMode::CrashLoopBanner {
            crashes: v.saturating_sub(MODE_CRASH_BANNER_BASE),
        },
    }
}

pub(super) type StopSignal = (Mutex<bool>, Condvar);

#[cfg(target_os = "linux")]
pub(crate) fn is_stopped(signal: &StopSignal) -> bool {
    match signal.0.lock() {
        Ok(g) => *g,
        Err(e) => *e.into_inner(),
    }
}

pub(crate) fn wait_stop(signal: &StopSignal, dur: Duration) -> bool {
    let (lock, cvar) = signal;
    let guard = match lock.lock() {
        Ok(g) => g,
        Err(e) => e.into_inner(),
    };
    if *guard {
        return true;
    }
    let (guard, _) = match cvar.wait_timeout(guard, dur) {
        Ok(res) => res,
        Err(e) => e.into_inner(),
    };
    *guard
}

/// Controller owning the dormant-until-needed DRM-master Reverse / Recovery failover thread.
pub struct DrmFailoverController {
    stop_signal: Option<Arc<StopSignal>>,
    handle: Option<JoinHandle<()>>,
    lvds_wake_gen: Arc<AtomicU32>,
    mode_atomic: Arc<AtomicU8>,
    cam_shm_path: PathBuf,
}

impl Default for DrmFailoverController {
    fn default() -> Self {
        Self::new(Arc::new(AtomicU32::new(0)), default_camera_shm_path())
    }
}

impl DrmFailoverController {
    /// Construct a failover controller sharing `lvds_wake_gen` (bumped strictly AFTER
    /// `DRM_IOCTL_MODE_SETCRTC` locks the LVDS pixel clock) and opening `cam_shm_path`
    /// (`$MZD_RUN_DIR/camera.shm`, default `/run/mzd/camera.shm`).
    pub fn new(lvds_wake_gen: Arc<AtomicU32>, cam_shm_path: PathBuf) -> Self {
        Self {
            stop_signal: None,
            handle: None,
            lvds_wake_gen,
            mode_atomic: Arc::new(AtomicU8::new(MODE_OFF)),
            cam_shm_path,
        }
    }

    pub fn set_mode(&mut self, mode: DrmFailoverMode) {
        self.mode_atomic
            .store(encode_mode_byte(mode), Ordering::Release);
        if mode == DrmFailoverMode::Off {
            self.stop();
            return;
        }
        if self.handle.is_some() {
            return;
        }
        let signal = Arc::new((Mutex::new(false), Condvar::new()));
        let bg = Arc::clone(&signal);
        let wake_gen = Arc::clone(&self.lvds_wake_gen);
        let mode_bg = Arc::clone(&self.mode_atomic);
        let shm_path = self.cam_shm_path.clone();
        match thread::Builder::new()
            .name("mzd-drm-failover".into())
            .spawn(move || {
                #[cfg(target_os = "linux")]
                linux_kms::run_failover_loop(&bg, &wake_gen, &mode_bg, &shm_path);
                #[cfg(not(target_os = "linux"))]
                {
                    let _ = (&wake_gen, &mode_bg, &shm_path);
                    while !wait_stop(&bg, Duration::from_millis(25)) {}
                }
            }) {
            Ok(h) => {
                self.stop_signal = Some(signal);
                self.handle = Some(h);
            }
            Err(e) => {
                eprintln!("mzdd: ERROR: failed to spawn mzd-drm-failover thread: {e}");
            }
        }
    }

    #[cfg(test)]
    pub fn set_active(&mut self, active: bool) {
        self.set_mode(if active {
            DrmFailoverMode::ReverseCamera
        } else {
            DrmFailoverMode::Off
        });
    }

    /// Wake the failover thread immediately via `Condvar` and join it synchronously so
    /// `DRM_IOCTL_DROP_MASTER` completes BEFORE returning (`< 1 ms` typical).
    pub fn stop(&mut self) {
        if let Some(signal) = self.stop_signal.take() {
            let (lock, cvar) = &*signal;
            {
                let mut stopped = match lock.lock() {
                    Ok(g) => g,
                    Err(e) => e.into_inner(),
                };
                *stopped = true;
            }
            cvar.notify_all();
        }
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

impl Drop for DrmFailoverController {
    fn drop(&mut self) {
        self.stop();
    }
}
