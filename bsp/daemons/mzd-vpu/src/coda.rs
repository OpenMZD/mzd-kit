// SPDX-License-Identifier: GPL-3.0-or-later
//! Asynchronous CODA960 H.264 decoder state, format/IPC registration, and buffer queue helpers.

use crate::coda_dev::{CaptureGeom, CapturePixFmt, CodaDevice, N_CAP, ZeroLagMode};
use crate::ipc::VideoIpcServer;
use crate::prewarm::{FILLER_BYTES, make_filler_nal};
use crate::sps_policy::ActiveSpsOrigin;
use crate::v4l2::{
    V4L2_BUF_TYPE_VIDEO_CAPTURE, V4L2_BUF_TYPE_VIDEO_OUTPUT, V4L2_EVENT_SOURCE_CHANGE,
    V4L2_MEMORY_MMAP, V4l2Buffer, V4l2Event, VIDIOC_DQBUF, VIDIOC_DQEVENT, VIDIOC_QBUF, xioctl,
};
use crate::{DST_H, DST_W, now_ms, vpu_log};
use mzd_protocol::dmabuf::{DMABUF_CMD_REGISTER_V1, DmabufRegV1, MAX_DMABUF_FDS};
use std::os::fd::{AsRawFd, RawFd};
use std::thread;
use std::time::Duration;

pub(crate) const TS_RING: usize = 64;

/// Outcome of a non-blocking H.264 Annex-B submission to CODA960.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SubmitOutcome {
    Queued,
    HeaderBuffered,
    Busy,
    DroppedOversized,
    HardwareError,
}

#[derive(Clone, Copy, Default)]
pub(crate) struct SubmitSlot {
    pub(crate) ms: f64,
    pub(crate) bytes: u32,
    pub(crate) gap_us: u32,
    pub(crate) idr: bool,
}

/// Session and FPS metrics shared across the decode/present loop.
pub struct CaptureMetrics {
    pub out_seq: u32,
    pub fps_frames: u32,
    pub fps_x10: u32,
    pub fps_t0_ms: f64,
    pub session_first_presented: bool,
    pub session_min_seq: u32,
    pub(crate) decode_error_streak: u32,
    pub(crate) last_frame_log_seq: u32,
    pub(crate) last_frame_log_us: u64,
}

impl Default for CaptureMetrics {
    fn default() -> Self {
        Self::new()
    }
}

impl CaptureMetrics {
    pub fn new() -> Self {
        Self {
            out_seq: 0,
            fps_frames: 0,
            fps_x10: 600,
            fps_t0_ms: now_ms(),
            session_first_presented: false,
            session_min_seq: 1,
            decode_error_streak: 0,
            last_frame_log_seq: 0,
            last_frame_log_us: 0,
        }
    }

    pub fn reset_session(&mut self, next_min_seq: u32) {
        self.session_first_presented = false;
        self.decode_error_streak = 0;
        self.last_frame_log_seq = 0;
        self.last_frame_log_us = 0;
        self.session_min_seq = next_min_seq;
    }
}

/// Stateful asynchronous CODA960 H.264 decoder with zero-copy DMABUF IPC handoff.
pub struct Coda960AsyncDecoder {
    pub(crate) dev: Option<CodaDevice>,
    pub(crate) geom: CaptureGeom,
    pub(crate) zero_lag: ZeroLagMode,
    pub(crate) dmabuf_registered: bool,
    pub(crate) prewarmed: bool,
    pub(crate) needs_reconfigure: bool,
    pub(crate) active_sps_origin: ActiveSpsOrigin,
    pub(crate) pending_hdr: Vec<u8>,
    pub(crate) last_sps_pps: Vec<u8>,
    pub(crate) active_sps: Vec<u8>,
    pub(crate) filler_nal: [u8; FILLER_BYTES],
    pub(crate) ts_ring: [SubmitSlot; TS_RING],
    pub(crate) last_submit_us: u64,
    pub(crate) in_seq: u32,
    pub metrics: CaptureMetrics,
}

impl Default for Coda960AsyncDecoder {
    fn default() -> Self {
        Self::new()
    }
}

impl Coda960AsyncDecoder {
    pub fn new() -> Self {
        Self {
            dev: None,
            geom: CaptureGeom {
                pixfmt: CapturePixFmt::Yu12,
                width: DST_W,
                height: DST_H,
                stride: DST_W,
            },
            zero_lag: ZeroLagMode::UserspaceFiller,
            dmabuf_registered: false,
            prewarmed: false,
            needs_reconfigure: false,
            active_sps_origin: ActiveSpsOrigin::None,
            pending_hdr: Vec::with_capacity(256),
            last_sps_pps: Vec::with_capacity(256),
            active_sps: Vec::with_capacity(64),
            filler_nal: make_filler_nal(),
            ts_ring: [SubmitSlot::default(); TS_RING],
            last_submit_us: 0,
            in_seq: 0,
            metrics: CaptureMetrics::new(),
        }
    }

    #[inline]
    pub fn raw_fd(&self) -> Option<RawFd> {
        self.dev.as_ref().map(|d| d.fd.as_raw_fd())
    }

    #[inline]
    pub fn is_prewarmed(&self) -> bool {
        self.prewarmed
    }

    #[inline]
    pub fn in_seq(&self) -> u32 {
        self.in_seq
    }

    #[inline]
    pub fn clear_dmabuf_registered(&mut self) {
        self.dmabuf_registered = false;
    }

    #[inline]
    pub fn can_eager_register(&self) -> bool {
        self.dev
            .as_ref()
            .is_some_and(|d| d.cap_streaming && d.cap_expbuf_ok)
    }

    #[inline]
    pub fn should_register_on_attach(&self) -> bool {
        self.prewarmed && self.can_eager_register() && !self.dmabuf_registered
    }

    pub fn close_dev(&mut self) {
        self.dev = None;
        self.dmabuf_registered = false;
        self.prewarmed = false;
        self.needs_reconfigure = false;
        self.active_sps_origin = ActiveSpsOrigin::None;
        self.pending_hdr.clear();
        self.active_sps.clear();
        self.metrics.session_first_presented = false;
        self.metrics.decode_error_streak = 0;
        self.metrics.last_frame_log_seq = 0;
        self.metrics.last_frame_log_us = 0;
    }

    pub fn init(&mut self) -> bool {
        self.close_dev();
        let Some((dev, geom, zero_lag)) = CodaDevice::open() else {
            return false;
        };
        self.dev = Some(dev);
        self.geom = geom;
        self.zero_lag = zero_lag;
        true
    }

    /// Drain pending V4L2 events (`POLLPRI`), flagging `needs_reconfigure` on `SOURCE_CHANGE`.
    pub fn poll_events(&mut self) {
        let Some(raw) = self.raw_fd() else {
            return;
        };
        loop {
            let mut ev = V4l2Event::default();
            // SAFETY: `VIDIOC_DQEVENT` takes `*mut V4l2Event`.
            if unsafe { xioctl(raw, VIDIOC_DQEVENT, &raw mut ev) }.is_err() {
                break;
            }
            if ev.type_ == V4L2_EVENT_SOURCE_CHANGE {
                // SAFETY: `ev.type_ == V4L2_EVENT_SOURCE_CHANGE` activates `u.src_change`.
                let changes = unsafe { ev.u.src_change.changes };
                vpu_log!("CODA960_VPU_SOURCE_CHANGE_EVENT: changes=0x{changes:x}");
                self.needs_reconfigure = true;
            }
        }
    }

    /// Cleanly reset CODA960 on SPS/geometry change or decode errors while preserving headers.
    pub fn reconfigure_preserve_headers(&mut self, ipc: &mut VideoIpcServer) -> bool {
        let saved_hdr = std::mem::take(&mut self.pending_hdr);
        let saved_sps_pps = std::mem::take(&mut self.last_sps_pps);
        if !ipc.send_stop() {
            ipc.close_client();
        }
        self.dmabuf_registered = false;
        let any_display = self
            .dev
            .as_ref()
            .is_some_and(|d| d.cap_bufs.iter().any(|b| b.in_display));
        if any_display {
            thread::sleep(Duration::from_millis(36));
        }
        self.close_dev();
        if !self.init() {
            return false;
        }
        self.pending_hdr = saved_hdr;
        self.last_sps_pps = saved_sps_pps;
        true
    }

    pub fn register_dmabufs_with_ipc(&mut self, ipc: &mut VideoIpcServer) -> bool {
        let Some(ref dev) = self.dev else {
            return false;
        };
        if !dev.cap_expbuf_ok || dev.cap_bufs.is_empty() || !ipc.has_client() {
            return false;
        }
        let mut fds = [0 as RawFd; MAX_DMABUF_FDS];
        let count = dev.cap_bufs.len().min(MAX_DMABUF_FDS);
        for (slot, buf) in fds[..count].iter_mut().zip(&dev.cap_bufs[..count]) {
            let Some(ref fd) = buf.dmabuf else {
                return false;
            };
            *slot = fd.as_raw_fd();
        }

        let y_size = (self.geom.stride * self.geom.height) as u32;
        let (v_offset, uv_stride) = match self.geom.pixfmt {
            CapturePixFmt::Nv12 => (0, self.geom.stride as u32),
            CapturePixFmt::Yu12 => {
                let uvs = (self.geom.stride >> 1) as u32;
                (y_size + uvs * ((self.geom.height >> 1) as u32), uvs)
            }
        };
        let msg = DmabufRegV1 {
            cmd: DMABUF_CMD_REGISTER_V1,
            count: count as u32,
            width: self.geom.width as u32,
            height: self.geom.height as u32,
            y_stride: self.geom.stride as u32,
            u_offset: y_size,
            v_offset,
            uv_stride,
            buf_size: dev.cap_bufs[0].map.len() as u32,
        };
        self.dmabuf_registered = ipc.send_register_buffers(&msg, &fds[..count]);
        self.dmabuf_registered
    }

    pub fn start_capture(&mut self, ipc: &mut VideoIpcServer, register_ipc: bool) -> bool {
        let Some(ref mut dev) = self.dev else {
            return false;
        };
        if !dev.start_capture_queue(&mut self.geom) {
            return false;
        }
        let count = dev.cap_bufs.len();
        let exp_ok = dev.cap_expbuf_ok;
        if register_ipc && exp_ok {
            self.register_dmabufs_with_ipc(ipc);
        }
        vpu_log!(
            "CODA960_CAPTURE_STREAMON_OK: {}x{} stride={} bufs={count} expbuf={} zero_copy_dmabuf={}",
            self.geom.width,
            self.geom.height,
            self.geom.stride,
            usize::from(exp_ok),
            usize::from(self.dmabuf_registered)
        );
        true
    }

    pub(crate) fn requeue_all_display_bufs(&mut self) {
        let cap_len = self.dev.as_ref().map_or(0, |d| d.cap_bufs.len());
        for i in 0..cap_len {
            if self.dev.as_ref().is_some_and(|d| d.cap_bufs[i].in_display) {
                self.qbuf_capture(i as u32);
            }
        }
    }

    pub fn qbuf_capture(&mut self, idx: u32) {
        let Some(ref mut dev) = self.dev else {
            return;
        };
        let i = idx as usize;
        if i >= dev.cap_bufs.len() {
            return;
        }
        let mut b = V4l2Buffer {
            type_: V4L2_BUF_TYPE_VIDEO_CAPTURE,
            memory: V4L2_MEMORY_MMAP,
            index: idx,
            ..V4l2Buffer::default()
        };
        // SAFETY: `VIDIOC_QBUF` takes `*mut V4l2Buffer`.
        if unsafe { xioctl(dev.fd.as_raw_fd(), VIDIOC_QBUF, &raw mut b) }.is_ok() {
            dev.cap_bufs[i].in_display = false;
        }
    }

    pub fn reclaim_released_buffers(&mut self, ipc: &mut VideoIpcServer) {
        let mut released = [0u32; N_CAP * 2];
        let mut n = 0usize;
        ipc.drain_releases(|idx| {
            if n < released.len() {
                released[n] = idx;
                n += 1;
            }
        });
        for &idx in &released[..n] {
            if self
                .dev
                .as_ref()
                .and_then(|d| d.cap_bufs.get(idx as usize))
                .is_some_and(|b| b.in_display)
            {
                self.qbuf_capture(idx);
            }
        }
        if self.dmabuf_registered && !ipc.has_client() {
            self.dmabuf_registered = false;
            self.requeue_all_display_bufs();
        }
    }

    pub fn drain_output(&mut self) {
        let Some(ref mut dev) = self.dev else {
            return;
        };
        let raw = dev.fd.as_raw_fd();
        loop {
            let mut b = V4l2Buffer {
                type_: V4L2_BUF_TYPE_VIDEO_OUTPUT,
                memory: V4L2_MEMORY_MMAP,
                ..V4l2Buffer::default()
            };
            // SAFETY: `VIDIOC_DQBUF` takes `*mut V4l2Buffer`.
            if unsafe { xioctl(raw, VIDIOC_DQBUF, &raw mut b) }.is_err() {
                break;
            }
            if let Some(slot) = dev.out_bufs.get_mut(b.index as usize) {
                slot.queued = false;
            }
        }
    }

    pub(crate) fn find_free_out_slot(&mut self) -> Option<usize> {
        self.drain_output();
        self.dev.as_ref()?.out_bufs.iter().position(|b| !b.queued)
    }

    pub(crate) fn dqbuf_capture_full(&self) -> Option<V4l2Buffer> {
        let dev = self.dev.as_ref()?;
        if !dev.cap_streaming {
            return None;
        }
        let mut cb = V4l2Buffer {
            type_: V4L2_BUF_TYPE_VIDEO_CAPTURE,
            memory: V4L2_MEMORY_MMAP,
            ..V4l2Buffer::default()
        };
        // SAFETY: `VIDIOC_DQBUF` takes `*mut V4l2Buffer`.
        unsafe { xioctl(dev.fd.as_raw_fd(), VIDIOC_DQBUF, &raw mut cb) }.ok()?;
        ((cb.index as usize) < dev.cap_bufs.len()).then_some(cb)
    }
}
