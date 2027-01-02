// SPDX-License-Identifier: GPL-3.0-or-later
//! Shared FAT32 cross-process `flock(2)` lock, `/dev/sd*` path validation, RAII mount guard,
//! and Live-USB boot marker verification.

use super::{LEGACY_LIVE_USB_VAULT_CACHE_FILENAME, LIVE_USB_VAULT_CACHE_FILENAME, LiveUsbError};
use crate::integrity::{is_non_posix_chmod_error, open_dir_nofollow, read_regular_bounded};
use crate::storage::{DATA_SUBDIR_NAME, MZD_BUNDLE_ZIP_MAGIC, StorageError, StoragePlatform};
use std::fs::{self, DirBuilder, File, OpenOptions};
use std::io::{self, Read};
use std::os::fd::AsRawFd;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Component, Path, PathBuf};
use std::thread;
use std::time::{Duration, Instant};

// ── Shared Cross-Process Kernel `flock(2)` Lock ──────────────────────────────

/// Exclusive cross-process kernel `flock(2)` guard on `/run/mzd-init/usb-fat32.lock`.
///
/// Released automatically by the kernel on `Drop` or process crash (`SIGKILL`).
pub struct UsbFat32Lock {
    _file: File,
}

impl UsbFat32Lock {
    /// Acquire an exclusive advisory `flock(2)` lock on `lock_path` within `timeout`.
    /// Rejects symlinks and non-regular files at `lock_path`.
    pub fn acquire(lock_path: &Path, timeout: Duration) -> Result<Self, LiveUsbError> {
        if lock_path.as_os_str().is_empty() {
            return Err(LiveUsbError::Validation("empty lock file path".to_string()));
        }
        if let Some(parent) = lock_path.parent()
            && !parent.as_os_str().is_empty()
        {
            if let Ok(meta) = fs::symlink_metadata(parent) {
                if meta.file_type().is_symlink() {
                    return Err(LiveUsbError::SymlinkRejected(parent.to_path_buf()));
                }
            } else {
                fs::create_dir_all(parent).map_err(|e| LiveUsbError::Io {
                    path: parent.to_path_buf(),
                    detail: e.to_string(),
                })?;
            }
        }

        let file = OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
            .open(lock_path)
            .map_err(|e| {
                if e.raw_os_error() == Some(libc::ELOOP) {
                    LiveUsbError::SymlinkRejected(lock_path.to_path_buf())
                } else {
                    LiveUsbError::Io {
                        path: lock_path.to_path_buf(),
                        detail: e.to_string(),
                    }
                }
            })?;
        let meta = file.metadata().map_err(|e| LiveUsbError::Io {
            path: lock_path.to_path_buf(),
            detail: e.to_string(),
        })?;
        if !meta.file_type().is_file() {
            return Err(LiveUsbError::Validation(format!(
                "lock path {} is not a regular file",
                lock_path.display()
            )));
        }

        let fd = file.as_raw_fd();
        let deadline = Instant::now() + timeout;
        loop {
            // SAFETY: `fd` is a valid open file descriptor owned by `file`.
            let rc = unsafe { libc::flock(fd, libc::LOCK_EX | libc::LOCK_NB) };
            if rc == 0 {
                return Ok(Self { _file: file });
            }
            let err = io::Error::last_os_error();
            match err.raw_os_error() {
                Some(code) if code == libc::EINTR => continue,
                Some(code) if code == libc::EWOULDBLOCK || code == libc::EAGAIN => {
                    let now = Instant::now();
                    if now >= deadline {
                        return Err(LiveUsbError::LockTimeout {
                            path: lock_path.to_path_buf(),
                            timeout_ms: timeout.as_millis() as u64,
                        });
                    }
                    let rem = deadline.saturating_duration_since(now);
                    thread::sleep(rem.min(Duration::from_millis(15)));
                }
                _ => {
                    return Err(LiveUsbError::Io {
                        path: lock_path.to_path_buf(),
                        detail: format!("flock(LOCK_EX) failed: {err}"),
                    });
                }
            }
        }
    }
}

// ── Device Path Validation ───────────────────────────────────────────────────

/// Strictly validate that `dev_path` names a removable SCSI/USB disk or partition
/// (`/dev/sd[a-z]` or `/dev/sd[a-z][0-9]+`).
///
/// Unconditionally rejects internal flash/eMMC/MTD/UBI/FlashFX/NVMe/loop/RAM devices,
/// relative paths, traversal segments, and unexpected characters.
pub fn validate_live_usb_device_path(dev_path: &Path) -> Result<String, LiveUsbError> {
    let raw = dev_path.to_str().ok_or_else(|| {
        LiveUsbError::ForbiddenDevice("non-UTF-8 device path rejected".to_string())
    })?;
    let mut comps = dev_path.components();
    match (comps.next(), comps.next(), comps.next(), comps.next()) {
        (
            Some(Component::RootDir),
            Some(Component::Normal(dev_dir)),
            Some(Component::Normal(leaf)),
            None,
        ) if dev_dir == "dev" => {
            let name = leaf.to_str().ok_or_else(|| {
                LiveUsbError::ForbiddenDevice(format!("non-UTF-8 device leaf `{raw}`"))
            })?;
            let bytes = name.as_bytes();
            let valid_sd = bytes.len() >= 3
                && bytes.len() <= 8
                && bytes[0] == b's'
                && bytes[1] == b'd'
                && bytes[2].is_ascii_lowercase()
                && bytes[3..].iter().all(|b| b.is_ascii_digit());
            if !valid_sd {
                return Err(LiveUsbError::ForbiddenDevice(format!(
                    "device `{raw}` is not a removable /dev/sd* USB block device"
                )));
            }
            Ok(raw.to_string())
        }
        _ => Err(LiveUsbError::ForbiddenDevice(format!(
            "device `{raw}` must be a direct canonical /dev/sd* node"
        ))),
    }
}

/// Safely read and validate the removable FAT32 Live-USB device path published by `/init`
/// in `/run/mzd-init/live-usb-dev` (rejects symlinks, FIFOs, oversized files, and internal flash).
pub fn read_live_usb_device_file(dev_file: &Path) -> Result<Option<PathBuf>, LiveUsbError> {
    let Some(raw) = read_regular_bounded(dev_file, 128)? else {
        return Ok(None);
    };
    let text = std::str::from_utf8(&raw).map_err(|_| {
        LiveUsbError::Validation(format!(
            "non-UTF-8 content in live-USB device file {}",
            dev_file.display()
        ))
    })?;
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    let path = PathBuf::from(trimmed);
    let _ = validate_live_usb_device_path(&path)?;
    Ok(Some(path))
}

// ── Live-USB Mount Guard & Marker Verification ───────────────────────────────

pub(super) struct LiveUsbMountGuard<'a> {
    pub(super) platform: &'a mut dyn StoragePlatform,
    pub(super) mount_point: PathBuf,
    pub(super) read_write: bool,
    pub(super) synced: bool,
    pub(super) mounted: bool,
    pub(super) _lock: UsbFat32Lock,
}

impl LiveUsbMountGuard<'_> {
    pub(super) fn sync_now(&mut self) -> Result<(), StorageError> {
        if self.read_write && self.mounted {
            self.platform.sync_filesystem(&self.mount_point)?;
            self.synced = true;
        }
        Ok(())
    }
}

impl Drop for LiveUsbMountGuard<'_> {
    fn drop(&mut self) {
        if !self.mounted {
            return;
        }
        if self.read_write {
            if !self.synced {
                let _ = self.platform.sync_filesystem(&self.mount_point);
            }
            let _ = self.platform.remount_read_only(&self.mount_point);
        }
        if self.platform.umount(&self.mount_point).is_err() {
            thread::sleep(Duration::from_millis(20));
            let _ = self.platform.umount(&self.mount_point);
        }
        self.mounted = false;
    }
}

/// Verify that `root_dir` contains at least one regular non-symlink non-dot `*.mzd` OS bundle
/// starting with ZIP magic `PK\x03\x04` and residing on `expected_st_dev`.
pub fn verify_live_usb_markers(root_dir: &Path, expected_st_dev: u64) -> Result<(), LiveUsbError> {
    let entries = fs::read_dir(root_dir).map_err(|e| LiveUsbError::Io {
        path: root_dir.to_path_buf(),
        detail: format!("read_dir failed: {e}"),
    })?;
    let mut saw_invalid_mzd = false;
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
        let p = entry.path();
        let mut file = match OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC)
            .open(&p)
        {
            Ok(f) => f,
            Err(e) if e.raw_os_error() == Some(libc::ELOOP) => {
                return Err(LiveUsbError::SymlinkRejected(p));
            }
            Err(_) => {
                saw_invalid_mzd = true;
                continue;
            }
        };
        let meta = file.metadata().map_err(|e| LiveUsbError::Io {
            path: p.clone(),
            detail: e.to_string(),
        })?;
        if !meta.file_type().is_file() {
            saw_invalid_mzd = true;
            continue;
        }
        if meta.dev() != expected_st_dev {
            return Err(LiveUsbError::MissingBootMarkers(format!(
                "marker {} crossed mount boundary (expected st_dev={expected_st_dev}, got {})",
                p.display(),
                meta.dev()
            )));
        }
        if meta.len() < 4 {
            saw_invalid_mzd = true;
            continue;
        }
        let mut magic = [0u8; 4];
        if file.read_exact(&mut magic).is_ok() && magic == MZD_BUNDLE_ZIP_MAGIC {
            return Ok(());
        }
        saw_invalid_mzd = true;
    }
    let detail = if saw_invalid_mzd {
        format!(
            "no valid .mzd OS bundle (PK\\x03\\x04 regular file) found in {}",
            root_dir.display()
        )
    } else {
        format!("no *.mzd OS bundle found in {}", root_dir.display())
    };
    Err(LiveUsbError::MissingBootMarkers(detail))
}

pub(super) fn resolve_existing_vault_cache_path(root: &Path) -> Option<PathBuf> {
    for name in [
        LIVE_USB_VAULT_CACHE_FILENAME,
        LEGACY_LIVE_USB_VAULT_CACHE_FILENAME,
    ] {
        let p = root.join(name);
        if fs::symlink_metadata(&p).is_ok_and(|m| m.file_type().is_file()) {
            return Some(p);
        }
    }
    None
}

pub(super) fn ensure_mount_point_dir(mount_point: &Path) -> Result<(), LiveUsbError> {
    match fs::symlink_metadata(mount_point) {
        Ok(meta) => {
            if meta.file_type().is_symlink() {
                return Err(LiveUsbError::SymlinkRejected(mount_point.to_path_buf()));
            }
            if !meta.file_type().is_dir() {
                return Err(LiveUsbError::Validation(format!(
                    "mount point {} is not a directory",
                    mount_point.display()
                )));
            }
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            fs::create_dir_all(mount_point).map_err(|e| LiveUsbError::Io {
                path: mount_point.to_path_buf(),
                detail: e.to_string(),
            })?;
        }
        Err(e) => {
            return Err(LiveUsbError::Io {
                path: mount_point.to_path_buf(),
                detail: e.to_string(),
            });
        }
    }
    let _ = open_dir_nofollow(mount_point, None)?;
    Ok(())
}

pub(super) fn ensure_data_subdir(
    root_dir: &Path,
    root_st_dev: u64,
) -> Result<PathBuf, LiveUsbError> {
    let data_dir = root_dir.join(DATA_SUBDIR_NAME);
    match fs::symlink_metadata(&data_dir) {
        Ok(meta) => {
            if meta.file_type().is_symlink() {
                return Err(LiveUsbError::SymlinkRejected(data_dir));
            }
            if !meta.file_type().is_dir() {
                return Err(LiveUsbError::Validation(format!(
                    "{} exists and is not a directory",
                    data_dir.display()
                )));
            }
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            DirBuilder::new()
                .mode(0o700)
                .create(&data_dir)
                .map_err(|e| LiveUsbError::Io {
                    path: data_dir.clone(),
                    detail: e.to_string(),
                })?;
        }
        Err(e) => {
            return Err(LiveUsbError::Io {
                path: data_dir,
                detail: e.to_string(),
            });
        }
    }
    let (dir_fd, _) = open_dir_nofollow(&data_dir, Some(root_st_dev))?;
    if let Err(e) = dir_fd.set_permissions(fs::Permissions::from_mode(0o700))
        && !is_non_posix_chmod_error(&e)
    {
        return Err(LiveUsbError::Io {
            path: data_dir,
            detail: format!("fchmod(0700) failed: {e}"),
        });
    }
    Ok(data_dir)
}
