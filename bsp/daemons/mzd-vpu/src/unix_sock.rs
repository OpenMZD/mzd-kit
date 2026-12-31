// SPDX-License-Identifier: GPL-3.0-or-later
//! Low-level Unix domain socket helpers (`SOCK_SEQPACKET` / `SOCK_STREAM`), safe directory &
//! socket unlinking, and the `/run/mzd/vpu-stream.sock` RAII `StreamListener`.

use crate::{VpuError, vpu_log};
use std::ffi::CString;
use std::io;
use std::mem::{size_of, zeroed};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::path::Path;
use std::ptr;

#[cfg(target_os = "linux")]
pub(crate) const SEND_FLAGS: libc::c_int = libc::MSG_DONTWAIT | libc::MSG_NOSIGNAL;
#[cfg(not(target_os = "linux"))]
pub(crate) const SEND_FLAGS: libc::c_int = libc::MSG_DONTWAIT;

#[cfg(target_os = "linux")]
pub(crate) const RECV_FLAGS: libc::c_int = libc::MSG_DONTWAIT | libc::MSG_CMSG_CLOEXEC;
#[cfg(not(target_os = "linux"))]
pub(crate) const RECV_FLAGS: libc::c_int = libc::MSG_DONTWAIT;

pub(crate) fn make_sockaddr_un(path: &str) -> Result<libc::sockaddr_un, VpuError> {
    if path.is_empty() || path.contains('\0') {
        return Err(VpuError::Invalid(format!(
            "invalid unix socket path: {path}"
        )));
    }
    // SAFETY: `sockaddr_un` is POD.
    let mut addr: libc::sockaddr_un = unsafe { zeroed() };
    addr.sun_family = libc::AF_UNIX as libc::sa_family_t;
    let bytes = path.as_bytes();
    if bytes.len() >= addr.sun_path.len() {
        return Err(VpuError::Invalid(format!(
            "unix socket path too long: {path}"
        )));
    }
    // SAFETY: `bytes.len() < addr.sun_path.len()` and buffer is zeroed.
    unsafe {
        ptr::copy_nonoverlapping(
            bytes.as_ptr(),
            addr.sun_path.as_mut_ptr().cast::<u8>(),
            bytes.len(),
        );
    }
    Ok(addr)
}

pub(crate) fn create_unix_socket(seqpacket: bool) -> Result<OwnedFd, VpuError> {
    #[cfg(target_os = "linux")]
    let raw = {
        let ty = if seqpacket {
            libc::SOCK_SEQPACKET
        } else {
            libc::SOCK_STREAM
        };
        // SAFETY: Valid domain and socket flags.
        unsafe {
            libc::socket(
                libc::AF_UNIX,
                ty | libc::SOCK_NONBLOCK | libc::SOCK_CLOEXEC,
                0,
            )
        }
    };
    #[cfg(not(target_os = "linux"))]
    let raw = {
        let _ = seqpacket;
        // SAFETY: Valid domain/type; sets non-blocking, CLOEXEC, and SO_NOSIGPIPE on macOS.
        unsafe {
            let s = libc::socket(libc::AF_UNIX, libc::SOCK_STREAM, 0);
            if s >= 0 {
                let fl = libc::fcntl(s, libc::F_GETFL);
                if fl >= 0 {
                    let _ = libc::fcntl(s, libc::F_SETFL, fl | libc::O_NONBLOCK);
                }
                let _ = libc::fcntl(s, libc::F_SETFD, libc::FD_CLOEXEC);
                let one: libc::c_int = 1;
                let _ = libc::setsockopt(
                    s,
                    libc::SOL_SOCKET,
                    libc::SO_NOSIGPIPE,
                    (&raw const one).cast(),
                    size_of::<libc::c_int>() as libc::socklen_t,
                );
            }
            s
        }
    };
    if raw < 0 {
        return Err(VpuError::last_os("socket"));
    }
    // SAFETY: `raw >= 0` is a unique newly created descriptor.
    Ok(unsafe { OwnedFd::from_raw_fd(raw) })
}

pub(crate) fn accept_nonblock(listen_fd: RawFd) -> io::Result<OwnedFd> {
    #[cfg(target_os = "linux")]
    let raw = unsafe {
        libc::accept4(
            listen_fd,
            ptr::null_mut(),
            ptr::null_mut(),
            libc::SOCK_NONBLOCK | libc::SOCK_CLOEXEC,
        )
    };
    #[cfg(not(target_os = "linux"))]
    let raw = unsafe {
        let c = libc::accept(listen_fd, ptr::null_mut(), ptr::null_mut());
        if c >= 0 {
            let fl = libc::fcntl(c, libc::F_GETFL);
            if fl >= 0 {
                let _ = libc::fcntl(c, libc::F_SETFL, fl | libc::O_NONBLOCK);
            }
            let _ = libc::fcntl(c, libc::F_SETFD, libc::FD_CLOEXEC);
            let one: libc::c_int = 1;
            let _ = libc::setsockopt(
                c,
                libc::SOL_SOCKET,
                libc::SO_NOSIGPIPE,
                (&raw const one).cast(),
                size_of::<libc::c_int>() as libc::socklen_t,
            );
        }
        c
    };
    if raw < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `raw >= 0` is a unique newly accepted descriptor.
    Ok(unsafe { OwnedFd::from_raw_fd(raw) })
}

fn lstat_path(path: &str) -> Result<Option<libc::stat>, io::Error> {
    let c_path = CString::new(path).map_err(|_| io::Error::from_raw_os_error(libc::EINVAL))?;
    // SAFETY: `st` is initialized by `lstat` on success.
    let mut st: libc::stat = unsafe { zeroed() };
    let rc = unsafe { libc::lstat(c_path.as_ptr(), &raw mut st) };
    if rc == 0 {
        Ok(Some(st))
    } else {
        let err = io::Error::last_os_error();
        if err.raw_os_error() == Some(libc::ENOENT) {
            Ok(None)
        } else {
            Err(err)
        }
    }
}

/// Ensure parent directory of `path` exists and is a real directory (not a symlink).
pub fn ensure_parent_dir_no_symlink(path: &str, mode: libc::mode_t) -> bool {
    if path.is_empty() {
        return false;
    }
    let Some(parent) = Path::new(path).parent() else {
        return true;
    };
    let Some(dir) = parent.to_str() else {
        return false;
    };
    if dir.is_empty() || dir == "/" {
        return true;
    }
    match lstat_path(dir) {
        Ok(Some(st)) => {
            if (st.st_mode & libc::S_IFMT) != libc::S_IFDIR {
                vpu_log!("vpu parent path is not a real directory: {dir}");
                return false;
            }
            true
        }
        Ok(None) => {
            let Ok(c_dir) = CString::new(dir) else {
                return false;
            };
            // SAFETY: Valid NUL-terminated directory path.
            if unsafe { libc::mkdir(c_dir.as_ptr(), mode) } == 0 {
                return true;
            }
            let err = io::Error::last_os_error();
            if err.raw_os_error() == Some(libc::EEXIST)
                && matches!(lstat_path(dir), Ok(Some(st)) if (st.st_mode & libc::S_IFMT) == libc::S_IFDIR)
            {
                return true;
            }
            vpu_log!("vpu parent dir {dir} invalid or mkdir failed: {err}");
            false
        }
        Err(err) => {
            vpu_log!("vpu lstat parent dir {dir} failed: {err}");
            false
        }
    }
}

/// Unlink `sock_path` strictly if it is a Unix domain socket (`S_ISSOCK`).
pub fn safe_unlink_socket(sock_path: &str) -> bool {
    match lstat_path(sock_path) {
        Ok(None) => true,
        Ok(Some(st)) => {
            if (st.st_mode & libc::S_IFMT) != libc::S_IFSOCK {
                vpu_log!("vpu refusing to unlink non-socket path: {sock_path}");
                return false;
            }
            let Ok(c_path) = CString::new(sock_path) else {
                return false;
            };
            // SAFETY: Valid NUL-terminated socket path.
            unsafe { libc::unlink(c_path.as_ptr()) == 0 }
        }
        Err(_) => false,
    }
}

fn probe_existing_socket(path: &str, seqpacket: bool) -> bool {
    let Ok(sock) = create_unix_socket(seqpacket) else {
        return false;
    };
    let Ok(addr) = make_sockaddr_un(path) else {
        return false;
    };
    // SAFETY: Valid socket fd and `sockaddr_un`.
    let rc = unsafe {
        libc::connect(
            sock.as_raw_fd(),
            (&raw const addr).cast::<libc::sockaddr>(),
            size_of::<libc::sockaddr_un>() as libc::socklen_t,
        )
    };
    if rc == 0 {
        return true;
    }
    if !seqpacket && io::Error::last_os_error().raw_os_error() == Some(libc::EINPROGRESS) {
        let mut pfd = libc::pollfd {
            fd: sock.as_raw_fd(),
            events: libc::POLLOUT,
            revents: 0,
        };
        // SAFETY: Valid 1-element pollfd slice.
        if unsafe { libc::poll(&raw mut pfd, 1, 200) } > 0 {
            let mut so_err: libc::c_int = 0;
            let mut len = size_of::<libc::c_int>() as libc::socklen_t;
            // SAFETY: Valid socket and `so_err` out-param.
            let ok = unsafe {
                libc::getsockopt(
                    sock.as_raw_fd(),
                    libc::SOL_SOCKET,
                    libc::SO_ERROR,
                    (&raw mut so_err).cast(),
                    &raw mut len,
                )
            };
            return ok == 0 && so_err == 0;
        }
    }
    false
}

pub(crate) fn bind_unix_listener(
    path: &str,
    seqpacket: bool,
    label: &str,
) -> Result<OwnedFd, VpuError> {
    if !ensure_parent_dir_no_symlink(path, 0o750) {
        return Err(VpuError::Invalid(format!(
            "{label}: invalid parent dir for {path}"
        )));
    }
    match lstat_path(path) {
        Ok(Some(st)) => {
            if (st.st_mode & libc::S_IFMT) != libc::S_IFSOCK {
                vpu_log!("vpu {label} path exists and is not a socket: {path}");
                return Err(VpuError::Invalid(format!("{path} is not a socket")));
            }
            if probe_existing_socket(path, seqpacket) {
                vpu_log!("vpu {label} socket already served by active instance: {path}");
                return Err(VpuError::Invalid(format!("{path} already active")));
            }
            let c_path = CString::new(path).map_err(|_| VpuError::Invalid(path.into()))?;
            // SAFETY: Valid NUL-terminated stale socket path.
            if unsafe { libc::unlink(c_path.as_ptr()) } != 0 {
                return Err(VpuError::last_os("unlink stale socket"));
            }
        }
        Ok(None) => {}
        Err(source) => {
            return Err(VpuError::Io {
                ctx: "lstat socket",
                source,
            });
        }
    }

    let addr = make_sockaddr_un(path)?;
    let sock = create_unix_socket(seqpacket)?;
    // SAFETY: Valid unbound socket and `sockaddr_un`.
    if unsafe {
        libc::bind(
            sock.as_raw_fd(),
            (&raw const addr).cast::<libc::sockaddr>(),
            size_of::<libc::sockaddr_un>() as libc::socklen_t,
        )
    } != 0
    {
        return Err(VpuError::last_os("bind unix socket"));
    }
    let c_path = CString::new(path).map_err(|_| VpuError::Invalid(path.into()))?;
    // SAFETY: Valid NUL-terminated socket path.
    unsafe {
        let _ = libc::chmod(c_path.as_ptr(), 0o660);
    }
    // SAFETY: Valid bound socket.
    if unsafe { libc::listen(sock.as_raw_fd(), 4) } != 0 {
        let err = VpuError::last_os("listen unix socket");
        safe_unlink_socket(path);
        return Err(err);
    }
    Ok(sock)
}

/// RAII listener for `/run/mzd/vpu-stream.sock` (`AF_UNIX` `SOCK_STREAM`), unlinking safely on drop.
pub struct StreamListener {
    fd: OwnedFd,
    sock_path: String,
}

impl StreamListener {
    pub fn bind(sock_path: impl Into<String>) -> Result<Self, VpuError> {
        let sock_path = sock_path.into();
        let fd = bind_unix_listener(&sock_path, false, "stream")?;
        Ok(Self { fd, sock_path })
    }

    #[inline]
    pub fn raw_fd(&self) -> RawFd {
        self.fd.as_raw_fd()
    }

    pub fn accept_client(&self) -> io::Result<OwnedFd> {
        let cfd = accept_nonblock(self.fd.as_raw_fd())?;
        let rcvbuf: libc::c_int = 1024 * 1024;
        // SAFETY: Valid accepted stream socket fd.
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
        safe_unlink_socket(&self.sock_path);
    }
}
