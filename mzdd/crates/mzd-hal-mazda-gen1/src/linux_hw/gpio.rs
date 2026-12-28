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

/// Pre-opened FD `GPIO43` (`DI_VIP_SHIFTR`) poller using 1-syscall `pread` (0 heap allocs at 200 Hz).
pub struct LinuxReverseGpio {
    gpio: u32,
    file: Option<File>,
    filter: GpioFaultFilter,
}

impl LinuxReverseGpio {
    pub fn open_default() -> Self {
        Self::open(HW_REVERSE_GPIO)
    }

    pub fn open(gpio: u32) -> Self {
        let file = open_gpio_input_file(gpio);
        if file.is_none() {
            eprintln!("mzd-rev-gpio: failed to open /sys/class/gpio/gpio{gpio}/value (will retry)");
        }
        let initial = file
            .as_ref()
            .and_then(|f| pread_gpio_bool(f.as_raw_fd()))
            .unwrap_or(false);
        Self {
            gpio,
            file,
            filter: GpioFaultFilter::new(initial),
        }
    }

    #[inline]
    pub fn is_open(&self) -> bool {
        self.file.is_some()
    }

    #[inline]
    pub fn poll(&mut self) -> bool {
        if self.file.is_none() {
            self.file = open_gpio_input_file(self.gpio);
            if self.file.is_some() {
                eprintln!(
                    "mzd-rev-gpio: recovered /sys/class/gpio/gpio{}/value",
                    self.gpio
                );
            }
        }
        let reading = self
            .file
            .as_ref()
            .and_then(|f| pread_gpio_bool(f.as_raw_fd()))
            .ok_or(());
        if reading.is_err() && self.file.is_some() {
            eprintln!("mzd-rev-gpio: pread failed on gpio{}; reopening", self.gpio);
            self.file = None;
        }
        self.filter.sample(reading)
    }
}

/// Retry reopening an unavailable `GPIO106` sysfs node every `100` `5 ms` ticks (`500 ms`) so
/// non-Mazda / faulted hosts incur zero per-tick path allocations while still recovering loudly.
const ACC_GPIO_REOPEN_TICKS: u8 = 100;

/// Pre-opened FD `GPIO106` (`DI_ACC_SENSE`, active-low) edge poller using 1-syscall `pread`
/// (`0` heap allocs/tick in steady state; 3-sample / `15 ms` glitch debounce).
pub struct LinuxAccGpio {
    gpio: u32,
    file: Option<File>,
    reopen_countdown: u8,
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
        let file = open_gpio_input_file(gpio);
        if file.is_none() {
            eprintln!("mzd-rev-gpio: failed to open /sys/class/gpio/gpio{gpio}/value (will retry)");
        }
        Self {
            gpio,
            reopen_countdown: if file.is_some() {
                0
            } else {
                ACC_GPIO_REOPEN_TICKS
            },
            file,
            debouncer: AccGpioDebouncer::new(init_acc_on),
        }
    }

    #[cfg(test)]
    pub(super) fn from_file(gpio: u32, file: File, init_acc_on: bool) -> Self {
        Self {
            gpio,
            file: Some(file),
            reopen_countdown: 0,
            debouncer: AccGpioDebouncer::new(init_acc_on),
        }
    }

    #[inline]
    pub fn is_open(&self) -> bool {
        self.file.is_some()
    }

    #[inline]
    pub fn confirmed_acc_on(&self) -> bool {
        self.debouncer.confirmed_acc_on()
    }

    /// Poll `GPIO106` via `pread` and return `Some(acc_on)` strictly on a debounced edge.
    #[inline]
    pub fn poll_edge(&mut self) -> Option<bool> {
        if self.file.is_none() {
            if self.reopen_countdown > 0 {
                self.reopen_countdown -= 1;
                return self.debouncer.sample_raw_high(Err(()));
            }
            self.file = open_gpio_input_file(self.gpio);
            if self.file.is_some() {
                eprintln!(
                    "mzd-rev-gpio: recovered /sys/class/gpio/gpio{}/value",
                    self.gpio
                );
            } else {
                self.reopen_countdown = ACC_GPIO_REOPEN_TICKS;
            }
        }
        let reading = self
            .file
            .as_ref()
            .and_then(|f| pread_gpio_bool(f.as_raw_fd()))
            .ok_or(());
        if reading.is_err() && self.file.is_some() {
            eprintln!("mzd-rev-gpio: pread failed on gpio{}; reopening", self.gpio);
            self.file = None;
            self.reopen_countdown = ACC_GPIO_REOPEN_TICKS;
        }
        self.debouncer.sample_raw_high(reading)
    }
}
