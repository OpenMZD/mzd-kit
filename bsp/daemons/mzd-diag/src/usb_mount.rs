// SPDX-License-Identifier: GPL-3.0-or-later
//! Exclusive `flock(2)`-coordinated VFAT mount lifecycle with RO-mounted bundle support
//! (`ro -> MS_REMOUNT rw,sync -> MS_REMOUNT ro -> umount2`) and edge-deduplicated
//! `/tmp/drive-diag.log` diagnostics.

use crate::probes::{DevSkipReason, UsbProbeCache};
use std::collections::{HashMap, HashSet};
use std::fs::{self, File, OpenOptions};
use std::io;
use std::os::unix::fs::OpenOptionsExt;
use std::os::unix::io::AsRawFd;
use std::path::{Path, PathBuf};
use std::time::Duration;

pub const LOCK_FILE: &str = "/run/mzd-init/usb-fat32.lock";
const REMOUNT_RO_ATTEMPTS: usize = 3;
const UMOUNT_ATTEMPTS: usize = 3;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MountMode {
    ReadOnly,
    ReadWrite,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ActiveMountState {
    ReadOnly,
    ReadWrite,
}

/// Returns `true` iff `/proc/mounts` text contains an exact mount entry for `dev` with option `ro`.
pub fn is_dev_mounted_ro(mounts_text: &str, dev: &Path) -> bool {
    let Some(dev_str) = dev.to_str() else {
        return false;
    };
    mounts_text.lines().any(|line| {
        let mut cols = line.split_ascii_whitespace();
        let Some(src) = cols.next() else {
            return false;
        };
        let _tgt = cols.next();
        let _fs = cols.next();
        let Some(opts) = cols.next() else {
            return false;
        };
        src == dev_str && opts.split(',').any(|o| o == "ro")
    })
}

/// Returns `true` iff `/proc/mounts` text currently has an entry mounted at `mnt`.
pub fn is_mountpoint_active(mounts_text: &str, mnt: &Path) -> bool {
    let Some(mnt_str) = mnt.to_str() else {
        return false;
    };
    mounts_text.lines().any(|line| {
        let mut cols = line.split_ascii_whitespace();
        let _src = cols.next();
        cols.next() == Some(mnt_str)
    })
}

/// Low-level mount syscall backend for deterministic unit testing of the RO/RW RAII state machine.
pub trait MountBackend {
    fn read_mounts(&self) -> String;
    fn mount_vfat(&mut self, dev: &Path, mnt: &Path, rw: bool) -> io::Result<()>;
    fn remount_rw_sync(&mut self, mnt: &Path) -> io::Result<()>;
    fn remount_ro(&mut self, mnt: &Path) -> io::Result<()>;
    fn umount(&mut self, mnt: &Path, detach: bool) -> io::Result<()>;
    fn sync_all(&mut self);
    fn retry_delay(&mut self);
    fn warn(&mut self, line: String);
}

struct FlockGuard {
    file: File,
}

impl FlockGuard {
    fn acquire(lock_path: &Path) -> Result<Self, String> {
        if let Some(parent) = lock_path.parent() {
            let _ = fs::create_dir_all(parent);
        }
        let file = OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
            .open(lock_path)
            .map_err(|e| format!("open {}: {e}", lock_path.display()))?;
        // SAFETY: Exclusive blocking flock on open lock descriptor.
        if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX) } != 0 {
            return Err(format!(
                "flock {}: {}",
                lock_path.display(),
                io::Error::last_os_error()
            ));
        }
        Ok(Self { file })
    }
}

impl Drop for FlockGuard {
    fn drop(&mut self) {
        // SAFETY: Unlock exclusive flock descriptor before File closes.
        unsafe {
            libc::flock(self.file.as_raw_fd(), libc::LOCK_UN);
        }
    }
}

struct UsbMountGuard<'a, B: MountBackend> {
    backend: &'a mut B,
    dev: PathBuf,
    mnt: PathBuf,
    state: ActiveMountState,
}

impl<'a, B: MountBackend> UsbMountGuard<'a, B> {
    fn mount_ro_then_remount_rw(
        backend: &'a mut B,
        dev: &Path,
        mnt: &Path,
    ) -> Result<Self, String> {
        backend
            .mount_vfat(dev, mnt, false)
            .map_err(|e| format!("mount {} ro: {e}", dev.display()))?;
        let mut guard = Self {
            backend,
            dev: dev.to_path_buf(),
            mnt: mnt.to_path_buf(),
            state: ActiveMountState::ReadOnly,
        };
        guard
            .backend
            .remount_rw_sync(&guard.mnt)
            .map_err(|e| format!("remount {} rw: {e}", mnt.display()))?;
        guard.state = ActiveMountState::ReadWrite;
        Ok(guard)
    }

    fn mount(backend: &'a mut B, dev: &Path, mnt: &Path, mode: MountMode) -> Result<Self, String> {
        let mut mounts = backend.read_mounts();
        if is_mountpoint_active(&mounts, mnt) {
            let _ = backend.remount_ro(mnt);
            backend
                .umount(mnt, false)
                .map_err(|e| format!("stale mountpoint {} busy: {e}", mnt.display()))?;
            mounts = backend.read_mounts();
        }
        match mode {
            MountMode::ReadOnly => {
                backend
                    .mount_vfat(dev, mnt, false)
                    .map_err(|e| format!("mount {} ro: {e}", dev.display()))?;
                Ok(Self {
                    backend,
                    dev: dev.to_path_buf(),
                    mnt: mnt.to_path_buf(),
                    state: ActiveMountState::ReadOnly,
                })
            }
            MountMode::ReadWrite => {
                if is_dev_mounted_ro(&mounts, dev) {
                    return Self::mount_ro_then_remount_rw(backend, dev, mnt);
                }
                match backend.mount_vfat(dev, mnt, true) {
                    Ok(()) => Ok(Self {
                        backend,
                        dev: dev.to_path_buf(),
                        mnt: mnt.to_path_buf(),
                        state: ActiveMountState::ReadWrite,
                    }),
                    Err(e) if e.raw_os_error() == Some(libc::EBUSY) => {
                        Self::mount_ro_then_remount_rw(backend, dev, mnt)
                    }
                    Err(e) => Err(format!("mount {} rw: {e}", dev.display())),
                }
            }
        }
    }
}

impl<B: MountBackend> Drop for UsbMountGuard<'_, B> {
    fn drop(&mut self) {
        if self.state == ActiveMountState::ReadWrite {
            let mut last_err = None;
            for attempt in 0..REMOUNT_RO_ATTEMPTS {
                match self.backend.remount_ro(&self.mnt) {
                    Ok(()) => {
                        last_err = None;
                        break;
                    }
                    Err(e) => {
                        last_err = Some(e);
                        if attempt + 1 < REMOUNT_RO_ATTEMPTS {
                            self.backend.retry_delay();
                        }
                    }
                }
            }
            if let Some(err) = last_err {
                self.backend.warn(format!(
                    "DRIVE_DIAG_WARN: dev={} op=remount_ro err={err}",
                    self.dev.display()
                ));
                self.backend.sync_all();
            }
        }
        let mut last_err = None;
        for attempt in 0..UMOUNT_ATTEMPTS {
            match self.backend.umount(&self.mnt, false) {
                Ok(()) => {
                    last_err = None;
                    break;
                }
                Err(e) => {
                    last_err = Some(e);
                    if attempt + 1 < UMOUNT_ATTEMPTS {
                        self.backend.retry_delay();
                    }
                }
            }
        }
        if let Some(err) = last_err {
            self.backend.warn(format!(
                "DRIVE_DIAG_WARN: dev={} op=umount err={err} fallback=detach",
                self.dev.display()
            ));
            let _ = self.backend.umount(&self.mnt, true);
        }
    }
}

/// Run `f()` while holding `lock_path` exclusive `flock` and a VFAT mount managed by `backend`.
pub fn with_usb_mount_backend<T, B: MountBackend>(
    backend: &mut B,
    lock_path: &Path,
    dev: &Path,
    mnt: &Path,
    mode: MountMode,
    f: impl FnOnce() -> Result<T, String>,
) -> Result<T, String> {
    let _flock = FlockGuard::acquire(lock_path)?;
    if fs::symlink_metadata(mnt).is_ok_and(|m| m.file_type().is_symlink()) {
        return Err(format!("refusing symlink mountpoint {}", mnt.display()));
    }
    fs::create_dir_all(mnt).map_err(|e| format!("mkdir {}: {e}", mnt.display()))?;
    let _guard = UsbMountGuard::mount(backend, dev, mnt, mode)?;
    f()
}

#[cfg(target_os = "linux")]
fn cstr_path(path: &Path) -> io::Result<std::ffi::CString> {
    std::ffi::CString::new(path.to_string_lossy().as_bytes())
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))
}

#[cfg(target_os = "linux")]
fn linux_mount_call(
    source: Option<&std::ffi::CString>,
    target: &std::ffi::CString,
    fstype: Option<&std::ffi::CString>,
    flags: libc::c_ulong,
) -> io::Result<()> {
    let src = source.map_or(std::ptr::null(), |s| s.as_ptr());
    let fs = fstype.map_or(std::ptr::null(), |s| s.as_ptr());
    // SAFETY: Caller passes valid NUL-terminated CStrings (or NULL for MS_REMOUNT).
    let rc = unsafe { libc::mount(src, target.as_ptr(), fs, flags, std::ptr::null()) };
    if rc == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

struct OsMountBackend;

impl MountBackend for OsMountBackend {
    fn read_mounts(&self) -> String {
        fs::read_to_string("/proc/mounts").unwrap_or_default()
    }

    #[cfg(target_os = "linux")]
    fn mount_vfat(&mut self, dev: &Path, mnt: &Path, rw: bool) -> io::Result<()> {
        let cd = cstr_path(dev)?;
        let cm = cstr_path(mnt)?;
        let cf = std::ffi::CString::new("vfat").expect("valid fstype");
        let base = libc::MS_NOATIME | libc::MS_NOSUID | libc::MS_NODEV | libc::MS_NOEXEC;
        let flags = if rw {
            base | libc::MS_SYNCHRONOUS
        } else {
            base | libc::MS_RDONLY
        };
        linux_mount_call(Some(&cd), &cm, Some(&cf), flags)
    }

    #[cfg(not(target_os = "linux"))]
    fn mount_vfat(&mut self, _dev: &Path, _mnt: &Path, _rw: bool) -> io::Result<()> {
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "mount requires Linux",
        ))
    }

    #[cfg(target_os = "linux")]
    fn remount_rw_sync(&mut self, mnt: &Path) -> io::Result<()> {
        let cm = cstr_path(mnt)?;
        let flags = libc::MS_REMOUNT
            | libc::MS_NOATIME
            | libc::MS_NOSUID
            | libc::MS_NODEV
            | libc::MS_NOEXEC
            | libc::MS_SYNCHRONOUS;
        linux_mount_call(None, &cm, None, flags)
    }

    #[cfg(not(target_os = "linux"))]
    fn remount_rw_sync(&mut self, _mnt: &Path) -> io::Result<()> {
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "remount requires Linux",
        ))
    }

    #[cfg(target_os = "linux")]
    fn remount_ro(&mut self, mnt: &Path) -> io::Result<()> {
        let cm = cstr_path(mnt)?;
        let full_flags = libc::MS_REMOUNT
            | libc::MS_RDONLY
            | libc::MS_NOATIME
            | libc::MS_NOSUID
            | libc::MS_NODEV
            | libc::MS_NOEXEC;
        linux_mount_call(None, &cm, None, full_flags)
            .or_else(|_| linux_mount_call(None, &cm, None, libc::MS_REMOUNT | libc::MS_RDONLY))
    }

    #[cfg(not(target_os = "linux"))]
    fn remount_ro(&mut self, _mnt: &Path) -> io::Result<()> {
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "remount requires Linux",
        ))
    }

    #[cfg(target_os = "linux")]
    fn umount(&mut self, mnt: &Path, detach: bool) -> io::Result<()> {
        let cm = cstr_path(mnt)?;
        let flags = if detach { libc::MNT_DETACH } else { 0 };
        // SAFETY: Valid NUL-terminated mountpoint path passed to Linux umount2(2).
        if unsafe { libc::umount2(cm.as_ptr(), flags) } == 0 {
            Ok(())
        } else {
            Err(io::Error::last_os_error())
        }
    }

    #[cfg(not(target_os = "linux"))]
    fn umount(&mut self, _mnt: &Path, _detach: bool) -> io::Result<()> {
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "umount requires Linux",
        ))
    }

    fn sync_all(&mut self) {
        // SAFETY: Best-effort global sync fallback after failed remount_ro.
        unsafe {
            libc::sync();
        }
    }

    fn retry_delay(&mut self) {
        std::thread::sleep(Duration::from_millis(50));
    }

    fn warn(&mut self, line: String) {
        eprintln!("{line}");
    }
}

/// Acquire `/run/mzd-init/usb-fat32.lock`, mount `dev` at `mnt` in `mode` (supporting already-RO
/// bundle mounts and `EBUSY` races cleanly), execute `f()`, and clean up via RAII.
pub fn with_usb_mount<T>(
    dev: &Path,
    mnt: &Path,
    mode: MountMode,
    f: impl FnOnce() -> Result<T, String>,
) -> Result<T, String> {
    let mut backend = OsMountBackend;
    with_usb_mount_backend(&mut backend, Path::new(LOCK_FILE), dev, mnt, mode, f)
}

/// Edge-deduplicated discovery, error, and lifecycle log state for `/tmp/drive-diag.log`.
#[derive(Debug, Default)]
pub struct DiagLogTracker {
    skips: HashMap<PathBuf, DevSkipReason>,
    errors: HashMap<(PathBuf, &'static str), String>,
    armed_target: Option<String>,
}

impl DiagLogTracker {
    /// Synchronize currently skipped removable devices; returns newly observed skip lines only.
    pub fn sync_skips(&mut self, skipped: &[(PathBuf, DevSkipReason)]) -> Vec<String> {
        let present: HashSet<&Path> = skipped.iter().map(|(p, _)| p.as_path()).collect();
        self.skips.retain(|p, _| present.contains(p.as_path()));
        let mut out = Vec::new();
        for (dev, reason) in skipped {
            if self.skips.get(dev).copied() != Some(*reason) {
                self.skips.insert(dev.clone(), *reason);
                out.push(format!(
                    "DRIVE_DIAG_SKIP: dev={} reason={}",
                    dev.display(),
                    reason.as_str()
                ));
            }
        }
        out
    }

    /// Prune probe/flush error dedup entries for block devices that are no longer present.
    pub fn retain_present_devs(&mut self, candidates: &[(PathBuf, u64)]) {
        let present: HashSet<&Path> = candidates.iter().map(|(p, _)| p.as_path()).collect();
        self.errors
            .retain(|(dev, _), _| present.contains(dev.as_path()));
    }

    /// Record a probe or flush error, returning a log line only when new or changed.
    pub fn note_err(&mut self, dev: &Path, op: &'static str, err: &str) -> Option<String> {
        let key = (dev.to_path_buf(), op);
        if self.errors.get(&key).map(String::as_str) == Some(err) {
            return None;
        }
        self.errors.insert(key, err.to_owned());
        Some(format!(
            "DRIVE_DIAG_ERR: dev={} op={op} err={err}",
            dev.display()
        ))
    }

    /// Clear deduplicated error state for `(dev, op)` once an operation succeeds.
    pub fn clear_err(&mut self, dev: &Path, op: &'static str) {
        self.errors.remove(&(dev.to_path_buf(), op));
    }

    /// Record an armed target transition, returning a log line only when the target changes.
    pub fn note_armed(&mut self, target_label: &str) -> Option<String> {
        if self.armed_target.as_deref() == Some(target_label) {
            return None;
        }
        self.armed_target = Some(target_label.to_owned());
        Some(format!("DRIVE_DIAG_ARMED: target={target_label}"))
    }

    /// Record target detachment and clear armed state.
    pub fn note_detached(&mut self, target_label: &str, reason: &str) -> String {
        self.armed_target = None;
        format!("DRIVE_DIAG_DETACHED: target={target_label} reason={reason}")
    }
}

/// Probe candidate FAT devices using `probe_fn`; negative-cache ONLY confirmed `Ok(false)` results
/// and keep transient `Err` retryable on the next scan while deduplicating diagnostic logs.
pub fn probe_usb_candidates(
    candidates: &[(PathBuf, u64)],
    cache: &mut UsbProbeCache,
    diag_log: &mut DiagLogTracker,
    mut probe_fn: impl FnMut(&Path) -> Result<bool, String>,
) -> (Option<PathBuf>, Vec<String>) {
    cache.retain_present(candidates);
    diag_log.retain_present_devs(candidates);
    let mut logs = Vec::new();
    for (dev, sectors) in candidates {
        if !cache.should_probe(dev, *sectors) {
            continue;
        }
        match probe_fn(dev) {
            Ok(true) => {
                diag_log.clear_err(dev, "probe");
                return (Some(dev.clone()), logs);
            }
            Ok(false) => {
                diag_log.clear_err(dev, "probe");
                cache.mark_non_diag(dev.clone(), *sectors);
            }
            Err(err) => {
                if let Some(line) = diag_log.note_err(dev, "probe", &err) {
                    logs.push(line);
                }
            }
        }
    }
    (None, logs)
}
