// SPDX-License-Identifier: GPL-3.0-or-later
//! Shared low-level Linux V4L2/I2C ABI, RAII `mmap`, `AF_UNIX` `SOCK_SEQPACKET`/`SCM_RIGHTS`
//! IPC, signal setup, and monotonic clock primitives shared by `mzd-cam` and `mzd-vpu`.

pub mod mmap;
pub mod unix_ipc;
pub mod v4l2;

use std::fmt;
use std::io::{self, Write};
use std::mem::zeroed;
use std::ptr;

/// Monotonic timestamp in microseconds (`CLOCK_MONOTONIC`).
#[inline]
pub fn mono_us() -> u64 {
    let mut ts = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: `ts` is a valid writable `timespec` for `CLOCK_MONOTONIC`.
    if unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &raw mut ts) } != 0 {
        return 0;
    }
    let sec = u64::try_from(ts.tv_sec).unwrap_or(0);
    let nsec = u64::try_from(ts.tv_nsec).unwrap_or(0);
    sec.saturating_mul(1_000_000).saturating_add(nsec / 1_000)
}

/// Monotonic timestamp in whole milliseconds (`CLOCK_MONOTONIC`).
#[inline]
pub fn mono_ms() -> u64 {
    mono_us() / 1_000
}

/// Monotonic timestamp in fractional milliseconds (`CLOCK_MONOTONIC`).
#[inline]
pub fn mono_ms_f64() -> f64 {
    (mono_us() as f64) / 1_000.0
}

/// Emit one `[<sec>.<ms>] <msg>` diagnostic line to stderr.
pub fn log_mono(args: fmt::Arguments<'_>) {
    let ms = mono_ms();
    let mut err = io::stderr().lock();
    let _ = writeln!(err, "[{}.{:03}] {args}", ms / 1_000, ms % 1_000);
}

/// Open a character device node with `O_CLOEXEC` (and optional `O_RDWR` / `O_NONBLOCK`).
pub fn open_dev_cloexec(path: &str, rw: bool, nonblock: bool) -> io::Result<std::os::fd::OwnedFd> {
    use std::fs::OpenOptions;
    use std::os::unix::fs::OpenOptionsExt;
    let mut flags = libc::O_CLOEXEC;
    if nonblock {
        flags |= libc::O_NONBLOCK;
    }
    Ok(OpenOptions::new()
        .read(true)
        .write(rw)
        .custom_flags(flags)
        .open(path)?
        .into())
}

/// Ignore `SIGPIPE` and install `handler` for `SIGINT` / `SIGTERM` without `SA_RESTART` so
/// blocking `poll()` / `ioctl()` calls wake immediately on shutdown signals.
pub fn install_stop_signals(handler: extern "C" fn(libc::c_int)) {
    // SAFETY: `SIG_IGN` and async-signal-safe `handler` registered via standard `sigaction`.
    unsafe {
        libc::signal(libc::SIGPIPE, libc::SIG_IGN);
        let mut sa: libc::sigaction = zeroed();
        sa.sa_sigaction = handler as *const () as libc::sighandler_t;
        libc::sigemptyset(&raw mut sa.sa_mask);
        let _ = libc::sigaction(libc::SIGINT, &raw const sa, ptr::null_mut());
        let _ = libc::sigaction(libc::SIGTERM, &raw const sa, ptr::null_mut());
    }
}
