// SPDX-License-Identifier: GPL-3.0-or-later
//! Non-blocking Unix socket server and client transport for `/run/mzd/input.sock`.

use super::MzdInputEvent;
use std::io;
use std::mem::size_of;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::io::{AsRawFd, RawFd};
use std::path::{Path, PathBuf};
use std::ptr;

#[cfg(target_os = "linux")]
const INPUT_SOCK_TYPE: libc::c_int = libc::SOCK_SEQPACKET;
#[cfg(not(target_os = "linux"))]
const INPUT_SOCK_TYPE: libc::c_int = libc::SOCK_STREAM;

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

fn create_nonblocking_unix_socket() -> io::Result<RawFd> {
    #[cfg(target_os = "linux")]
    let fd = unsafe {
        libc::socket(
            libc::AF_UNIX,
            INPUT_SOCK_TYPE | libc::SOCK_NONBLOCK | libc::SOCK_CLOEXEC,
            0,
        )
    };
    #[cfg(not(target_os = "linux"))]
    let fd = unsafe { libc::socket(libc::AF_UNIX, INPUT_SOCK_TYPE, 0) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    #[cfg(not(target_os = "linux"))]
    unsafe {
        let fd_flags = libc::fcntl(fd, libc::F_GETFD);
        if fd_flags >= 0 {
            libc::fcntl(fd, libc::F_SETFD, fd_flags | libc::FD_CLOEXEC);
        }
        let fl = libc::fcntl(fd, libc::F_GETFL);
        if fl >= 0 {
            libc::fcntl(fd, libc::F_SETFL, fl | libc::O_NONBLOCK);
        }
    }
    Ok(fd)
}

/// Non-blocking Layer-1 input publisher (`mzdd` / `mzd-vm`) broadcasting 16-byte events.
pub struct InputServer {
    listen_fd: RawFd,
    clients: Vec<RawFd>,
    path: PathBuf,
}

impl InputServer {
    pub fn bind(path: &Path) -> io::Result<Self> {
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent)?;
            }
        }
        let _ = std::fs::remove_file(path);
        let fd = create_nonblocking_unix_socket()?;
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
            clients: Vec::with_capacity(4),
            path: path.to_path_buf(),
        })
    }

    /// Accept any waiting client connections (bounded to 4 concurrent clients).
    pub fn accept_ready(&mut self) -> usize {
        let mut accepted = 0;
        loop {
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
                break;
            }
            #[cfg(not(target_os = "linux"))]
            unsafe {
                let fd_flags = libc::fcntl(cfd, libc::F_GETFD);
                if fd_flags >= 0 {
                    libc::fcntl(cfd, libc::F_SETFD, fd_flags | libc::FD_CLOEXEC);
                }
                let fl = libc::fcntl(cfd, libc::F_GETFL);
                if fl >= 0 {
                    libc::fcntl(cfd, libc::F_SETFL, fl | libc::O_NONBLOCK);
                }
                let one: libc::c_int = 1;
                libc::setsockopt(
                    cfd,
                    libc::SOL_SOCKET,
                    libc::SO_NOSIGPIPE,
                    &one as *const _ as *const libc::c_void,
                    size_of::<libc::c_int>() as libc::socklen_t,
                );
            }
            if self.clients.len() >= 4 {
                unsafe { libc::close(cfd) };
                continue;
            }
            self.clients.push(cfd);
            accepted += 1;
        }
        accepted
    }

    /// Non-blocking broadcast of a 16-byte event to all connected clients (drops dead peers).
    pub fn broadcast(&mut self, ev: &MzdInputEvent) {
        let raw = ev.to_le_bytes();
        #[cfg(target_os = "linux")]
        let flags = libc::MSG_DONTWAIT | libc::MSG_NOSIGNAL;
        #[cfg(not(target_os = "linux"))]
        let flags = libc::MSG_DONTWAIT;

        self.clients.retain(|&cfd| {
            let n = unsafe {
                libc::send(
                    cfd,
                    raw.as_ptr() as *const libc::c_void,
                    MzdInputEvent::WIRE_LEN,
                    flags,
                )
            };
            if n == MzdInputEvent::WIRE_LEN as isize {
                return true;
            }
            if n < 0 {
                let err = io::Error::last_os_error();
                if matches!(
                    err.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
                ) {
                    return true;
                }
            }
            unsafe { libc::close(cfd) };
            false
        });
    }

    pub fn client_count(&self) -> usize {
        self.clients.len()
    }
}

impl Drop for InputServer {
    fn drop(&mut self) {
        for cfd in self.clients.drain(..) {
            unsafe { libc::close(cfd) };
        }
        unsafe { libc::close(self.listen_fd) };
        let _ = std::fs::remove_file(&self.path);
    }
}

/// Zero-allocation non-blocking Guest reader for `/run/mzd/input.sock`.
pub struct InputClient {
    fd: RawFd,
    #[cfg(not(target_os = "linux"))]
    partial: [u8; 16],
    #[cfg(not(target_os = "linux"))]
    partial_len: usize,
}

impl InputClient {
    pub fn connect_default() -> io::Result<Self> {
        Self::connect(&crate::default_input_sock_path())
    }

    pub fn connect(path: &Path) -> io::Result<Self> {
        let fd = create_nonblocking_unix_socket()?;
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
            if err.raw_os_error() != Some(libc::EINPROGRESS) {
                unsafe { libc::close(fd) };
                return Err(err);
            }
        }
        Ok(Self {
            fd,
            #[cfg(not(target_os = "linux"))]
            partial: [0u8; 16],
            #[cfg(not(target_os = "linux"))]
            partial_len: 0,
        })
    }

    pub fn raw_fd(&self) -> RawFd {
        self.fd
    }

    /// Toggle `O_NONBLOCK` on the underlying `input.sock` file descriptor (symmetric with
    /// [`crate::HalClient::set_nonblocking`]).
    pub fn set_nonblocking(&self, nonblocking: bool) -> io::Result<()> {
        unsafe {
            let fl = libc::fcntl(self.fd, libc::F_GETFL);
            if fl < 0 {
                return Err(io::Error::last_os_error());
            }
            let new_fl = if nonblocking {
                fl | libc::O_NONBLOCK
            } else {
                fl & !libc::O_NONBLOCK
            };
            if libc::fcntl(self.fd, libc::F_SETFL, new_fl) < 0 {
                return Err(io::Error::last_os_error());
            }
        }
        Ok(())
    }

    /// Non-blocking read of one 16-byte [`MzdInputEvent`].
    /// Returns `Ok(None)` when no event is queued, or `Err(UnexpectedEof)` on server disconnect.
    /// On Linux `SOCK_SEQPACKET`, fails closed with `InvalidData` on any packet != 16 bytes.
    #[cfg(target_os = "linux")]
    pub fn try_recv(&mut self) -> io::Result<Option<MzdInputEvent>> {
        let mut buf = [0u8; MzdInputEvent::WIRE_LEN];
        let n = unsafe {
            libc::recv(
                self.fd,
                buf.as_mut_ptr() as *mut libc::c_void,
                buf.len(),
                libc::MSG_DONTWAIT | libc::MSG_TRUNC,
            )
        };
        if n < 0 {
            let err = io::Error::last_os_error();
            if matches!(
                err.kind(),
                io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
            ) {
                return Ok(None);
            }
            return Err(err);
        }
        if n == 0 {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "input.sock peer closed",
            ));
        }
        if n as usize != MzdInputEvent::WIRE_LEN {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!(
                    "input.sock packet length mismatch: got {n}, expected {}",
                    MzdInputEvent::WIRE_LEN
                ),
            ));
        }
        Ok(Some(MzdInputEvent::from_le_bytes(&buf)))
    }

    /// Non-blocking read of one 16-byte [`MzdInputEvent`].
    /// Returns `Ok(None)` when no event is queued, or `Err(UnexpectedEof)` on server disconnect.
    #[cfg(not(target_os = "linux"))]
    pub fn try_recv(&mut self) -> io::Result<Option<MzdInputEvent>> {
        let need = MzdInputEvent::WIRE_LEN - self.partial_len;
        let n = unsafe {
            libc::recv(
                self.fd,
                self.partial.as_mut_ptr().add(self.partial_len) as *mut libc::c_void,
                need,
                libc::MSG_DONTWAIT,
            )
        };
        if n < 0 {
            let err = io::Error::last_os_error();
            if matches!(
                err.kind(),
                io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
            ) {
                return Ok(None);
            }
            return Err(err);
        }
        if n == 0 {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "input.sock peer closed",
            ));
        }
        self.partial_len += n as usize;
        if self.partial_len == MzdInputEvent::WIRE_LEN {
            self.partial_len = 0;
            return Ok(Some(MzdInputEvent::from_le_bytes(&self.partial)));
        }
        Ok(None)
    }
}

#[cfg(unix)]
impl AsRawFd for InputClient {
    fn as_raw_fd(&self) -> RawFd {
        self.raw_fd()
    }
}

impl Drop for InputClient {
    fn drop(&mut self) {
        unsafe { libc::close(self.fd) };
    }
}
