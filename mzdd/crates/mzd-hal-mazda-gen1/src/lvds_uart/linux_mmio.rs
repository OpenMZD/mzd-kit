// SPDX-License-Identifier: GPL-3.0-or-later
//! Linux i.MX6Q LVDS UART1 MMIO register controller (`IOMUXC`, `GPIO5`, `UART1`) and event-driven
//! `poll(2)` touch reply reader.

use super::{decode_touch_frame, TouchFrameBatch};
#[cfg(target_arch = "arm")]
use std::fs::OpenOptions;
#[cfg(target_arch = "arm")]
use std::os::unix::io::AsRawFd;
use std::os::unix::io::RawFd;
use std::thread;
use std::time::{Duration, Instant};

/// IOMUXC `SW_MUX_CTL_PAD_CSI0_DATA11` (`0x020e0284`):
/// Reverse-channel RX pinmux switch (`3` = `UART1_RX_DATA`, `5` = `GPIO5_IO29`).
#[cfg(target_arch = "arm")]
const IOMUXC_BASE: libc::off_t = 0x020e_0000;
const UART1_RX_MUX_OFF: usize = 0x284 / 4;
#[cfg(target_arch = "arm")]
const UART1_RX_PAD_OFF: usize = 0x654 / 4;

/// GPIO5 (`0x020ac000`): `CSI0_DATA11` is `GPIO5_IO29` (bit 29 of `GPIO5_PSR` @ `+0x08`).
/// Reading `GPIO5_PSR` while parked at `ALT5` lets us observe the Mazda display's periodic
/// `49.94 Hz` (`20.025 ms`) double `262 us` reverse-channel pulse and phase-lock our touch
/// polls strictly into the `18.3 ms` quiet window between pulses.
#[cfg(target_arch = "arm")]
const GPIO5_BASE: libc::off_t = 0x020a_c000;
const GPIO5_PSR_OFF: usize = 0x08 / 4;
const GPIO5_RX_BIT: u32 = 1 << 29;

/// UART1 (`0x02020000`): `USR2` (`+0x98`) bit 3 = `TXDC` (Transmitter Complete).
/// Waiting for hardware `TXDC == 1` guarantees we open `MUX=3` + `UCR2_RXEN=1` right in
/// the middle of the ~220 us silent turnaround gap before byte 0 (`0x79`).
#[cfg(target_arch = "arm")]
const UART1_BASE: libc::off_t = 0x0202_0000;
const UART1_USR2_OFF: usize = 0x98 / 4;
const USR2_TXDC: u32 = 1 << 3;

/// Aggregate LVDS UART1 link & reply telemetry counters reported every 30 s outside the RX window.
#[derive(Debug, Default, PartialEq, Eq)]
pub(super) struct PollStats {
    pub(super) since_ms: Option<u32>,
    pub(super) sync_hits: u32,
    pub(super) sync_misses: u32,
    pub(super) valid: u32,
    pub(super) timeouts: u32,
    pub(super) invalid: u32,
    pub(super) bus_busy: u32,
    pub(super) tx_errors: u32,
}

/// Read an LVDS touch reply frame from a non-blocking Unix FD using event-driven `libc::poll()`
/// bounded strictly by `max_wait` (zero `250 us` busy-sleep loops!).
///
/// Distinguishes open TTYs (`isatty(fd) == 1`) from pipes/sockets:
/// - On pipes/closed peers (`!is_tty` or `POLLHUP`), `read() == 0` exits immediately with 0 spin.
/// - On an open TTY (`is_tty && (revents & POLLHUP) == 0`), a transient `read() == 0` (such as
///   a caller-configured `VMIN=0`) never aborts the poll window prematurely; it sleeps briefly
///   (bounded by remaining `max_wait`) instead of spinning at 100% CPU.
///
/// Returns `(decoded_batch, poll_calls)` so unit tests can verify bounded syscall rate.
#[cfg(test)]
pub(super) fn read_touch_frame_polled(
    fd: RawFd,
    ts_ms: u32,
    seq_counter: &mut u32,
    max_wait: Duration,
) -> (Option<TouchFrameBatch>, u32) {
    read_touch_reply(fd, ts_ms, seq_counter, max_wait, &mut PollStats::default())
}

pub(super) fn read_touch_reply(
    fd: RawFd,
    ts_ms: u32,
    seq_counter: &mut u32,
    max_wait: Duration,
    stats: &mut PollStats,
) -> (Option<TouchFrameBatch>, u32) {
    let mut rx = [0u8; 64];
    let mut got = 0usize;
    let mut poll_calls = 0u32;
    let is_tty = unsafe { libc::isatty(fd) == 1 };
    let deadline = Instant::now() + max_wait;

    while got < rx.len() {
        let rem = deadline.saturating_duration_since(Instant::now());
        if rem.is_zero() {
            stats.timeouts = stats.timeouts.saturating_add(1);
            break;
        }
        // Round up to whole milliseconds (min 1 ms, bounded by max_wait ceiling) for libc::poll().
        let timeout_ms = rem.as_micros().div_ceil(1000).clamp(1, i32::MAX as u128) as libc::c_int;
        let mut pfd = libc::pollfd {
            fd,
            events: libc::POLLIN,
            revents: 0,
        };
        poll_calls = poll_calls.saturating_add(1);
        let rc = unsafe { libc::poll(&mut pfd, 1, timeout_ms) };
        if rc < 0 {
            let err = std::io::Error::last_os_error();
            if err.kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            break;
        }
        if rc == 0 {
            stats.timeouts = stats.timeouts.saturating_add(1);
            break;
        }
        if (pfd.revents & (libc::POLLERR | libc::POLLNVAL)) != 0 {
            break;
        }
        if (pfd.revents & libc::POLLIN) == 0 {
            // Peer hangup with no readable data -> exit cleanly without spinning.
            break;
        }

        let n = unsafe {
            libc::read(
                fd,
                rx[got..].as_mut_ptr() as *mut libc::c_void,
                rx.len() - got,
            )
        };
        if n > 0 {
            got += n as usize;
            if let Some(batch) = decode_touch_frame(&rx[..got], ts_ms, seq_counter) {
                stats.valid = stats.valid.saturating_add(1);
                return (Some(batch), poll_calls);
            }
        } else if n == 0 {
            if !is_tty || (pfd.revents & libc::POLLHUP) != 0 {
                // Guard against spurious POLLIN + EOF spinning at 100% CPU on pipes or closed PTYs.
                break;
            }
            // Open TTY returned 0 (e.g. caller passed a VMIN=0 TTY): wait briefly without
            // aborting the reply window or spinning 100% CPU.
            let nap = deadline
                .saturating_duration_since(Instant::now())
                .min(Duration::from_micros(200));
            if nap.is_zero() {
                stats.timeouts = stats.timeouts.saturating_add(1);
                break;
            }
            thread::sleep(nap);
        } else {
            let err = std::io::Error::last_os_error();
            if matches!(
                err.kind(),
                std::io::ErrorKind::WouldBlock | std::io::ErrorKind::Interrupted
            ) {
                continue;
            }
            break;
        }
    }

    // Every successful read above already attempted a decode. A partial or corrupt
    // reply can also time out while waiting for a valid frame.
    if got > 0 {
        stats.invalid = stats.invalid.saturating_add(1);
    }
    (None, poll_calls)
}

/// RAII owning controller for optional i.MX6Q `/dev/mem` mappings (`IOMUXC`, `GPIO5`, `UART1`)
/// so early `open()` errors never leak `mmap` pages and raw register offsets stay encapsulated.
pub(super) struct LvdsMmio {
    iomux_page: *mut u32,
    gpio5_page: *const u32,
    uart1_page: *const u32,
}

// SAFETY: `LvdsMmio` owns its optional i.MX6 `/dev/mem` mappings and stays on one thread at a time.
unsafe impl Send for LvdsMmio {}

impl LvdsMmio {
    pub(super) fn empty() -> Self {
        Self {
            iomux_page: std::ptr::null_mut(),
            gpio5_page: std::ptr::null(),
            uart1_page: std::ptr::null(),
        }
    }

    #[cfg(target_arch = "arm")]
    pub(super) fn open_arm() -> Self {
        let Ok(f) = OpenOptions::new().read(true).write(true).open("/dev/mem") else {
            return Self::empty();
        };
        let map_rw = |base: libc::off_t| -> *mut u32 {
            let ptr = unsafe {
                libc::mmap(
                    std::ptr::null_mut(),
                    4096,
                    libc::PROT_READ | libc::PROT_WRITE,
                    libc::MAP_SHARED,
                    f.as_raw_fd(),
                    base,
                )
            };
            if ptr == libc::MAP_FAILED {
                std::ptr::null_mut()
            } else {
                ptr as *mut u32
            }
        };
        let map_ro = |base: libc::off_t| -> *const u32 {
            let ptr = unsafe {
                libc::mmap(
                    std::ptr::null_mut(),
                    4096,
                    libc::PROT_READ,
                    libc::MAP_SHARED,
                    f.as_raw_fd(),
                    base,
                )
            };
            if ptr == libc::MAP_FAILED {
                std::ptr::null()
            } else {
                ptr as *const u32
            }
        };
        Self {
            iomux_page: map_rw(IOMUXC_BASE),
            gpio5_page: map_ro(GPIO5_BASE),
            uart1_page: map_ro(UART1_BASE),
        }
    }

    #[cfg(not(target_arch = "arm"))]
    pub(super) fn open_arm() -> Self {
        Self::empty()
    }

    pub(super) fn init_idle_rx_pad(&self) {
        #[cfg(target_arch = "arm")]
        if !self.iomux_page.is_null() {
            unsafe {
                // Configure 100k pull-up on CSI0_DAT11 and park it at ALT5 (GPIO5_IO29) while idle.
                std::ptr::write_volatile(self.iomux_page.add(UART1_RX_PAD_OFF), 0x0001_b040);
                std::ptr::write_volatile(self.iomux_page.add(UART1_RX_MUX_OFF), 5);
            }
        }
    }

    #[inline]
    pub(super) fn has_gpio5(&self) -> bool {
        !self.gpio5_page.is_null()
    }

    #[inline]
    pub(super) fn has_uart1(&self) -> bool {
        !self.uart1_page.is_null()
    }

    #[inline]
    pub(super) fn set_rx_mux(&self, alt: u32) {
        if !self.iomux_page.is_null() {
            unsafe {
                std::ptr::write_volatile(self.iomux_page.add(UART1_RX_MUX_OFF), alt);
            }
        }
    }

    #[inline]
    pub(super) fn read_rx_pin(&self) -> bool {
        if self.gpio5_page.is_null() {
            true
        } else {
            unsafe {
                (std::ptr::read_volatile(self.gpio5_page.add(GPIO5_PSR_OFF)) & GPIO5_RX_BIT) != 0
            }
        }
    }

    #[inline]
    pub(super) fn tx_complete(&self) -> bool {
        if self.uart1_page.is_null() {
            false
        } else {
            unsafe {
                (std::ptr::read_volatile(self.uart1_page.add(UART1_USR2_OFF)) & USR2_TXDC) != 0
            }
        }
    }
}

impl Drop for LvdsMmio {
    fn drop(&mut self) {
        unsafe {
            if !self.iomux_page.is_null() {
                libc::munmap(self.iomux_page as *mut libc::c_void, 4096);
            }
            if !self.gpio5_page.is_null() {
                libc::munmap(self.gpio5_page as *mut libc::c_void, 4096);
            }
            if !self.uart1_page.is_null() {
                libc::munmap(self.uart1_page as *mut libc::c_void, 4096);
            }
        }
    }
}
