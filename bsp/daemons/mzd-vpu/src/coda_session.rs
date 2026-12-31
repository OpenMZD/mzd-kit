// SPDX-License-Identifier: GPL-3.0-or-later
//! CODA960 boot pre-warm (`prewarm`) and warm session disconnect settle (`on_stream_disconnect`).

use crate::coda::Coda960AsyncDecoder;
use crate::coda_dev::ZeroLagMode;
use crate::ipc::VideoIpcServer;
use crate::prewarm::{FILLER_BYTES, PREWARM_800X480_H264, extract_nal_payload};
use crate::sps_policy::ActiveSpsOrigin;
use crate::telemetry::FlightVpuEmitter;
use crate::v4l2::{
    self, V4L2_BUF_TYPE_VIDEO_OUTPUT, V4L2_FIELD_NONE, V4L2_MEMORY_MMAP, V4l2Buffer, VIDIOC_QBUF,
    xioctl,
};
use crate::{PREWARM_TAG_SEQ, now_us, stop_requested, vpu_log};
use std::io;
use std::os::fd::AsRawFd;

impl Coda960AsyncDecoder {
    /// Boot pre-warm using the embedded 800x480 High Profile SPS+PPS+black-IDR frame.
    pub fn prewarm(
        &mut self,
        ipc: &mut VideoIpcServer,
        flight_rec: &FlightVpuEmitter,
        eager_drm_register: bool,
        wait_ms: u64,
    ) -> bool {
        if self.dev.as_ref().is_none_or(|d| d.out_streaming) {
            return false;
        }
        let t0_us = now_us();
        eprintln!("BOOT_STAGE stage=vpu_prewarm_start ts_us={t0_us}");
        flight_rec.emit_boot_stage("vpu_prewarm_start", t0_us, None, None);

        if !self.queue_prewarm_frame() {
            return false;
        }
        self.active_sps.clear();
        if let Some(sps) = extract_nal_payload(&PREWARM_800X480_H264, 7) {
            self.active_sps.extend_from_slice(sps);
            self.active_sps_origin = ActiveSpsOrigin::Synthetic;
        } else {
            self.active_sps_origin = ActiveSpsOrigin::None;
        }
        if self.zero_lag == ZeroLagMode::UserspaceFiller {
            let _ = self.queue_prewarm_frame();
        }

        let Some(raw) = self.raw_fd() else {
            return false;
        };
        if let Err(e) = v4l2::stream_on(raw, V4L2_BUF_TYPE_VIDEO_OUTPUT) {
            vpu_log!("CODA PREWARM STREAMON OUTPUT: {e}");
            return false;
        }
        if let Some(ref mut dev) = self.dev {
            dev.out_streaming = true;
        }
        if !self.start_capture(ipc, eager_drm_register) {
            return false;
        }

        let recycled = self.wait_prewarm_recycle(wait_ms);
        self.drain_output();
        self.poll_events();
        self.needs_reconfigure = false;
        self.prewarmed = true;

        let t1_us = now_us();
        let elapsed_ms = ((t1_us - t0_us) as f64) / 1000.0;
        let (cap_count, exp_ok) = self
            .dev
            .as_ref()
            .map_or((0, false), |d| (d.cap_bufs.len(), d.cap_expbuf_ok));
        eprintln!(
            "BOOT_STAGE stage=vpu_prewarm_ready ts_us={t1_us} elapsed_ms={elapsed_ms:.2} bufs={cap_count} \
             dmabuf_exported={} drm_registered={} synthetic_recycled={}",
            usize::from(exp_ok),
            usize::from(self.dmabuf_registered),
            usize::from(recycled)
        );
        flight_rec.emit_boot_stage(
            "vpu_prewarm_ready",
            t1_us,
            Some(elapsed_ms),
            Some(if self.dmabuf_registered {
                "drm_registered"
            } else {
                "dmabuf_exported"
            }),
        );
        true
    }

    fn queue_prewarm_frame(&mut self) -> bool {
        let Some(slot) = self.find_free_out_slot() else {
            return false;
        };
        let total = PREWARM_800X480_H264.len() + FILLER_BYTES;
        let Some(ref mut dev) = self.dev else {
            return false;
        };
        let out_len = dev.out_bufs[slot].map.len();
        if total > out_len {
            return false;
        }
        let dst = dev.out_bufs[slot].map.as_mut_slice();
        dst[..PREWARM_800X480_H264.len()].copy_from_slice(&PREWARM_800X480_H264);
        dst[PREWARM_800X480_H264.len()..total].copy_from_slice(&self.filler_nal);

        let mut ob = V4l2Buffer {
            type_: V4L2_BUF_TYPE_VIDEO_OUTPUT,
            memory: V4L2_MEMORY_MMAP,
            index: slot as u32,
            field: V4L2_FIELD_NONE,
            length: out_len as u32,
            bytesused: total as u32,
            timestamp: libc::timeval {
                tv_sec: 0,
                tv_usec: PREWARM_TAG_SEQ as libc::suseconds_t,
            },
            ..V4l2Buffer::default()
        };
        // SAFETY: `VIDIOC_QBUF` takes `*mut V4l2Buffer`.
        if let Err(e) = unsafe { xioctl(dev.fd.as_raw_fd(), VIDIOC_QBUF, &raw mut ob) } {
            vpu_log!("CODA PREWARM QBUF: {e}");
            return false;
        }
        dev.out_bufs[slot].queued = true;
        true
    }

    fn wait_prewarm_recycle(&mut self, wait_ms: u64) -> bool {
        let deadline_us = now_us().saturating_add(wait_ms.saturating_mul(1000));
        let mut recycled = false;
        while !recycled && !stop_requested() {
            self.drain_output();
            while let Some(cb) = self.dqbuf_capture_full() {
                self.qbuf_capture(cb.index);
                if (cb.timestamp.tv_usec as u32) == PREWARM_TAG_SEQ {
                    recycled = true;
                }
            }
            let now = now_us();
            if recycled || now >= deadline_us {
                break;
            }
            let Some(raw) = self.raw_fd() else {
                break;
            };
            let mut pfd = libc::pollfd {
                fd: raw,
                events: libc::POLLIN | libc::POLLPRI,
                revents: 0,
            };
            let remain_ms = (((deadline_us - now) / 1000).clamp(1, 50)) as libc::c_int;
            // SAFETY: Valid 1-element pollfd.
            if unsafe { libc::poll(&raw mut pfd, 1, remain_ms) } < 0
                && io::Error::last_os_error().raw_os_error() != Some(libc::EINTR)
            {
                break;
            }
            if (pfd.revents & libc::POLLPRI) != 0 {
                self.poll_events();
            }
        }
        recycled
    }

    /// Cleanly settle a stream producer disconnect while keeping CODA960 and DMABUFs warm.
    pub fn on_stream_disconnect(&mut self, ipc: &mut VideoIpcServer) {
        let session_presented_any = self.metrics.session_first_presented;
        self.pending_hdr.clear();
        self.last_sps_pps.clear();
        self.metrics.reset_session(self.in_seq.wrapping_add(1));

        let had_display_bufs = self
            .dev
            .as_ref()
            .is_some_and(|d| d.cap_bufs.iter().any(|b| b.in_display));
        if had_display_bufs || session_presented_any {
            if ipc.has_client() {
                let _ = ipc.send_stop();
            }
            self.dmabuf_registered = false;
        }

        let settle_us = if had_display_bufs { 40_000 } else { 10_000 };
        let deadline = now_us().saturating_add(settle_us);
        while !stop_requested() {
            self.reclaim_released_buffers(ipc);
            self.drain_output();
            while let Some(cb) = self.dqbuf_capture_full() {
                self.qbuf_capture(cb.index);
            }
            let now = now_us();
            if now >= deadline {
                break;
            }
            let Some(raw) = self.raw_fd() else {
                break;
            };
            let mut pfds = [
                libc::pollfd {
                    fd: raw,
                    events: libc::POLLIN | libc::POLLPRI,
                    revents: 0,
                },
                libc::pollfd {
                    fd: ipc.client_raw_fd().unwrap_or(-1),
                    events: libc::POLLIN,
                    revents: 0,
                },
            ];
            let nfds = if ipc.has_client() { 2 } else { 1 };
            let remain_ms = (((deadline - now) / 1000).clamp(1, 10)) as libc::c_int;
            // SAFETY: Valid `pfds` slice of length `nfds`.
            if unsafe { libc::poll(pfds.as_mut_ptr(), nfds, remain_ms) } < 0
                && io::Error::last_os_error().raw_os_error() != Some(libc::EINTR)
            {
                break;
            }
            if (pfds[0].revents & libc::POLLPRI) != 0 {
                self.poll_events();
            }
        }
        self.reclaim_released_buffers(ipc);
        self.requeue_all_display_bufs();
        self.metrics.session_min_seq = self.in_seq.wrapping_add(1);
    }
}
