// SPDX-License-Identifier: GPL-3.0-or-later
//! POSIX `AF_UNIX` binary transport (`HalConn`, `HalClient`, `HalServer`) for `/run/mzd/hal.sock`.

use super::*;
use crate::MAX_HAL_PAYLOAD_BYTES;
use std::io;
use std::mem::size_of;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::io::{AsRawFd, RawFd};
use std::path::{Path, PathBuf};
use std::ptr;

// ── POSIX AF_UNIX Transport (`SOCK_SEQPACKET` on Linux, framed `SOCK_STREAM` on macOS) ─

#[cfg(target_os = "linux")]
const HAL_SOCK_TYPE: libc::c_int = libc::SOCK_SEQPACKET;
#[cfg(not(target_os = "linux"))]
const HAL_SOCK_TYPE: libc::c_int = libc::SOCK_STREAM;

fn make_sockaddr_un(path: &Path) -> io::Result<libc::sockaddr_un> {
    let bytes = path.as_os_str().as_encoded_bytes();
    let mut addr: libc::sockaddr_un = unsafe { std::mem::zeroed() };
    addr.sun_family = libc::AF_UNIX as libc::sa_family_t;
    let max_len = addr.sun_path.len().saturating_sub(1);
    if bytes.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "Unix socket path must not be empty",
        ));
    }
    if bytes.len() > max_len {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!(
                "Unix socket path too long ({} bytes > {} byte sun_path limit): {} — hint: use a shorter path such as `--run-dir /tmp/mzd-vm`",
                bytes.len(),
                max_len,
                path.display()
            ),
        ));
    }
    for (dst, &b) in addr.sun_path.iter_mut().zip(bytes.iter()) {
        *dst = b as libc::c_char;
    }
    Ok(addr)
}

fn configure_fd(fd: RawFd, nonblocking: bool) -> io::Result<()> {
    unsafe {
        let fd_flags = libc::fcntl(fd, libc::F_GETFD);
        if fd_flags >= 0 {
            libc::fcntl(fd, libc::F_SETFD, fd_flags | libc::FD_CLOEXEC);
        }
        let fl = libc::fcntl(fd, libc::F_GETFL);
        if fl < 0 {
            return Err(io::Error::last_os_error());
        }
        let new_fl = if nonblocking {
            fl | libc::O_NONBLOCK
        } else {
            fl & !libc::O_NONBLOCK
        };
        if libc::fcntl(fd, libc::F_SETFL, new_fl) < 0 {
            return Err(io::Error::last_os_error());
        }
        #[cfg(not(target_os = "linux"))]
        {
            let one: libc::c_int = 1;
            libc::setsockopt(
                fd,
                libc::SOL_SOCKET,
                libc::SO_NOSIGPIPE,
                &one as *const _ as *const libc::c_void,
                size_of::<libc::c_int>() as libc::socklen_t,
            );
        }
    }
    Ok(())
}

fn create_hal_socket(nonblocking: bool) -> io::Result<RawFd> {
    #[cfg(target_os = "linux")]
    let fd = unsafe {
        let extra = libc::SOCK_CLOEXEC | if nonblocking { libc::SOCK_NONBLOCK } else { 0 };
        libc::socket(libc::AF_UNIX, HAL_SOCK_TYPE | extra, 0)
    };
    #[cfg(not(target_os = "linux"))]
    let fd = unsafe { libc::socket(libc::AF_UNIX, HAL_SOCK_TYPE, 0) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    #[cfg(not(target_os = "linux"))]
    if let Err(e) = configure_fd(fd, nonblocking) {
        unsafe { libc::close(fd) };
        return Err(e);
    }
    Ok(fd)
}

fn send_raw_frame(fd: RawFd, raw: &[u8]) -> Result<(), ProtocolError> {
    #[cfg(target_os = "linux")]
    let flags = libc::MSG_NOSIGNAL;
    #[cfg(not(target_os = "linux"))]
    let flags = 0;

    #[cfg(target_os = "linux")]
    {
        loop {
            let n =
                unsafe { libc::send(fd, raw.as_ptr() as *const libc::c_void, raw.len(), flags) };
            if n < 0 {
                let err = io::Error::last_os_error();
                if err.kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                return Err(ProtocolError::Io(err));
            }
            if n as usize != raw.len() {
                return Err(ProtocolError::Io(io::Error::new(
                    io::ErrorKind::WriteZero,
                    "short SEQPACKET send on hal.sock",
                )));
            }
            return Ok(());
        }
    }

    #[cfg(not(target_os = "linux"))]
    {
        let mut off = 0;
        let mut partial_deadline: Option<std::time::Instant> = None;
        while off < raw.len() {
            let n = unsafe {
                libc::send(
                    fd,
                    raw.as_ptr().add(off) as *const libc::c_void,
                    raw.len() - off,
                    flags,
                )
            };
            if n < 0 {
                let err = io::Error::last_os_error();
                if err.kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                if err.kind() == io::ErrorKind::WouldBlock && off > 0 {
                    // Never leave a half-written frame on SOCK_STREAM: wait briefly for POLLOUT
                    // or fail closed with WriteZero so the caller tears down the desynced socket.
                    let deadline = *partial_deadline.get_or_insert_with(|| {
                        std::time::Instant::now() + std::time::Duration::from_millis(50)
                    });
                    let remaining_ms = deadline
                        .saturating_duration_since(std::time::Instant::now())
                        .as_millis() as libc::c_int;
                    if remaining_ms <= 0 {
                        return Err(ProtocolError::Io(io::Error::new(
                            io::ErrorKind::WriteZero,
                            "partial frame write timed out on hal.sock",
                        )));
                    }
                    let mut pfd = libc::pollfd {
                        fd,
                        events: libc::POLLOUT,
                        revents: 0,
                    };
                    let prc = unsafe { libc::poll(&mut pfd, 1, remaining_ms) };
                    if prc > 0
                        && (pfd.revents & (libc::POLLERR | libc::POLLHUP | libc::POLLNVAL)) == 0
                    {
                        continue;
                    }
                    return Err(ProtocolError::Io(io::Error::new(
                        io::ErrorKind::WriteZero,
                        "partial frame write aborted on hal.sock",
                    )));
                }
                return Err(ProtocolError::Io(err));
            }
            if n == 0 {
                return Err(ProtocolError::Io(io::Error::new(
                    io::ErrorKind::WriteZero,
                    "hal.sock closed while writing",
                )));
            }
            off += n as usize;
        }
        Ok(())
    }
}

/// Shared non-blocking / blocking binary frame connection (used by both [`HalConn`] and [`HalClient`]).
pub struct HalConn {
    fd: RawFd,
    rx_buf: Vec<u8>,
}

impl HalConn {
    fn from_raw_fd(fd: RawFd) -> Self {
        Self {
            fd,
            rx_buf: Vec::with_capacity(2048),
        }
    }

    pub fn raw_fd(&self) -> RawFd {
        self.fd
    }

    /// Query the connected peer's kernel-verified PID (`SO_PEERCRED` on Linux, `LOCAL_PEERPID` on macOS).
    pub fn peer_pid(&self) -> Option<libc::pid_t> {
        #[cfg(target_os = "linux")]
        {
            let mut cred: libc::ucred = unsafe { std::mem::zeroed() };
            let mut len = size_of::<libc::ucred>() as libc::socklen_t;
            let rc = unsafe {
                libc::getsockopt(
                    self.fd,
                    libc::SOL_SOCKET,
                    libc::SO_PEERCRED,
                    &mut cred as *mut libc::ucred as *mut libc::c_void,
                    &mut len,
                )
            };
            if rc == 0 && len == size_of::<libc::ucred>() as libc::socklen_t && cred.pid > 0 {
                Some(cred.pid)
            } else {
                None
            }
        }
        #[cfg(target_os = "macos")]
        {
            let mut pid: libc::pid_t = 0;
            let mut len = size_of::<libc::pid_t>() as libc::socklen_t;
            let rc = unsafe {
                libc::getsockopt(
                    self.fd,
                    libc::SOL_LOCAL,
                    libc::LOCAL_PEERPID,
                    &mut pid as *mut libc::pid_t as *mut libc::c_void,
                    &mut len,
                )
            };
            if rc == 0 && len == size_of::<libc::pid_t>() as libc::socklen_t && pid > 0 {
                Some(pid)
            } else {
                None
            }
        }
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        {
            None
        }
    }

    pub fn set_nonblocking(&self, nonblocking: bool) -> io::Result<()> {
        configure_fd(self.fd, nonblocking)
    }

    pub fn send_frame(&self, frame: &HalFrame) -> Result<(), ProtocolError> {
        let raw = frame.encode()?;
        send_raw_frame(self.fd, &raw)
    }

    pub fn send_hello(&self, hello: HalHello) -> Result<(), ProtocolError> {
        self.send_frame(&HalFrame::Hello(Box::new(hello)))
    }

    pub fn send_event(&self, event: HalEvent) -> Result<(), ProtocolError> {
        self.send_frame(&HalFrame::Event(event))
    }

    pub fn send_ack(&self, id: u32, ack: HalAck) -> Result<(), ProtocolError> {
        self.send_frame(&HalFrame::Ack { id, ack })
    }

    pub fn send_cmd(&self, id: u32, want_ack: bool, cmd: HalCommand) -> Result<(), ProtocolError> {
        self.send_frame(&HalFrame::Command { id, want_ack, cmd })
    }

    pub fn set_backlight_scale(
        &self,
        id: u32,
        want_ack: bool,
        scale_pct: u8,
        ramp_ms: u16,
    ) -> Result<(), ProtocolError> {
        self.send_cmd(
            id,
            want_ack,
            HalCommand::SetBacklightScale {
                scale_pct: scale_pct.min(100),
                ramp_ms: ramp_ms.min(BACKLIGHT_SCALE_MAX_RAMP_MS),
            },
        )
    }

    /// Non-blocking receive of one binary [`HalFrame`]. Returns `Ok(None)` when no complete frame
    /// is queued (`WouldBlock`), or `Err(ProtocolError::Io(UnexpectedEof))` on clean disconnect.
    pub fn try_recv(&mut self) -> Result<Option<HalFrame>, ProtocolError> {
        self.recv_inner(true)
    }

    /// Blocking receive of one binary [`HalFrame`] (convenient for CLI tools like `mzdctl`).
    pub fn recv(&mut self) -> Result<HalFrame, ProtocolError> {
        loop {
            if let Some(frame) = self.recv_inner(false)? {
                return Ok(frame);
            }
        }
    }

    #[cfg(target_os = "linux")]
    fn recv_inner(&mut self, nonblocking: bool) -> Result<Option<HalFrame>, ProtocolError> {
        let max_frame = MZD_HAL_HDR_SIZE + MAX_HAL_PAYLOAD_BYTES;
        if self.rx_buf.len() < max_frame {
            self.rx_buf.resize(max_frame, 0);
        }
        let flags = libc::MSG_TRUNC | if nonblocking { libc::MSG_DONTWAIT } else { 0 };
        loop {
            let n = unsafe {
                libc::recv(
                    self.fd,
                    self.rx_buf.as_mut_ptr() as *mut libc::c_void,
                    max_frame,
                    flags,
                )
            };
            if n < 0 {
                let err = io::Error::last_os_error();
                if err.kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                if nonblocking && err.kind() == io::ErrorKind::WouldBlock {
                    return Ok(None);
                }
                return Err(ProtocolError::Io(err));
            }
            if n == 0 {
                return Err(ProtocolError::Io(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "hal.sock peer closed",
                )));
            }
            let actual = n as usize;
            if actual > max_frame {
                return Err(ProtocolError::PayloadTooLarge {
                    max: MAX_HAL_PAYLOAD_BYTES,
                    actual: actual.saturating_sub(MZD_HAL_HDR_SIZE),
                });
            }
            return Ok(Some(HalFrame::decode(&self.rx_buf[..actual])?));
        }
    }

    #[cfg(not(target_os = "linux"))]
    fn recv_inner(&mut self, nonblocking: bool) -> Result<Option<HalFrame>, ProtocolError> {
        let flags = if nonblocking { libc::MSG_DONTWAIT } else { 0 };
        loop {
            if self.rx_buf.len() >= MZD_HAL_HDR_SIZE {
                let raw_hdr: [u8; MZD_HAL_HDR_SIZE] = self.rx_buf[..MZD_HAL_HDR_SIZE]
                    .try_into()
                    .map_err(|_| ProtocolError::Truncated)?;
                let hdr = MzdHalHdr::from_le_bytes(&raw_hdr);
                if hdr.magic_ver != MZD_HAL_MAGIC_VER {
                    self.rx_buf.clear();
                    return Err(ProtocolError::BadMagic {
                        expected: MZD_HAL_MAGIC_VER,
                        actual: hdr.magic_ver,
                    });
                }
                let plen = hdr.payload_len as usize;
                if plen > MAX_HAL_PAYLOAD_BYTES {
                    self.rx_buf.clear();
                    return Err(ProtocolError::PayloadTooLarge {
                        max: MAX_HAL_PAYLOAD_BYTES,
                        actual: plen,
                    });
                }
                let total = MZD_HAL_HDR_SIZE + plen;
                if self.rx_buf.len() >= total {
                    let payload = self.rx_buf[MZD_HAL_HDR_SIZE..total].to_vec();
                    self.rx_buf.drain(..total);
                    return Ok(Some(HalFrame::decode_parts(hdr, &payload)?));
                }
            }

            let mut tmp = [0u8; 2048];
            let n = unsafe {
                libc::recv(
                    self.fd,
                    tmp.as_mut_ptr() as *mut libc::c_void,
                    tmp.len(),
                    flags,
                )
            };
            if n < 0 {
                let err = io::Error::last_os_error();
                if err.kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                if nonblocking && err.kind() == io::ErrorKind::WouldBlock {
                    return Ok(None);
                }
                return Err(ProtocolError::Io(err));
            }
            if n == 0 {
                return Err(ProtocolError::Io(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "hal.sock peer closed",
                )));
            }
            self.rx_buf.extend_from_slice(&tmp[..n as usize]);
        }
    }
}

#[cfg(unix)]
impl AsRawFd for HalConn {
    fn as_raw_fd(&self) -> RawFd {
        self.raw_fd()
    }
}

impl Drop for HalConn {
    fn drop(&mut self) {
        unsafe { libc::close(self.fd) };
    }
}

/// Guest / CLI binary client for `/run/mzd/hal.sock`.
pub struct HalClient {
    conn: HalConn,
}

impl HalClient {
    pub fn connect_default() -> io::Result<Self> {
        Self::connect(&crate::default_hal_sock_path())
    }

    pub fn connect(path: &Path) -> io::Result<Self> {
        let fd = create_hal_socket(false)?;
        let addr = make_sockaddr_un(path)?;
        let rc = unsafe {
            libc::connect(
                fd,
                &addr as *const libc::sockaddr_un as *const libc::sockaddr,
                size_of::<libc::sockaddr_un>() as libc::socklen_t,
            )
        };
        if rc != 0 {
            let err = io::Error::last_os_error();
            unsafe { libc::close(fd) };
            return Err(err);
        }
        Ok(Self {
            conn: HalConn::from_raw_fd(fd),
        })
    }

    pub fn raw_fd(&self) -> RawFd {
        self.conn.raw_fd()
    }

    pub fn set_nonblocking(&self, nonblocking: bool) -> io::Result<()> {
        self.conn.set_nonblocking(nonblocking)
    }

    pub fn send_cmd(&self, id: u32, want_ack: bool, cmd: HalCommand) -> Result<(), ProtocolError> {
        self.conn.send_cmd(id, want_ack, cmd)
    }

    /// Request a transient hardware LVDS backlight PWM scale (`0..=100%`) with optional
    /// `easeOutCubic` ramp (`0..=3000 ms`). Never mutates user Day/Night settings.
    pub fn set_backlight_scale(
        &self,
        id: u32,
        want_ack: bool,
        scale_pct: u8,
        ramp_ms: u16,
    ) -> Result<(), ProtocolError> {
        self.conn
            .set_backlight_scale(id, want_ack, scale_pct, ramp_ms)
    }

    pub fn send_frame(&self, frame: &HalFrame) -> Result<(), ProtocolError> {
        self.conn.send_frame(frame)
    }

    pub fn try_recv(&mut self) -> Result<Option<HalFrame>, ProtocolError> {
        self.conn.try_recv()
    }

    pub fn recv(&mut self) -> Result<HalFrame, ProtocolError> {
        self.conn.recv()
    }
}

#[cfg(unix)]
impl AsRawFd for HalClient {
    fn as_raw_fd(&self) -> RawFd {
        self.raw_fd()
    }
}

/// Non-blocking Layer-1 binary server for `/run/mzd/hal.sock` (`mzdd` / `mzd-vm`).
pub struct HalServer {
    listen_fd: RawFd,
    path: PathBuf,
}

impl HalServer {
    pub fn bind(path: &Path) -> io::Result<Self> {
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent)?;
            }
        }
        let _ = std::fs::remove_file(path);
        let fd = create_hal_socket(true)?;
        let addr = make_sockaddr_un(path)?;
        let rc = unsafe {
            libc::bind(
                fd,
                &addr as *const libc::sockaddr_un as *const libc::sockaddr,
                size_of::<libc::sockaddr_un>() as libc::socklen_t,
            )
        };
        if rc != 0 {
            let err = io::Error::last_os_error();
            unsafe { libc::close(fd) };
            return Err(err);
        }
        if let Err(err) = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o660)) {
            unsafe { libc::close(fd) };
            let _ = std::fs::remove_file(path);
            return Err(err);
        }
        if unsafe { libc::listen(fd, 8) } != 0 {
            let err = io::Error::last_os_error();
            unsafe { libc::close(fd) };
            let _ = std::fs::remove_file(path);
            return Err(err);
        }
        Ok(Self {
            listen_fd: fd,
            path: path.to_path_buf(),
        })
    }

    pub fn raw_fd(&self) -> RawFd {
        self.listen_fd
    }

    pub fn accept_nonblocking(&self) -> io::Result<Option<HalConn>> {
        #[cfg(target_os = "linux")]
        let cfd = unsafe {
            libc::accept4(
                self.listen_fd,
                ptr::null_mut(),
                ptr::null_mut(),
                libc::SOCK_NONBLOCK | libc::SOCK_CLOEXEC,
            )
        };
        #[cfg(not(target_os = "linux"))]
        let cfd = unsafe { libc::accept(self.listen_fd, ptr::null_mut(), ptr::null_mut()) };
        if cfd < 0 {
            let err = io::Error::last_os_error();
            if matches!(
                err.kind(),
                io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
            ) {
                return Ok(None);
            }
            return Err(err);
        }
        #[cfg(not(target_os = "linux"))]
        if let Err(e) = configure_fd(cfd, true) {
            unsafe { libc::close(cfd) };
            return Err(e);
        }
        Ok(Some(HalConn::from_raw_fd(cfd)))
    }
}

impl Drop for HalServer {
    fn drop(&mut self) {
        unsafe { libc::close(self.listen_fd) };
        let _ = std::fs::remove_file(&self.path);
    }
}
