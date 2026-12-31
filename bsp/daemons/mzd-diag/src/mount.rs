// SPDX-License-Identifier: GPL-3.0-or-later
//! Cross-process `flock(2)`-serialized FAT32 USB mount lifecycle with RO-mounted bundle support.
//!
//! All `mzd-diag` probes and flushes share a single dedicated mountpoint ([`USB_MOUNT_DIR`])
//! serialized via `/run/mzd-init/usb-fat32.lock`. Every session clears any stale mount first,
//! attaches read-only (falling back to attaching an already-RW superblock without writes if
//! another mount holds it RW), and promotes to RW only after the caller verifies `MZD_DRIVE_DIAG`.
//! An RAII [`MountSession`] drop guard unconditionally flushes (`syncfs`), restores `remount,ro`
//! (clearing the FAT32 dirty bit and keeping `mzdd`'s RO bundle mount intact), and unmounts.

use std::fmt;
use std::fs::{self, File, OpenOptions};
use std::io;
use std::os::unix::fs::OpenOptionsExt;
use std::os::unix::io::AsRawFd;
use std::path::Path;
use std::time::{Duration, Instant};

pub const LOCK_FILE: &str = "/run/mzd-init/usb-fat32.lock";
pub const USB_MOUNT_DIR: &str = "/tmp/mzd-diag-usb";
pub const DEFAULT_LOCK_TIMEOUT: Duration = Duration::from_secs(5);
pub const SHUTDOWN_LOCK_TIMEOUT: Duration = Duration::from_millis(250);

const REMOUNT_RETRIES: usize = 3;
const UMOUNT_RETRIES: usize = 3;
const RETRY_SLEEP: Duration = Duration::from_millis(50);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MountMode {
    ReadOnly,
    ReadWrite,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MountFailure {
    pub step: &'static str,
    pub errno: Option<i32>,
    pub detail: String,
}

impl MountFailure {
    pub fn new(step: &'static str, detail: impl Into<String>) -> Self {
        Self {
            step,
            errno: None,
            detail: detail.into(),
        }
    }

    pub fn from_io(step: &'static str, err: &io::Error) -> Self {
        Self {
            step,
            errno: err.raw_os_error(),
            detail: err.to_string(),
        }
    }

    pub fn is_ebusy(&self) -> bool {
        self.errno == Some(libc::EBUSY)
    }

    pub fn is_retryable(&self) -> bool {
        matches!(
            self.errno,
            Some(e) if e == libc::EBUSY
                || e == libc::EAGAIN
                || e == libc::EWOULDBLOCK
                || e == libc::EINTR
        )
    }

    pub fn edge_key(&self) -> String {
        match self.errno {
            Some(e) => format!("{}:errno={e}", self.step),
            None => self.step.to_owned(),
        }
    }
}

impl fmt::Display for MountFailure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.errno {
            Some(e) => write!(f, "{} failed (errno={e}: {})", self.step, self.detail),
            None => write!(f, "{} failed ({})", self.step, self.detail),
        }
    }
}

/// Unescape octal escape sequences (`\040`, `\011`, `\134`, `\303\251`, etc.) from `/proc/mounts`
/// fields into UTF-8 safely without `u8` shift overflow or Latin-1 mangling.
pub fn unescape_proc_mount_field(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'\\' && i + 3 < bytes.len() {
            let (d0, d1, d2) = (bytes[i + 1], bytes[i + 2], bytes[i + 3]);
            if (b'0'..=b'3').contains(&d0)
                && (b'0'..=b'7').contains(&d1)
                && (b'0'..=b'7').contains(&d2)
            {
                out.push(((d0 - b'0') << 6) | ((d1 - b'0') << 3) | (d2 - b'0'));
                i += 4;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn dev_has_mount_option(proc_mounts: &str, dev: &Path, opt: &str) -> bool {
    let dev_str = dev.to_string_lossy();
    for line in proc_mounts.lines() {
        let mut fields = line.split_ascii_whitespace();
        let (Some(src), Some(_tgt), Some(_fs), Some(opts)) =
            (fields.next(), fields.next(), fields.next(), fields.next())
        else {
            continue;
        };
        if unescape_proc_mount_field(src) == dev_str && opts.split(',').any(|o| o == opt) {
            return true;
        }
    }
    false
}

/// Returns `true` iff `dev` appears mounted read-only (`ro` option) in `/proc/mounts`.
pub fn is_dev_mounted_ro(proc_mounts: &str, dev: &Path) -> bool {
    dev_has_mount_option(proc_mounts, dev, "ro")
}

/// Returns `true` iff `dev` appears mounted read-write (`rw` option) in `/proc/mounts`.
pub fn is_dev_mounted_rw(proc_mounts: &str, dev: &Path) -> bool {
    dev_has_mount_option(proc_mounts, dev, "rw")
}

/// Returns `true` iff `mnt` is currently an active mountpoint in `/proc/mounts`.
pub fn is_mountpoint_active(proc_mounts: &str, mnt: &Path) -> bool {
    let mnt_str = mnt.to_string_lossy();
    for line in proc_mounts.lines() {
        let mut fields = line.split_ascii_whitespace();
        let (Some(_src), Some(tgt)) = (fields.next(), fields.next()) else {
            continue;
        };
        if unescape_proc_mount_field(tgt) == mnt_str {
            return true;
        }
    }
    false
}

/// Exclusive cross-process kernel `flock(2)` guard on `/run/mzd-init/usb-fat32.lock`.
pub struct UsbLockGuard {
    file: File,
}

impl Drop for UsbLockGuard {
    fn drop(&mut self) {
        // SAFETY: Valid open lock descriptor owned by `self.file`.
        unsafe {
            libc::flock(self.file.as_raw_fd(), libc::LOCK_UN);
        }
    }
}

/// Acquire an exclusive non-blocking `flock(2)` on `lock_path` with bounded timeout and
/// symlink rejection (`O_NOFOLLOW | O_CLOEXEC`), retrying across `EINTR` and `EWOULDBLOCK`.
pub fn acquire_usb_lock(lock_path: &Path, timeout: Duration) -> Result<UsbLockGuard, MountFailure> {
    if let Some(parent) = lock_path.parent()
        && !parent.as_os_str().is_empty()
    {
        if let Ok(m) = fs::symlink_metadata(parent) {
            if m.file_type().is_symlink() {
                return Err(MountFailure::new("flock_dir", "lock parent is a symlink"));
            }
        } else {
            fs::create_dir_all(parent).map_err(|e| MountFailure::from_io("flock_dir", &e))?;
        }
    }
    let file = OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(lock_path)
        .map_err(|e| MountFailure::from_io("flock_open", &e))?;
    let meta = file
        .metadata()
        .map_err(|e| MountFailure::from_io("flock_stat", &e))?;
    if !meta.file_type().is_file() {
        return Err(MountFailure::new(
            "flock_stat",
            "lock path is not a regular file",
        ));
    }

    let fd = file.as_raw_fd();
    let deadline = Instant::now() + timeout;
    loop {
        // SAFETY: Valid open lock descriptor.
        if unsafe { libc::flock(fd, libc::LOCK_EX | libc::LOCK_NB) } == 0 {
            return Ok(UsbLockGuard { file });
        }
        let err = io::Error::last_os_error();
        match err.raw_os_error() {
            Some(code) if code == libc::EINTR => continue,
            Some(code) if code == libc::EWOULDBLOCK || code == libc::EAGAIN => {
                let now = Instant::now();
                if now >= deadline {
                    return Err(MountFailure {
                        step: "flock",
                        errno: Some(code),
                        detail: format!("usb-fat32.lock busy after {}ms", timeout.as_millis()),
                    });
                }
                let rem = deadline.saturating_duration_since(now);
                std::thread::sleep(rem.min(Duration::from_millis(15)));
            }
            _ => return Err(MountFailure::from_io("flock", &err)),
        }
    }
}

/// Ensure `mnt` is a real non-symlink directory, creating it if absent.
pub fn ensure_mount_dir_nofollow(mnt: &Path) -> Result<(), MountFailure> {
    match fs::symlink_metadata(mnt) {
        Ok(m) if m.file_type().is_symlink() => Err(MountFailure::new(
            "mount_dir",
            format!("refusing symlink mountpoint {}", mnt.display()),
        )),
        Ok(m) if !m.file_type().is_dir() => Err(MountFailure::new(
            "mount_dir",
            format!("mountpoint {} is not a directory", mnt.display()),
        )),
        Ok(_) => Ok(()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            fs::create_dir_all(mnt).map_err(|err| MountFailure::from_io("mount_dir", &err))
        }
        Err(e) => Err(MountFailure::from_io("mount_dir", &e)),
    }
}

/// Minimal mount/remount/sync/umount primitives separating Linux syscalls from state-machine logic.
pub trait MountOps {
    fn read_proc_mounts(&self) -> io::Result<String>;
    fn mount_vfat(&mut self, dev: &Path, mnt: &Path, mode: MountMode) -> Result<(), MountFailure>;
    fn remount_rw(&mut self, mnt: &Path) -> Result<(), MountFailure>;
    fn remount_ro(&mut self, mnt: &Path) -> Result<(), MountFailure>;
    fn sync_fs(&mut self, mnt: &Path) -> Result<(), MountFailure>;
    fn global_sync(&mut self);
    fn umount(&mut self, mnt: &Path, detach: bool) -> Result<(), MountFailure>;
    fn retry_pause(&mut self) {
        std::thread::sleep(RETRY_SLEEP);
    }
}

/// RAII mount session that starts strictly read-only (or attached to an existing RW superblock
/// with zero writes), supports explicit RW promotion via [`MountSession::promote_rw`], and
/// unconditionally cleans up (`syncfs -> remount,ro -> umount`) on `Drop` — including panics.
pub struct MountSession<'a, 'w> {
    ops: &'a mut dyn MountOps,
    mnt: &'a Path,
    warn: &'w mut dyn FnMut(&str),
    mounted_rw: bool,
    superblock_already_rw: bool,
    shared_ro_mount: bool,
}

impl MountSession<'_, '_> {
    /// Returns `true` iff `dev` was already mounted RO elsewhere (e.g. `mzdd` bundle mount) when
    /// this session attached.
    pub fn shared_ro_mount(&self) -> bool {
        self.shared_ro_mount
    }

    /// Promote the mounted filesystem from RO to RW after verifying `MZD_DRIVE_DIAG`.
    /// If the superblock was already RW elsewhere, marks the session RW so `Drop` flushes and
    /// restores RO without an extra `remount_rw` syscall.
    pub fn promote_rw(&mut self) -> Result<(), MountFailure> {
        if self.mounted_rw {
            return Ok(());
        }
        if !self.superblock_already_rw {
            self.ops.remount_rw(self.mnt)?;
        }
        self.mounted_rw = true;
        Ok(())
    }
}

impl Drop for MountSession<'_, '_> {
    fn drop(&mut self) {
        cleanup_mount(self.ops, self.mnt, self.mounted_rw, self.warn);
    }
}

fn clear_stale_mount(ops: &mut dyn MountOps, mnt: &Path) -> Result<String, MountFailure> {
    let proc_mounts = ops.read_proc_mounts().unwrap_or_default();
    if !is_mountpoint_active(&proc_mounts, mnt) {
        return Ok(proc_mounts);
    }
    let _ = ops.remount_ro(mnt);
    if ops.umount(mnt, false).is_err() {
        ops.umount(mnt, true).map_err(|e| MountFailure {
            step: "stale_umount",
            errno: e.errno,
            detail: e.detail,
        })?;
    }
    Ok(ops.read_proc_mounts().unwrap_or_default())
}

struct InitialMount {
    superblock_already_rw: bool,
    shared_ro_mount: bool,
}

fn attach_initial_mount(
    ops: &mut dyn MountOps,
    dev: &Path,
    mnt: &Path,
    proc_mounts: &str,
) -> Result<InitialMount, MountFailure> {
    let already_ro = is_dev_mounted_ro(proc_mounts, dev);
    let already_rw = is_dev_mounted_rw(proc_mounts, dev);

    if already_rw && !already_ro {
        ops.mount_vfat(dev, mnt, MountMode::ReadWrite)?;
        return Ok(InitialMount {
            superblock_already_rw: true,
            shared_ro_mount: false,
        });
    }

    match ops.mount_vfat(dev, mnt, MountMode::ReadOnly) {
        Ok(()) => Ok(InitialMount {
            superblock_already_rw: false,
            shared_ro_mount: already_ro,
        }),
        Err(ro_err) if ro_err.is_ebusy() => {
            // Superblock is currently RW (e.g. external mount or leaked RW superblock on a shared
            // bundle mount). Attach without MS_RDONLY while keeping `mounted_rw = false` so probes
            // perform zero writes and never disturb external mounts on cleanup.
            ops.mount_vfat(dev, mnt, MountMode::ReadWrite)
                .map_err(|rw_err| MountFailure {
                    step: "mount_rw_after_ro_ebusy",
                    errno: rw_err.errno,
                    detail: format!("{} (after ro EBUSY)", rw_err.detail),
                })?;
            Ok(InitialMount {
                superblock_already_rw: true,
                shared_ro_mount: already_ro,
            })
        }
        Err(ro_err) => Err(ro_err),
    }
}

fn cleanup_mount(ops: &mut dyn MountOps, mnt: &Path, mounted_rw: bool, warn: &mut dyn FnMut(&str)) {
    if mounted_rw {
        if let Err(err) = ops.sync_fs(mnt) {
            warn(&format!("step=syncfs mnt={} err={err}", mnt.display()));
        }
        let mut last_err = None;
        for attempt in 0..REMOUNT_RETRIES {
            match ops.remount_ro(mnt) {
                Ok(()) => {
                    last_err = None;
                    break;
                }
                Err(err) => {
                    let retryable = err.is_retryable();
                    last_err = Some(err);
                    if !retryable || attempt + 1 >= REMOUNT_RETRIES {
                        break;
                    }
                    ops.retry_pause();
                }
            }
        }
        if let Some(err) = last_err {
            warn(&format!("step=remount_ro mnt={} err={err}", mnt.display()));
            ops.global_sync();
        }
    }

    let mut last_umount = None;
    for attempt in 0..UMOUNT_RETRIES {
        match ops.umount(mnt, false) {
            Ok(()) => return,
            Err(err) => {
                let retryable = err.is_retryable();
                last_umount = Some(err);
                if !retryable || attempt + 1 >= UMOUNT_RETRIES {
                    break;
                }
                ops.retry_pause();
            }
        }
    }
    if let Some(err) = last_umount {
        warn(&format!(
            "step=umount mnt={} err={err} fallback=MNT_DETACH",
            mnt.display()
        ));
    }
    if let Err(detach_err) = ops.umount(mnt, true) {
        warn(&format!(
            "step=umount_detach mnt={} err={detach_err}",
            mnt.display()
        ));
    }
}

/// Mount `dev` at `mnt` read-only first (or attach to an existing RW superblock without writing),
/// passing an RAII [`MountSession`] to `f`. Cleanup runs unconditionally on drop, even on panic.
pub fn with_mount_ops<T, E>(
    ops: &mut dyn MountOps,
    dev: &Path,
    mnt: &Path,
    warn: &mut dyn FnMut(&str),
    f: impl FnOnce(&mut MountSession<'_, '_>) -> Result<T, E>,
) -> Result<T, E>
where
    E: From<MountFailure>,
{
    let proc_mounts = clear_stale_mount(ops, mnt)?;
    let init = attach_initial_mount(ops, dev, mnt, &proc_mounts)?;
    let mut session = MountSession {
        ops,
        mnt,
        warn,
        mounted_rw: false,
        superblock_already_rw: init.superblock_already_rw,
        shared_ro_mount: init.shared_ro_mount,
    };
    f(&mut session)
}

/// Acquire `/run/mzd-init/usb-fat32.lock`, validate `mnt`, and execute `f` inside an RAII
/// [`MountSession`] backed by native OS mount primitives.
pub fn with_usb_mount<T, E>(
    dev: &Path,
    mnt: &Path,
    lock_timeout: Duration,
    warn: &mut dyn FnMut(&str),
    f: impl FnOnce(&mut MountSession<'_, '_>) -> Result<T, E>,
) -> Result<T, E>
where
    E: From<MountFailure>,
{
    let _lock = acquire_usb_lock(Path::new(LOCK_FILE), lock_timeout)?;
    ensure_mount_dir_nofollow(mnt)?;
    #[cfg(target_os = "linux")]
    let mut ops = LinuxMountOps;
    #[cfg(not(target_os = "linux"))]
    let mut ops = HostMountOps;
    with_mount_ops(&mut ops, dev, mnt, warn, f)
}

/// Flush filesystem buffers for `dir` (`syncfs(2)` on Linux, falling back to `sync(2)`).
pub fn sync_dir_or_global(dir: &Path) {
    #[cfg(target_os = "linux")]
    {
        if sync_fs_linux(dir).is_ok() {
            return;
        }
    }
    #[cfg(not(target_os = "linux"))]
    let _ = dir;
    // SAFETY: Standard POSIX global filesystem flush fallback.
    unsafe {
        libc::sync();
    }
}

#[cfg(target_os = "linux")]
fn path_cstr(step: &'static str, path: &Path) -> Result<std::ffi::CString, MountFailure> {
    use std::os::unix::ffi::OsStrExt;
    std::ffi::CString::new(path.as_os_str().as_bytes())
        .map_err(|_| MountFailure::new(step, format!("NUL byte in path {}", path.display())))
}

#[cfg(target_os = "linux")]
fn sync_fs_linux(dir: &Path) -> Result<(), MountFailure> {
    let f = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_DIRECTORY | libc::O_CLOEXEC)
        .open(dir)
        .map_err(|e| MountFailure::from_io("syncfs_open", &e))?;
    // SAFETY: Valid open directory descriptor; `f` drops immediately after `syncfs`.
    if unsafe { libc::syncfs(f.as_raw_fd()) } == 0 {
        Ok(())
    } else {
        Err(MountFailure::from_io("syncfs", &io::Error::last_os_error()))
    }
}

#[cfg(target_os = "linux")]
struct LinuxMountOps;

#[cfg(target_os = "linux")]
impl MountOps for LinuxMountOps {
    fn read_proc_mounts(&self) -> io::Result<String> {
        fs::read_to_string("/proc/mounts")
    }

    fn mount_vfat(&mut self, dev: &Path, mnt: &Path, mode: MountMode) -> Result<(), MountFailure> {
        const BASE_FLAGS: libc::c_ulong =
            libc::MS_NOATIME | libc::MS_NOSUID | libc::MS_NODEV | libc::MS_NOEXEC;
        let (step, flags) = match mode {
            MountMode::ReadOnly => ("mount_ro", BASE_FLAGS | libc::MS_RDONLY),
            // Omit MS_SYNCHRONOUS on multi-file vfat bursts; explicit syncfs + remount_ro flushes
            // cleanly within ACC-OFF / reboot budgets without per-entry flash write amplification.
            MountMode::ReadWrite => ("mount_rw", BASE_FLAGS),
        };
        let cd = path_cstr(step, dev)?;
        let cm = path_cstr(step, mnt)?;
        let cf = std::ffi::CString::new("vfat").expect("static fstype contains no NUL");
        // SAFETY: Valid NUL-terminated C strings passed to Linux mount(2).
        let rc = unsafe {
            libc::mount(
                cd.as_ptr(),
                cm.as_ptr(),
                cf.as_ptr(),
                flags,
                std::ptr::null(),
            )
        };
        if rc == 0 {
            Ok(())
        } else {
            Err(MountFailure::from_io(step, &io::Error::last_os_error()))
        }
    }

    fn remount_rw(&mut self, mnt: &Path) -> Result<(), MountFailure> {
        let cm = path_cstr("remount_rw", mnt)?;
        let flags: libc::c_ulong = libc::MS_REMOUNT
            | libc::MS_NOATIME
            | libc::MS_NOSUID
            | libc::MS_NODEV
            | libc::MS_NOEXEC;
        // SAFETY: Valid NUL-terminated mountpoint path passed to Linux mount(2) MS_REMOUNT.
        let rc = unsafe {
            libc::mount(
                std::ptr::null(),
                cm.as_ptr(),
                std::ptr::null(),
                flags,
                std::ptr::null(),
            )
        };
        if rc == 0 {
            Ok(())
        } else {
            Err(MountFailure::from_io(
                "remount_rw",
                &io::Error::last_os_error(),
            ))
        }
    }

    fn remount_ro(&mut self, mnt: &Path) -> Result<(), MountFailure> {
        let cm = path_cstr("remount_ro", mnt)?;
        let flags: libc::c_ulong = libc::MS_REMOUNT
            | libc::MS_RDONLY
            | libc::MS_NOATIME
            | libc::MS_NOSUID
            | libc::MS_NODEV
            | libc::MS_NOEXEC;
        // SAFETY: Valid NUL-terminated mountpoint path passed to Linux mount(2) MS_REMOUNT|MS_RDONLY.
        if unsafe {
            libc::mount(
                std::ptr::null(),
                cm.as_ptr(),
                std::ptr::null(),
                flags,
                std::ptr::null(),
            )
        } == 0
        {
            return Ok(());
        }
        // Fallback to minimal `MS_REMOUNT | MS_RDONLY` in case option preservation flags were rejected.
        // SAFETY: Valid NUL-terminated mountpoint path passed to Linux mount(2).
        if unsafe {
            libc::mount(
                std::ptr::null(),
                cm.as_ptr(),
                std::ptr::null(),
                libc::MS_REMOUNT | libc::MS_RDONLY,
                std::ptr::null(),
            )
        } == 0
        {
            Ok(())
        } else {
            Err(MountFailure::from_io(
                "remount_ro",
                &io::Error::last_os_error(),
            ))
        }
    }

    fn sync_fs(&mut self, mnt: &Path) -> Result<(), MountFailure> {
        sync_fs_linux(mnt)
    }

    fn global_sync(&mut self) {
        // SAFETY: Standard POSIX global sync fallback on remount_ro failure.
        unsafe {
            libc::sync();
        }
    }

    fn umount(&mut self, mnt: &Path, detach: bool) -> Result<(), MountFailure> {
        let step = if detach { "umount_detach" } else { "umount" };
        let cm = path_cstr(step, mnt)?;
        let flags = if detach { libc::MNT_DETACH } else { 0 };
        // SAFETY: Valid NUL-terminated mountpoint path passed to Linux umount2(2).
        if unsafe { libc::umount2(cm.as_ptr(), flags) } == 0 {
            Ok(())
        } else {
            Err(MountFailure::from_io(step, &io::Error::last_os_error()))
        }
    }
}

#[cfg(not(target_os = "linux"))]
struct HostMountOps;

#[cfg(not(target_os = "linux"))]
impl MountOps for HostMountOps {
    fn read_proc_mounts(&self) -> io::Result<String> {
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "/proc/mounts unavailable on non-Linux host",
        ))
    }

    fn mount_vfat(
        &mut self,
        _dev: &Path,
        _mnt: &Path,
        mode: MountMode,
    ) -> Result<(), MountFailure> {
        let step = match mode {
            MountMode::ReadOnly => "mount_ro",
            MountMode::ReadWrite => "mount_rw",
        };
        Err(MountFailure::new(
            step,
            "Linux mount(2) unavailable on non-Linux host",
        ))
    }

    fn remount_rw(&mut self, _mnt: &Path) -> Result<(), MountFailure> {
        Err(MountFailure::new(
            "remount_rw",
            "Linux mount(2) unavailable on non-Linux host",
        ))
    }

    fn remount_ro(&mut self, _mnt: &Path) -> Result<(), MountFailure> {
        Err(MountFailure::new(
            "remount_ro",
            "Linux mount(2) unavailable on non-Linux host",
        ))
    }

    fn sync_fs(&mut self, _mnt: &Path) -> Result<(), MountFailure> {
        Ok(())
    }

    fn global_sync(&mut self) {
        // SAFETY: Standard POSIX sync(2).
        unsafe {
            libc::sync();
        }
    }

    fn umount(&mut self, _mnt: &Path, detach: bool) -> Result<(), MountFailure> {
        let step = if detach { "umount_detach" } else { "umount" };
        Err(MountFailure::new(
            step,
            "Linux umount2(2) unavailable on non-Linux host",
        ))
    }
}
