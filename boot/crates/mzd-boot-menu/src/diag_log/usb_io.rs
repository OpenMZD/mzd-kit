// SPDX-License-Identifier: GPL-3.0-or-later
//! Symlink-safe, durable opt-in diagnostic file I/O and `/proc/mounts` filtering.

#![forbid(unsafe_code)]

use super::{
    FlushOutcome, DIAG_LOGS_DIR_NAME, DIAG_LOG_FILE_NAME, DIAG_LOG_ROTATED_NAME, DIAG_MARKER_NAME,
    USB_LOG_MAX_BYTES,
};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;

#[cfg(all(target_os = "linux", any(target_arch = "arm", target_arch = "aarch64")))]
const OS_O_NOFOLLOW: i32 = 1 << 15;
#[cfg(all(
    target_os = "linux",
    any(target_arch = "x86_64", target_arch = "x86", target_arch = "riscv64")
))]
const OS_O_NOFOLLOW: i32 = 1 << 17;
#[cfg(target_os = "macos")]
const OS_O_NOFOLLOW: i32 = 0x0100;

#[cfg(target_os = "linux")]
const OS_O_CLOEXEC: i32 = 1 << 19;
#[cfg(target_os = "macos")]
const OS_O_CLOEXEC: i32 = 0x0100_0000;

#[cfg(all(target_os = "linux", any(target_arch = "arm", target_arch = "aarch64")))]
const OS_O_DIRECTORY: i32 = 1 << 14;
#[cfg(all(
    target_os = "linux",
    any(target_arch = "x86_64", target_arch = "x86", target_arch = "riscv64")
))]
const OS_O_DIRECTORY: i32 = 1 << 16;
#[cfg(target_os = "macos")]
const OS_O_DIRECTORY: i32 = 0x0010_0000;

/// Read-only check whether `mount_root` contains a regular non-symlink `MZD_DRIVE_DIAG` file.
pub fn is_armed_diag_root_ro(mount_root: &Path) -> bool {
    let marker = mount_root.join(DIAG_MARKER_NAME);
    fs::symlink_metadata(&marker)
        .map(|m| !m.file_type().is_symlink() && m.file_type().is_file())
        .unwrap_or(false)
}

fn sync_dir_durable(dir: &Path) -> Result<(), String> {
    let f = OpenOptions::new()
        .read(true)
        .custom_flags(OS_O_DIRECTORY | OS_O_CLOEXEC)
        .open(dir)
        .map_err(|e| format!("open dir {} for fsync: {e}", dir.display()))?;
    f.sync_all()
        .map_err(|e| format!("fsync dir {}: {e}", dir.display()))
}

/// Durably append `payload` to `<mount_root>/mzd-drive-logs/mzd-boot.log` if and only if
/// `<mount_root>/MZD_DRIVE_DIAG` is a regular non-symlink file.
///
/// Guarantees:
/// - **Zero writes** when `MZD_DRIVE_DIAG` is absent, a symlink, or a directory.
/// - Refuses symlinks on `mzd-drive-logs`, `mzd-boot.log`, and `mzd-boot.log.prev`.
/// - Rotates `mzd-boot.log` -> `mzd-boot.log.prev` when size would exceed `USB_LOG_MAX_BYTES` (`4 MiB`).
/// - Calls `fsync(2)` on both the log file and `mzd-drive-logs/` directory.
pub fn flush_bytes_to_armed_mount_root(
    mount_root: &Path,
    payload: &[u8],
) -> Result<FlushOutcome, String> {
    if !is_armed_diag_root_ro(mount_root) {
        return Ok(FlushOutcome::NotArmed);
    }
    if payload.is_empty() {
        return Ok(FlushOutcome::NothingToWrite);
    }

    let logs_dir = mount_root.join(DIAG_LOGS_DIR_NAME);
    let mut created_dir = false;
    match fs::symlink_metadata(&logs_dir) {
        Ok(m) => {
            if m.file_type().is_symlink() || !m.file_type().is_dir() {
                return Err(format!(
                    "refusing non-directory or symlink {}",
                    logs_dir.display()
                ));
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            fs::create_dir(&logs_dir)
                .map_err(|ce| format!("create {}: {ce}", logs_dir.display()))?;
            created_dir = true;
        }
        Err(e) => return Err(format!("lstat {}: {e}", logs_dir.display())),
    }
    if created_dir {
        let _ = sync_dir_durable(mount_root);
    }

    let log_path = logs_dir.join(DIAG_LOG_FILE_NAME);
    let rot_path = logs_dir.join(DIAG_LOG_ROTATED_NAME);

    let existing_len = match fs::symlink_metadata(&log_path) {
        Ok(m) => {
            if m.file_type().is_symlink() || !m.file_type().is_file() {
                return Err(format!(
                    "refusing non-regular or symlink {}",
                    log_path.display()
                ));
            }
            m.len()
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => 0,
        Err(e) => return Err(format!("lstat {}: {e}", log_path.display())),
    };

    let write_slice = if payload.len() as u64 > USB_LOG_MAX_BYTES {
        &payload[payload.len() - USB_LOG_MAX_BYTES as usize..]
    } else {
        payload
    };

    let mut rotated = false;
    if existing_len > 0 && existing_len.saturating_add(write_slice.len() as u64) > USB_LOG_MAX_BYTES
    {
        match fs::symlink_metadata(&rot_path) {
            Ok(m) => {
                if m.file_type().is_symlink() || !m.file_type().is_file() {
                    return Err(format!(
                        "refusing non-regular or symlink {}",
                        rot_path.display()
                    ));
                }
                fs::remove_file(&rot_path)
                    .map_err(|e| format!("remove old {}: {e}", rot_path.display()))?;
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(format!("lstat {}: {e}", rot_path.display())),
        }
        fs::rename(&log_path, &rot_path).map_err(|e| {
            format!(
                "rotate {} -> {}: {e}",
                log_path.display(),
                rot_path.display()
            )
        })?;
        rotated = true;
    }

    let mut file = OpenOptions::new()
        .create(true)
        .append(true)
        .custom_flags(OS_O_NOFOLLOW | OS_O_CLOEXEC)
        .open(&log_path)
        .map_err(|e| format!("open {} for append: {e}", log_path.display()))?;
    let fd_meta = file
        .metadata()
        .map_err(|e| format!("fstat {}: {e}", log_path.display()))?;
    if !fd_meta.file_type().is_file() {
        return Err(format!("{} is not a regular file", log_path.display()));
    }
    file.write_all(write_slice)
        .map_err(|e| format!("write {}: {e}", log_path.display()))?;
    file.sync_all()
        .map_err(|e| format!("fsync {}: {e}", log_path.display()))?;
    drop(file);
    sync_dir_durable(&logs_dir)?;

    Ok(FlushOutcome::Written {
        bytes: write_slice.len(),
        rotated,
    })
}

fn unescape_proc_mounts_field(raw: &str) -> String {
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'\\'
            && i + 3 < bytes.len()
            && (b'0'..=b'7').contains(&bytes[i + 1])
            && (b'0'..=b'7').contains(&bytes[i + 2])
            && (b'0'..=b'7').contains(&bytes[i + 3])
        {
            let val =
                ((bytes[i + 1] - b'0') << 6) | ((bytes[i + 2] - b'0') << 3) | (bytes[i + 3] - b'0');
            out.push(val);
            i += 4;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Look up `(device, fstype)` for an exact normalized mountpoint in `/proc/mounts` text.
pub fn parse_proc_mounts_for_target(proc_mounts: &str, target: &Path) -> Option<(String, String)> {
    let norm = target.to_string_lossy();
    let norm = norm.trim_end_matches('/');
    // Iterate in reverse so the most recently mounted entry wins if stacked.
    for line in proc_mounts.lines().rev() {
        let mut fields = line.split_whitespace();
        let Some(dev) = fields.next() else {
            continue;
        };
        let Some(mp) = fields.next() else {
            continue;
        };
        let Some(fstype) = fields.next() else {
            continue;
        };
        let mp_unesc = unescape_proc_mounts_field(mp);
        if mp_unesc.trim_end_matches('/') == norm {
            return Some((unescape_proc_mounts_field(dev), fstype.to_string()));
        }
    }
    None
}

/// Collect all mounted block device paths listed in `/proc/mounts` text.
pub fn mounted_devices_from_proc_mounts(proc_mounts: &str) -> Vec<String> {
    let mut out = Vec::new();
    for line in proc_mounts.lines() {
        if let Some(dev) = line.split_whitespace().next() {
            if dev.starts_with("/dev/") {
                let unesc = unescape_proc_mounts_field(dev);
                if !out.contains(&unesc) {
                    out.push(unesc);
                }
            }
        }
    }
    out
}

/// Returns `true` iff `dev` is a removable SCSI USB/SD device path (`/dev/sd[a-z]+...`) and
/// strictly NEVER internal eMMC (`/dev/mmcblk*`) or NAND (`/dev/ffx*`).
pub fn is_removable_sd_dev_path(dev: &str) -> bool {
    let Some(name) = dev.strip_prefix("/dev/") else {
        return false;
    };
    if !name.starts_with("sd") || name.len() < 3 || name.len() > 6 {
        return false;
    }
    let bytes = name.as_bytes();
    bytes[2].is_ascii_lowercase() && bytes[3..].iter().all(|b| b.is_ascii_alphanumeric())
}

/// Flush pending Stage 2 diagnostic log bytes to an already-mounted RO removable FAT32 USB
/// directory (`LiveUsbScanner`'s mount) if and only if regular non-symlink `MZD_DRIVE_DIAG` exists.
pub fn flush_to_existing_ro_mount(mount_dir: &Path) -> Result<FlushOutcome, String> {
    #[cfg(target_os = "linux")]
    {
        super::linux_flush::flush_to_existing_ro_mount_linux(mount_dir)
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = mount_dir;
        Ok(FlushOutcome::NotArmed)
    }
}

/// Periodic or final flush to any unmounted removable FAT32 USB partition carrying a regular
/// non-symlink `MZD_DRIVE_DIAG` marker (strictly zero writes on unarmed sticks, zero eMMC touches).
pub fn flush_to_any_armed_usb_blocking(
    skip_dev: Option<&str>,
    ignored_devs: Option<&mut Vec<String>>,
) -> Result<FlushOutcome, String> {
    #[cfg(target_os = "linux")]
    {
        super::linux_flush::flush_to_any_armed_usb_linux(skip_dev, ignored_devs)
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (skip_dev, ignored_devs);
        Ok(FlushOutcome::NotArmed)
    }
}

/// Final pre-reboot / pre-exit blocking flush: drains all remaining Stage 2 log bytes to any
/// armed removable FAT32 USB stick (`MZD_DRIVE_DIAG`) with `fsync` + `sync` + RCU-safe umount.
/// Best-effort (never blocks reboot on USB errors).
pub fn flush_final_before_reboot_best_effort(existing_ro_mount: Option<(&str, &Path)>) {
    if let Some((dev, mount_dir)) = existing_ro_mount {
        match flush_to_existing_ro_mount(mount_dir) {
            Ok(FlushOutcome::Written { .. }) | Ok(FlushOutcome::NothingToWrite) => return,
            Ok(FlushOutcome::NotArmed) | Err(_) => {
                let _ = flush_to_any_armed_usb_blocking(Some(dev), None);
                return;
            }
        }
    }
    let _ = flush_to_any_armed_usb_blocking(None, None);
}
