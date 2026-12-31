// SPDX-License-Identifier: GPL-3.0-or-later
//! Reverse-gated V4L2 DMA stream lifecycle state machine and `/run/mzd/state.shm` seqlock reader.
//!
//! Eliminates idle IPU2/AXI DMA bus pressure during forward driving (`0 MB/s`) while preserving
//! instant Reverse wake (`<= 10 ms` poll cadence in `IDLE`) and zero-hitch rapid `R -> D -> R`
//! transitions (`3000 ms` `COOLDOWN`).

use mzd_protocol::shm::{
    MZD_STATE_MAGIC, MZD_STATE_SIZE, MZD_STATE_VERSION, MzdFlags, StateShmReader,
};
use std::fs;
use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::sync::atomic::{AtomicU32, Ordering, fence};

pub const CAM_STREAM_COOLDOWN_MS: u64 = 3_000;
pub const CAM_IDLE_POLL_MS: i32 = 10;
pub const CAM_ACTIVE_POLL_MS: i32 = 200;

const STATE_SHM_REFRESH_ABSENT_MS: u64 = 250;
const STATE_SHM_REFRESH_PRESENT_MS: u64 = 500;

/// Phase of the Reverse-gated V4L2 DMA stream lifecycle.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CamStreamGatePhase {
    Idle,
    Streaming,
    Cooldown,
}

/// Action requested by [`CamStreamGate::step`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CamStreamGateAction {
    None,
    StreamOn,
    StreamOff,
}

/// Pure state machine governing `VIDIOC_STREAMON`, `COOLDOWN`, and `VIDIOC_STREAMOFF`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CamStreamGate {
    pub phase: CamStreamGatePhase,
    pub cooldown_ms: u64,
    pub cooldown_since_ms: u64,
    pub always_on: bool,
    pub streamon_count: u32,
    pub streamoff_count: u32,
}

impl CamStreamGate {
    pub const fn new(cooldown_ms: u64, always_on: bool) -> Self {
        Self {
            phase: CamStreamGatePhase::Idle,
            cooldown_ms,
            cooldown_since_ms: 0,
            always_on,
            streamon_count: 0,
            streamoff_count: 0,
        }
    }

    pub const fn is_streaming(&self) -> bool {
        !matches!(self.phase, CamStreamGatePhase::Idle)
    }

    /// Evaluate the next action. Call [`Self::commit_streamon`] or [`Self::commit_streamoff`]
    /// only after the corresponding V4L2 ioctl succeeds so failed ioctls retry cleanly.
    pub fn step(&mut self, demand: bool, now_ms: u64) -> CamStreamGateAction {
        let want_active = self.always_on || demand;
        match self.phase {
            CamStreamGatePhase::Idle => {
                if want_active {
                    CamStreamGateAction::StreamOn
                } else {
                    CamStreamGateAction::None
                }
            }
            CamStreamGatePhase::Streaming => {
                if !want_active {
                    self.phase = CamStreamGatePhase::Cooldown;
                    self.cooldown_since_ms = now_ms;
                }
                CamStreamGateAction::None
            }
            CamStreamGatePhase::Cooldown => {
                if want_active {
                    self.phase = CamStreamGatePhase::Streaming;
                    return CamStreamGateAction::None;
                }
                if now_ms >= self.cooldown_since_ms
                    && (now_ms - self.cooldown_since_ms) >= self.cooldown_ms
                {
                    CamStreamGateAction::StreamOff
                } else {
                    CamStreamGateAction::None
                }
            }
        }
    }

    pub fn commit_streamon(&mut self) {
        self.phase = CamStreamGatePhase::Streaming;
        self.streamon_count = self.streamon_count.saturating_add(1);
    }

    pub fn commit_streamoff(&mut self) {
        self.phase = CamStreamGatePhase::Idle;
        self.cooldown_since_ms = 0;
        self.streamoff_count = self.streamoff_count.saturating_add(1);
    }

    /// Recommended `poll(2)` timeout in milliseconds for the current gate phase.
    pub const fn poll_timeout_ms(&self, now_ms: u64) -> i32 {
        match self.phase {
            CamStreamGatePhase::Idle => CAM_IDLE_POLL_MS,
            CamStreamGatePhase::Streaming => CAM_ACTIVE_POLL_MS,
            CamStreamGatePhase::Cooldown => {
                let elapsed = now_ms.saturating_sub(self.cooldown_since_ms);
                if elapsed >= self.cooldown_ms {
                    0
                } else {
                    let rem = self.cooldown_ms - elapsed;
                    if rem < CAM_ACTIVE_POLL_MS as u64 {
                        rem as i32
                    } else {
                        CAM_ACTIVE_POLL_MS
                    }
                }
            }
        }
    }
}

/// Lock-free prefix read of a raw `state.shm` buffer (at least 64 bytes, 4-byte aligned).
///
/// Validates magic, version, size, even seqlock stability, and `MzdFlags::REVERSE_ACTIVE`.
/// Fails closed to `false` on any header mismatch or contended writer.
pub fn read_state_shm_reverse_from_words(words: &[AtomicU32]) -> bool {
    if words.len() * 4 < usize::from(MZD_STATE_SIZE) {
        return false;
    }
    const EXPECTED_MAGIC: u32 = u32::from_le_bytes(MZD_STATE_MAGIC);
    for _ in 0..8 {
        let s1 = words[2].load(Ordering::Acquire);
        if (s1 & 1) != 0 {
            std::hint::spin_loop();
            continue;
        }
        let magic = words[0].load(Ordering::Relaxed);
        let ver_size = words[1].load(Ordering::Relaxed);
        let flags = words[3].load(Ordering::Relaxed);
        fence(Ordering::Acquire);
        let s2 = words[2].load(Ordering::Relaxed);
        if s1 != s2 {
            continue;
        }
        let version = (ver_size & 0xFFFF) as u16;
        let size_bytes = ((ver_size >> 16) & 0xFFFF) as u16;
        if magic != EXPECTED_MAGIC || version != MZD_STATE_VERSION || size_bytes < MZD_STATE_SIZE {
            return false;
        }
        return (flags & MzdFlags::REVERSE_ACTIVE) != 0;
    }
    false
}

/// Fuse Reverse demand from `/run/mzd/camera.shm` (`demand` word) and `/run/mzd/state.shm`.
pub const fn fuse_reverse_demand(cam_shm_demand: u32, state_shm_reverse: bool) -> bool {
    cam_shm_demand != 0 || state_shm_reverse
}

/// RAII `/run/mzd/state.shm` reader tracking `(st_dev, st_ino)` across `mzdd` restarts.
pub struct LiveStateShm {
    path: std::path::PathBuf,
    mapped: Option<(StateShmReader, u64, u64)>,
    last_check_ms: u64,
}

impl LiveStateShm {
    pub fn new(path: &Path) -> Self {
        Self {
            path: path.to_path_buf(),
            mapped: None,
            last_check_ms: 0,
        }
    }

    /// Periodically verify `state.shm` inode identity and lazily open/reopen when `mzdd`
    /// starts or recreates `/run/mzd/state.shm`, then read `MzdFlags::REVERSE_ACTIVE`.
    pub fn sync_and_read_reverse(&mut self, now_ms: u64) -> bool {
        let interval = if self.mapped.is_some() {
            STATE_SHM_REFRESH_PRESENT_MS
        } else {
            STATE_SHM_REFRESH_ABSENT_MS
        };
        if self.last_check_ms == 0
            || (now_ms >= self.last_check_ms && (now_ms - self.last_check_ms) >= interval)
        {
            self.last_check_ms = now_ms;
            self.refresh();
        }
        self.read_reverse()
    }

    pub fn refresh(&mut self) {
        let Ok(meta) = fs::symlink_metadata(&self.path) else {
            self.mapped = None;
            return;
        };
        if !meta.file_type().is_file() || meta.len() < u64::from(MZD_STATE_SIZE) {
            self.mapped = None;
            return;
        }
        let dev = meta.dev();
        let ino = meta.ino();
        if let Some((_, cur_dev, cur_ino)) = &self.mapped
            && *cur_dev == dev
            && *cur_ino == ino
        {
            return;
        }
        self.mapped = StateShmReader::open(&self.path)
            .ok()
            .map(|reader| (reader, dev, ino));
    }

    pub fn read_reverse(&self) -> bool {
        self.mapped
            .as_ref()
            .and_then(|(reader, _, _)| reader.try_read())
            .is_some_and(|snap| (snap.flags & MzdFlags::REVERSE_ACTIVE) != 0)
    }

    pub fn is_open(&self) -> bool {
        self.mapped.is_some()
    }
}
