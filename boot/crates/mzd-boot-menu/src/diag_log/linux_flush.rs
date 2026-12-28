// SPDX-License-Identifier: GPL-3.0-or-later
//! Linux-only removable FAT32 mount/remount/sync/umount helpers for opt-in Stage 2 diag logging.

use super::{
    flush_bytes_to_armed_mount_root, is_armed_diag_root_ro, is_removable_sd_dev_path, mark_flushed,
    mounted_devices_from_proc_mounts, parse_proc_mounts_for_target, snapshot_pending, FlushOutcome,
};
use crate::hw_linux::{ensure_dev_node_from_sysfs, umount2_rcu_safe, SysfsDevKind, MNT_DETACH};
use std::ffi::{c_char, c_int, c_ulong, c_void, CString};
use std::fs;
use std::path::{Path, PathBuf};
use std::ptr;

const MS_RDONLY: c_ulong = 1;
const MS_NOSUID: c_ulong = 2;
const MS_NODEV: c_ulong = 4;
const MS_NOEXEC: c_ulong = 8;
const MS_REMOUNT: c_ulong = 32;
const MS_NOATIME: c_ulong = 1024;
const ENOENT_ERRNO: i32 = 2;
const EBUSY_ERRNO: i32 = 16;
const EINVAL_ERRNO: i32 = 22;
const DIAG_TEMP_MOUNT_DIR: &str = "/tmp/mzd-boot-diag-usb";

unsafe extern "C" {
    fn mount(
        source: *const c_char,
        target: *const c_char,
        fstype: *const c_char,
        mountflags: c_ulong,
        data: *const c_void,
    ) -> c_int;
    fn sync();
}

fn sync_all() {
    // SAFETY: Standard POSIX/Linux sync(2).
    unsafe {
        sync();
    }
}

fn umount_diag_rcu_safe(mount_dir: &Path) {
    if let Err(err) = umount2_rcu_safe(mount_dir, 0) {
        if !matches!(err.raw_os_error(), Some(ENOENT_ERRNO | EINVAL_ERRNO)) {
            let _ = umount2_rcu_safe(mount_dir, MNT_DETACH);
        }
    }
}

fn remount_vfat(mount_dir: &Path, rw: bool) -> Result<(), String> {
    let ctgt = CString::new(mount_dir.to_string_lossy().as_bytes())
        .map_err(|_| "invalid diag mountpoint path".to_string())?;
    let mut flags = MS_REMOUNT | MS_NOSUID | MS_NODEV | MS_NOEXEC;
    if rw {
        flags |= MS_NOATIME;
    } else {
        flags |= MS_RDONLY;
    }
    // SAFETY: Valid NUL-terminated target mountpoint path with MS_REMOUNT.
    let rc = unsafe { mount(ptr::null(), ctgt.as_ptr(), ptr::null(), flags, ptr::null()) };
    if rc == 0 {
        Ok(())
    } else {
        Err(format!(
            "remount({}, rw={rw}) failed: {}",
            mount_dir.display(),
            std::io::Error::last_os_error()
        ))
    }
}

struct RemountRoGuard<'a> {
    mount_dir: &'a Path,
}

impl Drop for RemountRoGuard<'_> {
    fn drop(&mut self) {
        let _ = remount_vfat(self.mount_dir, false);
        sync_all();
    }
}

struct TempDiagMountGuard<'a> {
    mount_dir: &'a Path,
    remounted_rw: bool,
}

impl Drop for TempDiagMountGuard<'_> {
    fn drop(&mut self) {
        if self.remounted_rw {
            let _ = remount_vfat(self.mount_dir, false);
            sync_all();
        }
        umount_diag_rcu_safe(self.mount_dir);
        if self.remounted_rw {
            sync_all();
        }
    }
}

fn list_removable_usb_parts_linux() -> Vec<String> {
    let mut parts = Vec::new();
    let Ok(rd) = fs::read_dir("/sys/block") else {
        return parts;
    };
    let mut disks: Vec<String> = rd
        .flatten()
        .filter_map(|e| e.file_name().into_string().ok())
        .filter(|n| n.starts_with("sd") && n.len() <= 4)
        .collect();
    disks.sort();
    for disk in disks {
        let removable = fs::read_to_string(format!("/sys/block/{disk}/removable"))
            .map(|s| s.trim() == "1")
            .unwrap_or(false);
        if !removable {
            continue;
        }
        let size_sectors = fs::read_to_string(format!("/sys/block/{disk}/size"))
            .ok()
            .and_then(|s| s.trim().parse::<u64>().ok())
            .unwrap_or(0);
        if size_sectors == 0 {
            continue;
        }
        let mut found_part = false;
        for p in 1..=4u8 {
            let cand = format!("/dev/{disk}{p}");
            let sysfs_dev = format!("/sys/block/{disk}/{disk}{p}/dev");
            if ensure_dev_node_from_sysfs(
                Path::new(&cand),
                Path::new(&sysfs_dev),
                SysfsDevKind::Block,
            )
            .unwrap_or(false)
            {
                parts.push(cand);
                found_part = true;
            }
        }
        if !found_part {
            let whole = format!("/dev/{disk}");
            let sysfs_dev = format!("/sys/block/{disk}/dev");
            if ensure_dev_node_from_sysfs(
                Path::new(&whole),
                Path::new(&sysfs_dev),
                SysfsDevKind::Block,
            )
            .unwrap_or(false)
            {
                parts.push(whole);
            }
        }
    }
    parts
}

fn prepare_temp_diag_mount_dir() -> Result<PathBuf, String> {
    let dir = PathBuf::from(DIAG_TEMP_MOUNT_DIR);
    if let Ok(m) = fs::symlink_metadata(&dir) {
        if m.file_type().is_symlink() || !m.file_type().is_dir() {
            return Err(format!(
                "refusing non-directory or symlink {}",
                dir.display()
            ));
        }
        return Ok(dir);
    }
    fs::create_dir_all(&dir).map_err(|e| format!("mkdir {}: {e}", dir.display()))?;
    Ok(dir)
}

/// Flush pending Stage 2 log bytes to an already-mounted RO `vfat` removable USB directory
/// (such as `LiveUsbScanner`'s `/tmp/mzd-boot-usb`).
///
/// Strictly checks RO `MZD_DRIVE_DIAG` BEFORE any remount so unarmed sticks suffer ZERO
/// remounts and ZERO writes.
pub(super) fn flush_to_existing_ro_mount_linux(mount_dir: &Path) -> Result<FlushOutcome, String> {
    if !is_armed_diag_root_ro(mount_dir) {
        return Ok(FlushOutcome::NotArmed);
    }
    let Some(snap) = snapshot_pending() else {
        return Ok(FlushOutcome::NothingToWrite);
    };
    let proc_mounts =
        fs::read_to_string("/proc/mounts").map_err(|e| format!("read /proc/mounts: {e}"))?;
    let Some((dev, fstype)) = parse_proc_mounts_for_target(&proc_mounts, mount_dir) else {
        return Ok(FlushOutcome::NotArmed);
    };
    if !is_removable_sd_dev_path(&dev) || fstype != "vfat" {
        return Ok(FlushOutcome::NotArmed);
    }

    remount_vfat(mount_dir, true)?;
    let _ro_guard = RemountRoGuard { mount_dir };
    let res = flush_bytes_to_armed_mount_root(mount_dir, &snap.bytes)?;
    if matches!(res, FlushOutcome::Written { .. }) {
        mark_flushed(snap.end_offset, snap.dropped_reported);
    }
    Ok(res)
}

/// Scan unmounted removable FAT32 USB partitions (`/dev/sd*`, strictly never eMMC/NAND),
/// mount strictly RO to check for regular non-symlink `MZD_DRIVE_DIAG`, and ONLY if armed,
/// remount RW -> append pending bytes -> `fsync` + `sync` -> remount RO -> RCU-safe umount.
///
/// When `ignored_devs` is provided (periodic menu flush), unarmed/non-vfat devices are
/// recorded so they are never re-mounted on subsequent 5 s ticks until replugged.
pub(super) fn flush_to_any_armed_usb_linux(
    skip_dev: Option<&str>,
    mut ignored_devs: Option<&mut Vec<String>>,
) -> Result<FlushOutcome, String> {
    let Some(snap) = snapshot_pending() else {
        return Ok(FlushOutcome::NothingToWrite);
    };
    let parts = list_removable_usb_parts_linux();
    if let Some(ref mut ignored) = ignored_devs {
        ignored.retain(|d| parts.contains(d));
    }
    if parts.is_empty() {
        return Ok(FlushOutcome::NotArmed);
    }

    let proc_mounts = fs::read_to_string("/proc/mounts").unwrap_or_default();
    let mounted_devs = mounted_devices_from_proc_mounts(&proc_mounts);
    let mount_dir = prepare_temp_diag_mount_dir()?;
    let ctgt = CString::new(mount_dir.to_string_lossy().as_bytes())
        .map_err(|_| "invalid diag temp mount dir".to_string())?;
    let cfs = CString::new("vfat").unwrap();

    for dev in parts {
        if !is_removable_sd_dev_path(&dev) {
            continue;
        }
        if skip_dev == Some(dev.as_str()) {
            continue;
        }
        if let Some(ref ignored) = ignored_devs {
            if ignored.contains(&dev) {
                continue;
            }
        }
        if mounted_devs.iter().any(|m| m == &dev) {
            continue;
        }
        let Ok(csrc) = CString::new(dev.as_bytes()) else {
            continue;
        };
        // Mount strictly RO first so unarmed USB drives experience ZERO writes!
        // SAFETY: Valid NUL-terminated CStrings; strictly read-only mount flags.
        let rc = unsafe {
            mount(
                csrc.as_ptr(),
                ctgt.as_ptr(),
                cfs.as_ptr(),
                MS_RDONLY | MS_NOSUID | MS_NODEV | MS_NOEXEC,
                ptr::null(),
            )
        };
        if rc != 0 {
            // Never permanently blacklist a transiently busy device (EBUSY).
            if std::io::Error::last_os_error().raw_os_error() != Some(EBUSY_ERRNO) {
                if let Some(ref mut ignored) = ignored_devs {
                    ignored.push(dev);
                }
            }
            continue;
        }

        let mut guard = TempDiagMountGuard {
            mount_dir: &mount_dir,
            remounted_rw: false,
        };
        if !is_armed_diag_root_ro(&mount_dir) {
            if let Some(ref mut ignored) = ignored_devs {
                ignored.push(dev);
            }
            drop(guard);
            continue;
        }

        if remount_vfat(&mount_dir, true).is_err() {
            drop(guard);
            continue;
        }
        guard.remounted_rw = true;
        let res = flush_bytes_to_armed_mount_root(&mount_dir, &snap.bytes);
        drop(guard);
        match res {
            Ok(FlushOutcome::Written { bytes, rotated }) => {
                mark_flushed(snap.end_offset, snap.dropped_reported);
                return Ok(FlushOutcome::Written { bytes, rotated });
            }
            Ok(_) => continue,
            Err(e) => return Err(e),
        }
    }
    Ok(FlushOutcome::NotArmed)
}
