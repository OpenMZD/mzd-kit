// SPDX-License-Identifier: GPL-3.0-or-later
//! Strictly opt-in HIL/bench raw non-blocking serial stdin RAII guard (`--bench-stdin`).

use super::linux_ffi::{
    fcntl, read, tcgetattr, tcsetattr, Termios, EAGAIN_ERRNO, ECHO, ECHONL, EINTR_ERRNO,
    ENOTTY_ERRNO, F_GETFL, F_SETFL, ICANON, ICRNL, IGNCR, INLCR, ISIG, IXON, O_NONBLOCK, TCSAFLUSH,
    TCSANOW, VMIN, VTIME,
};
use crate::state::{BenchStdinDecoder, MenuInput};
use std::ffi::{c_int, c_void};
use std::os::unix::io::RawFd;
use std::time::Instant;

/// RAII guard switching an input fd (stdin fd 0 in `--bench-stdin` mode) into non-blocking,
/// non-canonical no-echo raw input and unconditionally restoring exact original termios and
/// `O_NONBLOCK` file status flags on `Drop`.
///
/// Strictly instantiated ONLY when `cfg.bench_stdin == true` (`mzd.bench=1`). Fails closed
/// (disabling reads) if `O_NONBLOCK` cannot be enabled so a blocking `read()` can never starve
/// the VIP SPI `0x0030` + `DO_WDI` keepalive loop.
pub(super) struct BenchStdinGuard {
    fd: RawFd,
    restore_flags: Option<c_int>,
    orig_termios: Option<Termios>,
    is_tty: bool,
    decoder: BenchStdinDecoder,
    eof: bool,
}

impl BenchStdinGuard {
    pub(super) fn enter_stdin() -> Self {
        Self::enter_fd(0)
    }

    pub(super) fn enter_fd(fd: RawFd) -> Self {
        // SAFETY: Standard fcntl F_GETFL/F_SETFL on an open file descriptor.
        let (nonblocking_ready, restore_flags) = unsafe {
            let flags = fcntl(fd, F_GETFL);
            if flags < 0 {
                eprintln!(
                    "MZD_BOOT_BENCH_STDIN_ERR: fcntl(fd={fd}, F_GETFL) failed: {}",
                    std::io::Error::last_os_error()
                );
                (false, None)
            } else if (flags & O_NONBLOCK) != 0 {
                (true, None)
            } else if fcntl(fd, F_SETFL, flags | O_NONBLOCK) == 0 {
                (true, Some(flags))
            } else {
                eprintln!(
                    "MZD_BOOT_BENCH_STDIN_ERR: fcntl(fd={fd}, F_SETFL, O_NONBLOCK) failed: {}",
                    std::io::Error::last_os_error()
                );
                (false, None)
            }
        };

        if !nonblocking_ready {
            return Self {
                fd,
                restore_flags: None,
                orig_termios: None,
                is_tty: false,
                decoder: BenchStdinDecoder::new(),
                eof: true,
            };
        }

        let mut tio = Termios::default();
        // SAFETY: Valid Termios pointer; non-TTY fds (pipes/devnull) cleanly return -1 ENOTTY.
        let tcget_rc = unsafe { tcgetattr(fd, &mut tio) };
        let is_tty = tcget_rc == 0;
        let orig_termios = if is_tty {
            let orig = tio;
            // Disable kernel CR/NL translation + software flow control (`IXON`, so stray 0x13
            // XOFF warm-kexec UART noise can never pause console TX!) and disable canonical /
            // echo / signal processing (`ISIG`). Use `TCSAFLUSH` to discard any stale pre-entry
            // UART RX noise bytes before entering the interactive menu.
            // Keep `VMIN = 1, VTIME = 0` so Linux `n_tty_read()` with `O_NONBLOCK` returns
            // `-1 EAGAIN` (never `0`) when the TTY buffer is empty.
            tio.c_iflag &= !(INLCR | IGNCR | ICRNL | IXON);
            tio.c_lflag &= !(ICANON | ECHO | ECHONL | ISIG);
            tio.c_cc[VMIN] = 1;
            tio.c_cc[VTIME] = 0;
            // SAFETY: Valid fd and modified copy of retrieved Termios (c_oflag preserved).
            if unsafe { tcsetattr(fd, TCSAFLUSH, &tio) } == 0 {
                Some(orig)
            } else {
                eprintln!(
                    "MZD_BOOT_BENCH_STDIN_ERR: tcsetattr(fd={fd}, TCSAFLUSH) failed: {}",
                    std::io::Error::last_os_error()
                );
                None
            }
        } else {
            let err = std::io::Error::last_os_error();
            if err.raw_os_error() != Some(ENOTTY_ERRNO) {
                eprintln!("MZD_BOOT_BENCH_STDIN_WARN: tcgetattr(fd={fd}) failed: {err}");
            }
            None
        };

        Self {
            fd,
            restore_flags,
            orig_termios,
            is_tty,
            decoder: BenchStdinDecoder::new(),
            eof: false,
        }
    }

    /// True iff non-blocking input succeeded AND (for TTYs) raw `TCSAFLUSH` termios succeeded.
    pub(super) fn is_ready(&self) -> bool {
        !self.eof && (!self.is_tty || self.orig_termios.is_some())
    }

    pub(super) fn log_not_ready(&self) {
        eprintln!(
            "MZD_BOOT_BENCH_STDIN_ERR: stdin not ready (eof={} is_tty={} termios_ok={})",
            self.eof,
            self.is_tty,
            self.orig_termios.is_some()
        );
    }

    pub(super) fn poll(&mut self, out: &mut Vec<MenuInput>, now: Instant) {
        if !self.eof {
            let mut buf = [0u8; 32];
            // Bounded drain (<= 256 B per 16 ms tick) so flooded UART cannot starve VIP SPI.
            for _ in 0..8 {
                // SAFETY: Valid stack buffer and verified non-blocking fd.
                let n = unsafe { read(self.fd, buf.as_mut_ptr() as *mut c_void, buf.len()) };
                if n > 0 {
                    for &b in &buf[..n as usize] {
                        self.decoder.push_byte(b, now, out);
                    }
                    if (n as usize) < buf.len() {
                        break;
                    }
                } else if n == 0 {
                    // Only latch permanent EOF on non-TTY streams (pipes / `/dev/null`).
                    // Never latch permanent EOF on a live serial TTY.
                    if !self.is_tty {
                        self.eof = true;
                    }
                    break;
                } else {
                    match std::io::Error::last_os_error().raw_os_error() {
                        Some(EINTR_ERRNO) => continue,
                        Some(EAGAIN_ERRNO) => break,
                        _ => break,
                    }
                }
            }
        }
        self.decoder.flush_timeout(now, out);
    }

    #[cfg(test)]
    pub(super) fn is_eof(&self) -> bool {
        self.eof
    }
}

impl Drop for BenchStdinGuard {
    fn drop(&mut self) {
        if let Some(ref orig_tio) = self.orig_termios {
            // SAFETY: Valid fd and exact original Termios saved on enter.
            unsafe {
                let _ = tcsetattr(self.fd, TCSANOW, orig_tio);
            }
        }
        if let Some(orig_flags) = self.restore_flags {
            // SAFETY: Valid fd and exact original file status flags saved on enter.
            unsafe {
                let _ = fcntl(self.fd, F_SETFL, orig_flags);
            }
        }
    }
}
