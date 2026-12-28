// SPDX-License-Identifier: GPL-3.0-or-later
//! Non-blocking bounded FIFO outbound queue and socket buffer tuning for `/run/mzd/hal.sock`.
//!
//! Guarantees:
//! - Strict FIFO frame delivery across `accept()`, `unicast_events`, `Ack`, `broadcast_hello`,
//!   and `broadcast_event`: if any frame is queued behind backpressure (`WouldBlock` / `EAGAIN`),
//!   subsequent frames ALWAYS append behind it and NEVER jump ahead.
//! - Strictly bounded (`MAX_PENDING_FRAMES = 256`) so a genuinely wedged peer cannot exhaust
//!   1 GiB CMU RAM and is evicted cleanly with structured diagnostics.
//! - Zero busy-spin: `EPOLLOUT` (Linux) / `POLLOUT` (macOS) is armed ONLY while a client's
//!   outbound queue is non-empty and disarmed immediately when flushed empty.

#[cfg(target_os = "linux")]
use super::wakeup::epoll_mod_fd;
use std::collections::VecDeque;
use std::io;
use std::os::unix::io::RawFd;

/// Maximum queued outbound frames per connected `hal.sock` peer before evicting a wedged client.
/// Accommodates cold-boot `Hello` + `40+` `initial_events` + `CmdGuestReady` replay +
/// `CmdDumpFlightRecorder` chunks with wide margin while bounding worst-case memory.
pub const MAX_PENDING_FRAMES: usize = 256;

/// Target `SO_SNDBUF` / `SO_RCVBUF` size for `hal.sock` server and accepted sockets (`256 KiB`).
pub const HAL_SOCK_BUF_BYTES: libc::c_int = 256 * 1024;

/// Best-effort raise of `SO_SNDBUF` and `SO_RCVBUF` on a `hal.sock` socket.
/// Never fails daemon startup if the kernel caps socket buffers below `buf_bytes`.
pub(super) fn configure_hal_sock_buffers(fd: RawFd, buf_bytes: libc::c_int) {
    for opt in [libc::SO_SNDBUF, libc::SO_RCVBUF] {
        unsafe {
            let _ = libc::setsockopt(
                fd,
                libc::SOL_SOCKET,
                opt,
                (&buf_bytes as *const libc::c_int).cast::<libc::c_void>(),
                std::mem::size_of::<libc::c_int>() as libc::socklen_t,
            );
        }
    }
}

enum WriteProgress {
    Complete,
    WouldBlock { written: usize },
    Fatal(io::Error),
}

fn try_write_nonblocking(fd: RawFd, raw: &[u8], offset: usize) -> WriteProgress {
    #[cfg(target_os = "linux")]
    {
        debug_assert_eq!(offset, 0);
        let flags = libc::MSG_NOSIGNAL | libc::MSG_DONTWAIT;
        loop {
            let n =
                unsafe { libc::send(fd, raw.as_ptr().cast::<libc::c_void>(), raw.len(), flags) };
            if n < 0 {
                let err = io::Error::last_os_error();
                if err.kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                if err.kind() == io::ErrorKind::WouldBlock {
                    return WriteProgress::WouldBlock { written: 0 };
                }
                return WriteProgress::Fatal(err);
            }
            if n as usize != raw.len() {
                return WriteProgress::Fatal(io::Error::new(
                    io::ErrorKind::WriteZero,
                    "short SEQPACKET send on hal.sock",
                ));
            }
            return WriteProgress::Complete;
        }
    }

    #[cfg(not(target_os = "linux"))]
    {
        let mut off = offset;
        while off < raw.len() {
            let n = unsafe {
                libc::send(
                    fd,
                    raw.as_ptr().add(off).cast::<libc::c_void>(),
                    raw.len() - off,
                    libc::MSG_DONTWAIT,
                )
            };
            if n < 0 {
                let err = io::Error::last_os_error();
                if err.kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                if err.kind() == io::ErrorKind::WouldBlock {
                    return WriteProgress::WouldBlock { written: off };
                }
                return WriteProgress::Fatal(err);
            }
            if n == 0 {
                return WriteProgress::Fatal(io::Error::new(
                    io::ErrorKind::WriteZero,
                    "hal.sock closed while writing",
                ));
            }
            off += n as usize;
        }
        WriteProgress::Complete
    }
}

struct PendingFrame {
    raw: Vec<u8>,
    offset: usize,
}

pub(super) enum SendOutcome {
    Sent,
    Queued,
    Overflow,
    Fatal,
}

pub(super) struct OutboundQueue {
    queue: VecDeque<PendingFrame>,
    max_frames: usize,
    #[cfg(target_os = "linux")]
    epoll_out_armed: bool,
}

impl OutboundQueue {
    pub(super) fn new(max_frames: usize) -> Self {
        Self {
            queue: VecDeque::new(),
            max_frames,
            #[cfg(target_os = "linux")]
            epoll_out_armed: false,
        }
    }

    #[inline]
    pub(super) fn len(&self) -> usize {
        self.queue.len()
    }

    #[inline]
    pub(super) fn has_pending(&self) -> bool {
        !self.queue.is_empty()
    }

    #[cfg(target_os = "linux")]
    pub(super) fn sync_epoll_interest(&mut self, epfd: RawFd, fd: RawFd) {
        let want_out = self.has_pending();
        if want_out != self.epoll_out_armed {
            epoll_mod_fd(epfd, fd, want_out);
            self.epoll_out_armed = want_out;
        }
    }

    /// Flush as many queued frames as the non-blocking socket currently accepts.
    /// Returns `Ok(true)` when the queue is completely empty, `Ok(false)` when `WouldBlock`
    /// paused draining, or `Err(e)` on a fatal peer error (`BrokenPipe`, `ConnectionReset`, etc.).
    pub(super) fn flush(&mut self, fd: RawFd) -> Result<bool, io::Error> {
        while let Some(front) = self.queue.front_mut() {
            match try_write_nonblocking(fd, &front.raw, front.offset) {
                WriteProgress::Complete => {
                    self.queue.pop_front();
                }
                WriteProgress::WouldBlock { written } => {
                    front.offset = written;
                    return Ok(false);
                }
                WriteProgress::Fatal(err) => {
                    return Err(err);
                }
            }
        }
        Ok(true)
    }

    /// Send `raw` immediately iff the queue is empty (or drains empty first), otherwise enqueue
    /// at the tail to strictly preserve FIFO order.
    pub(super) fn send_or_enqueue(&mut self, fd: RawFd, raw: Vec<u8>) -> SendOutcome {
        if !self.queue.is_empty() {
            match self.flush(fd) {
                Ok(true) => {}
                Ok(false) => {
                    if self.queue.len() >= self.max_frames {
                        return SendOutcome::Overflow;
                    }
                    self.queue.push_back(PendingFrame { raw, offset: 0 });
                    return SendOutcome::Queued;
                }
                Err(_) => return SendOutcome::Fatal,
            }
        }

        match try_write_nonblocking(fd, &raw, 0) {
            WriteProgress::Complete => SendOutcome::Sent,
            WriteProgress::WouldBlock { written } => {
                if self.max_frames == 0 {
                    return SendOutcome::Overflow;
                }
                self.queue.push_back(PendingFrame {
                    raw,
                    offset: written,
                });
                SendOutcome::Queued
            }
            WriteProgress::Fatal(_) => SendOutcome::Fatal,
        }
    }
}
