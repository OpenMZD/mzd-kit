// SPDX-License-Identifier: GPL-3.0-or-later
//! Low-level Unix socket I/O helpers and DMABUF `SOCK_SEQPACKET` / fail-closed HAL probes.

use mzd_protocol::{
    AckStatus, HalAck, HalClient, HalFlags, HalFrame, InputClient, MzdHalHdr, MzdInputEvent,
    ProtocolError,
};
use std::io;
use std::os::unix::fs::FileTypeExt;
use std::os::unix::io::RawFd;
use std::path::Path;
use std::time::{Duration, Instant};

#[cfg(target_os = "linux")]
pub(super) const DMABUF_CMD_REGISTER_V1: u32 = 1;
#[cfg(target_os = "linux")]
pub(super) const DMABUF_CMD_REGISTER_V2: u32 = 4;

fn wait_readable(fd: RawFd, deadline: Instant) -> Result<(), String> {
    let now = Instant::now();
    if now >= deadline {
        return Err("timed out waiting for socket readability".to_string());
    }
    let rem_ms = deadline
        .saturating_duration_since(now)
        .as_millis()
        .min(i32::MAX as u128) as libc::c_int;
    let mut pfd = libc::pollfd {
        fd,
        events: libc::POLLIN,
        revents: 0,
    };
    let rc = unsafe { libc::poll(&mut pfd, 1, rem_ms.max(1)) };
    if rc < 0 {
        let e = io::Error::last_os_error();
        if e.kind() == io::ErrorKind::Interrupted {
            return Ok(());
        }
        return Err(format!("poll failed: {e}"));
    }
    if rc == 0 {
        return Err("timed out waiting for socket response".to_string());
    }
    Ok(())
}

pub(super) fn recv_hal_with_timeout(
    client: &mut HalClient,
    timeout: Duration,
) -> Result<HalFrame, String> {
    let deadline = Instant::now() + timeout;
    loop {
        match client.try_recv() {
            Ok(Some(frame)) => return Ok(frame),
            Ok(None) => wait_readable(client.raw_fd(), deadline)?,
            Err(e) => return Err(format!("{e}")),
        }
    }
}

pub(super) fn recv_until_ack(
    client: &mut HalClient,
    req_id: u32,
    timeout: Duration,
) -> Result<HalAck, String> {
    let deadline = Instant::now() + timeout;
    for _ in 0..64 {
        let rem = deadline.saturating_duration_since(Instant::now());
        if rem.is_zero() {
            break;
        }
        let frame = recv_hal_with_timeout(client, rem)?;
        if let HalFrame::Ack { id, ack } = frame
            && id == req_id
        {
            return Ok(ack);
        }
    }
    Err(format!("timed out waiting for Ack id={req_id}"))
}

pub(super) fn recv_input_with_timeout(
    client: &mut InputClient,
    timeout: Duration,
) -> Result<MzdInputEvent, String> {
    let deadline = Instant::now() + timeout;
    loop {
        match client.try_recv() {
            Ok(Some(ev)) => return Ok(ev),
            Ok(None) => wait_readable(client.raw_fd(), deadline)?,
            Err(e) => return Err(format!("input.sock recv failed: {e}")),
        }
    }
}

fn send_raw_bytes(fd: RawFd, data: &[u8]) -> io::Result<()> {
    #[cfg(target_os = "linux")]
    let flags = libc::MSG_NOSIGNAL;
    #[cfg(not(target_os = "linux"))]
    let flags = 0;

    let mut sent = 0usize;
    while sent < data.len() {
        let n = unsafe { libc::send(fd, data[sent..].as_ptr().cast(), data.len() - sent, flags) };
        if n < 0 {
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(err);
        }
        if n == 0 {
            return Err(io::Error::new(io::ErrorKind::WriteZero, "short send"));
        }
        sent += n as usize;
    }
    Ok(())
}

/// Probe unknown opcode `0x01FE` over an isolated connection so fail-closed disconnect OR
/// explicit `AckStatus::UnknownOpcode` are both verified cleanly without disrupting main session.
pub(super) fn probe_unknown_opcode_fail_closed(
    hal_path: &Path,
    timeout: Duration,
) -> Result<String, String> {
    let mut probe =
        HalClient::connect(hal_path).map_err(|e| format!("probe hal.sock connect failed: {e}"))?;
    probe
        .set_nonblocking(true)
        .map_err(|e| format!("probe set_nonblocking failed: {e}"))?;

    // Drain initial Hello before sending unknown opcode
    let _ = recv_hal_with_timeout(&mut probe, timeout)?;

    let bad_hdr = MzdHalHdr::new(0x01FE, HalFlags::CMD | HalFlags::WANT_ACK, 0, 9001, 0);
    send_raw_bytes(probe.raw_fd(), &bad_hdr.to_le_bytes())
        .map_err(|e| format!("send unknown opcode 0x01FE failed: {e}"))?;

    let deadline = Instant::now() + timeout;
    loop {
        match probe.try_recv() {
            Ok(Some(HalFrame::Ack { ack, .. })) => {
                if ack.status == AckStatus::UnknownOpcode {
                    return Ok(
                        "hal.sock invalid opcode 0x01FE rejected fail-closed (UnknownOpcode=8)"
                            .to_string(),
                    );
                }
                return Err(format!(
                    "hal.sock invalid opcode 0x01FE returned status={:?} (expected UnknownOpcode)",
                    ack.status
                ));
            }
            Ok(Some(_)) => continue, // skip unrelated burst events
            Ok(None) => wait_readable(probe.raw_fd(), deadline)?,
            Err(ProtocolError::Io(e)) if e.kind() == io::ErrorKind::UnexpectedEof => {
                return Ok(
                    "hal.sock invalid opcode 0x01FE rejected fail-closed (peer closed connection)"
                        .to_string(),
                );
            }
            Err(e) => return Err(format!("hal.sock unknown opcode probe error: {e}")),
        }
    }
}

pub(super) fn is_unix_socket_non_symlink(path: &Path) -> bool {
    std::fs::symlink_metadata(path)
        .map(|m| !m.file_type().is_symlink() && m.file_type().is_socket())
        .unwrap_or(false)
}

pub(super) fn is_regular_non_symlink(path: &Path) -> bool {
    std::fs::symlink_metadata(path)
        .map(|m| !m.file_type().is_symlink() && m.is_file())
        .unwrap_or(false)
}

#[cfg(target_os = "linux")]
struct FdGuard(RawFd);

#[cfg(target_os = "linux")]
impl Drop for FdGuard {
    fn drop(&mut self) {
        if self.0 >= 0 {
            unsafe {
                libc::close(self.0);
            }
        }
    }
}

#[cfg(target_os = "linux")]
fn connect_seqpacket_nonblock(label: &str, sock_path: &Path) -> Result<FdGuard, String> {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;

    let path_c = CString::new(sock_path.as_os_str().as_bytes())
        .map_err(|_| format!("{label}: socket path contains NUL"))?;
    let mut addr: libc::sockaddr_un = unsafe { std::mem::zeroed() };
    addr.sun_family = libc::AF_UNIX as libc::sa_family_t;
    let bytes = path_c.as_bytes_with_nul();
    if bytes.len() > addr.sun_path.len() {
        return Err(format!("{label}: socket path exceeds sun_path limit"));
    }
    unsafe {
        std::ptr::copy_nonoverlapping(
            bytes.as_ptr(),
            addr.sun_path.as_mut_ptr().cast(),
            bytes.len(),
        );
    }

    let s = unsafe {
        libc::socket(
            libc::AF_UNIX,
            libc::SOCK_SEQPACKET | libc::SOCK_NONBLOCK | libc::SOCK_CLOEXEC,
            0,
        )
    };
    if s < 0 {
        return Err(format!(
            "{label}: socket(SOCK_SEQPACKET) failed: {}",
            io::Error::last_os_error()
        ));
    }
    let guard = FdGuard(s);

    let rc = unsafe {
        libc::connect(
            s,
            (&addr as *const libc::sockaddr_un).cast(),
            std::mem::size_of::<libc::sockaddr_un>() as libc::socklen_t,
        )
    };
    if rc != 0 {
        let e = io::Error::last_os_error();
        if e.raw_os_error() != Some(libc::EINPROGRESS) {
            return Err(format!(
                "{label}: connect({}) failed: {e}",
                sock_path.display()
            ));
        }
    }
    Ok(guard)
}

#[cfg(target_os = "linux")]
fn recv_dmabuf_handshake_and_close_fds(
    fd: RawFd,
    buf: &mut [u8; 64],
) -> io::Result<(usize, usize)> {
    #[repr(C)]
    struct AlignedCbuf([u64; 32]);
    let mut cbuf = AlignedCbuf([0u64; 32]);
    let mut iov = libc::iovec {
        iov_base: buf.as_mut_ptr().cast(),
        iov_len: buf.len(),
    };
    let mut msg: libc::msghdr = unsafe { std::mem::zeroed() };
    msg.msg_iov = &mut iov;
    msg.msg_iovlen = 1 as _;
    msg.msg_control = cbuf.0.as_mut_ptr().cast();
    msg.msg_controllen = std::mem::size_of_val(&cbuf.0) as _;

    let n = unsafe { libc::recvmsg(fd, &mut msg, libc::MSG_DONTWAIT | libc::MSG_CMSG_CLOEXEC) };
    if n < 0 {
        return Err(io::Error::last_os_error());
    }
    let mut rx_fds: Vec<RawFd> = Vec::new();
    if n > 0 {
        unsafe {
            let mut cmsg = libc::CMSG_FIRSTHDR(&msg);
            let hdr_len = libc::CMSG_LEN(0) as usize;
            while !cmsg.is_null() {
                if (*cmsg).cmsg_level == libc::SOL_SOCKET && (*cmsg).cmsg_type == libc::SCM_RIGHTS {
                    let cmsg_len = (*cmsg).cmsg_len as usize;
                    if cmsg_len >= hdr_len {
                        let data_len = cmsg_len - hdr_len;
                        let fd_count = data_len / std::mem::size_of::<libc::c_int>();
                        let data_ptr = libc::CMSG_DATA(cmsg);
                        for i in 0..fd_count {
                            let rx_fd = std::ptr::read_unaligned(
                                data_ptr.add(i * std::mem::size_of::<libc::c_int>())
                                    as *const libc::c_int,
                            );
                            rx_fds.push(rx_fd);
                        }
                    }
                }
                cmsg = libc::CMSG_NXTHDR(&msg, cmsg);
            }
        }
    }
    let rx_fd_count = rx_fds.len();
    for rx_fd in rx_fds {
        if rx_fd >= 0 {
            unsafe {
                libc::close(rx_fd);
            }
        }
    }
    Ok((n as usize, rx_fd_count))
}

/// Probe a Layer-1 `SOCK_SEQPACKET` DMABUF server (`/run/mzd/camera.sock` or `/run/mzd/video.sock`)
/// when present:
/// - If unheld and buffers are exported, validates `REGISTER_BUFFERS` (36 B) /
///   `REGISTER_BUFFERS_V2` (40 B) + `SCM_RIGHTS` FD count (immediately closing all received FDs).
/// - If held by a live Guest, verifies fail-closed single-consumer rejection (immediate EOF/HUP).
/// - If connected pre-stream (e.g. `mzd-vpu --no-prewarm`), passes as connected standby.
#[cfg(target_os = "linux")]
pub(super) fn probe_dmabuf_seqpacket_server(
    label: &str,
    sock_path: &Path,
    timeout: Duration,
) -> Result<String, String> {
    let t0 = Instant::now();
    let guard = connect_seqpacket_nonblock(label, sock_path)?;

    let probe_wait_ms = timeout.min(Duration::from_millis(250)).as_millis().max(1) as libc::c_int;
    let mut pfd = libc::pollfd {
        fd: guard.0,
        events: libc::POLLIN | libc::POLLHUP,
        revents: 0,
    };
    let pr = loop {
        let r = unsafe { libc::poll(&mut pfd, 1, probe_wait_ms) };
        if r < 0 && io::Error::last_os_error().kind() == io::ErrorKind::Interrupted {
            continue;
        }
        break r;
    };
    if pr < 0 {
        return Err(format!(
            "{label}: poll failed: {}",
            io::Error::last_os_error()
        ));
    }
    if pr == 0 {
        return Ok(format!(
            "{label} L1 DMABUF server connected (standby pre-stream)"
        ));
    }

    let mut buf = [0u8; 64];
    let (n, rx_fd_count) = match recv_dmabuf_handshake_and_close_fds(guard.0, &mut buf) {
        Ok(pair) => pair,
        Err(e)
            if matches!(
                e.kind(),
                io::ErrorKind::ConnectionReset | io::ErrorKind::BrokenPipe
            ) =>
        {
            return Ok(format!(
                "{label} L1 DMABUF server active (held by live Guest, fail-closed single-consumer verified)"
            ));
        }
        Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
            return Ok(format!(
                "{label} L1 DMABUF server connected (standby pre-stream)"
            ));
        }
        Err(e) => return Err(format!("{label}: recvmsg failed: {e}")),
    };

    if n == 0 {
        return Ok(format!(
            "{label} L1 DMABUF server active (held by live Guest, fail-closed single-consumer verified)"
        ));
    }

    validate_dmabuf_register_frame(label, &buf, n, rx_fd_count, t0)
}

#[cfg(target_os = "linux")]
fn validate_dmabuf_register_frame(
    label: &str,
    buf: &[u8; 64],
    n_usize: usize,
    rx_fd_count: usize,
    t0: Instant,
) -> Result<String, String> {
    if n_usize < 16 {
        return Err(format!(
            "{label}: short DMABUF handshake frame ({n_usize} B)"
        ));
    }
    let cmd = u32::from_le_bytes([buf[0], buf[1], buf[2], buf[3]]);
    let count = u32::from_le_bytes([buf[4], buf[5], buf[6], buf[7]]);
    let width = u32::from_le_bytes([buf[8], buf[9], buf[10], buf[11]]);
    let height = u32::from_le_bytes([buf[12], buf[13], buf[14], buf[15]]);

    let valid_cmd = (cmd == DMABUF_CMD_REGISTER_V1 && n_usize == 36)
        || (cmd == DMABUF_CMD_REGISTER_V2 && n_usize == 40);
    if !valid_cmd
        || count == 0
        || count > 16
        || width == 0
        || height == 0
        || rx_fd_count != count as usize
    {
        return Err(format!(
            "{label}: invalid DMABUF register handshake (len={n_usize} cmd={cmd} count={count} fds={rx_fd_count} {width}x{height})"
        ));
    }
    let elapsed_us = t0.elapsed().as_micros();
    let kind = if cmd == DMABUF_CMD_REGISTER_V2 {
        "REGISTER_BUFFERS_V2"
    } else {
        "REGISTER_BUFFERS"
    };
    Ok(format!(
        "{label} L1 DMABUF server verified (unheld, {kind} bufs={count} {width}x{height} in {elapsed_us} us)"
    ))
}

#[cfg(not(target_os = "linux"))]
pub(super) fn probe_dmabuf_seqpacket_server(
    label: &str,
    _sock_path: &Path,
    _timeout: Duration,
) -> Result<String, String> {
    Ok(format!(
        "{label} socket present (SOCK_SEQPACKET DMABUF probe runs on Linux targets)"
    ))
}
