// SPDX-License-Identifier: GPL-3.0-or-later
//! Cross-thread sub-30 us wakeup primitive (`eventfd` on Linux, non-blocking pipe on macOS) and
//! Linux `epoll` fd registration helpers.

use std::io;
use std::os::unix::io::RawFd;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

/// Cross-thread sub-30 us wakeup primitive (`eventfd` on Linux, non-blocking pipe on macOS).
pub struct WakeupSignal {
    read_fd: RawFd,
    write_fd: RawFd,
}

#[derive(Clone)]
pub struct WakeupHandle {
    write_fd: RawFd,
    closed: Arc<AtomicBool>,
}

impl WakeupSignal {
    pub fn new() -> io::Result<Self> {
        #[cfg(target_os = "linux")]
        {
            let fd = unsafe { libc::eventfd(0, libc::EFD_NONBLOCK | libc::EFD_CLOEXEC) };
            if fd < 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(Self {
                read_fd: fd,
                write_fd: fd,
            })
        }
        #[cfg(not(target_os = "linux"))]
        {
            let mut fds = [-1 as RawFd; 2];
            if unsafe { libc::pipe(fds.as_mut_ptr()) } != 0 {
                return Err(io::Error::last_os_error());
            }
            for &fd in &fds {
                unsafe {
                    let fl = libc::fcntl(fd, libc::F_GETFL);
                    if fl >= 0 {
                        libc::fcntl(fd, libc::F_SETFL, fl | libc::O_NONBLOCK);
                    }
                    let fdfl = libc::fcntl(fd, libc::F_GETFD);
                    if fdfl >= 0 {
                        libc::fcntl(fd, libc::F_SETFD, fdfl | libc::FD_CLOEXEC);
                    }
                }
            }
            Ok(Self {
                read_fd: fds[0],
                write_fd: fds[1],
            })
        }
    }

    pub fn read_fd(&self) -> RawFd {
        self.read_fd
    }

    pub fn handle(&self, closed: Arc<AtomicBool>) -> WakeupHandle {
        WakeupHandle {
            write_fd: self.write_fd,
            closed,
        }
    }

    pub fn drain(&self) {
        let mut buf = [0u8; 64];
        loop {
            let n = unsafe {
                libc::read(
                    self.read_fd,
                    buf.as_mut_ptr() as *mut libc::c_void,
                    buf.len(),
                )
            };
            if n <= 0 {
                break;
            }
        }
    }
}

impl Drop for WakeupSignal {
    fn drop(&mut self) {
        unsafe {
            libc::close(self.read_fd);
            if self.write_fd != self.read_fd {
                libc::close(self.write_fd);
            }
        }
    }
}

impl WakeupHandle {
    #[inline]
    pub fn wake(&self) {
        if self.closed.load(Ordering::Acquire) {
            return;
        }
        #[cfg(target_os = "linux")]
        {
            let val: u64 = 1;
            let _ = unsafe {
                libc::write(
                    self.write_fd,
                    &val as *const u64 as *const libc::c_void,
                    std::mem::size_of::<u64>(),
                )
            };
        }
        #[cfg(not(target_os = "linux"))]
        {
            let val: u8 = 1;
            let _ =
                unsafe { libc::write(self.write_fd, &val as *const u8 as *const libc::c_void, 1) };
        }
    }
}

#[cfg(target_os = "linux")]
pub(super) fn epoll_add_fd(epfd: RawFd, fd: RawFd) {
    if epfd >= 0 {
        let mut ev = libc::epoll_event {
            events: libc::EPOLLIN as u32,
            u64: fd as u64,
        };
        unsafe {
            let _ = libc::epoll_ctl(epfd, libc::EPOLL_CTL_ADD, fd, &mut ev);
        }
    }
}

#[cfg(target_os = "linux")]
pub(super) fn epoll_mod_fd(epfd: RawFd, fd: RawFd, want_out: bool) {
    if epfd >= 0 {
        let events = if want_out {
            (libc::EPOLLIN | libc::EPOLLOUT) as u32
        } else {
            libc::EPOLLIN as u32
        };
        let mut ev = libc::epoll_event {
            events,
            u64: fd as u64,
        };
        unsafe {
            let _ = libc::epoll_ctl(epfd, libc::EPOLL_CTL_MOD, fd, &mut ev);
        }
    }
}

#[cfg(target_os = "linux")]
pub(super) fn epoll_del_fd(epfd: RawFd, fd: RawFd) {
    if epfd >= 0 {
        unsafe {
            let _ = libc::epoll_ctl(epfd, libc::EPOLL_CTL_DEL, fd, std::ptr::null_mut());
        }
    }
}
