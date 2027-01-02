// SPDX-License-Identifier: GPL-3.0-or-later
//! Zero-allocation Linux sysfs GPIO pollers (`GPIO43` Reverse, `GPIO106` ACC) and eMMC `boot1` probe.

use crate::vip::{
    linux::{open_gpio_input_file, pread_gpio_bool},
    HW_ACC_SENSE_GPIO, HW_REVERSE_GPIO,
};
use mzdd_core::power::AccGpioDebouncer;
use mzdd_core::reverse::GpioFaultFilter;
use std::fs::{self, File};
use std::os::unix::io::AsRawFd;

/// Retry reopening an unavailable Reverse `GPIO43` node every `10` `5 ms` ticks (`50 ms`) so
/// early-boot export races never stall FMVSS 111 Reverse detection.
const REVERSE_GPIO_REOPEN_TICKS: u8 = 10;
/// Retry reopening an unavailable ACC `GPIO106` node every `100` `5 ms` ticks (`500 ms`) so
/// non-Mazda / faulted hosts incur zero per-tick path allocations while still recovering loudly.
const ACC_GPIO_REOPEN_TICKS: u8 = 100;

/// Best-effort read of Mazda Gen-1 eMMC `boot1` capacity (`/sys/block/mmcblk0boot1/size` in 512 B sectors).
pub fn detect_boot1_bytes() -> u64 {
    let Ok(raw) = fs::read_to_string("/sys/block/mmcblk0boot1/size") else {
        return 0;
    };
    raw.trim()
        .parse::<u64>()
        .ok()
        .map_or(0, |sectors| sectors.saturating_mul(512))
}

struct SysfsGpioInput {
    gpio: u32,
    log_tag: &'static str,
    file: Option<File>,
    reopen_backoff_ticks: u8,
    reopen_countdown: u8,
}

impl SysfsGpioInput {
    fn open(gpio: u32, log_tag: &'static str, reopen_backoff_ticks: u8) -> Self {
        let file = open_gpio_input_file(gpio);
        if file.is_none() {
            eprintln!("{log_tag}: failed to open /sys/class/gpio/gpio{gpio}/value (will retry)");
        }
        Self {
            gpio,
            log_tag,
            reopen_backoff_ticks,
            reopen_countdown: if file.is_some() {
                0
            } else {
                reopen_backoff_ticks
            },
            file,
        }
    }

    #[cfg(test)]
    fn from_file(gpio: u32, log_tag: &'static str, reopen_backoff_ticks: u8, file: File) -> Self {
        Self {
            gpio,
            log_tag,
            file: Some(file),
            reopen_backoff_ticks,
            reopen_countdown: 0,
        }
    }

    #[inline]
    fn is_open(&self) -> bool {
        self.file.is_some()
    }

    #[inline]
    fn read_once(&self) -> Option<bool> {
        self.file
            .as_ref()
            .and_then(|f| pread_gpio_bool(f.as_raw_fd()))
    }

    #[inline]
    fn sample(&mut self) -> Result<bool, ()> {
        if self.file.is_none() {
            if self.reopen_countdown > 0 {
                self.reopen_countdown -= 1;
                return Err(());
            }
            self.file = open_gpio_input_file(self.gpio);
            if self.file.is_some() {
                eprintln!(
                    "{}: recovered /sys/class/gpio/gpio{}/value",
                    self.log_tag, self.gpio
                );
            } else {
                self.reopen_countdown = self.reopen_backoff_ticks;
                return Err(());
            }
        }
        let reading = self.read_once().ok_or(());
        if reading.is_err() {
            eprintln!(
                "{}: pread failed on gpio{}; reopening on next tick",
                self.log_tag, self.gpio
            );
            self.file = None;
            self.reopen_countdown = 0;
        }
        reading
    }
}

/// Pre-opened FD `GPIO43` (`DI_VIP_SHIFTR`) poller using 1-syscall `pread` (0 heap allocs at 200 Hz).
pub struct LinuxReverseGpio {
    input: SysfsGpioInput,
    filter: GpioFaultFilter,
}

impl LinuxReverseGpio {
    pub fn open_default() -> Self {
        Self::open(HW_REVERSE_GPIO)
    }

    pub fn open(gpio: u32) -> Self {
        let input = SysfsGpioInput::open(gpio, "mzd-rev-gpio", REVERSE_GPIO_REOPEN_TICKS);
        let initial = input.read_once().unwrap_or(false);
        Self {
            input,
            filter: GpioFaultFilter::new(initial),
        }
    }

    #[inline]
    pub fn is_open(&self) -> bool {
        self.input.is_open()
    }

    #[inline]
    pub fn poll(&mut self) -> bool {
        let reading = self.input.sample();
        self.filter.sample(reading)
    }
}

/// Pre-opened FD `GPIO106` (`DI_ACC_SENSE`, active-low) edge poller using 1-syscall `pread`
/// (`0` heap allocs/tick in steady state; 3-sample / `15 ms` glitch debounce).
pub struct LinuxAccGpio {
    input: SysfsGpioInput,
    debouncer: AccGpioDebouncer,
}

impl LinuxAccGpio {
    /// Open Mazda Gen-1 `GPIO106` (`DI_ACC_SENSE`), seeding the debouncer with the synchronous
    /// boot-time `init_acc_on` reading so any `OFF -> ON` flip during worker startup is caught
    /// cleanly as an edge on the first `15 ms` of polling.
    pub fn open_default(init_acc_on: bool) -> Self {
        Self::open(HW_ACC_SENSE_GPIO, init_acc_on)
    }

    pub fn open(gpio: u32, init_acc_on: bool) -> Self {
        Self {
            input: SysfsGpioInput::open(gpio, "mzd-acc-gpio", ACC_GPIO_REOPEN_TICKS),
            debouncer: AccGpioDebouncer::new(init_acc_on),
        }
    }

    #[cfg(test)]
    pub(super) fn from_file(gpio: u32, file: File, init_acc_on: bool) -> Self {
        Self {
            input: SysfsGpioInput::from_file(gpio, "mzd-acc-gpio", ACC_GPIO_REOPEN_TICKS, file),
            debouncer: AccGpioDebouncer::new(init_acc_on),
        }
    }

    #[inline]
    pub fn is_open(&self) -> bool {
        self.input.is_open()
    }

    #[inline]
    pub fn confirmed_acc_on(&self) -> bool {
        self.debouncer.confirmed_acc_on()
    }

    /// Poll `GPIO106` via `pread` and return `Some(acc_on)` strictly on a debounced edge.
    #[inline]
    pub fn poll_edge(&mut self) -> Option<bool> {
        let reading = self.input.sample();
        self.debouncer.sample_raw_high(reading)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pread_fault_retries_next_tick_and_only_open_failure_arms_backoff() {
        let empty_path =
            std::env::temp_dir().join(format!("mzd-gpio-pread-fault-{}.val", std::process::id()));
        fs::write(&empty_path, b"").expect("create empty temp gpio file");
        let file = File::open(&empty_path).expect("open empty temp gpio file");
        let _ = fs::remove_file(&empty_path);

        let mut input =
            SysfsGpioInput::from_file(u32::MAX, "mzd-rev-gpio", REVERSE_GPIO_REOPEN_TICKS, file);
        assert!(input.is_open());

        // Transient pread fault on an open FD drops the FD with countdown=0 (immediate next-tick reopen).
        assert_eq!(input.sample(), Err(()));
        assert!(!input.is_open());
        assert_eq!(input.reopen_countdown, 0);

        // Next tick attempts open immediately; only when open fails does backoff arm.
        assert_eq!(input.sample(), Err(()));
        assert!(!input.is_open());
        assert_eq!(input.reopen_countdown, REVERSE_GPIO_REOPEN_TICKS);
    }
}
