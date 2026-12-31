// SPDX-License-Identifier: GPL-3.0-or-later
//! Shared `AF_UNIX` (`SOCK_SEQPACKET` / `SOCK_STREAM` / `SOCK_DGRAM`) primitives, `SCM_RIGHTS`
//! FD-passing, `EINTR`-retrying non-blocking I/O, and single-consumer server lifecycle.

use crate::mmap::ensure_parent_dir_no_symlink;
use std::fs;
use std::io;
use std::mem::{align_of, offset_of, size_of, zeroed};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{FileTypeExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::ptr;

#[cfg(target_os = "linux")]
pub const SEND_FLAGS: libc::c_int = libc::MSG_DONTWAIT | libc::MSG_NOSIGNAL;
#[cfg(not(target_os = "linux"))]
pub const SEND_FLAGS: libc::c_int = libc::MSG_DONTWAIT;

/// Maximum number of file descriptors accepted by [`send_with_scm_rights`].
pub const MAX_SCM_RIGHTS_FDS: usize = 16;

#[cfg(not(target_os = "linux"))]
unsafe fn configure_fd(fd: RawFd, nonblock: bool, nosigpipe: bool) {
    if nonblock {
        let fl = unsafe { libc::fcntl(fd, libc::F_GETFL) };
        if fl >= 0 {
            let _ = unsafe { libc::fcntl(fd, libc::F_SETFL, fl | libc::O_NONBLOCK) };
        }
    }
    let _ = unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) };
    if nosigpipe {
        let one: libc::c_int = 1;
        let _ = unsafe {
            libc::setsockopt(
                fd,
                libc::SOL_SOCKET,
                libc::SO_NOSIGPIPE,
                (&raw const one).cast(),
                size_of::<libc::c_int>() as libc::socklen_t,
            )
        };
    }
}

fn open_unix_socket(ty: libc::c_int, nonblock: bool, nosigpipe: bool) -> io::Result<OwnedFd> {
    #[cfg(target_os = "linux")]
    let raw = {
        let _ = nosigpipe;
        let flags = libc::SOCK_CLOEXEC | if nonblock { libc::SOCK_NONBLOCK } else { 0 };
        unsafe { libc::socket(libc::AF_UNIX, ty | flags, 0) }
    };
    #[cfg(not(target_os = "linux"))]
    let raw = {
        let s = unsafe { libc::socket(libc::AF_UNIX, ty, 0) };
        if s >= 0 {
            unsafe { configure_fd(s, nonblock, nosigpipe) };
        }
        s
    };
    if raw < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(unsafe { OwnedFd::from_raw_fd(raw) })
}

/// Encode a filesystem path into `libc::sockaddr_un` with exact `socklen_t`.
pub fn make_sockaddr_un(path: &Path) -> io::Result<(libc::sockaddr_un, libc::socklen_t)> {
    let bytes = path.as_os_str().as_bytes();
    let mut addr: libc::sockaddr_un = unsafe { zeroed() };
    if bytes.is_empty() || bytes.contains(&0) || bytes.len() >= addr.sun_path.len() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("invalid unix socket path: {}", path.display()),
        ));
    }
    addr.sun_family = libc::AF_UNIX as libc::sa_family_t;
    unsafe {
        ptr::copy_nonoverlapping(
            bytes.as_ptr(),
            addr.sun_path.as_mut_ptr().cast::<u8>(),
            bytes.len(),
        );
    }
    let len = (offset_of!(libc::sockaddr_un, sun_path) + bytes.len() + 1) as libc::socklen_t;
    Ok((addr, len))
}

/// Remove `path` strictly if it is a Unix domain socket (`S_ISSOCK`).
pub fn safe_unlink_socket(path: &Path) -> io::Result<()> {
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_socket() => fs::remove_file(path),
        Ok(_) => Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("refusing to unlink non-socket path: {}", path.display()),
        )),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e),
    }
}

#[cfg(target_os = "linux")]
const SEQPACKET_OR_STREAM: libc::c_int = libc::SOCK_SEQPACKET;
#[cfg(not(target_os = "linux"))]
const SEQPACKET_OR_STREAM: libc::c_int = libc::SOCK_STREAM;

/// Create a non-blocking, close-on-exec `AF_UNIX` socket (`SOCK_SEQPACKET` on Linux when
/// `seqpacket == true`, falling back to `SOCK_STREAM` on non-Linux dev hosts).
pub fn create_unix_socket(seqpacket: bool) -> io::Result<OwnedFd> {
    let ty = if seqpacket {
        SEQPACKET_OR_STREAM
    } else {
        libc::SOCK_STREAM
    };
    open_unix_socket(ty, true, true)
}

/// Create a non-blocking, close-on-exec `AF_UNIX` `SOCK_DGRAM` socket with optional `SO_SNDBUF`.
pub fn create_unix_dgram_nonblock(sndbuf: Option<i32>) -> io::Result<OwnedFd> {
    let fd = open_unix_socket(libc::SOCK_DGRAM, true, false)?;
    if let Some(sz) = sndbuf {
        let sz = sz as libc::c_int;
        unsafe {
            let _ = libc::setsockopt(
                fd.as_raw_fd(),
                libc::SOL_SOCKET,
                libc::SO_SNDBUF,
                (&raw const sz).cast(),
                size_of::<libc::c_int>() as libc::socklen_t,
            );
        }
    }
    Ok(fd)
}

/// Accept one pending client non-blockingly with `CLOEXEC` (and `SO_NOSIGPIPE` on macOS).
pub fn accept_nonblock(listen_fd: RawFd) -> io::Result<OwnedFd> {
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
    let raw = {
        let c = unsafe { libc::accept(listen_fd, ptr::null_mut(), ptr::null_mut()) };
        if c >= 0 {
            unsafe { configure_fd(c, true, true) };
        }
        c
    };
    if raw < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(unsafe { OwnedFd::from_raw_fd(raw) })
}

fn probe_live_socket(path: &Path, seqpacket: bool) -> bool {
    let (Ok((addr, len)), Ok(sock)) = (make_sockaddr_un(path), create_unix_socket(seqpacket))
    else {
        return false;
    };
    if unsafe { libc::connect(sock.as_raw_fd(), (&raw const addr).cast(), len) } == 0 {
        return true;
    }
    let err = io::Error::last_os_error().raw_os_error();
    if seqpacket && matches!(err, Some(libc::EAGAIN | libc::EINPROGRESS)) {
        return true;
    }
    if !seqpacket && err == Some(libc::EINPROGRESS) {
        let mut pfd = libc::pollfd {
            fd: sock.as_raw_fd(),
            events: libc::POLLOUT,
            revents: 0,
        };
        if unsafe { libc::poll(&raw mut pfd, 1, 200) } > 0 {
            let (mut so_err, mut slen) = (
                0 as libc::c_int,
                size_of::<libc::c_int>() as libc::socklen_t,
            );
            let ok = unsafe {
                libc::getsockopt(
                    sock.as_raw_fd(),
                    libc::SOL_SOCKET,
                    libc::SO_ERROR,
                    (&raw mut so_err).cast(),
                    &raw mut slen,
                )
            };
            return ok == 0 && so_err == 0;
        }
    }
    false
}

/// Bind and listen (`backlog = 4`, mode `0o660`) on `path`, cleaning stale sockets while
/// refusing to overwrite non-sockets or an actively served socket.
pub fn bind_unix_listener(path: &Path, seqpacket: bool) -> io::Result<OwnedFd> {
    ensure_parent_dir_no_symlink(path, 0o750)?;
    match fs::symlink_metadata(path) {
        Ok(meta) if !meta.file_type().is_socket() => {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                format!("{} exists and is not a socket", path.display()),
            ));
        }
        Ok(_) if probe_live_socket(path, seqpacket) => {
            return Err(io::Error::new(
                io::ErrorKind::AddrInUse,
                format!("{} already served by active instance", path.display()),
            ));
        }
        Ok(_) => safe_unlink_socket(path)?,
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => return Err(e),
    }

    let (addr, len) = make_sockaddr_un(path)?;
    let sock = create_unix_socket(seqpacket)?;
    if unsafe { libc::bind(sock.as_raw_fd(), (&raw const addr).cast(), len) } != 0 {
        return Err(io::Error::last_os_error());
    }
    let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o660));
    if unsafe { libc::listen(sock.as_raw_fd(), 4) } != 0 {
        let err = io::Error::last_os_error();
        let _ = safe_unlink_socket(path);
        return Err(err);
    }
    Ok(sock)
}

/// Non-blocking `EINTR`-retrying exact datagram/packet send.
pub fn send_exact_nonblock(fd: RawFd, bytes: &[u8]) -> io::Result<()> {
    loop {
        let rc = unsafe { libc::send(fd, bytes.as_ptr().cast(), bytes.len(), SEND_FLAGS) };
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

/// Send `payload` together with `1..=16` file descriptors via `SCM_RIGHTS`, retrying on `EINTR`.
pub fn send_with_scm_rights(fd: RawFd, payload: &[u8], fds: &[RawFd]) -> io::Result<()> {
    if fds.is_empty() || fds.len() > MAX_SCM_RIGHTS_FDS {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "invalid SCM_RIGHTS fd count",
        ));
    }
    let fds_bytes = std::mem::size_of_val(fds);
    let space = unsafe { libc::CMSG_SPACE(fds_bytes as u32) as usize };
    let cmsg_len = unsafe { libc::CMSG_LEN(fds_bytes as u32) };

    const MAX_WORDS: usize = 32;
    assert!(space <= MAX_WORDS * size_of::<usize>());
    assert!(align_of::<usize>() >= align_of::<libc::cmsghdr>());
    let mut cbuf = [0usize; MAX_WORDS];

    let mut iov = libc::iovec {
        iov_base: payload.as_ptr().cast_mut().cast(),
        iov_len: payload.len(),
    };
    let mut msg: libc::msghdr = unsafe { zeroed() };
    msg.msg_iov = &raw mut iov;
    msg.msg_iovlen = 1;
    msg.msg_control = cbuf.as_mut_ptr().cast();
    msg.msg_controllen = space as _;

    unsafe {
        let cmsg = libc::CMSG_FIRSTHDR(&raw const msg);
        if cmsg.is_null() {
            return Err(io::Error::other("CMSG_FIRSTHDR returned null"));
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

    loop {
        let rc = unsafe { libc::sendmsg(fd, &raw const msg, SEND_FLAGS) };
        if rc == payload.len() as isize {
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

/// Receive one packet together with any `SCM_RIGHTS` file descriptors (blocking, `EINTR`-retrying).
pub fn recv_with_scm_rights(fd: RawFd, payload: &mut [u8]) -> io::Result<(usize, Vec<OwnedFd>)> {
    let mut iov = libc::iovec {
        iov_base: payload.as_mut_ptr().cast(),
        iov_len: payload.len(),
    };
    let mut cbuf = [0usize; 32];
    assert!(align_of::<usize>() >= align_of::<libc::cmsghdr>());
    let mut msg: libc::msghdr = unsafe { zeroed() };
    msg.msg_iov = &raw mut iov;
    msg.msg_iovlen = 1;
    msg.msg_control = cbuf.as_mut_ptr().cast();
    msg.msg_controllen = std::mem::size_of_val(&cbuf) as _;

    #[cfg(target_os = "linux")]
    let flags = libc::MSG_CMSG_CLOEXEC;
    #[cfg(not(target_os = "linux"))]
    let flags = 0;

    let rc = loop {
        let r = unsafe { libc::recvmsg(fd, &raw mut msg, flags) };
        if r < 0 && io::Error::last_os_error().raw_os_error() == Some(libc::EINTR) {
            continue;
        }
        break r;
    };
    if rc < 0 {
        return Err(io::Error::last_os_error());
    }
    let mut fds = Vec::new();
    unsafe {
        let mut cmsg = libc::CMSG_FIRSTHDR(&raw const msg);
        while !cmsg.is_null() {
            if (*cmsg).cmsg_level == libc::SOL_SOCKET && (*cmsg).cmsg_type == libc::SCM_RIGHTS {
                let data_len =
                    ((*cmsg).cmsg_len as usize).saturating_sub(libc::CMSG_LEN(0) as usize);
                let base = libc::CMSG_DATA(cmsg).cast::<RawFd>();
                for i in 0..(data_len / size_of::<RawFd>()) {
                    let raw = ptr::read_unaligned(base.add(i));
                    if raw >= 0 {
                        fds.push(OwnedFd::from_raw_fd(raw));
                    }
                }
            }
            cmsg = libc::CMSG_NXTHDR(&raw const msg, cmsg);
        }
    }
    Ok((rc as usize, fds))
}

/// Connect a blocking `AF_UNIX` client socket (`SOCK_SEQPACKET` on Linux, `SOCK_STREAM` on macOS).
pub fn connect_seqpacket_client(path: &Path) -> io::Result<OwnedFd> {
    let fd = open_unix_socket(SEQPACKET_OR_STREAM, false, false)?;
    let (addr, len) = make_sockaddr_un(path)?;
    if unsafe { libc::connect(fd.as_raw_fd(), (&raw const addr).cast(), len) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(fd)
}

/// Non-blocking `EINTR`-retrying packet receive (`Ok(0)` indicates peer EOF).
pub fn recv_packet_nonblock(fd: RawFd, buf: &mut [u8]) -> io::Result<usize> {
    loop {
        let rc = unsafe { libc::recv(fd, buf.as_mut_ptr().cast(), buf.len(), libc::MSG_DONTWAIT) };
        if rc >= 0 {
            return Ok(rc as usize);
        }
        let err = io::Error::last_os_error();
        if err.raw_os_error() == Some(libc::EINTR) {
            continue;
        }
        return Err(err);
    }
}

/// Check non-blockingly whether the connected Unix socket peer has hung up or closed.
pub fn peer_is_dead(fd: RawFd) -> bool {
    let mut pfd = libc::pollfd {
        fd,
        events: libc::POLLIN | libc::POLLHUP | libc::POLLERR,
        revents: 0,
    };
    let pr = loop {
        let rc = unsafe { libc::poll(&raw mut pfd, 1, 0) };
        if rc < 0 && io::Error::last_os_error().raw_os_error() == Some(libc::EINTR) {
            continue;
        }
        break rc;
    };
    if pr > 0 && (pfd.revents & (libc::POLLHUP | libc::POLLERR | libc::POLLNVAL)) != 0 {
        return true;
    }
    let mut probe = 0u8;
    loop {
        let rc = unsafe {
            libc::recv(
                fd,
                (&raw mut probe).cast(),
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
                Some(e) if e == libc::EAGAIN || e == libc::EWOULDBLOCK => return false,
                _ => return true,
            }
        }
        return false;
    }
}

/// True iff `err` is a non-blocking `EAGAIN` or `EWOULDBLOCK`.
#[inline]
pub fn is_would_block(err: &io::Error) -> bool {
    matches!(
        err.raw_os_error(),
        Some(e) if e == libc::EAGAIN || e == libc::EWOULDBLOCK
    )
}

/// View a packed/zero-padded `#[repr(C)]` POD wire struct as an immutable byte slice.
///
/// # Safety
/// Every byte of `val` must be initialized (no uninitialized padding bytes).
#[inline]
pub unsafe fn pod_as_bytes<T>(val: &T) -> &[u8] {
    unsafe { std::slice::from_raw_parts(ptr::from_ref(val).cast::<u8>(), size_of::<T>()) }
}

/// View a `#[repr(C)]` POD wire struct as a mutable byte slice for receiving wire messages.
///
/// # Safety
/// Any bit pattern written into the returned bytes must be valid for `T`.
#[inline]
pub unsafe fn pod_as_bytes_mut<T>(val: &mut T) -> &mut [u8] {
    unsafe { std::slice::from_raw_parts_mut(ptr::from_mut(val).cast::<u8>(), size_of::<T>()) }
}

/// RAII single-consumer `AF_UNIX` `SOCK_SEQPACKET` server shared by `video.sock` and `camera.sock`.
///
/// Sends `stop_word` (4-byte LE command) best-effort before closing the active client and safely
/// unlinks its bound socket path on `Drop`.
pub struct SingleConsumerServer {
    sock_path: PathBuf,
    listen_fd: Option<OwnedFd>,
    client_fd: Option<OwnedFd>,
    stop_word: u32,
}

impl SingleConsumerServer {
    pub fn new(sock_path: impl Into<PathBuf>, stop_word: u32) -> Self {
        Self {
            sock_path: sock_path.into(),
            listen_fd: None,
            client_fd: None,
            stop_word,
        }
    }

    #[inline]
    pub fn path(&self) -> &Path {
        &self.sock_path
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

    #[inline]
    pub fn is_listening(&self) -> bool {
        self.listen_fd.is_some()
    }

    pub fn bind(&mut self) -> io::Result<()> {
        if self.listen_fd.is_some() {
            return Ok(());
        }
        self.listen_fd = Some(bind_unix_listener(&self.sock_path, true)?);
        Ok(())
    }

    /// Accept the next pending connection non-blockingly, retrying `EINTR` internally.
    pub fn accept_next(&self) -> Option<OwnedFd> {
        let lfd = self.listen_raw_fd()?;
        loop {
            match accept_nonblock(lfd) {
                Ok(fd) => return Some(fd),
                Err(e) if e.raw_os_error() == Some(libc::EINTR) => continue,
                Err(_) => return None,
            }
        }
    }

    pub fn set_client(&mut self, fd: OwnedFd) {
        self.client_fd = Some(fd);
    }

    pub fn client_is_dead(&self) -> bool {
        self.client_raw_fd().is_none_or(peer_is_dead)
    }

    pub fn send_stop(&mut self) -> bool {
        let Some(fd) = self.client_raw_fd() else {
            return false;
        };
        if send_exact_nonblock(fd, &self.stop_word.to_ne_bytes()).is_err() {
            self.client_fd = None;
            return false;
        }
        true
    }

    pub fn close_client(&mut self) {
        if let Some(fd) = self.client_fd.take() {
            let _ = send_exact_nonblock(fd.as_raw_fd(), &self.stop_word.to_ne_bytes());
        }
    }

    pub fn close_listener(&mut self) {
        self.close_client();
        if self.listen_fd.take().is_some() {
            let _ = safe_unlink_socket(&self.sock_path);
        }
    }
}

impl Drop for SingleConsumerServer {
    fn drop(&mut self) {
        self.close_listener();
    }
}
