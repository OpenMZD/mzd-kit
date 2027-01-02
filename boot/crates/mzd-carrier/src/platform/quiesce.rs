// SPDX-License-Identifier: GPL-3.0-or-later
//! Pre-kexec storage quiesce (`/proc/mounts` target planner + Linux `sync`/`MS_REMOUNT` execution).

#[cfg(target_os = "linux")]
use super::PlatformError;
pub use mzd_boot_kexec::proc_mounts::normalize_mount_path;
use mzd_boot_kexec::proc_mounts::parse_proc_mounts;

/// Mount status parsed from `/proc/mounts` for a target mountpoint.
#[derive(Debug, Copy, Clone, PartialEq, Eq)]
pub enum MountState {
    NotMounted,
    MountedReadOnly,
    MountedReadWrite,
}

/// Parse `/proc/mounts` content to determine the current mount status of `target`.
///
/// Normalizes trailing slashes and decodes `/proc/mounts` octal escapes via the canonical
/// `mzd_boot_kexec::proc_mounts` parser. Uses the *last* matching entry (shadowed mounts win).
pub fn parse_proc_mounts_state(proc_mounts: &str, target: &str) -> MountState {
    let norm_target = normalize_mount_path(target);
    let mut state = MountState::NotMounted;
    for entry in parse_proc_mounts(proc_mounts) {
        if entry.mountpoint == norm_target {
            state = if entry.has_option("ro") {
                MountState::MountedReadOnly
            } else {
                MountState::MountedReadWrite
            };
        }
    }
    state
}

/// Find the deepest (longest-prefix) mountpoint in `/proc/mounts` containing `path`.
pub fn find_containing_mount(proc_mounts: &str, path: &str) -> Option<(String, MountState)> {
    let norm_path = normalize_mount_path(path);
    let mut best: Option<(String, MountState)> = None;
    for entry in parse_proc_mounts(proc_mounts) {
        let is_ro = entry.has_option("ro");
        let mnt = entry.mountpoint;
        let matches = mnt == "/"
            || norm_path == mnt
            || norm_path
                .strip_prefix(mnt.as_str())
                .is_some_and(|rest| rest.starts_with('/'));
        if !matches {
            continue;
        }
        let state = if is_ro {
            MountState::MountedReadOnly
        } else {
            MountState::MountedReadWrite
        };
        if best
            .as_ref()
            .is_none_or(|(prev_mnt, _)| mnt.len() >= prev_mnt.len())
        {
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
    /// falls back to double `sync()` instead of aborting kexec. If false (`CMUBOOT`), `EBUSY`
    /// fails closed.
    pub allow_ebusy: bool,
    /// True when `/proc/mounts` was unreadable so `ENOENT`/`EINVAL` means "not mounted".
    pub mount_state_unknown: bool,
}

/// Recorded state of mounts transitioned RO during quiesce for clean RW rollback.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct QuiesceRollbackState {
    pub remounted_ro: Vec<String>,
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

#[cfg(target_os = "linux")]
fn remount_linux(mount_point: &str, read_only: bool) -> Result<(), i32> {
    let c_target = std::ffi::CString::new(mount_point).map_err(|_| libc::EINVAL)?;
    let flags = if read_only {
        libc::MS_REMOUNT | libc::MS_RDONLY
    } else {
        libc::MS_REMOUNT
    };
    // SAFETY: Valid NUL-terminated mountpoint path and standard `MS_REMOUNT` flags.
    let rc = unsafe {
        libc::mount(
            std::ptr::null(),
            c_target.as_ptr(),
            std::ptr::null(),
            flags,
            std::ptr::null(),
        )
    };
    if rc != 0 {
        return Err(std::io::Error::last_os_error()
            .raw_os_error()
            .unwrap_or(libc::EIO));
    }
    Ok(())
}

/// Execute storage quiesce across all planned targets on Linux with atomic RW rollback on failure.
#[cfg(target_os = "linux")]
pub(super) fn quiesce_mounts_linux(
    targets: &[QuiesceTarget],
    rollback: &mut QuiesceRollbackState,
) -> Result<(), PlatformError> {
    // 1. Flush all dirty page-cache buffers globally (including CMUBOOT FAT32 & stock relfs).
    unsafe {
        libc::sync();
    }

    for target in targets {
        match remount_linux(&target.mount_point, true) {
            Ok(()) => {
                rollback.remounted_ro.push(target.mount_point.clone());
            }
            Err(errno)
                if target.mount_state_unknown
                    && (errno == libc::ENOENT || errno == libc::EINVAL) => {}
            Err(errno) if target.allow_ebusy && errno == libc::EBUSY => {
                // Stock Mazda `sm_svclauncher -l jciUpdateS` holds `O_WRONLY` on
                // `/tmp/mnt/data_persist/reflash/reflash.log` (RelFS has no FIFREEZE); flush cleanly.
                unsafe {
                    libc::sync();
                }
                eprintln!(
                    "WARN: quiesce_storage: {} busy (EBUSY, open stock fd); flushed cleanly via double sync()",
                    target.mount_point
                );
            }
            Err(errno) => {
                let err = std::io::Error::from_raw_os_error(errno);
                let _ = restore_mounts_linux(rollback);
                return Err(PlatformError::StorageQuiesce(format!(
                    "remount RO failed for {}: {err}",
                    target.mount_point
                )));
            }
        }
    }

    unsafe {
        libc::sync();
    }
    Ok(())
}

/// Restore all remounted-RO mounts back to active read-write state on Linux.
#[cfg(target_os = "linux")]
pub(super) fn restore_mounts_linux(
    rollback: &mut QuiesceRollbackState,
) -> Result<(), PlatformError> {
    let mut first_err: Option<PlatformError> = None;
    for target in rollback.remounted_ro.drain(..).rev() {
        if let Err(errno) = remount_linux(&target, false)
            && first_err.is_none()
        {
            let err = std::io::Error::from_raw_os_error(errno);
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
