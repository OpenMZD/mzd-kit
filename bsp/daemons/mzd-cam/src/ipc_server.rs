// SPDX-License-Identifier: GPL-3.0-or-later
//! RAII `AF_UNIX` `SOCK_SEQPACKET` DMA-BUF IPC server (`/run/mzd/camera.sock`).

use crate::dmabuf_ipc::{
    CAM_DMABUF_MAX_BUFS, CAM_IPC_RECONNECT_INTERVAL_MS, CamDmabufRingState, should_retry_connect,
};
use crate::shm::ensure_parent_dir_safe;
use crate::v4l2::cam_log;
use mzd_protocol::dmabuf::{
    DMABUF_CMD_PRESENT, DMABUF_CMD_RELEASE, DMABUF_CMD_STOP, DmabufPresent, DmabufRegV2,
    DmabufRelease, DmabufStop,
};
use std::fs;
use std::io;
use std::mem::{offset_of, size_of, zeroed};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{FileTypeExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::ptr;

#[repr(C, align(8))]
struct CmsgBuf([u8; 64]);

fn make_sockaddr_un(path: &Path) -> io::Result<(libc::sockaddr_un, libc::socklen_t)> {
    let bytes = path.as_os_str().as_bytes();
    let mut addr: libc::sockaddr_un = unsafe { zeroed() };
    if bytes.is_empty() || bytes.len() >= addr.sun_path.len() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "unix socket path empty or too long",
        ));
    }
    addr.sun_family = libc::AF_UNIX as libc::sa_family_t;
    unsafe {
        ptr::copy_nonoverlapping(
            bytes.as_ptr().cast::<libc::c_char>(),
            addr.sun_path.as_mut_ptr(),
            bytes.len(),
        );
    }
    let len = (offset_of!(libc::sockaddr_un, sun_path) + bytes.len() + 1) as libc::socklen_t;
    Ok((addr, len))
}

fn safe_unlink_socket(path: &Path) -> io::Result<()> {
    match fs::symlink_metadata(path) {
        Ok(m) if m.file_type().is_socket() => fs::remove_file(path),
        Ok(_) => Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "non-socket path",
        )),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e),
    }
}

fn create_seqpacket_sock() -> io::Result<OwnedFd> {
    let raw = unsafe {
        libc::socket(
            libc::AF_UNIX,
            libc::SOCK_SEQPACKET | libc::SOCK_NONBLOCK | libc::SOCK_CLOEXEC,
            0,
        )
    };
    if raw < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(unsafe { OwnedFd::from_raw_fd(raw) })
}

fn probe_live_socket(path: &Path) -> bool {
    let (Ok((addr, len)), Ok(probe)) = (make_sockaddr_un(path), create_seqpacket_sock()) else {
        return false;
    };
    let rc = unsafe {
        libc::connect(
            probe.as_raw_fd(),
            (&addr as *const libc::sockaddr_un).cast(),
            len,
        )
    };
    rc == 0
        || matches!(
            io::Error::last_os_error().raw_os_error(),
            Some(libc::EAGAIN | libc::EINPROGRESS)
        )
}

fn bind_seqpacket_listener(path: &Path) -> io::Result<OwnedFd> {
    ensure_parent_dir_safe(path)?;
    if let Ok(meta) = fs::symlink_metadata(path) {
        if !meta.file_type().is_socket() {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                "non-socket at path",
            ));
        }
        if probe_live_socket(path) {
            return Err(io::Error::new(
                io::ErrorKind::AddrInUse,
                "active server listening",
            ));
        }
        safe_unlink_socket(path)?;
    }
    let (addr, len) = make_sockaddr_un(path)?;
    let fd = create_seqpacket_sock()?;
    if unsafe {
        libc::bind(
            fd.as_raw_fd(),
            (&addr as *const libc::sockaddr_un).cast(),
            len,
        )
    } != 0
    {
        return Err(io::Error::last_os_error());
    }
    let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o660));
    if unsafe { libc::listen(fd.as_raw_fd(), 4) } != 0 {
        let err = io::Error::last_os_error();
        let _ = safe_unlink_socket(path);
        return Err(err);
    }
    cam_log!(
        "V4L2_CAM_DMABUF_IPC: listening sock={} mode=0660 single_consumer=1",
        path.display()
    );
    Ok(fd)
}

fn send_exact_seqpacket(fd: RawFd, bytes: &[u8]) -> io::Result<()> {
    loop {
        let rc = unsafe {
            libc::send(
                fd,
                bytes.as_ptr().cast(),
                bytes.len(),
                libc::MSG_DONTWAIT | libc::MSG_NOSIGNAL,
            )
        };
        if rc == bytes.len() as isize {
            return Ok(());
        }
        if rc < 0 {
            let err = io::Error::last_os_error();
            if err.raw_os_error() == Some(libc::EINTR) {
                continue;
            }
            return Err(err);
        }
        return Err(io::Error::new(io::ErrorKind::WriteZero, "short send"));
    }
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
    let mut raw_fds = [0i32; CAM_DMABUF_MAX_BUFS];
    for (slot, owned) in raw_fds.iter_mut().zip(dmabuf_fds.iter()) {
        *slot = owned.as_raw_fd();
    }
    let fd_bytes = dmabuf_fds.len() * size_of::<libc::c_int>();
    let cmsg_space = unsafe { libc::CMSG_SPACE(fd_bytes as u32) } as usize;
    let mut cmsg_buf = CmsgBuf([0u8; 64]);
    assert!(cmsg_space <= cmsg_buf.0.len());

    let mut iov = libc::iovec {
        iov_base: (reg as *const DmabufRegV2) as *mut libc::c_void,
        iov_len: size_of::<DmabufRegV2>(),
    };
    let mut msg: libc::msghdr = unsafe { zeroed() };
    msg.msg_iov = &mut iov;
    msg.msg_iovlen = 1;
    msg.msg_control = cmsg_buf.0.as_mut_ptr().cast();
    msg.msg_controllen = cmsg_space as _;
    unsafe {
        let cmsg = libc::CMSG_FIRSTHDR(&msg);
        assert!(!cmsg.is_null());
        (*cmsg).cmsg_level = libc::SOL_SOCKET;
        (*cmsg).cmsg_type = libc::SCM_RIGHTS;
        (*cmsg).cmsg_len = libc::CMSG_LEN(fd_bytes as u32) as _;
        ptr::copy_nonoverlapping(
            raw_fds.as_ptr().cast::<u8>(),
            libc::CMSG_DATA(cmsg),
            fd_bytes,
        );
    }
    loop {
        let rc = unsafe { libc::sendmsg(fd, &msg, libc::MSG_DONTWAIT | libc::MSG_NOSIGNAL) };
        if rc == size_of::<DmabufRegV2>() as isize {
            return Ok(());
        }
        if rc < 0 {
            let err = io::Error::last_os_error();
            if err.raw_os_error() == Some(libc::EINTR) {
                continue;
            }
            return Err(err);
        }
        return Err(io::Error::new(io::ErrorKind::WriteZero, "short sendmsg"));
    }
}

fn peer_is_dead(fd: RawFd) -> bool {
    let mut pfd = libc::pollfd {
        fd,
        events: libc::POLLIN | libc::POLLHUP | libc::POLLERR,
        revents: 0,
    };
    let pr = loop {
        let rc = unsafe { libc::poll(&mut pfd, 1, 0) };
        if rc < 0 && io::Error::last_os_error().raw_os_error() == Some(libc::EINTR) {
            continue;
        }
        break rc;
    };
    if pr > 0 && (pfd.revents & (libc::POLLHUP | libc::POLLERR | libc::POLLNVAL)) != 0 {
        return true;
    }
    let mut peek = [0u8; 1];
    loop {
        let rc = unsafe {
            libc::recv(
                fd,
                peek.as_mut_ptr().cast(),
                1,
                libc::MSG_PEEK | libc::MSG_DONTWAIT,
            )
        };
        if rc == 0 {
            return true;
        }
        if rc < 0 {
            match io::Error::last_os_error().raw_os_error() {
                Some(libc::EINTR) => continue,
                Some(libc::EAGAIN) => return false,
                _ => return true,
            }
        }
        return false;
    }
}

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

/// RAII single-consumer `camera.sock` server.
pub struct CamIpcServer {
    sock_path: PathBuf,
    listen_fd: Option<OwnedFd>,
    client_fd: Option<OwnedFd>,
    last_listen_try_ms: u64,
    last_bind_err: Option<String>,
}

impl CamIpcServer {
    pub fn new(sock_path: PathBuf) -> Self {
        let mut srv = Self {
            sock_path,
            listen_fd: None,
            client_fd: None,
            last_listen_try_ms: 0,
            last_bind_err: None,
        };
        srv.try_bind_listener();
        srv
    }

    fn try_bind_listener(&mut self) {
        match bind_seqpacket_listener(&self.sock_path) {
            Ok(fd) => {
                self.listen_fd = Some(fd);
                self.last_bind_err = None;
            }
            Err(e) => {
                let msg = e.to_string();
                if self.last_bind_err.as_deref() != Some(msg.as_str()) {
                    cam_log!(
                        "V4L2_CAM_ERR: bind camera.sock {} failed: {msg}",
                        self.sock_path.display()
                    );
                    self.last_bind_err = Some(msg);
                }
            }
        }
    }

    pub fn listen_raw_fd(&self) -> Option<RawFd> {
        self.listen_fd.as_ref().map(AsRawFd::as_raw_fd)
    }

    pub fn client_raw_fd(&self) -> Option<RawFd> {
        self.client_fd.as_ref().map(AsRawFd::as_raw_fd)
    }

    pub fn is_connected(&self) -> bool {
        self.client_fd.is_some()
    }

    pub fn ensure_listening(&mut self, now_ms: u64) {
        if self.listen_fd.is_none()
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
        if let Some(client) = self.client_fd.take() {
            let stop = DmabufStop {
                cmd: DMABUF_CMD_STOP,
            };
            let bytes = unsafe {
                std::slice::from_raw_parts(
                    (&stop as *const DmabufStop).cast(),
                    size_of::<DmabufStop>(),
                )
            };
            let _ = send_exact_seqpacket(client.as_raw_fd(), bytes);
        }
    }

    pub fn disconnect_and_reclaim<F>(
        &mut self,
        ring: &mut CamDmabufRingState,
        stream_active: bool,
        reason: &str,
        mut requeue_fn: F,
    ) -> IpcStepResult
    where
        F: FnMut(u32) -> io::Result<()>,
    {
        self.send_stop_and_close();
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
        let was_connected = self.is_connected();
        if ring.prepare_restart(was_connected, &mut self.last_listen_try_ms) {
            self.send_stop_and_close();
            cam_log!("V4L2_CAM_DMABUF_IPC: reset reason={reason} (closed client before STREAMOFF)");
        }
    }

    pub fn drain_releases<F>(
        &mut self,
        ring: &mut CamDmabufRingState,
        stream_active: bool,
        mut requeue_fn: F,
    ) -> IpcStepResult
    where
        F: FnMut(u32) -> io::Result<()>,
    {
        let Some(client_raw) = self.client_raw_fd() else {
            return IpcStepResult::Ok;
        };
        loop {
            let mut rel = DmabufRelease::default();
            let rc = unsafe {
                libc::recv(
                    client_raw,
                    (&mut rel as *mut DmabufRelease).cast(),
                    size_of::<DmabufRelease>(),
                    libc::MSG_DONTWAIT,
                )
            };
            if rc == size_of::<DmabufRelease>() as isize {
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
                continue;
            }
            if rc == 0 {
                return self.disconnect_and_reclaim(ring, stream_active, "peer_eof", requeue_fn);
            }
            if rc < 0 {
                match io::Error::last_os_error().raw_os_error() {
                    Some(libc::EINTR) => continue,
                    Some(libc::EAGAIN) => return IpcStepResult::Ok,
                    _ => {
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
    }

    pub fn accept_pending<F>(
        &mut self,
        ring: &mut CamDmabufRingState,
        stream_active: bool,
        reg: &DmabufRegV2,
        dmabuf_fds: &[OwnedFd],
        mut requeue_fn: F,
    ) -> IpcStepResult
    where
        F: FnMut(u32) -> io::Result<()>,
    {
        let Some(listen_raw) = self.listen_raw_fd() else {
            return IpcStepResult::Ok;
        };
        loop {
            let raw = unsafe {
                libc::accept4(
                    listen_raw,
                    ptr::null_mut(),
                    ptr::null_mut(),
                    libc::SOCK_NONBLOCK | libc::SOCK_CLOEXEC,
                )
            };
            if raw < 0 {
                if io::Error::last_os_error().raw_os_error() == Some(libc::EINTR) {
                    continue;
                }
                return IpcStepResult::Ok;
            }
            let new_fd = unsafe { OwnedFd::from_raw_fd(raw) };
            if self.client_fd.is_some() {
                if self.drain_releases(ring, stream_active, &mut requeue_fn)
                    == IpcStepResult::FatalQbufError
                {
                    return IpcStepResult::FatalQbufError;
                }
                if let Some(active_raw) = self.client_raw_fd() {
                    if !peer_is_dead(active_raw) {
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
                self.sock_path.display(),
                reg.count,
                reg.width,
                reg.height,
                reg.y_stride
            );
            self.client_fd = Some(new_fd);
        }
    }

    pub fn send_present<F>(
        &mut self,
        ring: &mut CamDmabufRingState,
        stream_active: bool,
        present: &DmabufPresent,
        requeue_fn: F,
    ) -> PresentOutcome
    where
        F: FnMut(u32) -> io::Result<()>,
    {
        let Some(client_raw) = self.client_raw_fd() else {
            return PresentOutcome::Skipped;
        };
        debug_assert_eq!(present.cmd, DMABUF_CMD_PRESENT);
        let bytes = unsafe {
            std::slice::from_raw_parts(
                (present as *const DmabufPresent).cast(),
                size_of::<DmabufPresent>(),
            )
        };
        match send_exact_seqpacket(client_raw, bytes) {
            Ok(()) => PresentOutcome::Sent,
            Err(e) if e.raw_os_error() == Some(libc::EAGAIN) => PresentOutcome::Skipped,
            Err(_) => {
                match self.disconnect_and_reclaim(ring, stream_active, "present_err", requeue_fn) {
                    IpcStepResult::FatalQbufError => PresentOutcome::FatalQbufError,
                    IpcStepResult::Ok | IpcStepResult::Disconnected => PresentOutcome::Skipped,
                }
            }
        }
    }
}

impl Drop for CamIpcServer {
    fn drop(&mut self) {
        self.send_stop_and_close();
        if self.listen_fd.take().is_some() {
            let _ = safe_unlink_socket(&self.sock_path);
        }
    }
}
