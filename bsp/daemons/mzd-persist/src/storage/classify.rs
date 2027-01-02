// SPDX-License-Identifier: GPL-3.0-or-later
//! `/proc/mounts` parsing, mountpoint lookup, and zero-brick internal-flash vs removable classification.

use super::{DeviceSafety, MountEntry, StorageError, SysBlockInfo};
use std::fs::{self, OpenOptions};
use std::io::Read;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

/// Standard ZIP local file header magic (`PK\x03\x04`) identifying a `.mzd` OS bundle.
pub const MZD_BUNDLE_ZIP_MAGIC: [u8; 4] = [0x50, 0x4B, 0x03, 0x04];

/// Parse `/proc/mounts` contents into structured entries (unescaping `\040`, `\011`, `\012`, `\134`).
pub fn parse_proc_mounts(content: &str) -> Vec<MountEntry> {
    let mut out = Vec::new();
    for line in content.lines() {
        let mut fields = line.split_whitespace();
        let Some(dev) = fields.next() else { continue };
        let Some(mp) = fields.next() else { continue };
        let Some(fs) = fields.next() else { continue };
        let Some(opts) = fields.next() else { continue };
        let read_only = opts.split(',').any(|o| o == "ro");
        out.push(MountEntry {
            device: unescape_mount_field(dev),
            mount_point: PathBuf::from(unescape_mount_field(mp)),
            fstype: fs.to_string(),
            read_only,
            options: opts.to_string(),
        });
    }
    out
}

fn unescape_mount_field(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = String::with_capacity(s.len());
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
        let ch = s[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

/// Find the active mount entry owning `path` (deepest mountpoint wins; later shadowed entry wins).
pub fn find_mount_for_path<'a>(mounts: &'a [MountEntry], path: &Path) -> Option<&'a MountEntry> {
    let mut best: Option<(usize, &'a MountEntry)> = None;
    for m in mounts {
        if path == m.mount_point || path.starts_with(&m.mount_point) {
            let depth = m.mount_point.components().count();
            match best {
                Some((best_depth, _)) if depth < best_depth => {}
                _ => best = Some((depth, m)),
            }
        }
    }
    best.map(|(_, entry)| entry)
}

#[cfg(target_os = "linux")]
pub(super) fn find_mount_for_canonical_path<'a>(
    mounts: &'a [MountEntry],
    canon_path: &Path,
) -> Option<&'a MountEntry> {
    find_mount_for_path(mounts, canon_path)
}

#[cfg(not(target_os = "linux"))]
pub(super) fn find_mount_for_canonical_path<'a>(
    mounts: &'a [MountEntry],
    canon_path: &Path,
) -> Option<&'a MountEntry> {
    if let Some(m) = find_mount_for_path(mounts, canon_path) {
        return Some(m);
    }
    // On macOS test hosts, `TempDir` lives under `/var/folders/...` which canonicalizes to
    // `/private/var/folders/...`; normalize trusted mock mountpoints for lookup only.
    let mut best: Option<(usize, &'a MountEntry)> = None;
    for m in mounts {
        let cmp_mp = fs::canonicalize(&m.mount_point).unwrap_or_else(|_| m.mount_point.clone());
        if canon_path == cmp_mp || canon_path.starts_with(&cmp_mp) {
            let depth = cmp_mp.components().count();
            match best {
                Some((best_depth, _)) if depth < best_depth => {}
                _ => best = Some((depth, m)),
            }
        }
    }
    best.map(|(_, entry)| entry)
}

/// Derive the Linux `/sys/block/<base>` device name from `/dev/sda4`, `/dev/mmcblk0p4`, etc.
pub fn base_block_device(device: &str) -> Option<String> {
    let name = device.strip_prefix("/dev/").unwrap_or(device);
    if name.is_empty() || name.contains('/') {
        return None;
    }
    if name.starts_with("mmcblk") || name.starts_with("nvme") {
        // e.g. mmcblk0p4 -> mmcblk0
        if let Some(pos) = name.rfind('p') {
            let suffix = &name[pos + 1..];
            if !suffix.is_empty() && suffix.bytes().all(|b| b.is_ascii_digit()) {
                return Some(name[..pos].to_string());
            }
        }
        return Some(name.to_string());
    }
    let trimmed = name.trim_end_matches(|c: char| c.is_ascii_digit());
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_string())
    }
}

/// Strictly classify whether `(device, fstype, sys_info)` is safe removable storage.
///
/// Enforces Mazda Gen-1 zero-brick locks:
/// - Internal NOR (`ecspi1`/`2008000`), NAND (`gpmi`/`00112000`/`112000.nand`/`112000.gpmi`/`mtd`/`ubi`/`ffx`),
///   eMMC (`usdhc3`/`2198000.mmc`, `usdhc4`/`219c000`, `device/type == "MMC"`), and eFuses (`ocotp`)
///   are unconditionally forbidden.
/// - `sys.sysfs_target` MUST be `Some(...)` before returning `SafeRemovable` (fail closed).
/// - `mmcblk*` is allowed ONLY if `removable == Some(true)`, `device_type == Some("SD")`, and
///   `sysfs_target` excludes forbidden controllers.
pub fn classify_device(device: &str, fstype: &str, sys: &SysBlockInfo) -> DeviceSafety {
    let fs_lower = fstype.to_ascii_lowercase();
    if matches!(
        fs_lower.as_str(),
        "tmpfs"
            | "ramfs"
            | "rootfs"
            | "devtmpfs"
            | "proc"
            | "sysfs"
            | "debugfs"
            | "overlay"
            | "squashfs"
            | "cgroup"
            | "cgroup2"
    ) || matches!(device, "none" | "tmpfs" | "rootfs" | "ramfs" | "devtmpfs")
    {
        return DeviceSafety::VolatileRam(format!("{device} ({fstype})"));
    }

    let dev_name = device.strip_prefix("/dev/").unwrap_or(device);
    let dev_lower = dev_name.to_ascii_lowercase();

    // Hard blocklist for internal flash, MTD, NAND, UBI, FlashFX, eMMC boot/RPMB partitions.
    for forbidden in ["mtd", "ubi", "ffx", "loop", "zram", "ram"] {
        if dev_lower.starts_with(forbidden) {
            return DeviceSafety::ForbiddenInternalFlash(format!(
                "device `{device}` matches internal/forbidden class `{forbidden}*`"
            ));
        }
    }
    if dev_lower.contains("boot0") || dev_lower.contains("boot1") || dev_lower.contains("rpmb") {
        return DeviceSafety::ForbiddenInternalFlash(format!(
            "device `{device}` is an eMMC hardware boot/RPMB partition"
        ));
    }

    // Hard blocklist on sysfs controller paths matching Mazda Gen-1 internal flash controllers.
    if let Some(ref target) = sys.sysfs_target {
        let t_low = target.to_ascii_lowercase();
        for forbidden_ctrl in [
            "2198000", // i.MX6 usdhc3 internal MMC04G eMMC
            "usdhc3",
            "219c000", // i.MX6 usdhc4
            "usdhc4",
            "00112000",    // i.MX6 gpmi NAND (legacy DT address)
            "112000.nand", // mainline Linux i.MX6Q DT `112000.nand-controller`
            "112000.gpmi",
            "gpmi",
            "2008000", // i.MX6 ecspi1 NOR flash
            "ecspi1",
            "21bc000", // i.MX6 ocotp eFuses
            "ocotp",
        ] {
            if t_low.contains(forbidden_ctrl) {
                return DeviceSafety::ForbiddenInternalFlash(format!(
                    "device `{device}` resolves to forbidden internal controller ({target})"
                ));
            }
        }
    }

    let Some(ref sysfs_target) = sys.sysfs_target else {
        // Fail closed when sysfs controller path cannot be resolved.
        if dev_lower.starts_with("mmcblk") && sys.removable != Some(true) {
            return DeviceSafety::ForbiddenInternalFlash(format!(
                "non-removable MMC device `{device}` treated as internal eMMC"
            ));
        }
        return DeviceSafety::Unverified(format!(
            "device `{device}` has no verified /sys/block controller path"
        ));
    };

    let is_usb_bus = sysfs_target.to_ascii_lowercase().contains("/usb");

    // Removable USB mass-storage / USB SD card reader (Mazda Gen-1 usbh1 0424:4040 -> /dev/sd*).
    if dev_lower.starts_with("sd") {
        if sys.removable == Some(true) || is_usb_bus {
            return DeviceSafety::SafeRemovable;
        }
        return DeviceSafety::Unverified(format!(
            "SCSI device `{device}` is neither flagged removable nor on a USB bus"
        ));
    }

    // External SD card on mmcblk (ONLY if explicitly removable, device/type == "SD", and outside usdhc3/4).
    if dev_lower.starts_with("mmcblk") {
        if sys.removable != Some(true) {
            return DeviceSafety::ForbiddenInternalFlash(format!(
                "non-removable MMC device `{device}` treated as internal eMMC"
            ));
        }
        match sys.device_type.as_deref() {
            Some("SD") => return DeviceSafety::SafeRemovable,
            Some("MMC") => {
                return DeviceSafety::ForbiddenInternalFlash(format!(
                    "MMC/eMMC card type (`device/type == MMC`) rejected on `{device}`"
                ));
            }
            Some(other) => {
                return DeviceSafety::Unverified(format!(
                    "MMC device `{device}` has unexpected device/type `{other}` (expected `SD`)"
                ));
            }
            None => {
                return DeviceSafety::Unverified(format!(
                    "MMC device `{device}` missing /sys/block/<dev>/device/type (`SD` required)"
                ));
            }
        }
    }

    DeviceSafety::Unverified(format!("unrecognized device `{device}` ({fstype})"))
}

/// Returns `true` if `mount_point` appears to be an OS-bundle boot partition (contains a
/// regular non-symlink non-dot `*.mzd` archive starting with ZIP magic `PK\x03\x04`).
pub fn is_cmu_boot_partition(mount_point: &Path) -> bool {
    let Ok(entries) = fs::read_dir(mount_point) else {
        return false;
    };
    for entry in entries.flatten() {
        let fname = entry.file_name();
        let Some(name_str) = fname.to_str() else {
            continue;
        };
        if name_str.starts_with('.') {
            continue;
        }
        let is_mzd = Path::new(name_str)
            .extension()
            .and_then(|s| s.to_str())
            .is_some_and(|ext| ext.eq_ignore_ascii_case("mzd"));
        if !is_mzd {
            continue;
        }
        let Ok(mut f) = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC)
            .open(entry.path())
        else {
            continue;
        };
        let Ok(meta) = f.metadata() else {
            continue;
        };
        if !meta.file_type().is_file() || meta.len() < 4 {
            continue;
        }
        let mut magic = [0u8; 4];
        if f.read_exact(&mut magic).is_ok() && magic == MZD_BUNDLE_ZIP_MAGIC {
            return true;
        }
    }
    false
}

/// Verify on-disk mountpoint boundary via `stat(mp).st_dev != stat(mp/..).st_dev` (rejecting symlinks and `/`).
pub fn verify_mount_boundary_stat(mount_point: &Path) -> Result<u64, StorageError> {
    let mp_meta = fs::symlink_metadata(mount_point).map_err(|e| {
        StorageError::MountFailed(format!("stat mountpoint {}: {e}", mount_point.display()))
    })?;
    if mp_meta.file_type().is_symlink() {
        return Err(StorageError::ForbiddenDevice(format!(
            "mountpoint {} is a symlink",
            mount_point.display()
        )));
    }
    if !mp_meta.file_type().is_dir() {
        return Err(StorageError::MountFailed(format!(
            "mountpoint {} is not a directory",
            mount_point.display()
        )));
    }
    if mount_point == Path::new("/") {
        return Err(StorageError::ForbiddenDevice(
            "root filesystem `/` is never a valid removable mountpoint".to_string(),
        ));
    }
    let Some(parent) = mount_point.parent() else {
        return Err(StorageError::ForbiddenDevice(format!(
            "mountpoint {} has no parent directory",
            mount_point.display()
        )));
    };
    let parent_meta = fs::metadata(parent).map_err(|e| {
        StorageError::MountFailed(format!("stat parent of {}: {e}", mount_point.display()))
    })?;
    if mp_meta.dev() == parent_meta.dev() {
        return Err(StorageError::MountFailed(format!(
            "{} is not an active mountpoint (st_dev {} == parent st_dev)",
            mount_point.display(),
            mp_meta.dev()
        )));
    }
    Ok(mp_meta.dev())
}
