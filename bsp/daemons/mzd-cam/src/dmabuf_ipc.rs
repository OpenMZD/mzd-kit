// SPDX-License-Identifier: GPL-3.0-or-later
//! Zero-copy RG16 DMA-BUF camera IPC wire helpers and V4L2 ring ownership state machine.
//!
//! Uses canonical `mzd_protocol::dmabuf` structs (`DmabufRegV2`, `DmabufPresent`, `DmabufRelease`,
//! `DmabufStop`) as the single source of truth for `/run/mzd/camera.sock`.

use mzd_protocol::dmabuf::{
    DMABUF_CMD_REGISTER_V2, DmabufRegV2, FOURCC_RG16, PRESENT_FLAG_CAM_SIGNAL,
};

/// Maximum V4L2 MMAP/DMA-BUF ring slots (`6` for VDIC 60p, `4` for weave 30i).
pub const CAM_DMABUF_MAX_BUFS: usize = 6;
/// Minimum buffers strictly kept queued in IPU2 IDMAC so DMA never starves.
pub const CAM_DMABUF_MIN_V4L2_QUEUED: u32 = 2;
/// Retry interval (`ms`) when lazily binding `/run/mzd/camera.sock`.
pub const CAM_IPC_RECONNECT_INTERVAL_MS: u64 = 250;
/// Cold warmup grace window (`ms`) suppressing unlocked `CAM_SIGNAL_WARMING` presents right after
/// `STREAMON` so cold camera lock keeps `held_count == 0` for an in-place `adv7182_in_lock` restart.
pub const CAM_WARMUP_GRACE_MS: u64 = 600;

/// Ownership state of each V4L2 MMAP/DMA-BUF ring buffer.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum CamBufOwner {
    #[default]
    InV4l2,
    Dequeued,
    HeldByDaemon,
}

/// Deterministic ownership state machine across `V4L2`, local capture loop, and display consumer.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CamDmabufRingState {
    pub nbufs: u32,
    pub max_daemon_held: u32,
    pub held_count: u32,
    pub state: [CamBufOwner; CAM_DMABUF_MAX_BUFS],
}

impl CamDmabufRingState {
    pub fn new(nbufs: u32) -> Self {
        let clamped = nbufs.min(CAM_DMABUF_MAX_BUFS as u32);
        let max_daemon_held = clamped.saturating_sub(CAM_DMABUF_MIN_V4L2_QUEUED);
        Self {
            nbufs: clamped,
            max_daemon_held,
            held_count: 0,
            state: [CamBufOwner::InV4l2; CAM_DMABUF_MAX_BUFS],
        }
    }

    pub fn in_v4l2_count(&self) -> u32 {
        self.state[..self.nbufs as usize]
            .iter()
            .filter(|&&s| s == CamBufOwner::InV4l2)
            .count() as u32
    }

    /// Record a successful `VIDIOC_DQBUF(idx)`.
    pub fn on_dqbuf(&mut self, idx: u32) -> bool {
        if idx >= self.nbufs {
            return false;
        }
        let slot = &mut self.state[idx as usize];
        if *slot == CamBufOwner::HeldByDaemon && self.held_count > 0 {
            self.held_count -= 1;
        }
        *slot = CamBufOwner::Dequeued;
        true
    }

    /// True iff presenting another buffer preserves at least `CAM_DMABUF_MIN_V4L2_QUEUED` in IDMAC.
    pub const fn can_present(&self) -> bool {
        self.max_daemon_held > 0 && self.held_count < self.max_daemon_held
    }

    /// Transition a locally dequeued buffer to `HeldByDaemon` after sending `PRESENT`.
    pub fn mark_presented(&mut self, idx: u32) -> bool {
        if idx >= self.nbufs || !self.can_present() {
            return false;
        }
        let slot = &mut self.state[idx as usize];
        if *slot != CamBufOwner::Dequeued {
            return false;
        }
        *slot = CamBufOwner::HeldByDaemon;
        self.held_count += 1;
        true
    }

    /// Record a local `VIDIOC_QBUF(idx)` returning a buffer to V4L2.
    pub fn on_qbuf(&mut self, idx: u32) {
        if idx >= self.nbufs {
            return;
        }
        let slot = &mut self.state[idx as usize];
        if *slot == CamBufOwner::HeldByDaemon && self.held_count > 0 {
            self.held_count -= 1;
        }
        *slot = CamBufOwner::InV4l2;
    }

    /// Handle a consumer `RELEASE(idx)`. Returns `true` iff `idx` was genuinely held and should be
    /// re-queued to V4L2. Duplicate, stale, or out-of-range indices return `false`.
    pub fn on_release(&mut self, idx: u32) -> bool {
        if idx >= self.nbufs {
            return false;
        }
        let slot = &mut self.state[idx as usize];
        if *slot != CamBufOwner::HeldByDaemon {
            return false;
        }
        *slot = CamBufOwner::InV4l2;
        if self.held_count > 0 {
            self.held_count -= 1;
        }
        true
    }

    /// Collect indices currently `HeldByDaemon` on consumer disconnect, resetting them to `InV4l2`
    /// while leaving any actively `Dequeued` buffer untouched so the main loop re-QBUFs it once.
    pub fn collect_reclaim(&mut self, out: &mut [u32]) -> usize {
        let mut count = 0usize;
        for i in 0..self.nbufs as usize {
            if self.state[i] == CamBufOwner::HeldByDaemon {
                self.state[i] = CamBufOwner::InV4l2;
                if count < out.len() {
                    out[count] = i as u32;
                    count += 1;
                }
            }
        }
        self.held_count = 0;
        count
    }

    /// Reset all ring ownership back to `InV4l2` after `STREAMOFF` + full `QBUF` + `STREAMON`.
    pub fn on_stream_restart(&mut self) {
        for slot in &mut self.state[..self.nbufs as usize] {
            *slot = CamBufOwner::InV4l2;
        }
        self.held_count = 0;
    }

    /// True iff `V4L2` can restart in-place without closing `/run/mzd/camera.sock`.
    pub const fn can_restart_inplace(&self) -> bool {
        self.held_count == 0
    }

    /// Prepare for a `STREAMOFF` / `QBUF` / `STREAMON` restart: clears `last_try_ms` for immediate
    /// next-tick re-registration, resets ring ownership, and returns `true` iff an active IPC client
    /// must be sent `STOP` and closed first.
    pub fn prepare_restart(&mut self, ipc_connected: bool, last_try_ms: &mut u64) -> bool {
        self.on_stream_restart();
        *last_try_ms = 0;
        ipc_connected
    }
}

/// True iff the reconnect/listen retry timer has elapsed (or `last_try_ms == 0`).
pub const fn should_retry_connect(now_ms: u64, last_try_ms: u64, interval_ms: u64) -> bool {
    last_try_ms == 0 || (now_ms >= last_try_ms && (now_ms - last_try_ms) >= interval_ms)
}

/// True iff an unlocked `warming_sig` frame should be suppressed from `PRESENT` during the cold
/// post-`STREAMON` warmup grace window so `adv7182_in_lock` restarts in-place with `held == 0`.
pub const fn should_suppress_warming_present(
    sig_state: u32,
    warming_sig: u32,
    now_ms: u64,
    streamon_ms: u64,
    grace_ms: u64,
) -> bool {
    if sig_state != warming_sig || grace_ms == 0 || now_ms < streamon_ms {
        return false;
    }
    (now_ms - streamon_ms) < grace_ms
}

/// Build a canonical `REGISTER_BUFFERS_V2` message for zero-copy `RG16` (`RGB565`) DMA-BUFs.
pub const fn fill_register_rg16(
    count: u32,
    width: u32,
    height: u32,
    bytesperline: u32,
    buf_size: u32,
) -> DmabufRegV2 {
    DmabufRegV2 {
        cmd: DMABUF_CMD_REGISTER_V2,
        count,
        width,
        height,
        y_stride: bytesperline,
        u_offset: 0,
        v_offset: 0,
        uv_stride: 0,
        buf_size,
        fourcc: FOURCC_RG16,
    }
}

/// Encode `camera_signal_state` into `DmabufPresent::meta_word` (`0x200 | (sig & 0xFF)`).
pub const fn encode_present_signal(sig_state: u32) -> u32 {
    PRESENT_FLAG_CAM_SIGNAL | (sig_state & 0xFF)
}

/// Nearest-neighbor horizontal RGB565 downsampler (`800 -> 720`) used exclusively for the
/// fallback `/run/mzd/camera.shm` path when no zero-copy `camera.sock` consumer is attached.
pub fn downsample_rgb565_row(src: &[u16], dst: &mut [u16]) {
    let src_w = src.len();
    let dst_w = dst.len();
    if src_w == 0 || dst_w == 0 {
        return;
    }
    if src_w == dst_w {
        dst.copy_from_slice(src);
        return;
    }
    for (x, out) in dst.iter_mut().enumerate() {
        let sx = (x * src_w) / dst_w;
        *out = src[sx];
    }
}
