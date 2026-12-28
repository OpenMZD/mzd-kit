// SPDX-License-Identifier: GPL-3.0-or-later
//! Clean pre-reboot USB detach, hardware watchdog backstop, MZB1 handoff, and hardware restart.

use super::diag::{
    dump_flight_recorder_to_tmp, read_pid_file_safe, signal_drive_diag_for_shutdown,
    wait_drive_diag_flushed, DRIVE_DIAG_FLUSHED_PATH, DRIVE_DIAG_FLUSH_WAIT_MS,
    DRIVE_DIAG_PID_PATH, FLIGHT_RECORDER_TMP_PATH,
};
use super::next_action::validate_path_a_next_action;
#[cfg(target_os = "linux")]
use super::next_action::{plan_mzb1_next_action, write_next_action_on_data_partition};
#[cfg(target_os = "linux")]
use super::persist_mount::{
    is_mzb1_active, quiesce_p3_persist_ro_for_powerdown, resolve_active_path_a_dev, PATH_A_P4_DEV,
};
#[cfg(target_os = "linux")]
use super::{spawn_and_wait_logged, MZD_BOOT_BIN};
use std::path::Path;

#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
const USB_BUNDLE_MOUNT_PREFIX: &str = "/run/mzd/usb-bundle";
#[cfg(target_os = "linux")]
const REBOOT_WATCHDOG_DEV: &str = "/dev/watchdog";
#[cfg(target_os = "linux")]
const REBOOT_WATCHDOG_TIMEOUT_SECS: u32 = 5;
/// Linux `WDIOC_SETTIMEOUT` (`_IOWR('W', 6, int)` = `0xC004_5706` on ARMv7, x86_64, & AArch64).
#[cfg(target_os = "linux")]
const WDIOC_SETTIMEOUT: libc::c_ulong = 0xC004_5706;

#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn unescape_proc_mount_path(raw: &str) -> String {
    let bytes = raw.as_bytes();
    let mut out = String::with_capacity(raw.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'\\' && i + 3 < bytes.len() {
            match &bytes[i + 1..i + 4] {
                b"040" => {
                    out.push(' ');
                    i += 4;
                    continue;
                }
                b"011" => {
                    out.push('\t');
                    i += 4;
                    continue;
                }
                b"012" => {
                    out.push('\n');
                    i += 4;
                    continue;
                }
                b"134" => {
                    out.push('\\');
                    i += 4;
                    continue;
                }
                _ => {}
            }
        }
        if let Some(ch) = raw[i..].chars().next() {
            out.push(ch);
            i += ch.len_utf8();
        } else {
            break;
        }
    }
    out
}

/// Parse `/proc/mounts` and return every mountpoint at or beneath `/run/mzd/usb-bundle`,
/// sorted deepest-first so nested mounts detach cleanly before parent mounts.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) fn parse_usb_bundle_mountpoints(proc_mounts: &str) -> Vec<String> {
    let mut mounts = Vec::new();
    for line in proc_mounts.lines() {
        let mut fields = line.split_ascii_whitespace();
        let Some(_dev) = fields.next() else {
            continue;
        };
        let Some(raw_mnt) = fields.next() else {
            continue;
        };
        let mnt = unescape_proc_mount_path(raw_mnt);
        let trimmed = mnt.trim_end_matches('/');
        if trimmed == USB_BUNDLE_MOUNT_PREFIX
            || trimmed
                .strip_prefix(USB_BUNDLE_MOUNT_PREFIX)
                .is_some_and(|rest| rest.starts_with('/'))
        {
            mounts.push(mnt);
        }
    }
    mounts.sort_by(|a, b| b.len().cmp(&a.len()).then_with(|| a.cmp(b)));
    mounts.dedup();
    mounts
}

/// Best-effort lazy detach (`MNT_DETACH`) of all `/run/mzd/usb-bundle/*` mounts right before
/// `libc::reboot()` so mounted FAT32 update/diagnostic USB drives never stall kernel shutdown.
pub(crate) fn detach_unmount_usb_bundles() -> usize {
    #[cfg(target_os = "linux")]
    {
        use std::ffi::CString;
        let Ok(raw) = std::fs::read_to_string("/proc/mounts") else {
            return 0;
        };
        let targets = parse_usb_bundle_mountpoints(&raw);
        let mut detached = 0usize;
        for mp in targets {
            let Ok(c_mp) = CString::new(mp.as_str()) else {
                continue;
            };
            let rc = unsafe { libc::umount2(c_mp.as_ptr(), libc::MNT_DETACH) };
            if rc == 0 {
                detached += 1;
            } else {
                eprintln!(
                    "mzdd: umount2({mp}, MNT_DETACH) before reboot failed: {}",
                    std::io::Error::last_os_error()
                );
            }
        }
        detached
    }
    #[cfg(not(target_os = "linux"))]
    {
        0
    }
}

/// Best-effort hardware watchdog backstop (`/dev/watchdog`, `imx2-wdt`, `timeout = 5 s`) armed
/// strictly right before `libc::reboot(LINUX_REBOOT_CMD_RESTART)` so i.MX6Q WDOG1 guarantees a
/// clean hardware reset within 5 s even if any kernel shutdown path ever stalls.
#[cfg(target_os = "linux")]
fn arm_hardware_watchdog_backstop(timeout_secs: u32) -> Option<libc::c_int> {
    use std::ffi::CString;
    use std::os::unix::fs::MetadataExt;

    let path = Path::new(REBOOT_WATCHDOG_DEV);
    let Ok(meta) = std::fs::symlink_metadata(path) else {
        return None;
    };
    if meta.file_type().is_symlink() || (meta.mode() & libc::S_IFMT) != libc::S_IFCHR {
        eprintln!(
            "mzdd: refusing non-char/symlink watchdog node {}",
            path.display()
        );
        return None;
    }
    let cpath = CString::new(REBOOT_WATCHDOG_DEV).ok()?;
    let fd = unsafe {
        libc::open(
            cpath.as_ptr(),
            libc::O_WRONLY | libc::O_CLOEXEC | libc::O_NOFOLLOW,
        )
    };
    if fd < 0 {
        eprintln!(
            "mzdd: watchdog backstop open({REBOOT_WATCHDOG_DEV}) skipped: {}",
            std::io::Error::last_os_error()
        );
        return None;
    }
    let mut secs = timeout_secs as libc::c_int;
    let rc = unsafe { libc::ioctl(fd, WDIOC_SETTIMEOUT as _, &mut secs) };
    if rc != 0 {
        eprintln!(
            "mzdd: watchdog WDIOC_SETTIMEOUT({timeout_secs}s) failed (keeping default timeout): {}",
            std::io::Error::last_os_error()
        );
    } else {
        eprintln!("mzdd: armed {REBOOT_WATCHDOG_DEV} hardware backstop (timeout={secs}s)");
    }
    Some(fd)
}

#[cfg(target_os = "linux")]
fn disarm_hardware_watchdog_backstop(fd: Option<libc::c_int>) {
    if let Some(fd) = fd {
        let magic = b'V';
        unsafe {
            let _ = libc::write(fd, (&magic as *const u8).cast::<libc::c_void>(), 1);
            libc::close(fd);
        }
    }
}

#[cfg(target_os = "linux")]
pub(super) fn request_path_a_next_action<F: FnMut()>(
    action: &str,
    flight: &mut mzdd_core::flight::FlightRecorder,
    now_ms: u64,
    before_reboot: F,
) -> Result<(), String> {
    let valid = validate_path_a_next_action(action)?;
    let data_dev = resolve_active_path_a_dev()
        .ok_or_else(|| format!("Two-Stage data partition {PATH_A_P4_DEV} is not present"))?;

    // Two-Stage #38 Stage 1 path: requires valid MZB1 on boot1. Uses atomic `mzd-boot mzb1
    // set-next-action` (ZERO p4 remount for `menu` & `boot-stock`; writes `p4/mzd-boot/next-action`
    // + arms `MZB1.next_action = boot-menu` for `confirm-install` / `confirm-restore`).
    if !is_mzb1_active() {
        return Err(
            "MZB1 control block on /dev/mmcblk0boot1 is missing or invalid (legacy non-MZB1 handoff retired)"
                .to_owned(),
        );
    }
    let plan = plan_mzb1_next_action(valid)?;
    if let Some(file_action) = plan.write_data_file_action {
        write_next_action_on_data_partition(data_dev, file_action)?;
    }
    let args = vec![
        "mzb1".to_owned(),
        "set-next-action".to_owned(),
        "--action".to_owned(),
        plan.mzb1_action.to_owned(),
    ];
    spawn_and_wait_logged(MZD_BOOT_BIN, &args)?;
    eprintln!(
        "mzdd: armed MZB1 next-action={} (file_action={:?}); flushing diag, sleeping LVDS and rebooting into Stage 1",
        plan.mzb1_action, plan.write_data_file_action
    );
    flight.record(
        now_ms,
        "lifecycle",
        &format!(
            "reboot_handoff armed mzb1={} file_action={:?}",
            plan.mzb1_action, plan.write_data_file_action
        ),
    );
    prepare_and_hardware_reboot(valid, flight, now_ms, before_reboot)
}

#[cfg(not(target_os = "linux"))]
pub(super) fn request_path_a_next_action<F: FnMut()>(
    action: &str,
    _flight: &mut mzdd_core::flight::FlightRecorder,
    _now_ms: u64,
    _before_reboot: F,
) -> Result<(), String> {
    let _ = validate_path_a_next_action(action)?;
    Err("Path A next-action reboot requires Linux".to_owned())
}

pub(super) fn prepare_and_hardware_reboot<F: FnMut()>(
    reason: &str,
    flight: &mut mzdd_core::flight::FlightRecorder,
    now_ms: u64,
    mut before_reboot: F,
) -> Result<(), String> {
    flight.record(
        now_ms,
        "lifecycle",
        &format!("reboot_handoff begin reason={reason}"),
    );
    // 1. Pre-dump final flight recorder into RAM tmpfs & fast-flush `drive-diag.sh` (<= 800 ms,
    //    0 ms when absent/dormant) so zero real-car pre-reboot logs are lost!
    if read_pid_file_safe(Path::new(DRIVE_DIAG_PID_PATH)).is_some()
        && !dump_flight_recorder_to_tmp(flight, Path::new(FLIGHT_RECORDER_TMP_PATH))
    {
        eprintln!(
            "mzdd: WARNING: failed to dump flight recorder to {FLIGHT_RECORDER_TMP_PATH} before reboot ({reason})"
        );
    }
    let diag_pid = signal_drive_diag_for_shutdown(
        Path::new(DRIVE_DIAG_PID_PATH),
        Path::new(DRIVE_DIAG_FLUSHED_PATH),
    );
    let diag_flushed = wait_drive_diag_flushed(
        diag_pid,
        Path::new(DRIVE_DIAG_FLUSHED_PATH),
        DRIVE_DIAG_FLUSH_WAIT_MS,
    );
    flight.record(
        now_ms,
        "lifecycle",
        &format!("reboot_handoff diag_flushed={diag_flushed} pid={diag_pid:?}"),
    );
    // 2. Detach-unmount any `/run/mzd/usb-bundle/*` mounts so mounted USB sticks cannot hang shutdown.
    let detached = detach_unmount_usb_bundles();
    if detached > 0 {
        flight.record(
            now_ms,
            "lifecycle",
            &format!("reboot_handoff detached_usb_bundles={detached}"),
        );
    }
    // 3. Sleep LVDS (`PWM=0` + 8 ms + `SleepMode 6`) and cleanly join hardware worker threads.
    before_reboot();
    // 4. Clean RO `p4` quiesce + `sync()` + 5 s `/dev/watchdog` backstop + `LINUX_REBOOT_CMD_RESTART`.
    hardware_reboot_restart()
}

fn hardware_reboot_restart() -> Result<(), String> {
    #[cfg(target_os = "linux")]
    {
        unsafe {
            libc::sync();
        }
        let _ = quiesce_p3_persist_ro_for_powerdown();
        unsafe {
            libc::sync();
        }
        let wdt_fd = arm_hardware_watchdog_backstop(REBOOT_WATCHDOG_TIMEOUT_SECS);
        let rc = unsafe { libc::reboot(libc::LINUX_REBOOT_CMD_RESTART) };
        if rc != 0 {
            let err = std::io::Error::last_os_error();
            disarm_hardware_watchdog_backstop(wdt_fd);
            return Err(format!("reboot(LINUX_REBOOT_CMD_RESTART) failed: {err}"));
        }
        Ok(())
    }
    #[cfg(not(target_os = "linux"))]
    {
        Err("hardware reboot requires Linux".to_owned())
    }
}
