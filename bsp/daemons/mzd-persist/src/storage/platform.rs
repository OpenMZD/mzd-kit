// SPDX-License-Identifier: GPL-3.0-or-later
//! Concrete [`StoragePlatform`] backends: Linux syscalls, non-Linux host stub, and test mock.

use super::classify::verify_mount_boundary_stat;
#[cfg(target_os = "linux")]
use super::classify::{find_mount_for_path, parse_proc_mounts};
#[cfg(target_os = "linux")]
use super::{PreservedMountFlags, mount_options_for_fstype};
use super::{StorageError, StoragePlatform, SysBlockInfo};
use std::collections::{BTreeMap, BTreeSet, VecDeque};
#[cfg(target_os = "linux")]
use std::fs::{self, OpenOptions};
use std::io;
#[cfg(target_os = "linux")]
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};

// ── Real Linux Implementation ────────────────────────────────────────────────

#[cfg(target_os = "linux")]
fn path_to_cstring(
    path: &Path,
    make_err: fn(String) -> StorageError,
) -> Result<std::ffi::CString, StorageError> {
    use std::os::unix::ffi::OsStrExt;
    std::ffi::CString::new(path.as_os_str().as_bytes())
        .map_err(|_| make_err(format!("NUL byte in path {}", path.display())))
}

#[cfg(target_os = "linux")]
#[derive(Debug, Default)]
pub struct LinuxStoragePlatform;

#[cfg(target_os = "linux")]
impl StoragePlatform for LinuxStoragePlatform {
    fn read_proc_mounts(&self) -> io::Result<String> {
        fs::read_to_string("/proc/mounts")
    }

    fn inspect_sys_block(&self, base_dev: &str) -> SysBlockInfo {
        let rem_path = format!("/sys/block/{base_dev}/removable");
        let removable = fs::read_to_string(&rem_path)
            .ok()
            .and_then(|s| match s.trim() {
                "1" => Some(true),
                "0" => Some(false),
                _ => None,
            });
        // Canonicalize `/sys/block/{base_dev}` so full controller path is resolved cleanly.
        let sysfs_target = fs::canonicalize(format!("/sys/block/{base_dev}"))
            .ok()
            .map(|p| p.to_string_lossy().to_string());
        let device_type = fs::read_to_string(format!("/sys/block/{base_dev}/device/type"))
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        SysBlockInfo {
            removable,
            sysfs_target,
            device_type,
        }
    }

    fn device_exists(&self, dev_path: &Path) -> bool {
        dev_path.exists()
    }

    fn resolve_device_path(&self, dev_path: &Path) -> PathBuf {
        if dev_path.starts_with("/dev") {
            fs::canonicalize(dev_path).unwrap_or_else(|_| dev_path.to_path_buf())
        } else {
            dev_path.to_path_buf()
        }
    }

    fn verify_mount_boundary(&self, mount_point: &Path) -> Result<(), StorageError> {
        verify_mount_boundary_stat(mount_point).map(|_| ())
    }

    fn mount_removable(
        &mut self,
        dev_path: &Path,
        mount_point: &Path,
        fstype: &str,
    ) -> Result<(), StorageError> {
        mount_removable_linux(dev_path, mount_point, fstype, false)
    }

    fn mount_removable_ro(
        &mut self,
        dev_path: &Path,
        mount_point: &Path,
        fstype: &str,
    ) -> Result<(), StorageError> {
        mount_removable_linux(dev_path, mount_point, fstype, true)
    }

    fn umount(&mut self, mount_point: &Path) -> Result<(), StorageError> {
        let c_mp = path_to_cstring(mount_point, StorageError::MountFailed)?;
        let rc = unsafe { libc::umount2(c_mp.as_ptr(), 0) };
        if rc == 0 {
            Ok(())
        } else {
            let err = io::Error::last_os_error();
            Err(StorageError::MountFailed(format!(
                "umount2({}) failed: {err}",
                mount_point.display()
            )))
        }
    }

    fn sync_filesystem(&mut self, dir: &Path) -> Result<(), StorageError> {
        use std::os::fd::AsRawFd;

        let f = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_DIRECTORY)
            .open(dir)
            .map_err(|e| StorageError::SyncFailed(format!("open {}: {e}", dir.display())))?;
        let rc = unsafe { libc::syncfs(f.as_raw_fd()) };
        if rc == 0 {
            Ok(())
        } else {
            let err = io::Error::last_os_error();
            // Never fall back to unbounded global `libc::sync()` during a 250 ms ACC-OFF window.
            Err(StorageError::SyncFailed(format!(
                "syncfs({}) failed: {err}",
                dir.display()
            )))
        }
    }

    fn remount_read_only(&mut self, mount_point: &Path) -> Result<(), StorageError> {
        remount_linux(mount_point, true)
    }

    fn remount_read_write(&mut self, mount_point: &Path) -> Result<(), StorageError> {
        remount_linux(mount_point, false)
    }
}

#[cfg(target_os = "linux")]
fn mount_removable_linux(
    dev_path: &Path,
    mount_point: &Path,
    fstype: &str,
    read_only: bool,
) -> Result<(), StorageError> {
    use std::ffi::CString;

    let c_dev = path_to_cstring(dev_path, StorageError::MountFailed)?;
    let c_mp = path_to_cstring(mount_point, StorageError::MountFailed)?;
    let c_fs =
        CString::new(fstype).map_err(|_| StorageError::MountFailed("NUL in fstype".into()))?;
    let c_data = mount_options_for_fstype(fstype)
        .map(|opts| CString::new(opts).expect("static mount options contain no NUL"));
    let data_ptr = c_data
        .as_ref()
        .map_or(std::ptr::null(), |s| s.as_ptr() as *const libc::c_void);

    // Mount `noatime,nosuid,nodev,noexec` + `MS_RDONLY` for RO bursts or `MS_SYNCHRONOUS` for RW bursts.
    let mut flags = libc::MS_NOATIME | libc::MS_NOSUID | libc::MS_NODEV | libc::MS_NOEXEC;
    if read_only {
        flags |= libc::MS_RDONLY;
    } else {
        flags |= libc::MS_SYNCHRONOUS;
    }
    let rc = unsafe {
        libc::mount(
            c_dev.as_ptr(),
            c_mp.as_ptr(),
            c_fs.as_ptr(),
            flags,
            data_ptr,
        )
    };
    if rc == 0 {
        Ok(())
    } else {
        let err = io::Error::last_os_error();
        Err(StorageError::MountFailed(format!(
            "mount({}, {}, {fstype}, ro={read_only}) failed: {err}",
            dev_path.display(),
            mount_point.display()
        )))
    }
}

#[cfg(target_os = "linux")]
fn remount_linux(mount_point: &Path, read_only: bool) -> Result<(), StorageError> {
    let c_mp = path_to_cstring(mount_point, StorageError::RemountFailed)?;

    let mut preserved = PreservedMountFlags::default();
    if let Ok(raw_mounts) = fs::read_to_string("/proc/mounts") {
        let mounts = parse_proc_mounts(&raw_mounts);
        if let Some(entry) = find_mount_for_path(&mounts, mount_point)
            && entry.mount_point == mount_point
        {
            preserved = preserved.merge(PreservedMountFlags::from_proc_options(&entry.options));
        }
    }

    let mut st: libc::statvfs = unsafe { std::mem::zeroed() };
    if unsafe { libc::statvfs(c_mp.as_ptr(), &mut st) } == 0 {
        preserved = preserved.merge(PreservedMountFlags::from_statvfs_flags(st.f_flag));
    }

    let mut flags: libc::c_ulong = libc::MS_REMOUNT | preserved.to_linux_flags();
    if read_only {
        flags |= libc::MS_RDONLY;
    } else {
        flags &= !libc::MS_RDONLY;
    }

    let rc = unsafe {
        libc::mount(
            std::ptr::null(),
            c_mp.as_ptr(),
            std::ptr::null(),
            flags,
            std::ptr::null(),
        )
    };
    if rc == 0 {
        Ok(())
    } else {
        let err = io::Error::last_os_error();
        Err(StorageError::RemountFailed(format!(
            "remount({}, ro={read_only}, flags={flags:#x}) failed: {err}",
            mount_point.display()
        )))
    }
}

// ── Non-Linux Desktop/Host Stub ──────────────────────────────────────────────

#[cfg(not(target_os = "linux"))]
#[derive(Debug, Default)]
pub struct HostStoragePlatform;

#[cfg(not(target_os = "linux"))]
impl StoragePlatform for HostStoragePlatform {
    fn read_proc_mounts(&self) -> io::Result<String> {
        Err(io::Error::new(
            io::ErrorKind::NotFound,
            "/proc/mounts unavailable on non-Linux host",
        ))
    }

    fn inspect_sys_block(&self, _base_dev: &str) -> SysBlockInfo {
        SysBlockInfo::default()
    }

    fn device_exists(&self, _dev_path: &Path) -> bool {
        false
    }

    fn verify_mount_boundary(&self, mount_point: &Path) -> Result<(), StorageError> {
        verify_mount_boundary_stat(mount_point).map(|_| ())
    }

    fn mount_removable(
        &mut self,
        _dev_path: &Path,
        _mount_point: &Path,
        _fstype: &str,
    ) -> Result<(), StorageError> {
        Err(StorageError::MountFailed(
            "auto-mounting requires Linux".to_string(),
        ))
    }

    fn mount_removable_ro(
        &mut self,
        _dev_path: &Path,
        _mount_point: &Path,
        _fstype: &str,
    ) -> Result<(), StorageError> {
        Err(StorageError::MountFailed(
            "auto-mounting requires Linux".to_string(),
        ))
    }

    fn umount(&mut self, _mount_point: &Path) -> Result<(), StorageError> {
        Err(StorageError::MountFailed(
            "unmounting requires Linux".to_string(),
        ))
    }

    fn sync_filesystem(&mut self, dir: &Path) -> Result<(), StorageError> {
        crate::integrity::fsync_dir(dir)
            .map_err(|e| StorageError::SyncFailed(format!("fsync {}: {e}", dir.display())))
    }

    fn remount_read_only(&mut self, _mount_point: &Path) -> Result<(), StorageError> {
        // Explicit directory mode on macOS has no mountpoint to remount; safe no-op.
        Ok(())
    }

    fn remount_read_write(&mut self, _mount_point: &Path) -> Result<(), StorageError> {
        Ok(())
    }
}

/// Construct the native `StoragePlatform` for the current OS.
pub fn native_storage_platform() -> Box<dyn StoragePlatform> {
    #[cfg(target_os = "linux")]
    {
        Box::new(LinuxStoragePlatform)
    }
    #[cfg(not(target_os = "linux"))]
    {
        Box::new(HostStoragePlatform)
    }
}

// ── Deterministic Mock for Unit & Integration Tests ──────────────────────────

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StorageOp {
    MountRemovable {
        dev: PathBuf,
        mount_point: PathBuf,
        fstype: String,
    },
    MountRemovableRo {
        dev: PathBuf,
        mount_point: PathBuf,
        fstype: String,
    },
    Umount(PathBuf),
    SyncFilesystem(PathBuf),
    RemountReadOnly(PathBuf),
    RemountReadWrite(PathBuf),
}

/// Deterministic mock platform for testing zero-brick device guards and ACC-OFF quiesce.
#[derive(Debug, Default)]
pub struct MockStoragePlatform {
    pub proc_mounts: String,
    pub sys_blocks: BTreeMap<String, SysBlockInfo>,
    pub existing_devices: Vec<PathBuf>,
    /// Optional `/dev/...` symlink resolutions for testing canonicalized device classification.
    pub device_symlinks: BTreeMap<PathBuf, PathBuf>,
    /// Mountpoints to treat as unmounted (`st_dev == parent.st_dev`) in `verify_mount_boundary`.
    pub unmounted_mount_points: BTreeSet<PathBuf>,
    pub mount_result: Option<Result<(), StorageError>>,
    pub umount_result: Option<Result<(), StorageError>>,
    pub sync_result: Option<Result<(), StorageError>>,
    pub remount_ro_result: Option<Result<(), StorageError>>,
    pub remount_rw_result: Option<Result<(), StorageError>>,
    /// Optional sequence of results for `remount_read_only` (popped from front; falls back to `remount_ro_result`).
    pub remount_ro_queue: VecDeque<Result<(), StorageError>>,
    /// Optional sequence of results for `sync_filesystem` (popped from front; falls back to `sync_result`).
    pub sync_queue: VecDeque<Result<(), StorageError>>,
    pub ops: Vec<StorageOp>,
}

impl StoragePlatform for MockStoragePlatform {
    fn read_proc_mounts(&self) -> io::Result<String> {
        Ok(self.proc_mounts.clone())
    }

    fn inspect_sys_block(&self, base_dev: &str) -> SysBlockInfo {
        self.sys_blocks.get(base_dev).cloned().unwrap_or_default()
    }

    fn device_exists(&self, dev_path: &Path) -> bool {
        self.existing_devices.iter().any(|p| p == dev_path)
    }

    fn resolve_device_path(&self, dev_path: &Path) -> PathBuf {
        self.device_symlinks
            .get(dev_path)
            .cloned()
            .unwrap_or_else(|| dev_path.to_path_buf())
    }

    fn verify_mount_boundary(&self, mount_point: &Path) -> Result<(), StorageError> {
        if self.unmounted_mount_points.contains(mount_point) {
            return Err(StorageError::MountFailed(format!(
                "{} is not an active mountpoint",
                mount_point.display()
            )));
        }
        Ok(())
    }

    fn mount_removable(
        &mut self,
        dev_path: &Path,
        mount_point: &Path,
        fstype: &str,
    ) -> Result<(), StorageError> {
        self.ops.push(StorageOp::MountRemovable {
            dev: dev_path.to_path_buf(),
            mount_point: mount_point.to_path_buf(),
            fstype: fstype.to_string(),
        });
        self.mount_result.clone().unwrap_or(Ok(()))
    }

    fn mount_removable_ro(
        &mut self,
        dev_path: &Path,
        mount_point: &Path,
        fstype: &str,
    ) -> Result<(), StorageError> {
        self.ops.push(StorageOp::MountRemovableRo {
            dev: dev_path.to_path_buf(),
            mount_point: mount_point.to_path_buf(),
            fstype: fstype.to_string(),
        });
        self.mount_result.clone().unwrap_or(Ok(()))
    }

    fn umount(&mut self, mount_point: &Path) -> Result<(), StorageError> {
        self.ops.push(StorageOp::Umount(mount_point.to_path_buf()));
        self.umount_result.clone().unwrap_or(Ok(()))
    }

    fn sync_filesystem(&mut self, dir: &Path) -> Result<(), StorageError> {
        self.ops.push(StorageOp::SyncFilesystem(dir.to_path_buf()));
        if let Some(res) = self.sync_queue.pop_front() {
            res
        } else {
            self.sync_result.clone().unwrap_or(Ok(()))
        }
    }

    fn remount_read_only(&mut self, mount_point: &Path) -> Result<(), StorageError> {
        self.ops
            .push(StorageOp::RemountReadOnly(mount_point.to_path_buf()));
        if let Some(res) = self.remount_ro_queue.pop_front() {
            res
        } else {
            self.remount_ro_result.clone().unwrap_or(Ok(()))
        }
    }

    fn remount_read_write(&mut self, mount_point: &Path) -> Result<(), StorageError> {
        self.ops
            .push(StorageOp::RemountReadWrite(mount_point.to_path_buf()));
        self.remount_rw_result.clone().unwrap_or(Ok(()))
    }
}
