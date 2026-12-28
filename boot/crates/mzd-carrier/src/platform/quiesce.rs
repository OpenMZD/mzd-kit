// SPDX-License-Identifier: GPL-3.0-or-later
//! Pre-kexec storage quiesce (`/proc/mounts` parser, RO remount + `FIFREEZE`, atomic rollback).

use super::PlatformError;
use std::io;

/// Mount status parsed from `/proc/mounts` for a target mountpoint.
#[derive(Debug, Copy, Clone, PartialEq, Eq)]
pub enum MountState {
    NotMounted,
    MountedReadOnly,
    MountedReadWrite,
}

/// Normalize a mountpoint path by stripping redundant trailing slashes (preserving `"/"`).
pub fn normalize_mount_path(path: &str) -> String {
    let trimmed = path.trim_end_matches('/');
    if trimmed.is_empty() {
        "/".to_string()
    } else {
        trimmed.to_string()
    }
}

/// Decode `/proc/mounts` octal escape sequences (e.g. `\040`, `\011`, `\012`, `\134`).
fn unescape_proc_mount_path(raw: &str) -> String {
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'\\'
            && i + 3 < bytes.len()
            && bytes[i + 1..i + 4]
                .iter()
                .all(|&b| (b'0'..=b'7').contains(&b))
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

/// Parse `/proc/mounts` content to determine the current mount status of `target`.
///
/// Normalizes trailing slashes and decodes `/proc/mounts` octal escapes (`\040`, etc.).
/// Uses the *last* matching entry (shadowed mounts win in Linux VFS).
pub fn parse_proc_mounts_state(proc_mounts: &str, target: &str) -> MountState {
    let norm_target = normalize_mount_path(target);
    let mut state = MountState::NotMounted;
    for line in proc_mounts.lines() {
        let mut fields = line.split_whitespace();
        let _dev = fields.next();
        let Some(raw_mnt) = fields.next() else {
            continue;
        };
        let _fstype = fields.next();
        let Some(opts) = fields.next() else { continue };
        let mnt = normalize_mount_path(&unescape_proc_mount_path(raw_mnt));
        if mnt == norm_target {
            let is_ro = opts.split(',').any(|opt| opt == "ro");
            state = if is_ro {
                MountState::MountedReadOnly
            } else {
                MountState::MountedReadWrite
            };
        }
    }
    state
}

/// Find the deepest (longest-prefix) mountpoint in `/proc/mounts` containing `path`.
///
/// Uses the *last* entry for any given mountpoint (shadowed mounts win in Linux VFS).
pub fn find_containing_mount(proc_mounts: &str, path: &str) -> Option<(String, MountState)> {
    let norm_path = normalize_mount_path(path);
    let mut best: Option<(String, MountState)> = None;
    for line in proc_mounts.lines() {
        let mut fields = line.split_whitespace();
        let _dev = fields.next();
        let Some(raw_mnt) = fields.next() else {
            continue;
        };
        let _fstype = fields.next();
        let Some(opts) = fields.next() else { continue };
        let mnt = normalize_mount_path(&unescape_proc_mount_path(raw_mnt));
        let matches = mnt == "/"
            || norm_path == mnt
            || norm_path
                .strip_prefix(mnt.as_str())
                .is_some_and(|rest| rest.starts_with('/'));
        if !matches {
            continue;
        }
        let state = if opts.split(',').any(|opt| opt == "ro") {
            MountState::MountedReadOnly
        } else {
            MountState::MountedReadWrite
        };
        let replace = match &best {
            None => true,
            Some((prev_mnt, _)) => mnt.len() >= prev_mnt.len(),
        };
        if replace {
            best = Some((mnt, state));
        }
    }
    best
}

/// A mount target scheduled for pre-kexec storage quiesce.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QuiesceTarget {
    pub mount_point: String,
    /// If true (stock secondary mounts like `/tmp/mnt/data_persist`), an `EBUSY` remount
    /// falls back to `FIFREEZE` (when supported) + double `sync()` instead of aborting kexec.
    /// If false (`CMUBOOT`), `EBUSY` fails closed.
    pub allow_ebusy: bool,
    /// True when `/proc/mounts` was unreadable so `ENOENT`/`EINVAL` means "not mounted".
    pub mount_state_unknown: bool,
}

/// Recorded state of mounts transitioned during `quiesce_mounts_with_ops` for clean rollback.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct QuiesceRollbackState {
    pub remounted_ro: Vec<String>,
    pub frozen: Vec<String>,
}

/// Low-level OS mount/freeze operations boundary (enables deterministic unit testing without root).
pub trait QuiesceOps {
    fn sync(&mut self);
    /// Remount `mount_point` read-only; returns `Err(errno)` on failure.
    fn remount_ro(&mut self, mount_point: &str) -> Result<(), i32>;
    /// Remount `mount_point` read-write; returns `Err(errno)` on failure.
    fn remount_rw(&mut self, mount_point: &str) -> Result<(), i32>;
    /// Freeze `mount_point` (`ioctl(FIFREEZE)`); returns `Err(errno)` on failure.
    fn freeze_fs(&mut self, mount_point: &str) -> Result<(), i32>;
    /// Thaw `mount_point` (`ioctl(FITHAW)`); returns `Err(errno)` on failure.
    fn thaw_fs(&mut self, mount_point: &str) -> Result<(), i32>;
}

/// Build the ordered, deduplicated list of mountpoints to quiesce before kexec.
///
/// 1. If `boot_mount_path` resolves (via `/proc/mounts`) to a non-root RW mountpoint (`CMUBOOT`),
///    it is queued FIRST as **strict** (`allow_ebusy = false`).
/// 2. If `quiesce_mount_path` (default `/tmp/mnt/data_persist`) is mounted RW (or `/proc/mounts`
///    is unavailable) and not already queued above, it is queued with `allow_ebusy = tolerate_busy_stock`.
pub fn plan_quiesce_targets(
    proc_mounts: Option<&str>,
    boot_mount_path: Option<&str>,
    quiesce_mount_path: &str,
    tolerate_busy_stock: bool,
) -> Vec<QuiesceTarget> {
    let mut targets = Vec::new();

    if let (Some(contents), Some(boot_raw)) = (proc_mounts, boot_mount_path)
        && let Some((mp, state)) = find_containing_mount(contents, boot_raw)
        && mp != "/"
        && state == MountState::MountedReadWrite
    {
        targets.push(QuiesceTarget {
            mount_point: mp,
            allow_ebusy: false,
            mount_state_unknown: false,
        });
    }

    let stock_mp = normalize_mount_path(quiesce_mount_path);
    if !targets.iter().any(|t| t.mount_point == stock_mp) {
        let known_state = proc_mounts.map(|contents| parse_proc_mounts_state(contents, &stock_mp));
        match known_state {
            Some(MountState::NotMounted) | Some(MountState::MountedReadOnly) => {}
            Some(MountState::MountedReadWrite) => {
                targets.push(QuiesceTarget {
                    mount_point: stock_mp,
                    allow_ebusy: tolerate_busy_stock,
                    mount_state_unknown: false,
                });
            }
            None => {
                targets.push(QuiesceTarget {
                    mount_point: stock_mp,
                    allow_ebusy: tolerate_busy_stock,
                    mount_state_unknown: true,
                });
            }
        }
    }

    targets
}

/// Execute storage quiesce across all planned targets with atomic rollback on failure.
pub fn quiesce_mounts_with_ops(
    targets: &[QuiesceTarget],
    ops: &mut dyn QuiesceOps,
    rollback: &mut QuiesceRollbackState,
) -> Result<(), PlatformError> {
    // 1. Flush all dirty page-cache buffers globally (including CMUBOOT FAT32 & stock relfs).
    ops.sync();

    for target in targets {
        match ops.remount_ro(&target.mount_point) {
            Ok(()) => {
                rollback.remounted_ro.push(target.mount_point.clone());
            }
            Err(errno)
                if target.mount_state_unknown
                    && (errno == libc::ENOENT || errno == libc::EINVAL) =>
            {
                // /proc/mounts unavailable and target is not mounted.
            }
            Err(errno) if target.allow_ebusy && errno == libc::EBUSY => {
                // Stock Mazda `sm_svclauncher -l jciUpdateS` holds `O_WRONLY` on
                // `/tmp/mnt/data_persist/reflash/reflash.log` by the time USB SD enumerates.
                // Attempt `FIFREEZE` (when non-root & supported by filesystem), then double-sync().
                let mut froze = false;
                if target.mount_point != "/" && ops.freeze_fs(&target.mount_point).is_ok() {
                    rollback.frozen.push(target.mount_point.clone());
                    froze = true;
                }
                ops.sync();
                eprintln!(
                    "WARN: quiesce_storage: {} busy (EBUSY, open stock fd); {}",
                    target.mount_point,
                    if froze {
                        "quiesced via FIFREEZE + sync()"
                    } else {
                        "flushed cleanly via double sync()"
                    }
                );
            }
            Err(errno) => {
                let err = io::Error::from_raw_os_error(errno);
                // Roll back any already-quiesced mounts before returning Err!
                let _ = restore_mounts_with_ops(ops, rollback);
                return Err(PlatformError::StorageQuiesce(format!(
                    "remount RO failed for {}: {err}",
                    target.mount_point
                )));
            }
        }
    }

    // Final global sync after all remounts/freezes.
    ops.sync();
    Ok(())
}

/// Restore all frozen and remounted-RO mounts back to active read-write state.
pub fn restore_mounts_with_ops(
    ops: &mut dyn QuiesceOps,
    rollback: &mut QuiesceRollbackState,
) -> Result<(), PlatformError> {
    let mut first_err: Option<PlatformError> = None;

    for target in rollback.frozen.drain(..).rev() {
        if let Err(errno) = ops.thaw_fs(&target)
            && first_err.is_none()
        {
            let err = io::Error::from_raw_os_error(errno);
            first_err = Some(PlatformError::StorageQuiesce(format!(
                "FITHAW restore failed for {target}: {err}"
            )));
        }
    }

    for target in rollback.remounted_ro.drain(..).rev() {
        if let Err(errno) = ops.remount_rw(&target)
            && first_err.is_none()
        {
            let err = io::Error::from_raw_os_error(errno);
            first_err = Some(PlatformError::StorageQuiesce(format!(
                "remount RW restore failed for {target}: {err}"
            )));
        }
    }

    match first_err {
        Some(e) => Err(e),
        None => Ok(()),
    }
}

/// Real Linux `mount(2)` / `sync(2)` / `FIFREEZE` / `FITHAW` implementation of [`QuiesceOps`].
#[cfg(target_os = "linux")]
pub(super) struct LinuxQuiesceOps;

#[cfg(target_os = "linux")]
impl LinuxQuiesceOps {
    // Linux `<linux/fs.h>`:
    //   FIFREEZE = _IOWR('X', 119, int) = 0xC0045877
    //   FITHAW   = _IOWR('X', 120, int) = 0xC0045878
    const FIFREEZE: libc::c_ulong = 0xC004_5877;
    const FITHAW: libc::c_ulong = 0xC004_5878;

    fn run_fs_ioctl(mount_point: &str, request: libc::c_ulong) -> Result<(), i32> {
        use std::fs;
        use std::os::fd::AsRawFd;
        use std::os::unix::fs::OpenOptionsExt;

        let dir = fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_DIRECTORY | libc::O_CLOEXEC | libc::O_NOFOLLOW)
            .open(mount_point)
            .map_err(|e| e.raw_os_error().unwrap_or(libc::EIO))?;
        let rc = unsafe { libc::ioctl(dir.as_raw_fd(), request as _, 0 as libc::c_int) };
        if rc != 0 {
            return Err(io::Error::last_os_error()
                .raw_os_error()
                .unwrap_or(libc::EIO));
        }
        Ok(())
    }
}

#[cfg(target_os = "linux")]
impl QuiesceOps for LinuxQuiesceOps {
    fn sync(&mut self) {
        unsafe {
            libc::sync();
        }
    }

    fn remount_ro(&mut self, mount_point: &str) -> Result<(), i32> {
        use std::ffi::CString;

        let c_target = CString::new(mount_point).map_err(|_| libc::EINVAL)?;
        let rc = unsafe {
            libc::mount(
                std::ptr::null(),
                c_target.as_ptr(),
                std::ptr::null(),
                libc::MS_REMOUNT | libc::MS_RDONLY,
                std::ptr::null(),
            )
        };
        if rc != 0 {
            return Err(io::Error::last_os_error()
                .raw_os_error()
                .unwrap_or(libc::EIO));
        }
        Ok(())
    }

    fn remount_rw(&mut self, mount_point: &str) -> Result<(), i32> {
        use std::ffi::CString;

        let c_target = CString::new(mount_point).map_err(|_| libc::EINVAL)?;
        let rc = unsafe {
            libc::mount(
                std::ptr::null(),
                c_target.as_ptr(),
                std::ptr::null(),
                libc::MS_REMOUNT,
                std::ptr::null(),
            )
        };
        if rc != 0 {
            return Err(io::Error::last_os_error()
                .raw_os_error()
                .unwrap_or(libc::EIO));
        }
        Ok(())
    }

    fn freeze_fs(&mut self, mount_point: &str) -> Result<(), i32> {
        Self::run_fs_ioctl(mount_point, Self::FIFREEZE)
    }

    fn thaw_fs(&mut self, mount_point: &str) -> Result<(), i32> {
        Self::run_fs_ioctl(mount_point, Self::FITHAW)
    }
}
