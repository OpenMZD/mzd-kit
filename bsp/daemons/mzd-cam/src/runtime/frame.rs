// SPDX-License-Identifier: GPL-3.0-or-later
//! Per-frame DQBUF processing, ADV7182 lock polling, detail logging, DMA-BUF present, and SHM write.

use super::CamRunner;
use crate::dmabuf_ipc::{
    CAM_WARMUP_GRACE_MS, encode_present_signal, should_suppress_warming_present,
};
use crate::ipc_server::{CamIpcServer, IpcStepResult, PresentOutcome};
use crate::pipeline::{V4L2_FIELD_SEQ_BT, V4L2_FIELD_SEQ_TB};
use crate::pixel::{compute_detail_metrics_rg16, compute_detail_metrics_yuv422};
use crate::resync::should_poll_i2c_now;
use crate::shm::{CAM_RG16_HEIGHT, CAM_RG16_WIDTH, ShmPublishMeta, measure_fps_x10, next_slot};
use crate::v4l2::{cam_log, mono_ms};
use mzd_media_sys::v4l2::{V4L2_BUF_FLAG_ERROR, V4l2Buffer};
use mzd_protocol::dmabuf::{
    CAM_SHM_SIGNAL_LOCKED, CAM_SHM_SIGNAL_UNKNOWN, CAM_SHM_SIGNAL_WARMING, DMABUF_CMD_PRESENT,
    DmabufPresent,
};

impl CamRunner<'_> {
    pub(super) fn handle_frame(&mut self) -> Result<(), &'static str> {
        let buf = match self.cap.dqbuf(self.stop) {
            Ok(b) => b,
            Err(e) if e.raw_os_error() == Some(libc::EAGAIN) => return Ok(()),
            Err(e) => {
                cam_log!("V4L2_CAM_ERR: VIDIOC_DQBUF failed: {e}");
                return Err("dqbuf_err");
            }
        };
        let idx = buf.index as usize;
        if idx >= self.cap.bufs.len() {
            cam_log!("V4L2_CAM_ERR: invalid DQBUF index {}", buf.index);
            return Err("bad_index");
        }
        let _ = self.ring.on_dqbuf(buf.index);
        self.rt.dma_frames += 1;

        let bad_dma = (buf.flags & V4L2_BUF_FLAG_ERROR) != 0
            || (buf.bytesused as usize) < self.cap.geom.min_frame_bytes
            || (buf.bytesused as usize) > self.cap.bufs[idx].len();

        let buffer_ms = mono_ms();
        let demand = self.current_demand(buffer_ms);
        if self
            .resync
            .on_demand_preserve_bg_lock(demand, self.rt.bg_hw_locked)
            && self.cap.fim_enabled
        {
            let _ = self.cap.drain_fim_events(self.stop);
        }

        if demand && bad_dma && self.handle_bad_dma_under_demand()? {
            return Ok(());
        }
        if self.poll_adv7182_bg_lock(demand)? {
            return Ok(());
        }
        if bad_dma || self.rt.post_restart_drop > 0 {
            if !bad_dma {
                self.rt.watchdog_since_ms = buffer_ms;
                self.rt.post_restart_drop -= 1;
            }
            if self.i2c.is_some() {
                self.shm.set_signal_state(CAM_SHM_SIGNAL_WARMING);
                self.rt.last_published_sig = CAM_SHM_SIGNAL_WARMING;
            }
            return self.requeue_buffer(buf.index, "discard_qbuf_failed");
        }

        self.rt.has_usable_dma = true;
        self.rt.watchdog_since_ms = buffer_ms;
        let sig_state = self.resolve_signal_state(demand);
        self.maybe_log_detail(&buf, demand, sig_state);

        if !self.try_present_dmabuf(&buf, demand, sig_state)? {
            let ipc_connected = self.ipc.as_ref().is_some_and(CamIpcServer::is_connected);
            if !ipc_connected && (self.rt.seq == 0 || demand) {
                self.publish_shm_frame(&buf, sig_state);
            } else if self
                .rt
                .dma_frames
                .is_multiple_of(u64::from(self.pipe.warm_dma_log_interval))
            {
                let fps_x10 = self.rt.update_fps_window(mono_ms(), false);
                cam_log!(
                    "V4L2_CAM_WARM_DMA: dma={} published_seq={} bytes={} ipc={} held={} deint={} fps_x10={fps_x10}",
                    self.rt.dma_frames,
                    self.rt.seq,
                    buf.bytesused,
                    u8::from(ipc_connected),
                    self.ring.held_count,
                    self.pipe.mode_name,
                );
            }
            self.requeue_buffer(buf.index, "qbuf_err")?;
        }
        Ok(())
    }

    fn handle_bad_dma_under_demand(&mut self) -> Result<bool, &'static str> {
        if self.resync.should_buf_err(true, mono_ms()) {
            self.perform_resync_restart("v4l2_buf_flag_error", false)?;
            self.resync.record_buf_err(mono_ms());
            return Ok(true);
        }
        if self.rt.has_usable_dma {
            let sig = self.default_warming_sig();
            self.shm.set_inactive_and_signal(sig);
            self.rt.last_published_sig = sig;
            self.rt.logged_locked = false;
            self.rt.has_usable_dma = false;
            if let Some(ipc) = self.ipc.as_mut()
                && ipc.is_connected()
            {
                let (cap_ref, stop) = (&self.cap, self.stop);
                if ipc.disconnect_and_reclaim(
                    &mut self.ring,
                    cap_ref.is_streaming(),
                    "bad_dma",
                    |i| cap_ref.qbuf(i, stop),
                ) == IpcStepResult::FatalQbufError
                {
                    return Err("qbuf_err");
                }
            }
        }
        Ok(false)
    }

    fn poll_adv7182_bg_lock(&mut self, demand: bool) -> Result<bool, &'static str> {
        let Some(i2c) = self.i2c.as_ref() else {
            return Ok(false);
        };
        let now_ms = mono_ms();
        if !should_poll_i2c_now(
            demand,
            self.rt.bg_hw_locked,
            self.resync.bg_locked_snapped(),
            now_ms,
            self.rt.last_i2c_poll_ms,
        ) {
            return Ok(false);
        }
        self.rt.last_i2c_poll_ms = now_ms;
        let Some((locked, s1, s3)) = i2c.poll_hw_lock(self.stop) else {
            return Ok(false);
        };
        self.rt.last_s1 = s1;
        self.rt.last_s3 = s3;
        self.rt.bg_hw_locked = Some(locked);
        if self.resync.on_bg_lock_sample(Some(locked)) {
            self.perform_resync_restart("adv7182_in_lock", true)?;
            self.resync.record_bg_in_lock_snap(mono_ms());
            return Ok(true);
        }
        if !locked {
            self.rt.logged_locked = false;
        }
        Ok(false)
    }

    fn resolve_signal_state(&mut self, demand: bool) -> u32 {
        let sig_state = if self.i2c.is_none() {
            CAM_SHM_SIGNAL_UNKNOWN
        } else if self.rt.bg_hw_locked == Some(true) && self.resync.bg_locked_snapped() {
            if !self.rt.logged_locked {
                self.rt.logged_locked = true;
                cam_log!(
                    "V4L2_CAM_LOCKED: seq={} bg={} s1=0x{:02x} s3=0x{:02x}",
                    self.rt.seq + 1,
                    u8::from(!demand),
                    self.rt.last_s1,
                    self.rt.last_s3,
                );
            }
            CAM_SHM_SIGNAL_LOCKED
        } else {
            CAM_SHM_SIGNAL_WARMING
        };
        if sig_state != self.rt.last_published_sig {
            self.shm.set_signal_state(sig_state);
            self.rt.last_published_sig = sig_state;
        }
        sig_state
    }

    fn maybe_log_detail(&mut self, buf: &V4l2Buffer, demand: bool, sig_state: u32) {
        let g = self.cap.geom;
        if !self.rt.detail_enabled
            || !demand
            || sig_state != CAM_SHM_SIGNAL_LOCKED
            || (buf.flags & V4L2_BUF_FLAG_ERROR) != 0
            || self.rt.seq == 0
            || g.field == V4L2_FIELD_SEQ_BT
            || g.field == V4L2_FIELD_SEQ_TB
        {
            return;
        }
        let region = &self.cap.bufs[buf.index as usize];
        if g.src_h == 0
            || g.bpl > region.len() / g.src_h
            || g.bpl > (buf.bytesused as usize) / g.src_h
        {
            return;
        }
        let now = mono_ms();
        if now < self.rt.next_detail_ms || now < self.rt.streamon_ms.saturating_add(500) {
            return;
        }
        let m = if g.rg16_capture && g.src_w == CAM_RG16_WIDTH && g.src_h == CAM_RG16_HEIGHT {
            compute_detail_metrics_rg16(region.as_slice(), g.bpl)
        } else if !g.rg16_capture {
            compute_detail_metrics_yuv422(region.as_slice(), g.src_w, g.src_h, g.bpl, g.is_yuyv)
        } else {
            None
        };
        let Some(m) = m else {
            return;
        };
        let det_fps_x10 = if self.rt.detail_prev_ms > 0 && now > self.rt.detail_prev_ms {
            measure_fps_x10(
                self.rt.dma_frames.saturating_sub(self.rt.detail_prev_dma) as u32,
                now - self.rt.detail_prev_ms,
            )
        } else if now > self.rt.rate_window_ms {
            measure_fps_x10(
                self.rt.dma_frames.saturating_sub(self.rt.rate_window_dma) as u32,
                now - self.rt.rate_window_ms,
            )
        } else {
            0
        };
        let fps = if det_fps_x10 != 0 {
            det_fps_x10
        } else {
            self.rt.last_fps_x10
        };
        let out_w = if self.ipc.as_ref().is_some_and(CamIpcServer::is_connected) {
            g.src_w
        } else {
            g.shm_out_w
        };
        cam_log!(
            "V4L2_CAM_DETAIL: dma_seq={} deint={} field={} buf={}x{} out={}x{} bpl={} fps_x10={} target_fps_x10={} samples={} dx_x100={} dy_x100={} dy2_x100={} alternating={}",
            buf.sequence,
            self.pipe.mode_name,
            g.field,
            g.src_w,
            g.src_h,
            out_w,
            g.src_h,
            g.bpl,
            fps,
            self.pipe.nominal_fps_x10,
            m.samples,
            m.dx_x100,
            m.dy_x100,
            m.dy2_x100,
            m.alternating,
        );
        self.rt.detail_prev_ms = now;
        self.rt.detail_prev_dma = self.rt.dma_frames;
        self.rt.next_detail_ms = now + 1_000;
    }

    fn try_present_dmabuf(
        &mut self,
        buf: &V4l2Buffer,
        demand: bool,
        sig_state: u32,
    ) -> Result<bool, &'static str> {
        let suppress = should_suppress_warming_present(
            sig_state,
            CAM_SHM_SIGNAL_WARMING,
            mono_ms(),
            self.rt.streamon_ms,
            CAM_WARMUP_GRACE_MS,
        );
        let Some(ipc) = self.ipc.as_mut() else {
            return Ok(false);
        };
        if !ipc.is_connected() || !demand || suppress {
            return Ok(false);
        }
        self.shm.set_signal_state(sig_state);
        let (cap_ref, stop) = (&self.cap, self.stop);
        if ipc.drain_releases(&mut self.ring, cap_ref.is_streaming(), |i| {
            cap_ref.qbuf(i, stop)
        }) == IpcStepResult::FatalQbufError
        {
            return Err("qbuf_err");
        }
        if !ipc.is_connected() || !self.ring.can_present() {
            return Ok(false);
        }
        let present = DmabufPresent {
            cmd: DMABUF_CMD_PRESENT,
            buf_idx: buf.index,
            seq: self.rt.seq.wrapping_add(1),
            fps_x10: self.rt.last_fps_x10,
            meta_word: encode_present_signal(sig_state),
        };
        match ipc.send_present(&mut self.ring, cap_ref.is_streaming(), &present, |i| {
            cap_ref.qbuf(i, stop)
        }) {
            PresentOutcome::FatalQbufError => return Err("qbuf_err"),
            PresentOutcome::Skipped => return Ok(false),
            PresentOutcome::Sent => {}
        }
        self.rt.seq = self.rt.seq.wrapping_add(1);
        let _ = self.ring.mark_presented(buf.index);
        if self.rt.seq == 1 || self.rt.seq.is_multiple_of(self.pipe.log_frame_interval) {
            let fps_x10 = self.rt.update_fps_window(mono_ms(), self.rt.seq == 1);
            cam_log!(
                "V4L2_CAM_FRAME: seq={} dma={} bytes={} sig={sig_state} mode=dmabuf_rg16 deint={} buf={} held={} fps_x10={fps_x10}",
                self.rt.seq,
                self.rt.dma_frames,
                buf.bytesused,
                self.pipe.mode_name,
                buf.index,
                self.ring.held_count,
            );
        }
        Ok(true)
    }

    fn publish_shm_frame(&mut self, buf: &V4l2Buffer, sig_state: u32) {
        let slot = next_slot(self.rt.current_slot);
        let src = self.cap.bufs[buf.index as usize].as_slice();
        let meta = ShmPublishMeta {
            slot,
            fps_x10: self.rt.last_fps_x10,
            sig_state,
        };
        if !self.shm.write_and_publish_frame(
            src,
            self.cap.geom.shm_frame_format(),
            &self.yuv_lut,
            &mut self.scratch,
            meta,
            &mut self.rt.seq,
        ) {
            cam_log!(
                "V4L2_CAM_WARN: skipped SHM frame publish due to invalid frame geometry ({}x{} bpl={})",
                self.cap.geom.src_w,
                self.cap.geom.src_h,
                self.cap.geom.bpl,
            );
            return;
        }
        self.rt.current_slot = slot;
        if self.rt.seq == 1 || self.rt.seq.is_multiple_of(self.pipe.log_frame_interval) {
            let fps_x10 = self.rt.update_fps_window(mono_ms(), self.rt.seq == 1);
            cam_log!(
                "V4L2_CAM_FRAME: seq={} dma={} bytes={} sig={sig_state} slot={slot} deint={} fps_x10={fps_x10}",
                self.rt.seq,
                self.rt.dma_frames,
                buf.bytesused,
                self.pipe.mode_name,
            );
        }
    }

    fn requeue_buffer(&mut self, idx: u32, err_tag: &'static str) -> Result<(), &'static str> {
        self.cap.qbuf(idx, self.stop).map_err(|e| {
            cam_log!("V4L2_CAM_ERR: VIDIOC_QBUF[{idx}] failed: {e}");
            err_tag
        })?;
        self.ring.on_qbuf(idx);
        Ok(())
    }
}
