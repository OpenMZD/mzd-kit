// SPDX-License-Identifier: GPL-3.0-or-later
//! Sysfs GPIO alias resolution, external `DO_WDI` kicker, and write-only Mazda Gen-1 LVDS
//! UART1 (`230400 8E1`, `CREAD=0`) backlight/wake commands.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

pub const REVERSE_GPIO: u32 = 43;
/// External hardware watchdog kick GPIO (`GPIO3_IO20`, `DO_WDI`: `1 -> 300 us -> 0`).
pub const HW_WDI_GPIO: u32 = 84;
/// Ordered `/sys/class/gpio/<name>` aliases for `HW_WDI_GPIO` (`gpio84`).
pub const HW_WDI_ALIASES: [&str; 2] = ["Watchdog Interrupt", "gpio84"];
/// External hardware watchdog disable GPIO (`GPIO3_IO23`, `DO_WDI_DISABLE`: `1 = disabled`).
pub const HW_WDI_DISABLE_GPIO: u32 = 87;
/// Ordered `/sys/class/gpio/<name>` aliases for `HW_WDI_DISABLE_GPIO` (`gpio87`).
pub const HW_WDI_DISABLE_ALIASES: [&str; 2] = ["Watchdog Disable", "gpio87"];
/// Stock `3.0.35` USB Host1 hub VBUS enable GPIO (`GPIO3_IO31`, active-HIGH).
pub const USB_HOST1_PWR_GPIO: u32 = 95;
/// Ordered `/sys/class/gpio/<name>` aliases for `USB_HOST1_PWR_GPIO` (`gpio95`).
pub const USB_HOST1_PWR_ALIASES: [&str; 2] = ["DO_HOST1_PWR", "gpio95"];
/// Stock `3.0.35` USB OTG hub VBUS enable GPIO (`GPIO4_IO15`, active-HIGH).
pub const USB_OTG_PWR_GPIO: u32 = 111;
/// Ordered `/sys/class/gpio/<name>` aliases for `USB_OTG_PWR_GPIO` (`gpio111`).
pub const USB_OTG_PWR_ALIASES: [&str; 2] = ["DO_OTG_PWR", "gpio111"];

/// Verbatim Stock Mazda `74.00.324A` 11-step (`-5..=+5`) Day LVDS PWM curve (`0..=10_000`).
pub const STOCK_DAY_CURVE: [u16; 11] = [
    100, 230, 500, 1140, 2430, 5000, 5890, 6670, 7440, 8450, 9800,
];
/// Verbatim Stock Mazda `74.00.324A` 11-step (`-5..=+5`) Night LVDS PWM curve (`0..=10_000`).
pub const STOCK_NIGHT_CURVE: [u16; 11] = [10, 20, 30, 50, 90, 150, 250, 390, 620, 940, 1500];

/// Daytime-readable initial cold-wake LVDS PWM (`DP3` = `7_440`) used strictly until the first
/// VIP `0x00E0` / `0x0118` illumination frame arrives.
pub const LVDS_BRIGHTNESS_WAKE_SAFE: u16 = STOCK_DAY_CURVE[8];
/// Daytime boot LVDS PWM floor (`DP0` = `5_000`) and ceiling (`DP5` = `9_800`) on `STOCK_DAY_CURVE`.
pub const LVDS_BRIGHTNESS_DAY_MIN: u16 = STOCK_DAY_CURVE[5];
pub const LVDS_BRIGHTNESS_DAY: u16 = STOCK_DAY_CURVE[10];
/// Nighttime LVDS PWM floor (`NM5` = `10`), Stock default (`NP0` = `150`), and ceiling
/// (`NP5` = `1_500`) on `STOCK_NIGHT_CURVE`.
pub const LVDS_BRIGHTNESS_NIGHT_MIN: u16 = STOCK_NIGHT_CURVE[0];
pub const LVDS_BRIGHTNESS_NIGHT_DEFAULT: u16 = STOCK_NIGHT_CURVE[5];
pub const LVDS_BRIGHTNESS_NIGHT_MAX: u16 = STOCK_NIGHT_CURVE[10];
/// Mazda Gen-1 HEC `0x0118` cluster dimmer percentage bounds (`28..=100`, midpoint `64` -> `50%`).
pub const HEC_DIMMER_MIN_PCT: u8 = 28;
pub const HEC_DIMMER_DEFAULT_PCT: u8 = 64;
pub const HEC_DIMMER_MAX_PCT: u8 = 100;
/// MAX9259 GMSL pixel-clock lock settle delay after `DRM_IOCTL_MODE_SETCRTC` or `LVDS Powerdown`
/// (`gpio148`) HIGH release before Pass 1 of the write-only LVDS HDCP-off / wake sequence
/// (silicon-proven `100 ms` settle eliminates warm-kexec RGB HDCP confetti snow).
pub const LVDS_GMSL_SETTLE_MS: u64 = 100;
/// Delay after initial `DRM_IOCTL_MODE_SETCRTC` for the single idempotent Pass 2 write-only LVDS
/// HDCP-off / wake sequence inside `run_standalone_menu_linux` (matches `mzdd`'s 150 ms post-DRM
/// wake window while keeping VIP SPI / `DO_WDI` heartbeats active in between).
pub const LVDS_WAKE_RETRY_DELAY_MS: u64 = 150;
/// MAX9259 LVDS serializer power-down release GPIO (`GPIO5_IO20`, active-HIGH).
pub const LVDS_PWRDWN_GPIO: u32 = 148;
/// Ordered `/sys/class/gpio/<name>` candidate directories for `LVDS_PWRDWN_GPIO` (`gpio148`).
///
/// Stock `3.0.35` `gpiolib` creates `/sys/class/gpio/LVDS Powerdown/` (with a space — verified
/// from `/jci/lvds/lvds_service` `lvds_RestartSerializer` and live Mazda3 silicon) ONLY AFTER
/// `"148\n"` is written to `/sys/class/gpio/export`. Linux `7.x` DT / generic kernels may expose
/// `DO_LVDS_PWRDWN` or numeric `gpio148`.
pub const LVDS_PWRDWN_ALIASES: [&str; 3] = ["LVDS Powerdown", "DO_LVDS_PWRDWN", "gpio148"];

/// Verified 11-byte write-only LVDS backlight-off command (`PWM = 0`).
pub const LVDS_BACKLIGHT_BLANK_CMD: [u8; 11] = [
    0x79, 0x04, 0x00, 0x06, 0x01, 0x01, 0x02, 0x00, 0x00, 0x00, 0x87,
];

/// Verified 11-byte Stock-matched `LVDS_SendSleepMode()` command (mode 6 sleep, checksum `0x87`).
pub const LVDS_SLEEP_MODE_CMD: [u8; 11] = [
    0x79, 0x04, 0x00, 0x06, 0x01, 0x01, 0x01, 0x01, 0x00, 0x00, 0x87,
];

/// Verified 37-byte write-only Mazda Gen-1 LVDS cold-wake + ~70% brightness sequence
/// (strictly TX-only on `/dev/ttymxc0`, 230400 8E1; zero touch polling).
pub const LVDS_SER_HDCP_OFF_CMD: [u8; 5] = [0x79, 0x80, 0x95, 0x01, 0x00];
pub const LVDS_DESER_HDCP_OFF_CMD: [u8; 5] = [0x79, 0x90, 0x95, 0x01, 0x00];
pub const LVDS_DESER_AUTO_RESET_CMD: [u8; 5] = [0x79, 0x90, 0x06, 0x01, 0x4f];
pub const LVDS_NORMAL_MODE_CMD: [u8; 11] = [
    0x79, 0x04, 0x00, 0x06, 0x01, 0x01, 0x01, 0x02, 0x00, 0x00, 0x88,
];

pub fn encode_lvds_brightness_cmd(level: u16) -> [u8; 11] {
    let clamped = level.min(10_000);
    let [lo, hi] = clamped.to_le_bytes();
    let csum = 0x87u8.wrapping_add(lo).wrapping_add(hi);
    [0x79, 0x04, 0x00, 0x06, 0x01, 0x01, 0x02, 0x00, lo, hi, csum]
}

/// Interpolate normalized `0..=100` brightness onto a Stock `74.00.324A` 11-step curve
/// (matching `mzdd-core::backlight::curves::percent_to_stock_pwm` verbatim, keeping `0` at step
/// `-5` (`10` Night / `100` Day) so the active boot UI never drops to LED-off while awake).
pub fn percent_to_stock_boot_pwm(percent: u8, night_mode: bool) -> u16 {
    let pct = percent.min(100);
    let curve = if night_mode {
        &STOCK_NIGHT_CURVE
    } else {
        &STOCK_DAY_CURVE
    };
    let scaled = u32::from(pct) * 10; // 0..=1000 across 10 intervals
    let idx = (scaled / 100).min(9) as usize;
    let frac = scaled - (idx as u32 * 100);
    let lo = u32::from(curve[idx]);
    let hi = u32::from(curve[idx + 1]);
    (lo + ((hi - lo) * frac + 50) / 100) as u16
}

/// Compute LVDS backlight PWM (`0..=10_000`) from Mazda CAN illumination (`0x00E0` / `0x0118`)
/// using the verbatim Stock `74.00.324A` Day and Night curves:
/// - **Night (`night_mode == true`):** scales HEC cluster dimmer `28..=100` -> `0..=100%` on
///   `STOCK_NIGHT_CURVE` (`10..=1_500`, with midpoint `64` -> `NP0 = 150` and `100` -> `1_500`).
/// - **Day (`night_mode == false`):** scales HEC cluster dimmer `28..=100` -> `50..=100%`
///   (`DP0..=DP5`, `5_000..=9_800`) on `STOCK_DAY_CURVE` so daytime boot stays readable in direct
///   sunlight even when the night dash dimmer stalk was left at `28%`.
pub fn compute_lvds_brightness_level(night_mode: bool, dimmer_pct: u8) -> u16 {
    let d = u32::from(dimmer_pct.clamp(HEC_DIMMER_MIN_PCT, HEC_DIMMER_MAX_PCT));
    let norm_pct = (((d - u32::from(HEC_DIMMER_MIN_PCT)) * 100) + 36) / 72;
    let curve_pct = if night_mode {
        norm_pct as u8
    } else {
        (50 + norm_pct.div_ceil(2)).min(100) as u8
    };
    percent_to_stock_boot_pwm(curve_pct, night_mode)
}

/// Compute the initial `last_sent_brightness` tracker value when entering a menu session:
/// - When `wake_lvds == true`, Frame 1 actually woke the panel at `wake_brightness`.
/// - When `wake_lvds == false` (`lvds_already_awake`), preserve the panel's last actually-sent
///   PWM (`actual_panel_brightness`) when known, or `u16::MAX` when unknown, so tick 0
///   reconciles whenever VIP illumination changed across a Menu <-> Progress handoff.
#[inline]
pub const fn initial_last_sent_brightness(
    wake_lvds: bool,
    wake_brightness: u16,
    actual_panel_brightness: Option<u16>,
) -> u16 {
    if wake_lvds {
        wake_brightness
    } else {
        match actual_panel_brightness {
            Some(pwm) => pwm,
            None => u16::MAX,
        }
    }
}

/// Find an already-exported sysfs GPIO directory under `sys_gpio_root`, checking each named
/// alias in order and falling back to numeric `gpio{gpio}`.
pub fn find_exported_sysfs_gpio_dir(
    sys_gpio_root: &Path,
    aliases: &[&str],
    gpio: u32,
) -> Option<PathBuf> {
    for alias in aliases {
        if alias.is_empty() {
            continue;
        }
        let dir = sys_gpio_root.join(alias);
        if dir.join("value").exists() {
            return Some(dir);
        }
    }
    let numeric = sys_gpio_root.join(format!("gpio{gpio}"));
    if numeric.join("value").exists() {
        return Some(numeric);
    }
    None
}

pub(super) fn write_existing_sysfs_attr(path: &Path, data: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    let mut f = std::fs::OpenOptions::new()
        .write(true)
        .truncate(true)
        .open(path)?;
    f.write_all(data)
}

/// Export (if needed) and drive a sysfs GPIO output under `sys_gpio_root`, re-resolving ALL
/// candidate `aliases` (plus numeric `gpio{gpio}`) **after** writing `{gpio}\n` to `export`.
///
/// Re-resolving aliases post-export is mandatory on Stock Mazda `3.0.35`, where writing `148` to
/// `/sys/class/gpio/export` synchronously creates `/sys/class/gpio/LVDS Powerdown/` (with a space)
/// rather than `/sys/class/gpio/gpio148/`.
///
/// `on_after_export` is invoked immediately after a successful `export` write (no-op in
/// production; test hook in unit tests to simulate `gpiolib` creating the exported directory).
pub fn set_sysfs_gpio_output_at<F>(
    sys_gpio_root: &Path,
    gpio: u32,
    aliases: &[&str],
    high: bool,
    on_after_export: F,
) -> Result<PathBuf, String>
where
    F: FnOnce(),
{
    let dir = match find_exported_sysfs_gpio_dir(sys_gpio_root, aliases, gpio) {
        Some(existing) => existing,
        None => {
            let export_path = sys_gpio_root.join("export");
            let payload = format!("{gpio}\n");
            let export_err = write_existing_sysfs_attr(&export_path, payload.as_bytes()).err();
            if export_err.is_none() {
                on_after_export();
            }
            match find_exported_sysfs_gpio_dir(sys_gpio_root, aliases, gpio) {
                Some(created) => created,
                None => {
                    let exp_detail = match export_err {
                        Some(e) => format!("export write failed: {e}"),
                        None => "export succeeded but no matching GPIO dir appeared".to_string(),
                    };
                    return Err(format!(
                        "sysfs gpio {gpio} not found under {} (checked {:?} + gpio{gpio}; {exp_detail})",
                        sys_gpio_root.display(),
                        aliases,
                    ));
                }
            }
        }
    };

    let dir_path = dir.join("direction");
    let val_path = dir.join("value");
    let dir_bytes: &[u8] = if high { b"high\n" } else { b"low\n" };
    let val_bytes: &[u8] = if high { b"1\n" } else { b"0\n" };

    match write_existing_sysfs_attr(&dir_path, dir_bytes) {
        Ok(()) => {
            // Confirm/update `value` as well (idempotent on Linux gpiolib once direction is
            // output, and keeps fake-sysfs tests consistent across both attributes).
            write_existing_sysfs_attr(&val_path, val_bytes).map_err(|val_err| {
                format!(
                    "sysfs gpio {gpio} ({}) value write failed after direction set: {val_err}",
                    dir.display()
                )
            })?;
            Ok(dir)
        }
        Err(dir_err) => {
            // Fallback for kernels rejecting "high"/"low" shorthand or pre-exported board GPIOs
            // with `direction_may_change=0` (where `direction` is absent/unwritable while `value`
            // is directly writable).
            let _ = write_existing_sysfs_attr(&dir_path, b"out\n");
            write_existing_sysfs_attr(&val_path, val_bytes).map_err(|val_err| {
                format!(
                    "sysfs gpio {gpio} ({}) write failed (direction: {dir_err}; value: {val_err})",
                    dir.display()
                )
            })?;
            Ok(dir)
        }
    }
}

/// Export (if needed) and drive a sysfs GPIO output under `/sys/class/gpio` using the shared
/// post-export alias resolver.
pub fn set_sysfs_gpio_output(gpio: u32, aliases: &[&str], high: bool) -> Result<PathBuf, String> {
    set_sysfs_gpio_output_at(Path::new("/sys/class/gpio"), gpio, aliases, high, || {})
}

/// Drive the MAX9259 LVDS serializer `PWDNB` GPIO (`GPIO5_IO20`, `gpio148`) LOW (`false`) or
/// HIGH (`true`) using the shared `/sys/class/gpio` alias resolver (`LVDS Powerdown`,
/// `DO_LVDS_PWRDWN`, `gpio148`).
pub fn set_lvds_pwrdwn_gpio(high: bool) -> Result<PathBuf, String> {
    set_sysfs_gpio_output(LVDS_PWRDWN_GPIO, &LVDS_PWRDWN_ALIASES, high)
}

/// Pulse the external hardware watchdog kick GPIO (`HW_WDI_GPIO` = `gpio84` /
/// `"Watchdog Interrupt"`): `1 -> 300 us -> 0` under `sys_gpio_root`.
pub fn kick_hw_wdi_at(sys_gpio_root: &Path) -> Result<PathBuf, String> {
    let dir = set_sysfs_gpio_output_at(sys_gpio_root, HW_WDI_GPIO, &HW_WDI_ALIASES, true, || {})?;
    std::thread::sleep(Duration::from_micros(300));
    write_existing_sysfs_attr(&dir.join("value"), b"0\n").map_err(|e| {
        format!(
            "sysfs gpio {HW_WDI_GPIO} ({}) low pulse write failed: {e}",
            dir.display()
        )
    })?;
    Ok(dir)
}

/// Pure deterministic scheduler for the single idempotent post-modeset LVDS wake retry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LvdsWakeRetry {
    modeset_at: Option<Instant>,
    delay: Duration,
    second_pass_sent: bool,
}

impl LvdsWakeRetry {
    pub const fn new() -> Self {
        Self::with_delay(Duration::from_millis(LVDS_WAKE_RETRY_DELAY_MS))
    }

    pub const fn with_delay(delay: Duration) -> Self {
        Self {
            modeset_at: None,
            delay,
            second_pass_sent: false,
        }
    }

    /// Arm the one-shot retry timer when initial `DRM_IOCTL_MODE_SETCRTC` completes.
    /// Subsequent calls are ignored so the second pass fires at most once per menu session.
    pub fn arm(&mut self, modeset_at: Instant) {
        if self.modeset_at.is_none() {
            self.modeset_at = Some(modeset_at);
            self.second_pass_sent = false;
        }
    }

    /// Returns `true` at most once when `now >= modeset_at + delay`, consuming the retry.
    pub fn take_due(&mut self, now: Instant) -> bool {
        if self.second_pass_sent {
            return false;
        }
        let Some(armed_at) = self.modeset_at else {
            return false;
        };
        if now.saturating_duration_since(armed_at) >= self.delay {
            self.second_pass_sent = true;
            true
        } else {
            false
        }
    }

    pub const fn is_armed(&self) -> bool {
        self.modeset_at.is_some()
    }

    pub const fn second_pass_sent(&self) -> bool {
        self.second_pass_sent
    }
}

impl Default for LvdsWakeRetry {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(target_os = "linux")]
mod linux_io {
    use super::*;
    use crate::hw_linux::linux_ffi::{
        tcgetattr, tcsetattr, write, Termios, B230400, CBAUD, CLOCAL, CREAD, CRTSCTS, CS8, CSIZE,
        CSTOPB, O_CLOEXEC, O_NOCTTY, O_NOFOLLOW, PARENB, PARODD, TCSANOW,
    };
    use std::ffi::c_void;
    use std::fs::{self, File, OpenOptions};
    use std::os::unix::fs::OpenOptionsExt;
    use std::os::unix::io::{AsRawFd, RawFd};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::thread;

    /// Open `/dev/ttymxc0` strictly write-only (`230400 8E1`, `CREAD=0`) — NEVER polls touch!
    fn open_lvds_tx_only() -> Result<File, String> {
        let file = OpenOptions::new()
            .write(true)
            .custom_flags(O_NOCTTY | O_NOFOLLOW | O_CLOEXEC)
            .open("/dev/ttymxc0")
            .map_err(|e| format!("open /dev/ttymxc0: {e}"))?;
        let fd = file.as_raw_fd();
        let mut tio = Termios::default();
        // SAFETY: Valid TTY fd and initialized Termios struct.
        if unsafe { tcgetattr(fd, &mut tio) } == 0 {
            tio.c_iflag = 0;
            tio.c_oflag = 0;
            tio.c_lflag = 0;
            tio.c_cflag = (tio.c_cflag & !(CSIZE | PARODD | CSTOPB | CRTSCTS | CBAUD | CREAD))
                | CS8
                | PARENB
                | CLOCAL
                | B230400;
            tio.c_ispeed = B230400;
            tio.c_ospeed = B230400;
            if unsafe { tcsetattr(fd, TCSANOW, &tio) } != 0 {
                eprintln!(
                    "MZD_BOOT_LVDS_TTY_WARN: tcsetattr /dev/ttymxc0 failed: {}",
                    std::io::Error::last_os_error()
                );
            }
        }
        Ok(file)
    }

    fn write_lvds_frame_best_effort(fd: RawFd, frame: &[u8], tag: &str) {
        // SAFETY: Valid open write-only TTY fd and bounded slice.
        let n = unsafe { write(fd, frame.as_ptr() as *const c_void, frame.len()) };
        if n < 0 {
            eprintln!(
                "MZD_BOOT_LVDS_TX_WARN: {tag} write failed: {}",
                std::io::Error::last_os_error()
            );
        } else if (n as usize) != frame.len() {
            eprintln!(
                "MZD_BOOT_LVDS_TX_WARN: {tag} short write ({n}/{})",
                frame.len()
            );
        }
    }

    /// 37-byte write-only LVDS cold-wake + brightness on `/dev/ttymxc0` (`230400 8E1`).
    /// Strictly `O_WRONLY` (`CREAD=0`) — NEVER reads UART1 or polls touchscreen!
    /// Uses 4 × 10 ms inter-frame delays (40 ms total) so the VIP SPI / `DO_WDI` loop is never
    /// blocked > 50 ms.
    pub(in crate::hw_linux) fn wake_lvds_backlight_write_only(brightness_level: u16) {
        let file = match open_lvds_tx_only() {
            Ok(f) => f,
            Err(e) => {
                eprintln!("MZD_BOOT_LVDS_TTY_WARN: wake skipped ({e})");
                return;
            }
        };
        let fd = file.as_raw_fd();
        let brightness_cmd = encode_lvds_brightness_cmd(brightness_level);
        let frames: [&[u8]; 5] = [
            &LVDS_SER_HDCP_OFF_CMD,
            &LVDS_DESER_HDCP_OFF_CMD,
            &LVDS_DESER_AUTO_RESET_CMD,
            &LVDS_NORMAL_MODE_CMD,
            &brightness_cmd,
        ];
        for (idx, f) in frames.iter().enumerate() {
            write_lvds_frame_best_effort(fd, f, "wake");
            if idx + 1 < frames.len() {
                thread::sleep(Duration::from_millis(10));
            }
        }
    }

    /// Send an 11-byte write-only LVDS brightness adjustment frame (`0x0118` / `0x00e0` day/night).
    pub(in crate::hw_linux) fn send_lvds_brightness_write_only(level: u16) {
        let file = match open_lvds_tx_only() {
            Ok(f) => f,
            Err(e) => {
                eprintln!("MZD_BOOT_LVDS_TTY_WARN: brightness skipped ({e})");
                return;
            }
        };
        let cmd = encode_lvds_brightness_cmd(level);
        write_lvds_frame_best_effort(file.as_raw_fd(), &cmd, "brightness");
    }

    /// Blank LVDS cleanly (`PWM = 0` + 8 ms settle + Stock `LVDS_SLEEP_MODE_CMD` mode 6 + 8 ms
    /// settle) before DRM teardown, `WDOG1` reset, or kexec handover so the MAX9259/panel stays
    /// pitch dark with zero pulsing static or backlight linger.
    pub(in crate::hw_linux) fn blank_lvds_backlight_write_only_linux() {
        let file = match open_lvds_tx_only() {
            Ok(f) => f,
            Err(e) => {
                crate::diag_log::log_stderr(&format!(
                    "MZD_BOOT_LVDS_TTY_WARN: blank skipped ({e})"
                ));
                return;
            }
        };
        let fd = file.as_raw_fd();
        write_lvds_frame_best_effort(fd, &LVDS_BACKLIGHT_BLANK_CMD, "blank");
        thread::sleep(Duration::from_millis(8));
        write_lvds_frame_best_effort(fd, &LVDS_SLEEP_MODE_CMD, "sleep");
        thread::sleep(Duration::from_millis(8));
    }

    pub(in crate::hw_linux) fn release_lvds_pwrdwn_gpio_best_effort() {
        match set_lvds_pwrdwn_gpio(true) {
            Ok(dir) => {
                let name = dir
                    .file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or("gpio148");
                crate::diag_log::log_stderr(&format!("MZD_BOOT_LVDS_PWRDWN: high ({name})"));
            }
            Err(e) => {
                crate::diag_log::log_stderr(&format!(
                    "MZD_BOOT_LVDS_PWRDWN_WARN: high failed: {e}"
                ));
            }
        }
    }

    pub(in crate::hw_linux) fn ensure_stock_wdi_disable_high_best_effort() {
        if let Err(e) = set_sysfs_gpio_output(HW_WDI_DISABLE_GPIO, &HW_WDI_DISABLE_ALIASES, true) {
            eprintln!("MZD_BOOT_WDI_DISABLE_WARN: high failed: {e}");
        }
    }

    pub(in crate::hw_linux) fn authorize_usb_devices_best_effort() {
        let Ok(rd) = fs::read_dir("/sys/bus/usb/devices") else {
            return;
        };
        for entry in rd.flatten() {
            let dir = entry.path();
            for fname in ["authorized_default", "authorized"] {
                let p = dir.join(fname);
                if p.exists()
                    && fs::read_to_string(&p)
                        .map(|s| s.trim() != "1")
                        .unwrap_or(true)
                {
                    if let Err(e) = fs::write(&p, b"1\n") {
                        eprintln!("MZD_BOOT_USB_AUTH_WARN: {}: {e}", p.display());
                    }
                }
            }
        }
    }

    pub(in crate::hw_linux) fn kick_hw_wdi() {
        static LOGGED_WDI_WARN: AtomicBool = AtomicBool::new(false);
        if let Err(e) = kick_hw_wdi_at(Path::new("/sys/class/gpio")) {
            if !LOGGED_WDI_WARN.swap(true, Ordering::Relaxed) {
                eprintln!("MZD_BOOT_WDI_WARN: {e}");
            }
        }
    }

    pub(in crate::hw_linux) fn ensure_gpio_input(gpio: u32, aliases: &[&str]) {
        let root = Path::new("/sys/class/gpio");
        let dir = match find_exported_sysfs_gpio_dir(root, aliases, gpio) {
            Some(d) => d,
            None => {
                let payload = format!("{gpio}\n");
                let _ = write_existing_sysfs_attr(&root.join("export"), payload.as_bytes());
                match find_exported_sysfs_gpio_dir(root, aliases, gpio) {
                    Some(d) => d,
                    None => {
                        eprintln!("MZD_BOOT_GPIO_IN_WARN: gpio{gpio} missing after export");
                        return;
                    }
                }
            }
        };
        let dir_attr = dir.join("direction");
        if dir_attr.exists() {
            if let Err(e) = write_existing_sysfs_attr(&dir_attr, b"in\n") {
                eprintln!("MZD_BOOT_GPIO_IN_WARN: {}: {e}", dir.display());
            }
        }
    }
}

#[cfg(target_os = "linux")]
pub(super) use linux_io::{
    authorize_usb_devices_best_effort, blank_lvds_backlight_write_only_linux, ensure_gpio_input,
    ensure_stock_wdi_disable_high_best_effort, kick_hw_wdi, release_lvds_pwrdwn_gpio_best_effort,
    send_lvds_brightness_write_only, wake_lvds_backlight_write_only,
};
