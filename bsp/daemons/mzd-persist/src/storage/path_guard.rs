// SPDX-License-Identifier: GPL-3.0-or-later
//! Symlink-free path canonicalization, mount-boundary guards, and safe directory suffix creation.

use super::classify::{
    base_block_device, classify_device, find_mount_for_canonical_path, is_cmu_boot_partition,
    parse_proc_mounts,
};
use super::{
    AccessMode, CMUBOOT_MARKER_FILE, DeviceSafety, MountEntry, StorageError, StoragePlatform,
};
use crate::integrity::open_dir_nofollow;
use std::ffi::OsString;
use std::fs;
use std::io;
use std::os::unix::fs::MetadataExt;
use std::path::{Component, Path, PathBuf};

pub(super) struct SafePathResolution {
    pub(super) ancestor: PathBuf,
    pub(super) canon_ancestor: PathBuf,
    pub(super) suffix: Vec<OsString>,
}

/// Resolve `dir` safely without falling back to raw un-canonicalized paths:
/// - Rejects any `Component::ParentDir` (`..`).
/// - Walks up via `symlink_metadata` (never `exists()`, so dangling symlinks are caught and rejected).
/// - Rejects any symlink or non-directory component at the deepest existing ancestor.
/// - Canonicalizes the deepest existing ancestor (fail closed on error).
pub(super) fn resolve_deepest_safe_ancestor(
    dir: &Path,
) -> Result<SafePathResolution, StorageError> {
    if dir.as_os_str().is_empty() {
        return Err(StorageError::ForbiddenDevice(
            "empty storage directory path".to_string(),
        ));
    }
    for comp in dir.components() {
        if matches!(comp, Component::ParentDir) {
            return Err(StorageError::ForbiddenDevice(format!(
                "path traversal `..` rejected in {}",
                dir.display()
            )));
        }
    }

    let mut cur = dir.to_path_buf();
    let mut rev_suffix: Vec<OsString> = Vec::new();
    let ancestor = loop {
        match fs::symlink_metadata(&cur) {
            Ok(meta) => {
                if meta.file_type().is_symlink() {
                    return Err(StorageError::ForbiddenDevice(format!(
                        "symlink rejected at {}",
                        cur.display()
                    )));
                }
                if !meta.file_type().is_dir() {
                    return Err(StorageError::ForbiddenDevice(format!(
                        "non-directory path component at {}",
                        cur.display()
                    )));
                }
                break cur;
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                let Some(name) = cur.file_name() else {
                    return Err(StorageError::ForbiddenDevice(format!(
                        "no existing ancestor found for {}",
                        dir.display()
                    )));
                };
                if name == "." || name == ".." {
                    return Err(StorageError::ForbiddenDevice(format!(
                        "traversal segment rejected in {}",
                        dir.display()
                    )));
                }
                rev_suffix.push(name.to_os_string());
                let Some(parent) = cur.parent() else {
                    return Err(StorageError::ForbiddenDevice(format!(
                        "no existing parent for {}",
                        cur.display()
                    )));
                };
                cur = if parent.as_os_str().is_empty() {
                    PathBuf::from(".")
                } else {
                    parent.to_path_buf()
                };
            }
            Err(e) => {
                return Err(StorageError::ForbiddenDevice(format!(
                    "cannot inspect path {}: {e}",
                    cur.display()
                )));
            }
        }
    };

    let canon_ancestor = fs::canonicalize(&ancestor).map_err(|e| {
        StorageError::ForbiddenDevice(format!(
            "failed to canonicalize {}: {e}",
            ancestor.display()
        ))
    })?;
    rev_suffix.reverse();

    Ok(SafePathResolution {
        ancestor,
        canon_ancestor,
        suffix: rev_suffix,
    })
}

/// Verify that every directory component between `base` and `target` (inclusive) is a real
/// non-symlink directory residing on `expected_st_dev`.
fn verify_no_symlinks_or_submounts(
    base: &Path,
    target: &Path,
    expected_st_dev: u64,
) -> Result<(), StorageError> {
    let Ok(rel) = target.strip_prefix(base) else {
        return Err(StorageError::ForbiddenDevice(format!(
            "path {} escapes mount root {}",
            target.display(),
            base.display()
        )));
    };
    let mut cur = base.to_path_buf();
    for comp in rel.components() {
        match comp {
            Component::Normal(seg) => {
                cur.push(seg);
                let meta = fs::symlink_metadata(&cur).map_err(|e| {
                    StorageError::ForbiddenDevice(format!("cannot inspect {}: {e}", cur.display()))
                })?;
                if meta.file_type().is_symlink() {
                    return Err(StorageError::ForbiddenDevice(format!(
                        "symlink rejected along mount path at {}",
                        cur.display()
                    )));
                }
                if !meta.file_type().is_dir() {
                    return Err(StorageError::ForbiddenDevice(format!(
                        "non-directory component at {}",
                        cur.display()
                    )));
                }
                if meta.dev() != expected_st_dev {
                    return Err(StorageError::ForbiddenDevice(format!(
                        "sub-mount/device change detected at {} (st_dev {} != mount {})",
                        cur.display(),
                        meta.dev(),
                        expected_st_dev
                    )));
                }
            }
            Component::CurDir => {}
            _ => {
                return Err(StorageError::ForbiddenDevice(format!(
                    "unsafe path component in {}",
                    target.display()
                )));
            }
        }
    }
    Ok(())
}

pub(super) struct VerifiedMount {
    pub(super) entry: MountEntry,
    pub(super) resolved_device: String,
    pub(super) mount_st_dev: u64,
    pub(super) resolution: SafePathResolution,
}

pub(super) fn verify_removable_dir_internal(
    dir: &Path,
    access_mode: AccessMode,
    platform: &dyn StoragePlatform,
) -> Result<VerifiedMount, StorageError> {
    let resolution = resolve_deepest_safe_ancestor(dir)?;

    let raw_mounts = platform
        .read_proc_mounts()
        .map_err(|e| StorageError::Io(format!("failed reading /proc/mounts: {e}")))?;
    let mounts = parse_proc_mounts(&raw_mounts);

    let Some(entry) = find_mount_for_canonical_path(&mounts, &resolution.canon_ancestor) else {
        return Err(StorageError::ForbiddenDevice(format!(
            "no mount entry found for {}",
            resolution.canon_ancestor.display()
        )));
    };

    platform.verify_mount_boundary(&entry.mount_point)?;
    let (_, mount_st_dev) = open_dir_nofollow(&entry.mount_point, None)
        .map_err(|e| StorageError::ForbiddenDevice(e.to_string()))?;

    let canon_mp = fs::canonicalize(&entry.mount_point).map_err(|e| {
        StorageError::ForbiddenDevice(format!(
            "cannot canonicalize mountpoint {}: {e}",
            entry.mount_point.display()
        ))
    })?;

    verify_no_symlinks_or_submounts(&canon_mp, &resolution.canon_ancestor, mount_st_dev)?;
    if resolution.ancestor.starts_with(&entry.mount_point) {
        verify_no_symlinks_or_submounts(&entry.mount_point, &resolution.ancestor, mount_st_dev)?;
    }

    if is_cmu_boot_partition(&entry.mount_point) {
        return Err(StorageError::ForbiddenDevice(format!(
            "mountpoint {} contains {CMUBOOT_MARKER_FILE} (CMUBOOT boot partition is off-limits)",
            entry.mount_point.display()
        )));
    }

    let resolved_dev_path = platform.resolve_device_path(Path::new(&entry.device));
    let resolved_device = resolved_dev_path.to_string_lossy().to_string();
    let sys = base_block_device(&resolved_device)
        .map(|b| platform.inspect_sys_block(&b))
        .unwrap_or_default();

    match classify_device(&resolved_device, &entry.fstype, &sys) {
        DeviceSafety::SafeRemovable => {
            if access_mode == AccessMode::ReadWrite && entry.read_only {
                return Err(StorageError::MountFailed(format!(
                    "{} ({}) is mounted read-only",
                    entry.mount_point.display(),
                    resolved_device
                )));
            }
            Ok(VerifiedMount {
                entry: entry.clone(),
                resolved_device,
                mount_st_dev,
                resolution,
            })
        }
        DeviceSafety::ForbiddenInternalFlash(reason) => Err(StorageError::ForbiddenDevice(reason)),
        DeviceSafety::VolatileRam(reason) => Err(StorageError::ForbiddenDevice(format!(
            "volatile RAM filesystem rejected for persistence: {reason}"
        ))),
        DeviceSafety::Unverified(reason) => Err(StorageError::ForbiddenDevice(reason)),
    }
}

/// Verify whether `dir` resides on a safe writable removable device according to `/proc/mounts`.
pub fn verify_removable_dir(
    dir: &Path,
    platform: &dyn StoragePlatform,
) -> Result<MountEntry, StorageError> {
    verify_removable_dir_with_mode(dir, AccessMode::ReadWrite, platform)
}

/// Verify whether `dir` resides on a safe removable device under `access_mode`
/// (`AccessMode::ReadOnly` permits RO mounts; `ReadWrite`/`QuiesceFast` require RW).
pub fn verify_removable_dir_with_mode(
    dir: &Path,
    access_mode: AccessMode,
    platform: &dyn StoragePlatform,
) -> Result<MountEntry, StorageError> {
    verify_removable_dir_internal(dir, access_mode, platform).map(|v| v.entry)
}

/// Create remaining non-existent `suffix` segments one-by-one under `base`, verifying
/// `O_DIRECTORY | O_NOFOLLOW` and `expected_st_dev` at every single step (never crosses an
/// unmounted mountpoint).
pub(super) fn create_suffix_on_dev(
    base: &Path,
    suffix: &[OsString],
    expected_st_dev: Option<u64>,
) -> Result<(PathBuf, u64), StorageError> {
    let (_, mut cur_dev) =
        open_dir_nofollow(base, expected_st_dev).map_err(|e| StorageError::Io(e.to_string()))?;
    let expected = Some(expected_st_dev.unwrap_or(cur_dev));

    let mut cur = base.to_path_buf();
    for seg in suffix {
        let _ = open_dir_nofollow(&cur, expected).map_err(|e| StorageError::Io(e.to_string()))?;
        cur.push(seg);
        match fs::create_dir(&cur) {
            Ok(()) => {}
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
            Err(e) => {
                return Err(StorageError::Io(format!(
                    "create_dir {} failed: {e}",
                    cur.display()
                )));
            }
        }
        let (_, dev) =
            open_dir_nofollow(&cur, expected).map_err(|e| StorageError::Io(e.to_string()))?;
        cur_dev = dev;
    }
    Ok((cur, cur_dev))
}
