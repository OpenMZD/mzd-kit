// SPDX-License-Identifier: GPL-3.0-or-later
//! RAII `AF_UNIX` `SOCK_SEQPACKET` DMA-BUF IPC server (`/run/mzd/camera.sock`).

use crate::dmabuf_ipc::{
    CAM_DMABUF_MAX_BUFS, CAM_IPC_RECONNECT_INTERVAL_MS, CamDmabufRingState, should_retry_connect,
};
use crate::v4l2::cam_log;
use mzd_media_sys::unix_ipc::{
    SingleConsumerServer, is_would_block, pod_as_bytes, pod_as_bytes_mut, recv_packet_nonblock,
    send_exact_nonblock, send_with_scm_rights,
};
use mzd_protocol::dmabuf::{
    DMABUF_CMD_PRESENT, DMABUF_CMD_RELEASE, DMABUF_CMD_STOP, DmabufPresent, DmabufRegV2,
    DmabufRelease,
};
use std::io;
use std::mem::size_of;
use std::os::fd::{AsRawFd, OwnedFd, RawFd};
use std::path::PathBuf;

/// Outcome of draining consumer `RELEASE` packets or handling disconnects.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IpcStepResult {
    Ok,
    Disconnected,
    FatalQbufError,
}

/// Outcome of sending one `PRESENT` message to the active consumer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PresentOutcome {
    Sent,
    Skipped,
    FatalQbufError,
}

fn send_register_v2_with_fds(
    fd: RawFd,
    reg: &DmabufRegV2,
    dmabuf_fds: &[OwnedFd],
) -> io::Result<()> {
    if dmabuf_fds.is_empty() || dmabuf_fds.len() > CAM_DMABUF_MAX_BUFS {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "invalid fd count",
        ));
    }
    let mut raw_fds = [0 as RawFd; CAM_DMABUF_MAX_BUFS];
    for (slot, owned) in raw_fds.iter_mut().zip(dmabuf_fds.iter()) {
        *slot = owned.as_raw_fd();
    }
    send_with_scm_rights(
        fd,
        unsafe { pod_as_bytes(reg) },
        &raw_fds[..dmabuf_fds.len()],
    )
}

/// RAII single-consumer `camera.sock` server backed by [`SingleConsumerServer`].
pub struct CamIpcServer {
    srv: SingleConsumerServer,
    last_listen_try_ms: u64,
    last_bind_err: Option<String>,
}

impl CamIpcServer {
    pub fn new(sock_path: PathBuf) -> Self {
        let mut s = Self {
            srv: SingleConsumerServer::new(sock_path, DMABUF_CMD_STOP),
            last_listen_try_ms: 0,
            last_bind_err: None,
        };
        s.try_bind_listener();
        s
    }

    fn try_bind_listener(&mut self) {
        match self.srv.bind() {
            Ok(()) => {
                cam_log!(
                    "V4L2_CAM_DMABUF_IPC: listening sock={} mode=0660 single_consumer=1",
                    self.srv.path().display()
                );
                self.last_bind_err = None;
            }
            Err(e) => {
                let msg = e.to_string();
                if self.last_bind_err.as_deref() != Some(msg.as_str()) {
                    cam_log!(
                        "V4L2_CAM_ERR: bind camera.sock {} failed: {msg}",
                        self.srv.path().display()
                    );
                    self.last_bind_err = Some(msg);
                }
            }
        }
    }

    pub fn listen_raw_fd(&self) -> Option<RawFd> {
        self.srv.listen_raw_fd()
    }

    pub fn client_raw_fd(&self) -> Option<RawFd> {
        self.srv.client_raw_fd()
    }

    pub fn is_connected(&self) -> bool {
        self.srv.has_client()
    }

    pub fn ensure_listening(&mut self, now_ms: u64) {
        if !self.srv.is_listening()
            && should_retry_connect(
                now_ms,
                self.last_listen_try_ms,
                CAM_IPC_RECONNECT_INTERVAL_MS,
            )
        {
            self.last_listen_try_ms = now_ms;
            self.try_bind_listener();
        }
    }

    pub fn send_stop_and_close(&mut self) {
        self.srv.close_client();
    }

    pub fn disconnect_and_reclaim<F: FnMut(u32) -> io::Result<()>>(
        &mut self,
        ring: &mut CamDmabufRingState,
        stream_active: bool,
        reason: &str,
        mut requeue_fn: F,
    ) -> IpcStepResult {
        self.srv.close_client();
        let mut reclaim = [0u32; CAM_DMABUF_MAX_BUFS];
        let count = ring.collect_reclaim(&mut reclaim);
        if stream_active {
            for &idx in &reclaim[..count] {
                if let Err(e) = requeue_fn(idx) {
                    cam_log!("V4L2_CAM_ERR: reclaim VIDIOC_QBUF[{idx}] failed: {e}");
                    return IpcStepResult::FatalQbufError;
                }
            }
        }
        cam_log!("V4L2_CAM_DMABUF_IPC: disconnected reason={reason} reclaimed={count}");
        IpcStepResult::Disconnected
    }

    pub fn reset_for_stream_restart(&mut self, ring: &mut CamDmabufRingState, reason: &str) {
        if ring.prepare_restart(self.srv.has_client(), &mut self.last_listen_try_ms) {
            self.srv.close_client();
            cam_log!("V4L2_CAM_DMABUF_IPC: reset reason={reason} (closed client before STREAMOFF)");
        }
    }

    pub fn drain_releases<F: FnMut(u32) -> io::Result<()>>(
        &mut self,
        ring: &mut CamDmabufRingState,
        stream_active: bool,
        mut requeue_fn: F,
    ) -> IpcStepResult {
        let Some(client_raw) = self.srv.client_raw_fd() else {
            return IpcStepResult::Ok;
        };
        loop {
            let mut rel = DmabufRelease::default();
            match recv_packet_nonblock(client_raw, unsafe { pod_as_bytes_mut(&mut rel) }) {
                Ok(n) if n == size_of::<DmabufRelease>() => {
                    if rel.cmd == DMABUF_CMD_RELEASE
                        && ring.on_release(rel.buf_idx)
                        && stream_active
                        && let Err(e) = requeue_fn(rel.buf_idx)
                    {
                        cam_log!(
                            "V4L2_CAM_ERR: release VIDIOC_QBUF[{}] failed: {e}",
                            rel.buf_idx
                        );
                        return IpcStepResult::FatalQbufError;
                    }
                }
                Ok(0) => {
                    return self.disconnect_and_reclaim(
                        ring,
                        stream_active,
                        "peer_eof",
                        requeue_fn,
                    );
                }
                Ok(_) => {}
                Err(e) if is_would_block(&e) => return IpcStepResult::Ok,
                Err(_) => {
                    return self.disconnect_and_reclaim(
                        ring,
                        stream_active,
                        "recv_err",
                        requeue_fn,
                    );
                }
            }
        }
    }

    pub fn accept_pending<F: FnMut(u32) -> io::Result<()>>(
        &mut self,
        ring: &mut CamDmabufRingState,
        stream_active: bool,
        reg: &DmabufRegV2,
        dmabuf_fds: &[OwnedFd],
        mut requeue_fn: F,
    ) -> IpcStepResult {
        while let Some(new_fd) = self.srv.accept_next() {
            if self.srv.has_client() {
                if self.drain_releases(ring, stream_active, &mut requeue_fn)
                    == IpcStepResult::FatalQbufError
                {
                    return IpcStepResult::FatalQbufError;
                }
                if self.srv.has_client() {
                    if !self.srv.client_is_dead() {
                        cam_log!(
                            "V4L2_CAM_DMABUF_IPC: rejected extra consumer (active client alive)"
                        );
                        continue;
                    }
                    if self.disconnect_and_reclaim(
                        ring,
                        stream_active,
                        "peer_replaced_dead",
                        &mut requeue_fn,
                    ) == IpcStepResult::FatalQbufError
                    {
                        return IpcStepResult::FatalQbufError;
                    }
                }
            }
            if let Err(e) = send_register_v2_with_fds(new_fd.as_raw_fd(), reg, dmabuf_fds) {
                cam_log!("V4L2_CAM_WARN: REGISTER_BUFFERS_V2 sendmsg failed: {e}");
                continue;
            }
            cam_log!(
                "V4L2_CAM_DMABUF_IPC: registered consumer path={} bufs={} {}x{} bpl={} fourcc=RG16",
                self.srv.path().display(),
                reg.count,
                reg.width,
                reg.height,
                reg.y_stride
            );
            self.srv.set_client(new_fd);
        }
        IpcStepResult::Ok
    }

    pub fn send_present<F: FnMut(u32) -> io::Result<()>>(
        &mut self,
        ring: &mut CamDmabufRingState,
        stream_active: bool,
        present: &DmabufPresent,
        requeue_fn: F,
    ) -> PresentOutcome {
        let Some(client_raw) = self.srv.client_raw_fd() else {
            return PresentOutcome::Skipped;
        };
        debug_assert_eq!(present.cmd, DMABUF_CMD_PRESENT);
        match send_exact_nonblock(client_raw, unsafe { pod_as_bytes(present) }) {
            Ok(()) => PresentOutcome::Sent,
            Err(e) if is_would_block(&e) => PresentOutcome::Skipped,
            Err(_) => {
                match self.disconnect_and_reclaim(ring, stream_active, "present_err", requeue_fn) {
                    IpcStepResult::FatalQbufError => PresentOutcome::FatalQbufError,
                    IpcStepResult::Ok | IpcStepResult::Disconnected => PresentOutcome::Skipped,
                }
            }
        }
    }
}
