// SPDX-License-Identifier: GPL-3.0-or-later
//! Fail-closed single-consumer `/run/mzd/video.sock` (`SOCK_SEQPACKET` + `SCM_RIGHTS`) server
//! and `/run/mzd/vpu-stream.sock` (`SOCK_STREAM`) listener.

pub use crate::stream_reader::StreamFrameReader;
pub use mzd_media_sys::unix_ipc::safe_unlink_socket;

use crate::{VIDEO_SOCK_PATH, vpu_log};
use mzd_media_sys::unix_ipc::{
    SingleConsumerServer, accept_nonblock, bind_unix_listener, is_would_block, pod_as_bytes,
    pod_as_bytes_mut, recv_packet_nonblock, send_exact_nonblock, send_with_scm_rights,
};
use mzd_protocol::dmabuf::{
    DMABUF_CMD_PRESENT, DMABUF_CMD_RELEASE, DMABUF_CMD_STOP, DmabufPresent, DmabufRegV1,
    DmabufRelease,
};
use std::io;
use std::mem::size_of;
use std::os::fd::{AsRawFd, OwnedFd, RawFd};
use std::path::{Path, PathBuf};

/// RAII listener for `/run/mzd/vpu-stream.sock` (`AF_UNIX` `SOCK_STREAM`), unlinking on drop.
pub struct StreamListener {
    fd: OwnedFd,
    sock_path: PathBuf,
}

impl StreamListener {
    pub fn bind(sock_path: impl Into<PathBuf>) -> io::Result<Self> {
        let sock_path = sock_path.into();
        let fd = bind_unix_listener(&sock_path, false)?;
        Ok(Self { fd, sock_path })
    }

    #[inline]
    pub fn raw_fd(&self) -> RawFd {
        self.fd.as_raw_fd()
    }

    pub fn accept_client(&self) -> io::Result<OwnedFd> {
        let cfd = accept_nonblock(self.fd.as_raw_fd())?;
        let rcvbuf: libc::c_int = 1024 * 1024;
        unsafe {
            let _ = libc::setsockopt(
                cfd.as_raw_fd(),
                libc::SOL_SOCKET,
                libc::SO_RCVBUF,
                (&raw const rcvbuf).cast(),
                size_of::<libc::c_int>() as libc::socklen_t,
            );
        }
        Ok(cfd)
    }
}

impl Drop for StreamListener {
    fn drop(&mut self) {
        let _ = safe_unlink_socket(&self.sock_path);
    }
}

/// Fail-closed single-consumer L1 `SOCK_SEQPACKET` server for `/run/mzd/video.sock`.
pub struct VideoIpcServer {
    srv: SingleConsumerServer,
}

impl VideoIpcServer {
    pub fn new(sock_path: impl Into<PathBuf>) -> Self {
        Self {
            srv: SingleConsumerServer::new(sock_path, DMABUF_CMD_STOP),
        }
    }

    pub fn default_path() -> Self {
        Self::new(Path::new(VIDEO_SOCK_PATH))
    }

    #[inline]
    pub fn listen_raw_fd(&self) -> Option<RawFd> {
        self.srv.listen_raw_fd()
    }

    #[inline]
    pub fn client_raw_fd(&self) -> Option<RawFd> {
        self.srv.client_raw_fd()
    }

    #[inline]
    pub fn has_client(&self) -> bool {
        self.srv.has_client()
    }

    pub fn bind_listener(&mut self) -> bool {
        if self.srv.is_listening() {
            return true;
        }
        match self.srv.bind() {
            Ok(()) => {
                vpu_log!(
                    "CODA960_VPU_IPC: listening sock={} mode=0660 single_consumer=1",
                    self.srv.path().display()
                );
                true
            }
            Err(e) => {
                vpu_log!("CODA960_VPU_IPC: bind failed ({e})");
                false
            }
        }
    }

    /// Accept pending consumers with fail-closed single-consumer enforcement.
    pub fn accept_pending<F: FnMut(&mut Self)>(&mut self, mut on_reclaim: F) -> bool {
        let mut accepted_new = false;
        while let Some(cfd) = self.srv.accept_next() {
            if self.srv.has_client() {
                on_reclaim(self);
                if self.srv.has_client() && self.srv.client_is_dead() {
                    self.srv.close_client();
                    on_reclaim(self);
                }
            }
            if self.srv.has_client() {
                drop(cfd);
                vpu_log!(
                    "CODA960_VPU_IPC: reject_busy sock={} (active consumer alive)",
                    self.srv.path().display()
                );
                continue;
            }
            let raw = cfd.as_raw_fd();
            self.srv.set_client(cfd);
            accepted_new = true;
            vpu_log!(
                "CODA960_VPU_IPC: accepted consumer sock={} fd={raw}",
                self.srv.path().display()
            );
        }
        accepted_new
    }

    pub fn send_stop(&mut self) -> bool {
        self.srv.send_stop()
    }

    pub fn close_client(&mut self) {
        self.srv.close_client();
    }

    /// Send `DmabufRegV1` (36 bytes) together with `fds.len()` (`1..=16`) `SCM_RIGHTS` descriptors.
    pub fn send_register_buffers(&mut self, info: &DmabufRegV1, fds: &[RawFd]) -> bool {
        let Some(fd) = self.srv.client_raw_fd() else {
            return false;
        };
        if let Err(e) = send_with_scm_rights(fd, unsafe { pod_as_bytes(info) }, fds) {
            vpu_log!("video_ipc send_register_buffers failed: {e}");
            self.srv.close_client();
            return false;
        }
        true
    }

    pub fn send_present(
        &mut self,
        buf_idx: u32,
        seq: u32,
        fps_x10: u32,
        right_edge_luma: u32,
    ) -> bool {
        let Some(fd) = self.srv.client_raw_fd() else {
            return false;
        };
        let m = DmabufPresent {
            cmd: DMABUF_CMD_PRESENT,
            buf_idx,
            seq,
            fps_x10,
            meta_word: right_edge_luma,
        };
        match send_exact_nonblock(fd, unsafe { pod_as_bytes(&m) }) {
            Ok(()) => true,
            Err(e) if is_would_block(&e) => false,
            Err(_) => {
                self.srv.close_client();
                false
            }
        }
    }

    pub fn drain_releases<F: FnMut(u32)>(&mut self, mut on_release: F) {
        while let Some(fd) = self.srv.client_raw_fd() {
            let mut m = DmabufRelease::default();
            match recv_packet_nonblock(fd, unsafe { pod_as_bytes_mut(&mut m) }) {
                Ok(n) if n == size_of::<DmabufRelease>() && m.cmd == DMABUF_CMD_RELEASE => {
                    on_release(m.buf_idx);
                }
                Ok(0) => {
                    self.srv.close_client();
                    break;
                }
                Ok(_) => break,
                Err(e) if is_would_block(&e) => break,
                Err(_) => {
                    self.srv.close_client();
                    break;
                }
            }
        }
    }
}
