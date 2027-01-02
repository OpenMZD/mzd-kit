// SPDX-License-Identifier: GPL-3.0-or-later
//! Linux PID-1 display (MAX9259 LVDS blank/wake), cpufreq, USB VBUS power, bench stdin, and
//! Complete / Error confirmation wait loops prior to reboot.

use super::{
    B230400, CBAUD, CLOCAL, CREAD, CRTSCTS, CS8, CSIZE, CSTOPB, F_GETFL, F_SETFL, KernelTermios,
    O_NOCTTY, O_NONBLOCK, PARENB, PARODD, TCGETS, TCSETS, VipKeepaliveGuard, fcntl, ioctl, read,
    sync_and_reboot, wait_char_dev,
};
use crate::fb_progress::Fb0ProgressPresenter;
use crate::pid1_helper::{
    LVDS_BRIGHTNESS_WAKE_SAFE, LVDS_PWRDWN_RESET_PULSE_MS, LVDS_WAKE_PASSES, USB_HOST1_PWR_ALIASES,
    USB_HOST1_PWR_GPIO, USB_OTG_PWR_ALIASES, USB_OTG_PWR_GPIO, VipKeepaliveStats,
    configure_cpufreq_at, encode_lvds_brightness_cmd, run_lvds_wake_passes, set_lvds_pwrdwn_gpio,
    set_sysfs_gpio_output,
};
use mzd_boot_menu::hw_linux::authorize_usb_devices_best_effort;
use std::ffi::c_void;
use std::fs::{File, OpenOptions};
use std::io::Write;
use std::os::fd::AsRawFd;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

/// Tracks whether `blank_lvds_display_best_effort()` already drove `DO_LVDS_PWRDWN` (`gpio148`)
/// LOW so `wake_lvds_display_best_effort()` only inserts an extra 30 ms reset pulse when needed.
static LVDS_PWRDWN_HELD_LOW: AtomicBool = AtomicBool::new(false);

/// Mark `LVDS_PWRDWN_HELD_LOW` true after `--usb-reexec` inherits an already-blanked display.
pub(in crate::pid1_helper) fn mark_lvds_already_blanked_low() {
    LVDS_PWRDWN_HELD_LOW.store(true, Ordering::Relaxed);
}

/// Best-effort switch i.MX6Q cpufreq to full clock (`performance` governor or `userspace`
/// `scaling_setspeed = scaling_max_freq` on Stock `3.0.35`) early in PID 1 so Stage 2 UI
/// rendering, SHA-256 verification, and RelFS backup/restore run at full clock.
pub(in crate::pid1_helper) fn set_cpu_performance_governor_best_effort() {
    let status = configure_cpufreq_at(Path::new("/sys/devices/system/cpu/cpu0/cpufreq"));
    println!("GL_FLASH_HELPER_CPUFREQ: {status}");
}

pub(in crate::pid1_helper) fn enable_usb_hub_power_best_effort() {
    let fmt_res = |res: Result<PathBuf, String>, fallback: &str| match res {
        Ok(dir) => {
            let name = dir.file_name().and_then(|n| n.to_str()).unwrap_or(fallback);
            format!("ok({name})")
        }
        Err(e) => format!("warn({e})"),
    };
    let h1 = fmt_res(
        set_sysfs_gpio_output(USB_HOST1_PWR_GPIO, &USB_HOST1_PWR_ALIASES, true),
        "gpio95",
    );
    let otg = fmt_res(
        set_sysfs_gpio_output(USB_OTG_PWR_GPIO, &USB_OTG_PWR_ALIASES, true),
        "gpio111",
    );
    authorize_usb_devices_best_effort();
    println!("GL_FLASH_HELPER_USB_PWR: host1={h1} otg={otg}");
}

fn configure_lvds_uart_tx_only(tty: &File) {
    let fd = tty.as_raw_fd();
    // SAFETY: Zeroed 36-byte Linux kernel `struct termios` matches ARM32/AArch64/x86_64 UAPI.
    let mut tio: KernelTermios = unsafe { std::mem::zeroed() };
    // SAFETY: Valid TTY fd and 36-byte KernelTermios pointer for TCGETS/TCSETS.
    if unsafe { ioctl(fd, TCGETS, &mut tio) } == 0 {
        tio.c_iflag = 0;
        tio.c_oflag = 0;
        tio.c_lflag = 0;
        tio.c_cflag = (tio.c_cflag & !(CSIZE | PARODD | CSTOPB | CRTSCTS | CBAUD | CREAD))
            | CS8
            | PARENB
            | CLOCAL
            | B230400;
        // SAFETY: Valid TTY fd and initialized KernelTermios pointer.
        let _ = unsafe { ioctl(fd, TCSETS, &tio) };
    }
}

/// Send an 11-byte write-only LVDS brightness adjustment frame (`0x00E0` / `0x0118` day/night +
/// dash dimmer) on `/dev/ttymxc0` (`230400 8E1`, `CREAD=0`, zero touch RX!).
pub(super) fn send_lvds_brightness_best_effort(level: u16) -> bool {
    let mut tty = match OpenOptions::new()
        .write(true)
        .custom_flags(O_NOCTTY | crate::os_o_nofollow() | crate::os_o_cloexec())
        .open("/dev/ttymxc0")
    {
        Ok(f) => f,
        Err(e) => {
            mzd_boot_menu::diag_log::log_stderr(&format!(
                "GL_FLASH_HELPER_LVDS_BRIGHT: warn=open_ttymxc0({e})"
            ));
            return false;
        }
    };
    configure_lvds_uart_tx_only(&tty);
    let cmd = encode_lvds_brightness_cmd(level);
    if let Err(e) = tty.write_all(&cmd) {
        mzd_boot_menu::diag_log::log_stderr(&format!(
            "GL_FLASH_HELPER_LVDS_BRIGHT: warn=write({e})"
        ));
        return false;
    }
    true
}

/// Best-effort MAX9259 LVDS wake (`gpio148` / `LVDS Powerdown` clean LOW->HIGH hardware reset
/// edge + `100 ms` GMSL lock settle + two-pass verified 37-byte write-only HDCP-off &
/// brightness sequence separated by `150 ms` on `/dev/ttymxc0` `230400 8E1`, `CREAD=0`, zero
/// touch RX!). Mirrors `mzd-boot`'s silicon-proven warm-kexec settle + retry so direct
/// `mzd_boot.stock_pid1=1` / Stage 2 from running Stock `74.00.324A` (`HdcpModeStatus = 1`)
/// hardware-resets MAX9259 out of Stock's HDCP cipher latch and never exhibits HDCP snow.
pub(crate) fn wake_lvds_display_best_effort(brightness: u16) {
    let was_held_low = LVDS_PWRDWN_HELD_LOW.swap(false, Ordering::Relaxed);
    if !was_held_low {
        if let Err(e) = set_lvds_pwrdwn_gpio(false) {
            println!("GL_FLASH_HELPER_LVDS_WAKE: pwrdwn_low_warn={e}");
        }
        std::thread::sleep(Duration::from_millis(LVDS_PWRDWN_RESET_PULSE_MS));
    }
    match set_lvds_pwrdwn_gpio(true) {
        Ok(dir) => {
            let name = dir
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("gpio148");
            println!("GL_FLASH_HELPER_LVDS_PWRDWN: high({name})");
        }
        Err(e) => {
            println!("GL_FLASH_HELPER_LVDS_WAKE: pwrdwn_high_warn={e}");
        }
    }
    let _ = wait_char_dev(
        Path::new("/dev/ttymxc0"),
        "/sys/class/tty/ttymxc0/dev",
        5,
        Duration::from_millis(20),
    );

    let mut tty = match OpenOptions::new()
        .write(true)
        .custom_flags(O_NOCTTY | crate::os_o_nofollow() | crate::os_o_cloexec())
        .open("/dev/ttymxc0")
    {
        Ok(f) => f,
        Err(e) => {
            println!("GL_FLASH_HELPER_LVDS_WAKE: warn=open_ttymxc0({e})");
            return;
        }
    };
    configure_lvds_uart_tx_only(&tty);
    let ok = run_lvds_wake_passes(
        brightness,
        |frame| tty.write_all(frame).is_ok(),
        |ms| std::thread::sleep(Duration::from_millis(ms)),
    );
    if ok {
        mzd_boot_menu::diag_log::log_stdout(&format!(
            "GL_FLASH_HELPER_LVDS_WAKE: ok (passes={LVDS_WAKE_PASSES} pwm={brightness})"
        ));
    } else {
        mzd_boot_menu::diag_log::log_stdout("GL_FLASH_HELPER_LVDS_WAKE: warn=write");
    }
}

/// Fade LVDS backlight cleanly to PWM=0 and drive `DO_LVDS_PWRDWN` (`gpio148` = MAX9259
/// `PWDNB`) LOW (at PID-1 entry before `/dev/fb0` open, and before rebooting) so MAX9259
/// hardware-resets cleanly out of warm-Stock `HdcpModeStatus = 1` cipher state while dark!
/// Materializes `/dev/ttymxc0` via `wait_char_dev` first so this works at PID-1 start on
/// Stock `3.0.35` (`CONFIG_DEVTMPFS=n`).
pub(crate) fn blank_lvds_display_best_effort() {
    let _ = wait_char_dev(
        Path::new("/dev/ttymxc0"),
        "/sys/class/tty/ttymxc0/dev",
        5,
        Duration::from_millis(20),
    );
    let tty_status = match OpenOptions::new()
        .write(true)
        .custom_flags(O_NOCTTY | crate::os_o_nofollow() | crate::os_o_cloexec())
        .open("/dev/ttymxc0")
    {
        Ok(mut tty) => {
            configure_lvds_uart_tx_only(&tty);
            let blank = encode_lvds_brightness_cmd(0);
            let mut write_res = tty.write_all(&blank);
            std::thread::sleep(Duration::from_millis(8));
            if let Err(e) = tty.write_all(&mzd_boot_menu::hw_linux::LVDS_SLEEP_MODE_CMD) {
                write_res = Err(e);
            }
            std::thread::sleep(Duration::from_millis(8));
            match write_res {
                Ok(()) => "ok".to_string(),
                Err(e) => format!("warn=write({e})"),
            }
        }
        Err(e) => format!("warn=open_ttymxc0({e})"),
    };
    // Drive `LVDS Powerdown` (`gpio148` = MAX9259 PWDNB) LOW while backlight is dark so
    // MAX9259 exits warm-Stock's latched HDCP encryption state before `/dev/fb0` modeset &
    // wake!
    let pwrdwn_status = match set_lvds_pwrdwn_gpio(false) {
        Ok(dir) => {
            LVDS_PWRDWN_HELD_LOW.store(true, Ordering::Relaxed);
            let name = dir
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("gpio148");
            format!("low({name})")
        }
        Err(e) => format!("warn({e})"),
    };
    mzd_boot_menu::diag_log::log_stdout(&format!(
        "GL_FLASH_HELPER_LVDS_BLANK: {tty_status} pwrdwn={pwrdwn_status}"
    ));
}

pub(super) fn is_bench_cmdline() -> bool {
    std::fs::read_to_string("/proc/cmdline")
        .ok()
        .is_some_and(|raw| raw.split_whitespace().any(|t| t == "mzd.bench=1"))
}

fn enable_bench_stdin_nonblock() -> bool {
    if !is_bench_cmdline() {
        return false;
    }
    // SAFETY: Standard POSIX fcntl(F_GETFL/F_SETFL) on stdin fd 0.
    unsafe {
        let flags = fcntl(0, F_GETFL);
        flags >= 0 && ((flags & O_NONBLOCK) != 0 || fcntl(0, F_SETFL, flags | O_NONBLOCK) == 0)
    }
}

fn poll_bench_stdin_enter() -> bool {
    let mut buf = [0u8; 32];
    loop {
        // SAFETY: Valid buffer pointer and length on non-blocking stdin fd 0.
        let n = unsafe { read(0, buf.as_mut_ptr().cast::<c_void>(), buf.len()) };
        if n <= 0 {
            return false;
        }
        if buf[..n as usize]
            .iter()
            .any(|&b| b == b'\r' || b == b'\n' || b == b'p' || b == b'P')
        {
            return true;
        }
    }
}

pub(crate) fn stop_vip_and_log(vip_guard: Option<VipKeepaliveGuard>) -> VipKeepaliveStats {
    if let Some(guard) = vip_guard {
        let stats = guard.stop_and_join();
        mzd_boot_menu::diag_log::log_stdout(&format!(
            "GL_FLASH_HELPER_VIP: transfers={} acks={} valid={} nacks={} hb={} wdi={} cs_change={} pwm={:?}",
            stats.transfers,
            stats.rx_acks,
            stats.rx_valid,
            stats.rx_nacks,
            stats.hb_queued,
            stats.wdi_kicks,
            stats.cs_change,
            stats.illumination.desired_lvds_brightness
        ));
        stats
    } else {
        VipKeepaliveStats::default()
    }
}

pub(in crate::pid1_helper) fn wait_error_and_reboot(
    fb_prog: &mut Fb0ProgressPresenter,
    vip_guard: Option<VipKeepaliveGuard>,
    copy: &crate::fb_progress::FbErrorCopy,
    wake_lvds_after_blit: bool,
) -> ! {
    // Flush buffered diagnostics immediately upon entering an early PID-1 error screen so logs
    // survive even if the user turns off the car without pressing OK to reboot.
    mzd_boot_menu::diag_log::flush_final_before_reboot_best_effort(None);
    // Always blit the error frame BEFORE waking MAX9259 LVDS (with 120 ms IPU1/LDB clock
    // settle) so Stage 2 early errors never flash unblitted framebuffer garbage or HDCP snow!
    fb_prog.present_error(copy);
    if wake_lvds_after_blit {
        if fb_prog.is_active() {
            std::thread::sleep(Duration::from_millis(120));
        }
        let wake_pwm = vip_guard.as_ref().map_or(
            LVDS_BRIGHTNESS_WAKE_SAFE,
            VipKeepaliveGuard::wake_brightness,
        );
        wake_lvds_display_best_effort(wake_pwm);
        if let Some(ref guard) = vip_guard {
            guard.enable_live_lvds_brightness(wake_pwm);
        }
    }
    mzd_boot_menu::diag_log::log_stdout(&format!(
        "GL_FLASH_HELPER_WAIT_CONFIRM: kind=error title=\"{}\"",
        copy.title
    ));

    let bench_stdin = enable_bench_stdin_nonblock();
    if let Some(ref guard) = vip_guard {
        let baseline = guard.ok_press_count();
        loop {
            if guard.ok_press_count() > baseline || (bench_stdin && poll_bench_stdin_enter()) {
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    } else {
        // Failure happened before spidev/VIP started: show error screen for 8 s (safe inside
        // 20 s cold-boot VIP WDT) so the driver can read it before restarting.
        let started = Instant::now();
        while Instant::now().saturating_duration_since(started) < Duration::from_secs(8) {
            if bench_stdin && poll_bench_stdin_enter() {
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    let _ = stop_vip_and_log(vip_guard);
    fb_prog.blank_black();
    blank_lvds_display_best_effort();
    mzd_boot_menu::diag_log::flush_final_before_reboot_best_effort(None);
    sync_and_reboot();
}
