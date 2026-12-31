// SPDX-License-Identifier: GPL-3.0-or-later
//! Hot-path CODA960 frame submission (`try_submit`) and capture presentation (`drain_captures`).

use crate::coda::{Coda960AsyncDecoder, SubmitOutcome, SubmitSlot, TS_RING};
use crate::coda_dev::{CapturePixFmt, ZeroLagMode};
use crate::ipc::VideoIpcServer;
use crate::mmap::{H264RingWriter, ShmSurface};
use crate::pixel::{nv12_to_bgra, sample_nv12_right_edge_luma, yuv420_to_bgra};
use crate::prewarm::{
    FILLER_BYTES, extract_nal_payload, format_sps_hex, has_nal_type, has_vcl_slice,
};
use crate::sps_policy::{ActiveSpsOrigin, parse_h264_sps, should_cold_reconfigure_vpu};
use crate::telemetry::{FlightVpuEmitter, FrameTelemetry};
use crate::v4l2::{
    self, V4L2_BUF_FLAG_ERROR, V4L2_BUF_TYPE_VIDEO_OUTPUT, V4L2_FIELD_NONE, V4L2_MEMORY_MMAP,
    V4l2Buffer, VIDIOC_QBUF, xioctl,
};
use crate::{DST_H, DST_W, PREWARM_TAG_SEQ, now_ms, now_us, vpu_log};
use std::os::fd::AsRawFd;

const MAX_PENDING_HDR_BYTES: usize = 64 * 1024;

impl Coda960AsyncDecoder {
    /// Non-blocking submission of one H.264 Annex-B unit.
    pub fn try_submit(
        &mut self,
        data: &[u8],
        ipc: &mut VideoIpcServer,
        flight_rec: &FlightVpuEmitter,
        h264_ring: &mut H264RingWriter,
    ) -> SubmitOutcome {
        if !has_vcl_slice(data) {
            return self.buffer_non_vcl_header(data, flight_rec, h264_ring);
        }
        if !self.check_sps_reconfigure(data, ipc) {
            return SubmitOutcome::HardwareError;
        }
        let Some(slot) = self.find_free_out_slot() else {
            return SubmitOutcome::Busy;
        };
        let out_streaming = self.dev.as_ref().is_some_and(|d| d.out_streaming);
        let prepend_cached = self.pending_hdr.is_empty()
            && !out_streaming
            && !has_nal_type(data, 7)
            && !self.last_sps_pps.is_empty();
        let hdr_len = if prepend_cached {
            self.last_sps_pps.len()
        } else {
            self.pending_hdr.len()
        };
        let pad_bytes = if self.zero_lag == ZeroLagMode::KernelFiller {
            0
        } else {
            FILLER_BYTES
        };
        let total = hdr_len + data.len() + pad_bytes;
        let out_cap = self.dev.as_ref().map_or(0, |d| d.out_bufs[slot].map.len());
        if total > out_cap {
            flight_rec.emit_err("frame_exceeds_out_buf");
            vpu_log!("CODA960_VPU_DROP_OVERSIZED_FRAME: bytes={total} cap={out_cap}");
            return SubmitOutcome::DroppedOversized;
        }
        self.write_and_queue_output(slot, data, prepend_cached, pad_bytes, ipc, h264_ring)
    }

    fn buffer_non_vcl_header(
        &mut self,
        data: &[u8],
        flight_rec: &FlightVpuEmitter,
        h264_ring: &mut H264RingWriter,
    ) -> SubmitOutcome {
        if data.len() > MAX_PENDING_HDR_BYTES {
            flight_rec.emit_err("hdr_exceeds_64k_cap");
            return SubmitOutcome::DroppedOversized;
        }
        if has_nal_type(data, 7) || self.pending_hdr.len() + data.len() > MAX_PENDING_HDR_BYTES {
            self.pending_hdr.clear();
        }
        self.pending_hdr.extend_from_slice(data);
        if has_nal_type(&self.pending_hdr, 7) {
            self.last_sps_pps.clear();
            self.last_sps_pps.extend_from_slice(&self.pending_hdr);
        }
        h264_ring.update_sps(&self.pending_hdr);
        flight_rec.emit_sps(data.len() as u32, DST_W as u16, DST_H as u16);
        SubmitOutcome::HeaderBuffered
    }

    fn check_sps_reconfigure(&mut self, data: &[u8], ipc: &mut VideoIpcServer) -> bool {
        let out_streaming = self.dev.as_ref().is_some_and(|d| d.out_streaming);
        let inc = extract_nal_payload(&self.pending_hdr, 7)
            .or_else(|| extract_nal_payload(data, 7))
            .unwrap_or(&[]);

        if should_cold_reconfigure_vpu(
            out_streaming,
            self.needs_reconfigure,
            self.active_sps_origin,
            inc,
            &self.active_sps,
        ) {
            vpu_log!(
                "CODA960_VPU_RECONFIGURE_ON_SPS_CHANGE: incoming_sps={} active_sps={} \
                 synthetic={} ev={} inc={} act={}",
                inc.len(),
                self.active_sps.len(),
                usize::from(self.active_sps_origin == ActiveSpsOrigin::Synthetic),
                usize::from(self.needs_reconfigure),
                format_sps_hex(inc),
                format_sps_hex(&self.active_sps)
            );
            return self.reconfigure_preserve_headers(ipc);
        }
        if out_streaming
            && self.active_sps_origin == ActiveSpsOrigin::Synthetic
            && !inc.is_empty()
            && inc != self.active_sps.as_slice()
        {
            let inc_s = parse_h264_sps(inc).unwrap_or_default();
            let act_s = parse_h264_sps(&self.active_sps).unwrap_or_default();
            vpu_log!(
                "CODA960_VPU_PREWARM_SPS_COMPATIBLE: incoming_sps={} active_sps={} \
                 {}x{} prof={}->{} dpb={}->{} inc={} (keeping prewarmed=1)",
                inc.len(),
                self.active_sps.len(),
                inc_s.coded_width,
                inc_s.coded_height,
                act_s.profile_idc,
                inc_s.profile_idc,
                act_s.effective_dpb_frames,
                inc_s.effective_dpb_frames,
                format_sps_hex(inc)
            );
        }
        true
    }

    fn write_and_queue_output(
        &mut self,
        slot: usize,
        data: &[u8],
        prepend_cached: bool,
        pad_bytes: usize,
        ipc: &mut VideoIpcServer,
        h264_ring: &mut H264RingWriter,
    ) -> SubmitOutcome {
        let mut inc_sps = [0u8; 256];
        let inc_sps_len = extract_nal_payload(&self.pending_hdr, 7)
            .or_else(|| extract_nal_payload(data, 7))
            .filter(|s| s.len() <= inc_sps.len())
            .map_or(0, |s| {
                inc_sps[..s.len()].copy_from_slice(s);
                s.len()
            });

        let is_idr = has_nal_type(data, 5);
        let tag_seq = self.next_tag_seq();
        let hdr_slice: &[u8] = if prepend_cached {
            &self.last_sps_pps
        } else {
            &self.pending_hdr
        };
        let has_sps = !hdr_slice.is_empty() || has_nal_type(data, 7);
        let rflags = u32::from(is_idr) | (u32::from(has_sps) << 1);
        h264_ring.push_frame(self.in_seq, rflags, hdr_slice, data);

        let Some(ref mut dev) = self.dev else {
            return SubmitOutcome::HardwareError;
        };
        let dst = dev.out_bufs[slot].map.as_mut_slice();
        let mut pos = 0usize;
        if !hdr_slice.is_empty() {
            dst[..hdr_slice.len()].copy_from_slice(hdr_slice);
            pos += hdr_slice.len();
        }
        dst[pos..pos + data.len()].copy_from_slice(data);
        pos += data.len();
        if pad_bytes > 0 {
            dst[pos..pos + pad_bytes].copy_from_slice(&self.filler_nal[..pad_bytes]);
            pos += pad_bytes;
        }

        if !prepend_cached && !self.pending_hdr.is_empty() {
            if has_nal_type(&self.pending_hdr, 7) {
                self.last_sps_pps.clear();
                self.last_sps_pps.extend_from_slice(&self.pending_hdr);
            }
            self.pending_hdr.clear();
        }

        self.record_submit_telemetry(tag_seq, data.len() as u32, is_idr);
        if self.can_eager_register() && !self.dmabuf_registered && ipc.has_client() {
            self.register_dmabufs_with_ipc(ipc);
        }

        let Some(ref mut dev) = self.dev else {
            return SubmitOutcome::HardwareError;
        };
        let mut ob = V4l2Buffer {
            type_: V4L2_BUF_TYPE_VIDEO_OUTPUT,
            memory: V4L2_MEMORY_MMAP,
            index: slot as u32,
            field: V4L2_FIELD_NONE,
            length: dev.out_bufs[slot].map.len() as u32,
            bytesused: pos as u32,
            timestamp: libc::timeval {
                tv_sec: 0,
                tv_usec: tag_seq as libc::suseconds_t,
            },
            ..V4l2Buffer::default()
        };
        // SAFETY: `VIDIOC_QBUF` takes `*mut V4l2Buffer`.
        if unsafe { xioctl(dev.fd.as_raw_fd(), VIDIOC_QBUF, &raw mut ob) }.is_err() {
            return SubmitOutcome::HardwareError;
        }
        dev.out_bufs[slot].queued = true;
        self.update_active_sps_and_streamon(&inc_sps[..inc_sps_len], ipc)
    }

    fn next_tag_seq(&mut self) -> u32 {
        self.in_seq = self.in_seq.wrapping_add(1);
        let mut tag_seq = self.in_seq & 0x7FFF_FFFF;
        if tag_seq == 0 || tag_seq == PREWARM_TAG_SEQ {
            self.in_seq = self.in_seq.wrapping_add(1);
            tag_seq = self.in_seq & 0x7FFF_FFFF;
        }
        tag_seq
    }

    fn record_submit_telemetry(&mut self, tag_seq: u32, bytes: u32, idr: bool) {
        let t_now_us = now_us();
        let gap_us = if self.last_submit_us > 0 && t_now_us >= self.last_submit_us {
            (t_now_us - self.last_submit_us).min(60_000_000) as u32
        } else {
            0
        };
        self.last_submit_us = t_now_us;
        self.ts_ring[(tag_seq as usize) % TS_RING] = SubmitSlot {
            ms: (t_now_us as f64) / 1000.0,
            bytes,
            gap_us,
            idr,
        };
    }

    fn update_active_sps_and_streamon(
        &mut self,
        incoming_sps: &[u8],
        ipc: &mut VideoIpcServer,
    ) -> SubmitOutcome {
        let out_streaming = self.dev.as_ref().is_some_and(|d| d.out_streaming);
        if !out_streaming {
            let Some(raw) = self.raw_fd() else {
                return SubmitOutcome::HardwareError;
            };
            if let Err(e) = v4l2::stream_on(raw, V4L2_BUF_TYPE_VIDEO_OUTPUT) {
                vpu_log!("CODA STREAMON OUTPUT: {e}");
                return SubmitOutcome::HardwareError;
            }
            if let Some(ref mut dev) = self.dev {
                dev.out_streaming = true;
            }
            self.active_sps.clear();
            if !incoming_sps.is_empty() {
                self.active_sps.extend_from_slice(incoming_sps);
            } else if let Some(sps) = extract_nal_payload(&self.last_sps_pps, 7) {
                self.active_sps.extend_from_slice(sps);
            }
            self.active_sps_origin = ActiveSpsOrigin::Real;
            if !self.start_capture(ipc, true) {
                return SubmitOutcome::HardwareError;
            }
        } else {
            if self.active_sps_origin != ActiveSpsOrigin::Synthetic
                && !incoming_sps.is_empty()
                && incoming_sps != self.active_sps.as_slice()
            {
                vpu_log!(
                    "CODA960_VPU_INBAND_SPS_PASSTHROUGH: incoming_sps={} prev_sps={} (keeping live stream)",
                    incoming_sps.len(),
                    self.active_sps.len()
                );
            }
            if !incoming_sps.is_empty() {
                self.active_sps.clear();
                self.active_sps.extend_from_slice(incoming_sps);
            }
            self.active_sps_origin = ActiveSpsOrigin::Real;
        }
        SubmitOutcome::Queued
    }

    /// Drain every ready decoded capture buffer immediately and hand off via zero-copy DMABUF IPC
    /// (or BGRA8888 SHM fallback when no DMABUF consumer is active).
    pub fn drain_captures(
        &mut self,
        ipc: &mut VideoIpcServer,
        shm: &mut ShmSurface,
        flight_rec: &FlightVpuEmitter,
        allow_present: bool,
    ) -> usize {
        let mut presented = 0usize;
        while let Some(cb) = self.dqbuf_capture_full() {
            let idx = cb.index;
            let tag_seq = cb.timestamp.tv_usec as u32;
            if !allow_present
                || tag_seq == PREWARM_TAG_SEQ
                || tag_seq < self.metrics.session_min_seq
            {
                self.qbuf_capture(idx);
                continue;
            }
            if (cb.flags & V4L2_BUF_FLAG_ERROR) != 0 || cb.bytesused == 0 {
                self.metrics.decode_error_streak += 1;
                vpu_log!(
                    "CODA960_VPU_CAP_ERROR: flags=0x{:x} bytesused={} streak={}",
                    cb.flags,
                    cb.bytesused,
                    self.metrics.decode_error_streak
                );
                if self.metrics.decode_error_streak >= 2 {
                    self.needs_reconfigure = true;
                }
                self.qbuf_capture(idx);
                continue;
            }
            self.metrics.decode_error_streak = 0;
            self.present_one_frame(idx, tag_seq, ipc, shm, flight_rec);
            presented += 1;
        }
        presented
    }

    fn present_one_frame(
        &mut self,
        idx: u32,
        tag_seq: u32,
        ipc: &mut VideoIpcServer,
        shm: &mut ShmSurface,
        flight_rec: &FlightVpuEmitter,
    ) {
        let t_done_us = now_us();
        let t_done = (t_done_us as f64) / 1000.0;
        let slot = self.ts_ring[(tag_seq as usize) % TS_RING];
        let vpu_ms = if tag_seq > 0 && tag_seq <= self.in_seq {
            t_done - slot.ms
        } else {
            0.0
        };

        self.metrics.out_seq = self.metrics.out_seq.wrapping_add(1);
        self.metrics.fps_frames += 1;
        let dt_fps = (t_done - self.metrics.fps_t0_ms) / 1000.0;
        if dt_fps >= 1.0 {
            let fps = (((self.metrics.fps_frames as f64) / dt_fps) * 10.0) as u32;
            self.metrics.fps_x10 = fps.min(600);
            shm.set_fps_x10(self.metrics.fps_x10);
            self.metrics.fps_t0_ms = t_done;
            self.metrics.fps_frames = 0;
        }

        if self.dmabuf_registered && ipc.has_client() {
            let edge_luma = self.dev.as_ref().map_or(0, |d| {
                sample_nv12_right_edge_luma(
                    d.cap_bufs[idx as usize].map.as_slice(),
                    self.geom.width,
                    self.geom.height,
                    self.geom.stride,
                )
            });
            if let Some(ref mut dev) = self.dev {
                dev.cap_bufs[idx as usize].in_display = true;
            }
            if !ipc.send_present(idx, self.metrics.out_seq, self.metrics.fps_x10, edge_luma) {
                self.qbuf_capture(idx);
            }
        } else {
            self.present_shm_fallback(idx, shm);
            self.qbuf_capture(idx);
        }

        let present_ms = now_ms() - t_done;
        self.emit_frame_logs(t_done_us, tag_seq, slot, vpu_ms, present_ms, flight_rec);
    }

    fn present_shm_fallback(&self, idx: u32, shm: &mut ShmSurface) {
        if self.geom.width < DST_W || self.geom.height < DST_H || self.geom.stride < DST_W {
            return;
        }
        let Some(ref dev) = self.dev else {
            return;
        };
        let src = dev.cap_bufs[idx as usize].map.as_slice();
        let y_size = self.geom.stride * self.geom.height;
        if src.len() < y_size {
            return;
        }
        let dst = shm.pixels_mut();
        match self.geom.pixfmt {
            CapturePixFmt::Nv12 => {
                nv12_to_bgra(
                    &src[..y_size],
                    &src[y_size..],
                    self.geom.stride,
                    self.geom.stride,
                    dst,
                );
            }
            CapturePixFmt::Yu12 => {
                let uv_stride = self.geom.stride >> 1;
                let uv_size = uv_stride * (self.geom.height >> 1);
                if src.len() >= y_size + uv_size * 2 {
                    yuv420_to_bgra(
                        &src[..y_size],
                        &src[y_size..y_size + uv_size],
                        &src[y_size + uv_size..],
                        self.geom.stride,
                        uv_stride,
                        dst,
                    );
                }
            }
        }
        shm.publish_frame(self.metrics.out_seq);
    }

    fn emit_frame_logs(
        &mut self,
        t_done_us: u64,
        tag_seq: u32,
        slot: SubmitSlot,
        vpu_ms: f64,
        present_ms: f64,
        flight_rec: &FlightVpuEmitter,
    ) {
        if !self.metrics.session_first_presented {
            self.metrics.session_first_presented = true;
            eprintln!(
                "BOOT_STAGE stage=vpu_first_idr_presented ts_us={t_done_us} vpu_ms={vpu_ms:.2} \
                 present_ms={present_ms:.3} dmabuf={} prewarmed={}",
                usize::from(self.dmabuf_registered),
                usize::from(self.prewarmed)
            );
            flight_rec.emit_boot_stage(
                "vpu_first_idr_presented",
                t_done_us,
                Some(vpu_ms),
                Some(if self.prewarmed { "prewarmed" } else { "cold" }),
            );
        }

        let lag = self.in_seq.wrapping_sub(tag_seq) as i32;
        flight_rec.emit_frame(FrameTelemetry {
            seq: self.metrics.out_seq,
            in_seq: self.in_seq,
            lag,
            bytes: if tag_seq > 0 { slot.bytes } else { 0 },
            idr: tag_seq > 0 && slot.idr,
            read_gap_us: if tag_seq > 0 { slot.gap_us } else { 0 },
            vpu_us: (vpu_ms.max(0.0) * 1000.0) as u32,
            present_us: (present_ms.max(0.0) * 1000.0) as u32,
        });

        let is_anomaly = vpu_ms > 20.0 || lag > 1;
        let is_summary = self.metrics.out_seq == 1
            || self
                .metrics
                .out_seq
                .wrapping_sub(self.metrics.last_frame_log_seq)
                >= 300
            || self.metrics.last_frame_log_us == 0
            || t_done_us >= self.metrics.last_frame_log_us + 10_000_000;
        if is_anomaly || is_summary {
            self.metrics.last_frame_log_seq = self.metrics.out_seq;
            self.metrics.last_frame_log_us = t_done_us;
            vpu_log!(
                "MZD_VPU_FRAME: backend=CODA960 dmabuf={} seq={} in_seq={} lag={lag} \
                 src={}x{} vpu_ms={vpu_ms:.2} present_ms={present_ms:.3} fps={:.1}{}",
                usize::from(self.dmabuf_registered),
                self.metrics.out_seq,
                self.in_seq,
                self.geom.width,
                self.geom.height,
                (self.metrics.fps_x10 as f64) / 10.0,
                if is_anomaly { " anomaly=1" } else { "" }
            );
        }
    }
}
