// SPDX-License-Identifier: GPL-3.0-or-later
//! Fail-closed single-consumer `/run/mzd/video.sock` (`SOCK_SEQPACKET` + `SCM_RIGHTS`) server.

pub use crate::stream_reader::StreamFrameReader;
pub use crate::unix_sock::{StreamListener, ensure_parent_dir_no_symlink, safe_unlink_socket};

use crate::unix_sock::{RECV_FLAGS, SEND_FLAGS, accept_nonblock, bind_unix_listener};
use crate::{VIDEO_SOCK_PATH, vpu_log};
use mzd_protocol::dmabuf::{
    DMABUF_CMD_PRESENT, DMABUF_CMD_RELEASE, DMABUF_CMD_STOP, DmabufPresent, DmabufRegV1,
    DmabufRelease, MAX_DMABUF_FDS,
};
use std::io;
use std::mem::{align_of, size_of, zeroed};
use std::os::fd::{AsRawFd, OwnedFd, RawFd};
use std::ptr;

/// Fail-closed single-consumer L1 `SOCK_SEQPACKET` server for `/run/mzd/video.sock`.
pub struct VideoIpcServer {
    listen_fd: Option<OwnedFd>,
    client_fd: Option<OwnedFd>,
    sock_path: String,
    bound_listener: bool,
}

impl VideoIpcServer {
    pub fn new(sock_path: impl Into<String>) -> Self {
        Self {
            listen_fd: None,
            client_fd: None,
            sock_path: sock_path.into(),
            bound_listener: false,
        }
    }

    pub fn default_path() -> Self {
        Self::new(VIDEO_SOCK_PATH)
    }

    #[inline]
    pub fn listen_raw_fd(&self) -> Option<RawFd> {
        self.listen_fd.as_ref().map(AsRawFd::as_raw_fd)
    }

    #[inline]
    pub fn client_raw_fd(&self) -> Option<RawFd> {
        self.client_fd.as_ref().map(AsRawFd::as_raw_fd)
    }

    #[inline]
    pub fn has_client(&self) -> bool {
        self.client_fd.is_some()
    }

    pub fn bind_listener(&mut self) -> bool {
        if self.listen_fd.is_some() {
            return true;
        }
        match bind_unix_listener(&self.sock_path, true, "video") {
            Ok(fd) => {
                self.listen_fd = Some(fd);
                self.bound_listener = true;
                vpu_log!(
                    "CODA960_VPU_IPC: listening sock={} mode=0660 single_consumer=1",
                    self.sock_path
                );
                true
            }
            Err(e) => {
                vpu_log!("CODA960_VPU_IPC: bind failed ({e})");
                false
            }
        }
    }

    pub fn peer_is_dead(&self) -> bool {
        let Some(ref fd) = self.client_fd else {
            return true;
        };
        let mut pfd = libc::pollfd {
            fd: fd.as_raw_fd(),
            events: libc::POLLIN | libc::POLLHUP | libc::POLLERR,
            revents: 0,
        };
        let pr = loop {
            // SAFETY: Valid 1-element pollfd.
            let r = unsafe { libc::poll(&raw mut pfd, 1, 0) };
            if r < 0 && io::Error::last_os_error().raw_os_error() == Some(libc::EINTR) {
                continue;
            }
            break r;
        };
        if pr > 0 && (pfd.revents & (libc::POLLHUP | libc::POLLERR | libc::POLLNVAL)) != 0 {
            return true;
        }
        let mut probe = 0u8;
        let r = loop {
            // SAFETY: Valid socket fd and 1-byte stack probe buffer.
            let rc = unsafe {
                libc::recv(
                    fd.as_raw_fd(),
                    (&raw mut probe).cast(),
                    1,
                    libc::MSG_PEEK | libc::MSG_DONTWAIT,
                )
            };
            if rc < 0 && io::Error::last_os_error().raw_os_error() == Some(libc::EINTR) {
                continue;
            }
            break rc;
        };
        if r == 0 {
            return true;
        }
        if r < 0 {
            let e = io::Error::last_os_error().raw_os_error();
            return e != Some(libc::EAGAIN) && e != Some(libc::EWOULDBLOCK);
        }
        false
    }

    /// Accept pending consumers with fail-closed single-consumer enforcement.
    ///
    /// Rejects concurrent newcomers while the active consumer is alive, immediately evicts dead
    /// peers on `POLLHUP`/EOF, and invokes `on_reclaim` so display buffers return to CODA960.
    pub fn accept_pending<F: FnMut(&mut Self)>(&mut self, mut on_reclaim: F) -> bool {
        let Some(lfd) = self.listen_raw_fd() else {
            return false;
        };
        let mut accepted_new = false;
        loop {
            let cfd = match accept_nonblock(lfd) {
                Ok(fd) => fd,
                Err(e) if e.raw_os_error() == Some(libc::EINTR) => continue,
                Err(_) => break,
            };
            if self.client_fd.is_some() {
                on_reclaim(self);
                if self.client_fd.is_some() && self.peer_is_dead() {
                    self.close_client();
                    on_reclaim(self);
                }
            }
            if self.client_fd.is_some() {
                drop(cfd);
                vpu_log!(
                    "CODA960_VPU_IPC: reject_busy sock={} (active consumer alive)",
                    self.sock_path
                );
                continue;
            }
            let raw = cfd.as_raw_fd();
            self.client_fd = Some(cfd);
            accepted_new = true;
            vpu_log!(
                "CODA960_VPU_IPC: accepted consumer sock={} fd={raw}",
                self.sock_path
            );
        }
        accepted_new
    }

    pub fn send_stop(&mut self) -> bool {
        let Some(fd) = self.client_raw_fd() else {
            return false;
        };
        let stop_cmd = DMABUF_CMD_STOP;
        let r = loop {
            // SAFETY: Valid connected socket and 4-byte `u32` payload.
            let rc = unsafe {
                libc::send(
                    fd,
                    (&raw const stop_cmd).cast(),
                    size_of::<u32>(),
                    SEND_FLAGS,
                )
            };
            if rc < 0 && io::Error::last_os_error().raw_os_error() == Some(libc::EINTR) {
                continue;
            }
            break rc;
        };
        if r != size_of::<u32>() as isize {
            self.client_fd = None;
            return false;
        }
        true
    }

    pub fn close_client(&mut self) {
        if let Some(fd) = self.client_fd.take() {
            let stop_cmd = DMABUF_CMD_STOP;
            loop {
                // SAFETY: Best-effort non-blocking stop notification before closing fd.
                let rc = unsafe {
                    libc::send(
                        fd.as_raw_fd(),
                        (&raw const stop_cmd).cast(),
                        size_of::<u32>(),
                        SEND_FLAGS,
                    )
                };
                if rc < 0 && io::Error::last_os_error().raw_os_error() == Some(libc::EINTR) {
                    continue;
                }
                break;
            }
            drop(fd);
        }
    }

    pub fn close_listener(&mut self) {
        self.close_client();
        self.listen_fd = None;
        if self.bound_listener {
            safe_unlink_socket(&self.sock_path);
            self.bound_listener = false;
        }
    }

    /// Send `DmabufRegV1` (36 bytes) together with `fds.len()` (`1..=16`) `SCM_RIGHTS` descriptors.
    pub fn send_register_buffers(&mut self, info: &DmabufRegV1, fds: &[RawFd]) -> bool {
        let Some(fd) = self.client_raw_fd() else {
            return false;
        };
        if fds.is_empty() || fds.len() > MAX_DMABUF_FDS {
            return false;
        }
        let fds_bytes = std::mem::size_of_val(fds);
        // SAFETY: `CMSG_SPACE` and `CMSG_LEN` are pure size calculations.
        let space = unsafe { libc::CMSG_SPACE(fds_bytes as u32) as usize };
        let cmsg_len = unsafe { libc::CMSG_LEN(fds_bytes as u32) };

        const MAX_WORDS: usize = 32;
        assert!(space <= MAX_WORDS * size_of::<usize>());
        assert!(align_of::<usize>() >= align_of::<libc::cmsghdr>());
        let mut cbuf = [0usize; MAX_WORDS];

        let mut iov = libc::iovec {
            iov_base: ptr::from_ref(info).cast_mut().cast(),
            iov_len: size_of::<DmabufRegV1>(),
        };
        // SAFETY: `msghdr` is POD; control buffer is aligned and zeroed.
        let mut msg: libc::msghdr = unsafe { zeroed() };
        msg.msg_iov = &raw mut iov;
        msg.msg_iovlen = 1;
        msg.msg_control = cbuf.as_mut_ptr().cast();
        msg.msg_controllen = space as _;

        // SAFETY: `msg` has valid `msg_control` / `msg_controllen` for `fds.len()` `RawFd`s.
        unsafe {
            let cmsg = libc::CMSG_FIRSTHDR(&raw const msg);
            if cmsg.is_null() {
                return false;
            }
            (*cmsg).cmsg_level = libc::SOL_SOCKET;
            (*cmsg).cmsg_type = libc::SCM_RIGHTS;
            (*cmsg).cmsg_len = cmsg_len as _;
            ptr::copy_nonoverlapping(
                fds.as_ptr(),
                libc::CMSG_DATA(cmsg).cast::<RawFd>(),
                fds.len(),
            );
        }

        let r = loop {
            // SAFETY: Valid connected socket and initialized `msghdr`.
            let rc = unsafe { libc::sendmsg(fd, &raw const msg, SEND_FLAGS) };
            if rc < 0 && io::Error::last_os_error().raw_os_error() == Some(libc::EINTR) {
                continue;
            }
            break rc;
        };
        if r != size_of::<DmabufRegV1>() as isize {
            vpu_log!(
                "video_ipc send_register_buffers failed: {}",
                io::Error::last_os_error()
            );
            self.close_client();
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
        let Some(fd) = self.client_raw_fd() else {
            return false;
        };
        let m = DmabufPresent {
            cmd: DMABUF_CMD_PRESENT,
            buf_idx,
            seq,
            fps_x10,
            meta_word: right_edge_luma,
        };
        let r = loop {
            // SAFETY: Valid socket and 20-byte `#[repr(C)]` `DmabufPresent`.
            let rc = unsafe {
                libc::send(
                    fd,
                    (&raw const m).cast(),
                    size_of::<DmabufPresent>(),
                    SEND_FLAGS,
                )
            };
            if rc < 0 && io::Error::last_os_error().raw_os_error() == Some(libc::EINTR) {
                continue;
            }
            break rc;
        };
        if r != size_of::<DmabufPresent>() as isize {
            let e = io::Error::last_os_error().raw_os_error();
            if e == Some(libc::EAGAIN) || e == Some(libc::EWOULDBLOCK) {
                return false;
            }
            self.close_client();
            return false;
        }
        true
    }

    pub fn drain_releases<F: FnMut(u32)>(&mut self, mut on_release: F) {
        while let Some(fd) = self.client_raw_fd() {
            let mut m = DmabufRelease::default();
            let mut iov = libc::iovec {
                iov_base: (&raw mut m).cast(),
                iov_len: size_of::<DmabufRelease>(),
            };
            // SAFETY: `msghdr` is POD and points at stack `DmabufRelease`.
            let mut msg: libc::msghdr = unsafe { zeroed() };
            msg.msg_iov = &raw mut iov;
            msg.msg_iovlen = 1;
            // SAFETY: Valid socket fd and initialized `msghdr`.
            let r = unsafe { libc::recvmsg(fd, &raw mut msg, RECV_FLAGS) };
            if r == size_of::<DmabufRelease>() as isize && m.cmd == DMABUF_CMD_RELEASE {
                on_release(m.buf_idx);
            } else if r == 0 {
                self.close_client();
                break;
            } else if r < 0 {
                let e = io::Error::last_os_error().raw_os_error();
                if e == Some(libc::EINTR) {
                    continue;
                }
                if e != Some(libc::EAGAIN) && e != Some(libc::EWOULDBLOCK) {
                    self.close_client();
                }
                break;
            } else {
                break;
            }
        }
    }
}

impl Drop for VideoIpcServer {
    fn drop(&mut self) {
        self.close_listener();
    }
}
