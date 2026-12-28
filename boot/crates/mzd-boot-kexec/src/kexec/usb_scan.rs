// SPDX-License-Identifier: GPL-3.0-or-later
//! Strictly read-only removable USB block-device discovery and RAII probe mount guard.

#[cfg(not(target_os = "linux"))]
use super::live_usb::InspectedUsb;
#[cfg(not(target_os = "linux"))]
use super::KexecError;

#[cfg(target_os = "linux")]
mod imp {
    use super::super::linux_ffi::sys;
    use super::super::live_usb::{
        inspect_and_verify_usb_dir, is_removable_usb_block_name, select_best_usb_in_pass,
        unescape_proc_mounts_field, usb_parent_disk_name, InspectedUsb,
    };
    use super::super::KexecError;
    use std::collections::HashSet;
    use std::fs;
    use std::path::{Path, PathBuf};
    use std::time::{Duration, Instant};

    fn find_existing_mountpoint(dev_path: &str) -> Option<PathBuf> {
        let mounts = fs::read_to_string("/proc/mounts").ok()?;
        for line in mounts.lines() {
            let mut parts = line.split_whitespace();
            let src = parts.next()?;
            let dst = parts.next()?;
            if src == dev_path {
                return Some(PathBuf::from(unescape_proc_mounts_field(dst)));
            }
        }
        None
    }

    fn is_sysfs_removable(block_name: &str) -> bool {
        let Some(parent) = usb_parent_disk_name(block_name) else {
            return false;
        };
        let rem_path = PathBuf::from("/sys/class/block")
            .join(parent)
            .join("removable");
        match fs::read_to_string(&rem_path) {
            Ok(s) => s.trim() == "1",
            Err(_) => false,
        }
    }

    fn list_removable_usb_candidates() -> Vec<String> {
        let mut parts = Vec::new();
        let mut wholes = Vec::new();
        let Ok(rd) = fs::read_dir("/dev") else {
            return parts;
        };
        for entry in rd.flatten() {
            let name = entry.file_name();
            let Some(s) = name.to_str() else {
                continue;
            };
            if !is_removable_usb_block_name(s) {
                continue;
            }
            if !is_sysfs_removable(s) {
                continue;
            }
            if s.len() > 3 {
                parts.push(s.to_string());
            } else {
                wholes.push(s.to_string());
            }
        }
        parts.sort();
        wholes.sort();
        // Prefer partitioned sticks (sda1, sda2, ...) before superfloppy whole-disk (sda).
        parts.extend(wholes);
        parts
    }

    struct TempRoMount {
        target: PathBuf,
        target_c: Vec<u8>,
    }

    impl TempRoMount {
        fn mount_ro(dev_path: &str, target: &Path) -> Option<Self> {
            use std::os::unix::fs::DirBuilderExt;
            // Refuse any pre-existing symlink or non-directory at mount target before mount(2).
            match fs::symlink_metadata(target) {
                Ok(meta) => {
                    if meta.file_type().is_symlink() || !meta.file_type().is_dir() {
                        return None;
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                    if fs::DirBuilder::new().mode(0o700).create(target).is_err() {
                        return None;
                    }
                }
                Err(_) => return None,
            }
            let mut src_c = dev_path.as_bytes().to_vec();
            src_c.push(0);
            let mut dst_c = target.to_string_lossy().as_bytes().to_vec();
            dst_c.push(0);
            let flags = sys::MS_RDONLY | sys::MS_NOSUID | sys::MS_NODEV | sys::MS_NOEXEC;

            for fstype in [b"vfat\0".as_slice(), b"ext4\0".as_slice()] {
                // SAFETY: `src_c`, `dst_c`, and `fstype` are NUL-terminated byte buffers and
                // `data` is NULL for a strictly read-only mount.
                let rc = unsafe {
                    sys::mount(
                        src_c.as_ptr(),
                        dst_c.as_ptr(),
                        fstype.as_ptr(),
                        flags,
                        core::ptr::null(),
                    )
                };
                if rc == 0 {
                    return Some(Self {
                        target: target.to_path_buf(),
                        target_c: dst_c,
                    });
                }
            }
            let _ = fs::remove_dir(target);
            None
        }
    }

    impl Drop for TempRoMount {
        fn drop(&mut self) {
            // SAFETY: `self.target_c` is a valid NUL-terminated mountpoint path owned by `self`.
            let rc = unsafe { sys::umount2(self.target_c.as_ptr(), 0) };
            if rc != 0 {
                // SAFETY: Same valid NUL-terminated path with `MNT_DETACH` fallback.
                let _ = unsafe { sys::umount2(self.target_c.as_ptr(), sys::MNT_DETACH) };
            }
            let _ = fs::remove_dir(&self.target);
        }
    }

    pub(in super::super) fn scan_removable_usb_devices(
        poll_ms: u64,
    ) -> Result<Option<(String, InspectedUsb)>, KexecError> {
        let deadline = Instant::now() + Duration::from_millis(poll_ms);
        let probe_dir = PathBuf::from(format!("/tmp/mzd-boot-usb-probe-{}", std::process::id()));
        let mut failed_devs: HashSet<String> = HashSet::new();
        let mut last_err: Option<KexecError> = None;

        loop {
            let mut pass_results: Vec<(String, Result<InspectedUsb, KexecError>)> = Vec::new();
            for cand in list_removable_usb_candidates() {
                let dev_path = format!("/dev/{cand}");
                if failed_devs.contains(&dev_path) {
                    continue;
                }
                let inspected = if let Some(existing_mnt) = find_existing_mountpoint(&dev_path) {
                    Some(inspect_and_verify_usb_dir(&existing_mnt))
                } else if let Some(guard) = TempRoMount::mount_ro(&dev_path, &probe_dir) {
                    let res = inspect_and_verify_usb_dir(&guard.target);
                    drop(guard); // ALWAYS unmount BEFORE moving on or kexec!
                    Some(res)
                } else {
                    None
                };
                if let Some(res) = inspected {
                    if res.is_err() {
                        failed_devs.insert(dev_path.clone());
                    }
                    let is_boot_stock = matches!(res, Ok(InspectedUsb::BootStockMarker));
                    pass_results.push((dev_path, res));
                    if is_boot_stock {
                        break;
                    }
                }
            }

            let (selected, pass_err) = select_best_usb_in_pass(pass_results);
            if let Some(found) = selected {
                return Ok(Some(found));
            }
            if let Some(err) = pass_err {
                last_err = Some(err);
            }
            if Instant::now() >= deadline {
                if let Some(err) = last_err {
                    return Err(err);
                }
                return Ok(None);
            }
            std::thread::sleep(Duration::from_millis(100));
        }
    }
}

#[cfg(target_os = "linux")]
pub(super) use imp::scan_removable_usb_devices;

#[cfg(not(target_os = "linux"))]
pub(super) fn scan_removable_usb_devices(
    _poll_ms: u64,
) -> Result<Option<(String, InspectedUsb)>, KexecError> {
    Err(KexecError::UnsupportedHost(
        "--scan-dev requires Linux (use --usb-dir <DIR> on macOS/host)".to_string(),
    ))
}
