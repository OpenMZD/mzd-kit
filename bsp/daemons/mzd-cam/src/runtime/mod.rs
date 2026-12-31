// SPDX-License-Identifier: GPL-3.0-or-later
//! Main Linux capture event loop, stream gating, poll dispatch, and resync orchestration.

mod frame;
mod session;

pub use session::run;

use crate::dmabuf_ipc::CamDmabufRingState;
use crate::ipc_server::{CamIpcServer, IpcStepResult};
use crate::pipeline::{
    CamPipelineConfig, CamPipelineMode, VDIC_FRAME_TIMEOUT_MS, vdic_frame_timed_out,
};
use crate::pixel::CamYuvLut;
use crate::resync::CamResyncState;
use crate::shm::{CamShmMap, ShmScratchRows};
use crate::stream_gate::{
    CamStreamGate, CamStreamGateAction, CamStreamGatePhase, LiveStateShm, fuse_reverse_demand,
};
use crate::v4l2::{Adv7182I2c, V4l2BufferPool, cam_log, mono_ms};
use mzd_protocol::dmabuf::{CAM_SHM_SIGNAL_UNKNOWN, CAM_SHM_SIGNAL_WARMING, DmabufRegV2};
use session::RuntimeCounters;
use std::io;
use std::sync::atomic::{AtomicBool, Ordering};

struct CamRunner<'a> {
    pipe: CamPipelineConfig,
    cap: V4l2BufferPool,
    shm: CamShmMap,
    state_shm: LiveStateShm,
    ipc: Option<CamIpcServer>,
    reg_msg: DmabufRegV2,
    ring: CamDmabufRingState,
    gate: CamStreamGate,
    resync: CamResyncState,
    i2c: Option<Adv7182I2c>,
    yuv_lut: CamYuvLut,
    scratch: ShmScratchRows,
    rt: RuntimeCounters,
    stop: &'a AtomicBool,
}

enum PollOutcome {
    TimedOut,
    FatalQbuf,
    V4l2Error,
    V4l2Ready { pri: bool, readable: bool },
}

impl CamRunner<'_> {
    pub(super) const fn default_warming_sig(&self) -> u32 {
        if self.i2c.is_some() {
            CAM_SHM_SIGNAL_WARMING
        } else {
            CAM_SHM_SIGNAL_UNKNOWN
        }
    }

    pub(super) fn current_demand(&mut self, now_ms: u64) -> bool {
        let rev_state = self.state_shm.sync_and_read_reverse(now_ms);
        fuse_reverse_demand(self.shm.demand(), rev_state)
    }

    pub(super) fn run_loop(&mut self) -> Option<&'static str> {
        while !self.stop.load(Ordering::Relaxed) {
            let now_ms = mono_ms();
            if let Some(ipc) = self.ipc.as_mut() {
                ipc.ensure_listening(now_ms);
            }
            let demand = self.current_demand(now_ms);
            if !demand || matches!(self.gate.phase, CamStreamGatePhase::Cooldown) {
                self.rt.watchdog_since_ms = now_ms;
            }
            if let Err(reason) = self.handle_stream_gate(demand, now_ms) {
                return Some(reason);
            }
            let poll_ms = mono_ms();
            if vdic_frame_timed_out(
                self.pipe.mode,
                self.cap.is_streaming() && demand,
                self.rt.watchdog_since_ms,
                poll_ms,
            ) {
                return Some(if self.rt.has_usable_dma {
                    "frame_stall"
                } else {
                    "first_frame_timeout"
                });
            }
            let Some(poll_res) = self.poll_once(demand, poll_ms) else {
                return Some("poll_failed");
            };
            if matches!(poll_res, PollOutcome::FatalQbuf) {
                return Some("qbuf_err");
            }
            if !self.cap.is_streaming() {
                continue;
            }
            let post_demand = self.sync_demand_after_poll();
            match poll_res {
                PollOutcome::TimedOut => {}
                PollOutcome::FatalQbuf => return Some("qbuf_err"),
                PollOutcome::V4l2Error => return Some("poll_err"),
                PollOutcome::V4l2Ready { pri, readable } => {
                    if pri {
                        match self.handle_fim_event(post_demand) {
                            Ok(true) => continue,
                            Ok(false) => {}
                            Err(reason) => return Some(reason),
                        }
                    }
                    if readable && let Err(reason) = self.handle_frame() {
                        return Some(reason);
                    }
                }
            }
        }
        None
    }

    fn handle_stream_gate(&mut self, demand: bool, now_ms: u64) -> Result<(), &'static str> {
        match self.gate.step(demand, now_ms) {
            CamStreamGateAction::None => Ok(()),
            CamStreamGateAction::StreamOn => self.start_streaming(demand),
            CamStreamGateAction::StreamOff => self.stop_streaming_idle(),
        }
    }

    fn start_streaming(&mut self, demand: bool) -> Result<(), &'static str> {
        self.rt.has_usable_dma = false;
        let pre = self.i2c.as_ref().and_then(|i| i.poll_hw_lock(self.stop));
        self.cap.qbuf_all(self.stop).map_err(|e| {
            cam_log!("V4L2_CAM_ERR: reverse-gate VIDIOC_QBUF failed: {e}");
            "buf_setup_failed"
        })?;
        let t0 = mono_ms();
        self.cap.stream_on(self.stop).map_err(|e| {
            cam_log!("V4L2_CAM_ERR: VIDIOC_STREAMON failed: {e}");
            "streamon_failed"
        })?;
        self.gate.commit_streamon();
        let on_ms = mono_ms();
        self.rt.streamon_ms = on_ms;
        self.rt
            .reset_after_restart(self.pipe.post_restart_drop_frames);
        self.ring.on_stream_restart();
        self.resync = CamResyncState::new();
        self.resync.set_prev_demand(demand);
        match pre {
            Some((true, s1, s3)) => {
                self.rt.bg_hw_locked = Some(true);
                self.rt.last_s1 = s1;
                self.rt.last_s3 = s3;
                self.resync.record_bg_in_lock_snap(on_ms);
            }
            Some((false, _, _)) => self.rt.bg_hw_locked = Some(false),
            None => self.rt.bg_hw_locked = None,
        }
        self.rt.last_i2c_poll_ms = 0;
        if self.cap.fim_enabled {
            let _ = self.cap.drain_fim_events(self.stop);
        }
        let pre_i = match pre {
            Some((true, _, _)) => 1,
            Some((false, _, _)) => 0,
            None => -1,
        };
        cam_log!(
            "V4L2_CAM_STREAMON: bufs={} i2c={} pre_lock={pre_i} ioctl_ms={} fim={} rg16={} expbuf={} deint={} cycle={}",
            self.cap.nbufs(),
            if self.i2c.is_some() { "ok" } else { "absent" },
            on_ms.saturating_sub(t0),
            u8::from(self.cap.fim_enabled),
            u8::from(self.cap.geom.rg16_capture),
            u8::from(self.cap.dmabuf_ready()),
            self.pipe.mode_name,
            self.gate.streamon_count,
        );
        Ok(())
    }

    fn stop_streaming_idle(&mut self) -> Result<(), &'static str> {
        if let Some(ipc) = self.ipc.as_mut() {
            let _ = ipc.drain_releases(&mut self.ring, false, |_| Ok(()));
            if ipc.is_connected() && self.ring.held_count > 0 {
                ipc.reset_for_stream_restart(&mut self.ring, "idle_streamoff_reclaim");
            }
        }
        self.cap.stream_off(self.stop).map_err(|e| {
            cam_log!("V4L2_CAM_ERR: idle VIDIOC_STREAMOFF failed: {e}");
            "streamoff_failed"
        })?;
        self.gate.commit_streamoff();
        self.ring.on_stream_restart();
        self.resync = CamResyncState::new();
        self.rt.bg_hw_locked = None;
        self.rt.logged_locked = false;
        let sig = self.default_warming_sig();
        self.shm.set_inactive_and_signal(sig);
        self.rt.last_published_sig = sig;
        cam_log!(
            "V4L2_CAM_IDLE_STREAMOFF: dma={} published_seq={} ipc={} deint={} cycle={}",
            self.rt.dma_frames,
            self.rt.seq,
            u8::from(self.ipc.as_ref().is_some_and(CamIpcServer::is_connected)),
            self.pipe.mode_name,
            self.gate.streamoff_count,
        );
        Ok(())
    }

    fn poll_once(&mut self, demand: bool, poll_ms: u64) -> Option<PollOutcome> {
        let mut pfds = [libc::pollfd {
            fd: -1,
            events: 0,
            revents: 0,
        }; 3];
        let (mut nfds, mut v4l2_idx, mut listen_idx, mut ipc_idx) = (0usize, None, None, None);
        if self.cap.is_streaming() {
            v4l2_idx = Some(nfds);
            pfds[nfds] = libc::pollfd {
                fd: self.cap.raw_fd(),
                events: libc::POLLIN
                    | if self.cap.fim_enabled {
                        libc::POLLPRI
                    } else {
                        0
                    },
                revents: 0,
            };
            nfds += 1;
        }
        if let Some(lfd) = self.ipc.as_ref().and_then(CamIpcServer::listen_raw_fd) {
            listen_idx = Some(nfds);
            pfds[nfds] = libc::pollfd {
                fd: lfd,
                events: libc::POLLIN,
                revents: 0,
            };
            nfds += 1;
        }
        if let Some(cfd) = self.ipc.as_ref().and_then(CamIpcServer::client_raw_fd) {
            ipc_idx = Some(nfds);
            pfds[nfds] = libc::pollfd {
                fd: cfd,
                events: libc::POLLIN,
                revents: 0,
            };
            nfds += 1;
        }
        let mut timeout_ms = self.gate.poll_timeout_ms(poll_ms);
        if self.cap.is_streaming()
            && demand
            && matches!(self.pipe.mode, CamPipelineMode::Vdic60p)
            && poll_ms >= self.rt.watchdog_since_ms
        {
            let rem = VDIC_FRAME_TIMEOUT_MS.saturating_sub(poll_ms - self.rt.watchdog_since_ms);
            timeout_ms = timeout_ms.min(rem as i32);
        }
        let pr = unsafe {
            let ptr = if nfds > 0 {
                pfds.as_mut_ptr()
            } else {
                std::ptr::null_mut()
            };
            libc::poll(ptr, nfds as libc::nfds_t, timeout_ms)
        };
        if pr < 0 {
            let err = io::Error::last_os_error();
            if err.raw_os_error() == Some(libc::EINTR) {
                return Some(PollOutcome::TimedOut);
            }
            cam_log!("V4L2_CAM_ERR: poll failed: {err}");
            return None;
        }

        let (stream_active, cap_ref, stop) = (self.cap.is_streaming(), &self.cap, self.stop);
        if let Some(idx) = ipc_idx
            && (pfds[idx].revents & (libc::POLLIN | libc::POLLHUP | libc::POLLERR)) != 0
            && let Some(ipc) = self.ipc.as_mut()
            && ipc.drain_releases(&mut self.ring, stream_active, |i| cap_ref.qbuf(i, stop))
                == IpcStepResult::FatalQbufError
        {
            return Some(PollOutcome::FatalQbuf);
        }
        if let Some(idx) = listen_idx
            && (pfds[idx].revents & libc::POLLIN) != 0
            && let Some(ipc) = self.ipc.as_mut()
            && ipc.accept_pending(
                &mut self.ring,
                stream_active,
                &self.reg_msg,
                &cap_ref.dmabuf_fds,
                |i| cap_ref.qbuf(i, stop),
            ) == IpcStepResult::FatalQbufError
        {
            return Some(PollOutcome::FatalQbuf);
        }
        if pr == 0 {
            return Some(PollOutcome::TimedOut);
        }
        let Some(vidx) = v4l2_idx else {
            return Some(PollOutcome::TimedOut);
        };
        let rev = pfds[vidx].revents;
        if (rev & (libc::POLLERR | libc::POLLHUP | libc::POLLNVAL)) != 0
            && (rev & libc::POLLIN) == 0
        {
            cam_log!(
                "V4L2_CAM_ERR: v4l2 poll error revents=0x{rev:x} dma={}",
                self.rt.dma_frames
            );
            return Some(PollOutcome::V4l2Error);
        }
        Some(PollOutcome::V4l2Ready {
            pri: (rev & libc::POLLPRI) != 0,
            readable: (rev & libc::POLLIN) != 0,
        })
    }

    fn sync_demand_after_poll(&mut self) -> bool {
        let demand = self.current_demand(mono_ms());
        if self
            .resync
            .on_demand_preserve_bg_lock(demand, self.rt.bg_hw_locked)
            && self.cap.fim_enabled
        {
            let _ = self.cap.drain_fim_events(self.stop);
        }
        if !demand
            && self.i2c.is_some()
            && !(self.rt.bg_hw_locked == Some(true) && self.resync.bg_locked_snapped())
        {
            self.rt.logged_locked = false;
            self.shm.set_signal_state(CAM_SHM_SIGNAL_WARMING);
            self.rt.last_published_sig = CAM_SHM_SIGNAL_WARMING;
        }
        demand
    }

    fn handle_fim_event(&mut self, demand: bool) -> Result<bool, &'static str> {
        if !self.cap.drain_fim_events(self.stop) || !demand {
            return Ok(false);
        }
        let fim_locked = self
            .i2c
            .as_ref()
            .and_then(|i| i.poll_hw_lock(self.stop))
            .map(|(l, _, _)| l);
        if self
            .resync
            .should_fim(demand, self.i2c.is_some(), fim_locked, mono_ms())
        {
            self.perform_resync_restart("imx_fim_interval_error", false)?;
            self.resync.record_fim(mono_ms());
            return Ok(true);
        } else if self.resync.fim_cap_reached() && !self.resync.fim_cap_logged() {
            self.resync.mark_fim_cap_logged();
            cam_log!(
                "V4L2_CAM_FIM_CAP_REACHED: resyncs={} (keeping live stream without further FIM resets)",
                self.resync.fim_resyncs_this_reverse
            );
        }
        Ok(false)
    }

    pub(super) fn perform_resync_restart(
        &mut self,
        reason: &str,
        allow_inplace: bool,
    ) -> Result<(), &'static str> {
        let sig = self.default_warming_sig();
        self.shm.set_inactive_and_signal(sig);
        self.rt.last_published_sig = sig;
        if let Some(ipc) = self.ipc.as_mut() {
            if allow_inplace && ipc.is_connected() {
                let _ = ipc.drain_releases(&mut self.ring, false, |_| Ok(()));
                if ipc.is_connected() {
                    if self.ring.can_restart_inplace() {
                        cam_log!(
                            "V4L2_CAM_DMABUF_IPC: restart_inplace reason={reason} held={}",
                            self.ring.held_count
                        );
                    } else {
                        ipc.reset_for_stream_restart(&mut self.ring, reason);
                    }
                }
            } else {
                ipc.reset_for_stream_restart(&mut self.ring, reason);
            }
        }
        self.cap.restart_stream(reason, self.stop).map_err(|e| {
            cam_log!("V4L2_CAM_ERR: restart_stream({reason}) failed: {e}");
            "resync_failed"
        })?;
        self.ring.on_stream_restart();
        self.rt
            .reset_after_restart(self.pipe.post_restart_drop_frames);
        Ok(())
    }

    pub(super) fn shutdown_log(&mut self) {
        let sig = self.default_warming_sig();
        self.shm.set_inactive_and_signal(sig);
        if let Some(ipc) = self.ipc.as_mut() {
            ipc.send_stop_and_close();
        }
        if self.cap.is_streaming() {
            let _ = self.cap.stream_off(self.stop);
        }
        cam_log!(
            "V4L2_CAM_STOP: published_seq={} dma={} deint={} cycles_on={} cycles_off={}",
            self.rt.seq,
            self.rt.dma_frames,
            self.pipe.mode_name,
            self.gate.streamon_count,
            self.gate.streamoff_count,
        );
    }
}
