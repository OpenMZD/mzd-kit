// SPDX-License-Identifier: GPL-3.0-or-later
//! Sysfs device-node materialization (`CONFIG_DEVTMPFS=n`) and removable-media detection.

#![forbid(unsafe_code)]

use std::path::Path;
use std::time::Duration;

#[cfg(target_os = "linux")]
use std::path::PathBuf;

/// Linux device node kind for `CONFIG_DEVTMPFS=n` `SYS_mknodat` materialization.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SysfsDevKind {
    Block,
    Char,
}

impl SysfsDevKind {
    pub(super) fn label(self) -> &'static str {
        match self {
            Self::Block => "block",
            Self::Char => "char",
        }
    }
}

/// Parse a Linux sysfs `dev` attribute (`"<major>:<minor>\n"`) into validated `(major, minor)`.
/// Enforces Linux 12-bit major (`1..=4095`) and 20-bit minor (`0..=1_048_575`) bounds.
pub fn parse_sysfs_dev_major_minor(raw: &str) -> Result<(u32, u32), String> {
    let trimmed = raw.trim();
    let (maj_s, min_s) = trimmed
        .split_once(':')
        .ok_or_else(|| format!("malformed sysfs dev string {trimmed:?} (expected major:minor)"))?;
    let major = maj_s
        .parse::<u32>()
        .map_err(|e| format!("invalid sysfs major {maj_s:?}: {e}"))?;
    let minor = min_s
        .parse::<u32>()
        .map_err(|e| format!("invalid sysfs minor {min_s:?}: {e}"))?;
    if major == 0 || major > 0x0fff {
        return Err(format!("sysfs dev major {major} outside 1..=4095"));
    }
    if minor > 0x000f_ffff {
        return Err(format!("sysfs dev minor {minor} outside 0..=1048575"));
    }
    Ok((major, minor))
}

/// Encode `(major, minor)` into Linux kernel `dev_t` format (`<linux/kdev_t.h>` `new_encode_dev` /
/// glibc `makedev` for 12-bit major and 20-bit minor).
pub fn encode_linux_dev(major: u32, minor: u32) -> u64 {
    let maj = u64::from(major & 0x0fff);
    let min_lo = u64::from(minor & 0xff);
    let min_hi = u64::from(minor & !0xff);
    min_lo | (maj << 8) | (min_hi << 12)
}

/// Ensure `dev_path` exists as a verified non-symlink block or char device matching explicit
/// `(major, minor)`. Shared by [`ensure_dev_node_from_sysfs`] and early PID-1 `/dev/console`
/// (`5:1`) bring-up before `/sys` is mounted.
pub fn ensure_dev_node_major_minor(
    dev_path: &Path,
    kind: SysfsDevKind,
    major: u32,
    minor: u32,
) -> Result<(), String> {
    if major == 0 || major > 0x0fff {
        return Err(format!("sysfs dev major {major} outside 1..=4095"));
    }
    if minor > 0x000f_ffff {
        return Err(format!("sysfs dev minor {minor} outside 0..=1048575"));
    }
    let expected_dev = encode_linux_dev(major, minor);
    let kind_lbl = kind.label();

    match std::fs::symlink_metadata(dev_path) {
        Ok(meta) => {
            if meta.file_type().is_symlink() {
                return Err(format!(
                    "refusing symlinked {kind_lbl} device {}",
                    dev_path.display()
                ));
            }
            #[cfg(unix)]
            {
                use std::os::unix::fs::{FileTypeExt, MetadataExt};
                let matches_kind = match kind {
                    SysfsDevKind::Block => meta.file_type().is_block_device(),
                    SysfsDevKind::Char => meta.file_type().is_char_device(),
                };
                if !matches_kind {
                    return Err(format!(
                        "{} exists but is not a {kind_lbl} device",
                        dev_path.display()
                    ));
                }
                if meta.rdev() == expected_dev {
                    return Ok(());
                }
                #[cfg(target_os = "linux")]
                {
                    // Stale CONFIG_DEVTMPFS=n node from a previous hotplug: replace cleanly.
                    std::fs::remove_file(dev_path).map_err(|e| {
                        format!(
                            "remove stale {kind_lbl} node {} (rdev={:#x}, want {major}:{minor}): {e}",
                            dev_path.display(),
                            meta.rdev()
                        )
                    })?;
                }
                #[cfg(not(target_os = "linux"))]
                {
                    return Err(format!(
                        "stale {kind_lbl} node {} (rdev={:#x}, want {major}:{minor}) requires Linux mknodat",
                        dev_path.display(),
                        meta.rdev()
                    ));
                }
            }
            #[cfg(not(unix))]
            {
                return Err(format!(
                    "{} exists but device nodes require Linux",
                    dev_path.display()
                ));
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => {
            return Err(format!("stat {}: {e}", dev_path.display()));
        }
    }

    #[cfg(target_os = "linux")]
    {
        super::linux_ffi::mknodat_and_verify(dev_path, kind, major, minor, expected_dev)?;
        Ok(())
    }
    #[cfg(not(target_os = "linux"))]
    {
        Err(format!(
            "mknodat({}, {kind_lbl} {major}:{minor}) requires Linux",
            dev_path.display()
        ))
    }
}

/// Ensure `dev_path` exists as a verified non-symlink block or char device matching the
/// `major:minor` published in `sysfs_dev_path`.
///
/// Single source of truth shared across `LiveUsbScanner` and Stock `3.0.35` Stage 2 PID-1
/// (`option-a2-ffx00`):
/// - Returns `Ok(false)` when `sysfs_dev_path` does not exist (device/partition absent).
/// - On `CONFIG_DEVTMPFS=y` (Linux 7), verifies non-symlink + exact device kind + exact `rdev`
///   and returns `Ok(true)` with zero `mknodat` syscalls.
/// - On Stock `3.0.35` (`CONFIG_DEVTMPFS=n`, no `udev` in Stage 2 PID 1), materializes missing
///   nodes via `SYS_mknodat(AT_FDCWD, path, S_IFBLK|S_IFCHR | 0o600, dev)` and refreshes stale
///   `rdev` nodes on hotplug replug.
/// - Fails closed (`Err`) on symlinks, wrong-type squatters (regular file or char-vs-block
///   mismatch), malformed sysfs, or `mknodat`/`remove_file` errors.
pub fn ensure_dev_node_from_sysfs(
    dev_path: &Path,
    sysfs_dev_path: &Path,
    kind: SysfsDevKind,
) -> Result<bool, String> {
    let raw = match std::fs::read_to_string(sysfs_dev_path) {
        Ok(s) => s,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(e) => {
            return Err(format!("read {}: {e}", sysfs_dev_path.display()));
        }
    };
    let (major, minor) = parse_sysfs_dev_major_minor(&raw)?;
    ensure_dev_node_major_minor(dev_path, kind, major, minor)?;
    Ok(true)
}

/// Poll [`ensure_dev_node_from_sysfs`] up to `attempts` times (sleeping `delay` between
/// `Ok(false)` polls while the kernel probes the driver) until `dev_path` exists and matches
/// `sysfs_dev_path`. Fails fast on the first `Err` (symlink, squatter, malformed sysfs, or
/// `mknodat` failure).
pub fn wait_dev_node_from_sysfs(
    dev_path: &Path,
    sysfs_dev_path: &Path,
    kind: SysfsDevKind,
    attempts: usize,
    delay: Duration,
) -> Result<bool, String> {
    for attempt in 0..attempts {
        if ensure_dev_node_from_sysfs(dev_path, sysfs_dev_path, kind)? {
            return Ok(true);
        }
        if attempt + 1 < attempts && !delay.is_zero() {
            std::thread::sleep(delay);
        }
    }
    Ok(false)
}

/// Extract base removable SCSI disk name (`"sda"`, `"sdb"`, ...) from a block device path
/// like `"/dev/sda1"` or `"/dev/sdb"` so `/sys/block/<disk>` unplug polling works reliably.
pub fn block_disk_name_from_dev_path(dev: &Path) -> Option<String> {
    let name = dev.file_name()?.to_str()?;
    if !name.starts_with("sd") {
        return None;
    }
    let disk: String = name
        .chars()
        .take_while(|c| c.is_ascii_alphabetic())
        .collect();
    if disk.starts_with("sd") && disk.len() >= 3 && disk.len() <= 4 {
        Some(disk)
    } else {
        None
    }
}

#[cfg(target_os = "linux")]
pub(super) fn is_media_absent_open_errno(errno: Option<i32>) -> bool {
    // Linux asm-generic errno values (identical on ARM32/AArch64/x86_64):
    // ENOENT=2, ENXIO=6, ENODEV=19, ENOMEDIUM=123
    matches!(errno, Some(2 | 6 | 19 | 123))
}

#[cfg(target_os = "linux")]
fn is_valid_sd_disk_name(disk: &str) -> bool {
    disk.starts_with("sd")
        && (3..=4).contains(&disk.len())
        && disk[2..].bytes().all(|b| b.is_ascii_lowercase())
}

#[cfg(target_os = "linux")]
fn is_removable_sd_sysfs(disk_sysfs: &Path) -> bool {
    std::fs::read_to_string(disk_sysfs.join("removable"))
        .map(|s| s.trim() == "1")
        .unwrap_or(false)
}

#[cfg(target_os = "linux")]
fn probe_linux_removable_disk_media_absent(disk_sysfs: &Path) -> bool {
    use super::linux_ffi::{O_CLOEXEC, O_NOFOLLOW};
    use std::os::unix::fs::OpenOptionsExt;

    if disk_sysfs.parent() != Some(Path::new("/sys/block")) {
        return false;
    }
    let Some(disk) = disk_sysfs.file_name().and_then(|n| n.to_str()) else {
        return false;
    };
    if !is_valid_sd_disk_name(disk) || !is_removable_sd_sysfs(disk_sysfs) {
        return false;
    }
    let dev_path = PathBuf::from(format!("/dev/{disk}"));
    match ensure_dev_node_from_sysfs(&dev_path, &disk_sysfs.join("dev"), SysfsDevKind::Block) {
        Ok(false) => return true,
        Err(_) => return false,
        Ok(true) => {}
    }
    // Open O_RDONLY without O_NONBLOCK so Linux 3.0.35 `sd_open()` runs `check_disk_change()` ->
    // SCSI `TEST UNIT READY` -> `-ENOMEDIUM` (and updates `/sys/block/<disk>/size` to `0`) even
    // when `events_dfl_poll_msecs == 0` and no `udevd` runs in Stage 2 PID-1.
    let mut opts = std::fs::OpenOptions::new();
    opts.read(true).custom_flags(O_NOFOLLOW | O_CLOEXEC);
    match opts.open(&dev_path) {
        Ok(_) => false,
        Err(e) => is_media_absent_open_errno(e.raw_os_error()),
    }
}

/// True when a removable block device's sysfs directory no longer exists (USB stick unplugged),
/// its `/sys/block/<disk>/size` reads `0` (SD card ejected from Mazda Connect's permanently
/// attached internal `Generic Ultra HS-COMBO` USB card reader, where `/sys/block/sda` stays
/// present forever), or a live Linux `O_RDONLY` open on `/dev/<disk>` reports `-ENOMEDIUM` /
/// `-ENXIO` / `-ENODEV` (forcing `sd_open() -> check_disk_change()` under Stock `3.0.35` PID-1
/// where `events_dfl_poll_msecs == 0` and no `udevd` is running).
pub fn is_removable_disk_sysfs_absent_or_empty(disk_sysfs: &Path) -> bool {
    if !disk_sysfs.exists() {
        return true;
    }
    match std::fs::read_to_string(disk_sysfs.join("size")) {
        Ok(s) if s.trim().parse::<u64>().ok() == Some(0) => return true,
        // If `size` vanished mid-hotplug unplug, treat as removed!
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return true,
        Err(_) => return false,
        Ok(_) => {}
    }
    #[cfg(target_os = "linux")]
    {
        probe_linux_removable_disk_media_absent(disk_sysfs)
    }
    #[cfg(not(target_os = "linux"))]
    {
        false
    }
}

/// Testable sysfs root variant of [`is_removable_disk_absent_or_empty`].
pub fn is_removable_disk_absent_or_empty_at(sys_block_root: &Path, disk: &str) -> bool {
    is_removable_disk_sysfs_absent_or_empty(&sys_block_root.join(disk))
}

/// True when `/sys/block/<disk>` is absent (USB stick pulled) OR `/sys/block/<disk>/size` is `0`
/// (SD card ejected from a permanent USB card reader such as Mazda's `Generic Ultra HS-COMBO`).
pub fn is_removable_disk_absent_or_empty(disk: &str) -> bool {
    is_removable_disk_absent_or_empty_at(Path::new("/sys/block"), disk)
}

/// Actively probe a `size == 0` removable SCSI card reader (such as Mazda Connect's internal
/// `clarion Ultra HS-COMBO` `0424:4040`) once via non-blocking `O_RDONLY` open on `/dev/<disk>`.
///
/// On Stock Linux `3.0.35` (`CONFIG_DEVTMPFS=n`, `events_dfl_poll_msecs == 0`, no `udevd`), a
/// hot-inserted SD card can remain invisible at `size == 0` until `sd_open()` runs
/// `check_disk_change()` -> `sd_revalidate_disk()` -> `rescan_partitions()`. Returns the
/// refreshed `/sys/block/<disk>/size` sector count.
pub fn probe_empty_removable_scsi_disk(disk: &str) -> u64 {
    #[cfg(target_os = "linux")]
    {
        use super::linux_ffi::{O_CLOEXEC, O_NOFOLLOW, O_NONBLOCK};
        use std::os::unix::fs::OpenOptionsExt;

        let disk_sysfs = PathBuf::from(format!("/sys/block/{disk}"));
        if !is_valid_sd_disk_name(disk) || !is_removable_sd_sysfs(&disk_sysfs) {
            return 0;
        }
        let dev_path = PathBuf::from(format!("/dev/{disk}"));
        if ensure_dev_node_from_sysfs(&dev_path, &disk_sysfs.join("dev"), SysfsDevKind::Block)
            .unwrap_or(false)
        {
            let mut opts = std::fs::OpenOptions::new();
            opts.read(true)
                .custom_flags(O_NONBLOCK | O_NOFOLLOW | O_CLOEXEC);
            let _ = opts.open(&dev_path);
        }
        std::fs::read_to_string(disk_sysfs.join("size"))
            .ok()
            .and_then(|s| s.trim().parse::<u64>().ok())
            .unwrap_or(0)
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = disk;
        0
    }
}

/// Discover and materialize block nodes for removable SCSI USB/SD partitions (`/dev/sd*`,
/// strictly never `mmcblk*`/`ffx*`). Single source of truth shared by `LiveUsbScanner` and
/// `diag_log::linux_flush`.
#[cfg(target_os = "linux")]
pub(crate) fn list_removable_usb_parts(probe_empty_readers: bool) -> Vec<String> {
    let mut parts = Vec::new();
    let Ok(rd) = std::fs::read_dir("/sys/block") else {
        return parts;
    };
    let mut disks: Vec<String> = rd
        .flatten()
        .filter_map(|e| e.file_name().into_string().ok())
        .filter(|n| is_valid_sd_disk_name(n))
        .collect();
    disks.sort();
    for disk in disks {
        let disk_sysfs = PathBuf::from(format!("/sys/block/{disk}"));
        if !is_removable_sd_sysfs(&disk_sysfs) {
            continue;
        }
        let mut size_sectors = std::fs::read_to_string(disk_sysfs.join("size"))
            .ok()
            .and_then(|s| s.trim().parse::<u64>().ok())
            .unwrap_or(0);
        if size_sectors == 0 {
            if probe_empty_readers {
                size_sectors = probe_empty_removable_scsi_disk(&disk);
            }
            if size_sectors == 0 {
                continue;
            }
        }
        let mut found_part = false;
        for p in 1..=4u8 {
            let cand = format!("/dev/{disk}{p}");
            let sysfs_dev = format!("/sys/block/{disk}/{disk}{p}/dev");
            match ensure_dev_node_from_sysfs(
                Path::new(&cand),
                Path::new(&sysfs_dev),
                SysfsDevKind::Block,
            ) {
                Ok(true) => {
                    parts.push(cand);
                    found_part = true;
                }
                Ok(false) => {}
                Err(e) => eprintln!("MZD_BOOT_USB_DEV_ERR: {cand}: {e}"),
            }
        }
        if !found_part {
            let whole = format!("/dev/{disk}");
            let sysfs_dev = format!("/sys/block/{disk}/dev");
            match ensure_dev_node_from_sysfs(
                Path::new(&whole),
                Path::new(&sysfs_dev),
                SysfsDevKind::Block,
            ) {
                Ok(true) => parts.push(whole),
                Ok(false) => {}
                Err(e) => eprintln!("MZD_BOOT_USB_DEV_ERR: {whole}: {e}"),
            }
        }
    }
    parts
}
