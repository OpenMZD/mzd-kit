// SPDX-License-Identifier: GPL-3.0-or-later
//! Removable storage backend discovery (`discover_storage`) and writability probing.

use super::classify::{
    base_block_device, classify_device, find_mount_for_path, is_cmu_boot_partition,
    parse_proc_mounts,
};
use super::path_guard::{
    create_suffix_on_dev, resolve_deepest_safe_ancestor, verify_removable_dir_internal,
};
use super::{
    AccessMode, DATA_SUBDIR_NAME, DeviceSafety, DiscoveryConfig, MountEntry, StorageError,
    StorageMode, StoragePlatform, StoragePolicy,
};
use crate::integrity::open_dir_nofollow;
use std::ffi::OsString;
use std::fs::{self, OpenOptions};
use std::io;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

static PROBE_SEQ: AtomicU64 = AtomicU64::new(1);

/// Prepare `<mount_point>/greenlight-data` safely on `mount_st_dev` (rejecting symlinks & sub-mounts).
fn ensure_data_subdir_on_mount(
    mount_point: &Path,
    mount_st_dev: u64,
    access_mode: AccessMode,
) -> Result<Option<PathBuf>, StorageError> {
    let data_dir = mount_point.join(DATA_SUBDIR_NAME);
    match fs::symlink_metadata(&data_dir) {
        Ok(meta) => {
            if meta.file_type().is_symlink() {
                return Err(StorageError::ForbiddenDevice(format!(
                    "symlink rejected at {}",
                    data_dir.display()
                )));
            }
            if !meta.file_type().is_dir() {
                return Err(StorageError::ForbiddenDevice(format!(
                    "non-directory at {}",
                    data_dir.display()
                )));
            }
            let _ = open_dir_nofollow(&data_dir, Some(mount_st_dev))
                .map_err(|e| StorageError::ForbiddenDevice(e.to_string()))?;
            Ok(Some(data_dir))
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => match access_mode {
            AccessMode::ReadOnly | AccessMode::QuiesceFast => Ok(None),
            AccessMode::ReadWrite => {
                let (created, _) = create_suffix_on_dev(
                    mount_point,
                    &[OsString::from(DATA_SUBDIR_NAME)],
                    Some(mount_st_dev),
                )?;
                Ok(Some(created))
            }
        },
        Err(e) => Err(StorageError::Io(format!(
            "stat {} failed: {e}",
            data_dir.display()
        ))),
    }
}

enum CandidateOutcome {
    Selected(StorageMode),
    AlreadyRoFallback(StorageMode),
    Skipped { quiesce_reason: Option<String> },
}

fn evaluate_candidate_mount(
    entry: &MountEntry,
    access_mode: AccessMode,
    platform: &dyn StoragePlatform,
) -> CandidateOutcome {
    if access_mode == AccessMode::ReadWrite && entry.read_only {
        return CandidateOutcome::Skipped {
            quiesce_reason: None,
        };
    }
    if let Err(e) = platform.verify_mount_boundary(&entry.mount_point) {
        return CandidateOutcome::Skipped {
            quiesce_reason: (access_mode == AccessMode::QuiesceFast).then(|| {
                format!(
                    "removable mount {} ({}, {}) skipped before quiesce: {e}",
                    entry.mount_point.display(),
                    entry.device,
                    entry.fstype
                )
            }),
        };
    }
    if is_cmu_boot_partition(&entry.mount_point) {
        return CandidateOutcome::Skipped {
            quiesce_reason: None,
        };
    }
    let mp_dev = match open_dir_nofollow(&entry.mount_point, None) {
        Ok((_, dev)) => dev,
        Err(e) => {
            return CandidateOutcome::Skipped {
                quiesce_reason: (access_mode == AccessMode::QuiesceFast).then(|| {
                    format!(
                        "removable mount {} ({}, {}) already inaccessible before quiesce (USB/SD likely disconnected by ACC power cut; prior rw,sync commits durable): {e}",
                        entry.mount_point.display(),
                        entry.device,
                        entry.fstype
                    )
                }),
            };
        }
    };

    let resolved_dev = platform
        .resolve_device_path(Path::new(&entry.device))
        .to_string_lossy()
        .to_string();
    let base_dev = base_block_device(&resolved_dev);
    let sys = base_dev
        .as_deref()
        .map(|b| platform.inspect_sys_block(b))
        .unwrap_or_default();
    match classify_device(&resolved_dev, &entry.fstype, &sys) {
        DeviceSafety::SafeRemovable => {}
        DeviceSafety::Unverified(reason) => {
            let quiesce_reason = (access_mode == AccessMode::QuiesceFast).then(|| {
                match base_dev.as_deref() {
                    Some(base) if base.starts_with("sd") && sys.sysfs_target.is_none() => {
                        format!(
                            "removable mount {} ({}, {}) already disconnected before quiesce (sysfs /sys/block/{base} gone after ACC power cut; prior rw,sync commits durable)",
                            entry.mount_point.display(),
                            resolved_dev,
                            entry.fstype
                        )
                    }
                    _ => format!(
                        "removable mount {} ({}, {}) skipped before quiesce: {reason}",
                        entry.mount_point.display(),
                        resolved_dev,
                        entry.fstype
                    ),
                }
            });
            return CandidateOutcome::Skipped { quiesce_reason };
        }
        DeviceSafety::ForbiddenInternalFlash(_) | DeviceSafety::VolatileRam(_) => {
            return CandidateOutcome::Skipped {
                quiesce_reason: None,
            };
        }
    }

    let data_dir = match ensure_data_subdir_on_mount(&entry.mount_point, mp_dev, access_mode) {
        Ok(Some(dir)) => {
            if access_mode == AccessMode::ReadWrite && !probe_writable(&dir, Some(mp_dev)) {
                return CandidateOutcome::Skipped {
                    quiesce_reason: None,
                };
            }
            dir
        }
        Ok(None) => entry.mount_point.join(DATA_SUBDIR_NAME),
        Err(e) => {
            return CandidateOutcome::Skipped {
                quiesce_reason: (access_mode == AccessMode::QuiesceFast).then(|| {
                    format!(
                        "removable mount {} ({}, {}) data dir inaccessible before quiesce: {e}",
                        entry.mount_point.display(),
                        resolved_dev,
                        entry.fstype
                    )
                }),
            };
        }
    };

    let candidate_mode = StorageMode::Persistent {
        data_dir,
        mount_point: Some(entry.mount_point.clone()),
        backing_device: Some(resolved_dev),
        fstype: Some(entry.fstype.clone()),
        read_only: access_mode == AccessMode::ReadOnly || entry.read_only,
        expected_st_dev: Some(mp_dev),
    };

    // In QuiesceFast, prefer an active RW removable mount over an already-RO mount so a
    // write-protected/already-quiesced mount never shadows a secondary RW removable mount.
    if access_mode == AccessMode::QuiesceFast && entry.read_only {
        CandidateOutcome::AlreadyRoFallback(candidate_mode)
    } else {
        CandidateOutcome::Selected(candidate_mode)
    }
}

/// Discover and validate the active storage backend (gracefully falling back to `InMemory`).
pub fn discover_storage(cfg: &DiscoveryConfig, platform: &mut dyn StoragePlatform) -> StorageMode {
    if let Some(ref explicit) = cfg.explicit_dir {
        return match cfg.policy {
            StoragePolicy::ExplicitDirectory => discover_explicit_dir(explicit, cfg.access_mode),
            StoragePolicy::RemovableOnly => {
                discover_removable_explicit(explicit, cfg.access_mode, platform)
            }
        };
    }

    let raw_mounts = match platform.read_proc_mounts() {
        Ok(s) => s,
        Err(e) => {
            return StorageMode::InMemory {
                reason: format!("cannot inspect /proc/mounts ({e}); using in-memory fallback"),
            };
        }
    };
    let mounts = parse_proc_mounts(&raw_mounts);

    let mut already_ro_fallback: Option<StorageMode> = None;
    let mut quiesce_rejection_reason: Option<String> = None;

    for mp in &cfg.candidate_mounts {
        let Some(entry) = find_mount_for_path(&mounts, mp).filter(|e| e.mount_point == *mp) else {
            continue;
        };
        match evaluate_candidate_mount(entry, cfg.access_mode, platform) {
            CandidateOutcome::Selected(mode) => return mode,
            CandidateOutcome::AlreadyRoFallback(mode) => {
                if already_ro_fallback.is_none() {
                    already_ro_fallback = Some(mode);
                }
            }
            CandidateOutcome::Skipped { quiesce_reason } => {
                if quiesce_rejection_reason.is_none() {
                    quiesce_rejection_reason = quiesce_reason;
                }
            }
        }
    }

    if let Some(ro_mode) = already_ro_fallback {
        return ro_mode;
    }

    StorageMode::InMemory {
        reason: match cfg.access_mode {
            AccessMode::ReadOnly => "no readable removable SD/USB data partition mounted".into(),
            AccessMode::QuiesceFast => quiesce_rejection_reason.unwrap_or_else(|| {
                "no already-mounted writable removable SD/USB partition to quiesce".into()
            }),
            AccessMode::ReadWrite => "no writable removable SD/USB data partition mounted".into(),
        },
    }
}

fn discover_explicit_dir(explicit: &Path, access_mode: AccessMode) -> StorageMode {
    let res = match resolve_deepest_safe_ancestor(explicit) {
        Ok(r) => r,
        Err(e) => {
            return StorageMode::InMemory {
                reason: format!("explicit directory {} rejected: {e}", explicit.display()),
            };
        }
    };

    match access_mode {
        AccessMode::ReadOnly | AccessMode::QuiesceFast => {
            if !res.suffix.is_empty() {
                let mode_label = if access_mode == AccessMode::ReadOnly {
                    "read-only mode"
                } else {
                    "quiesce-fast mode"
                };
                return StorageMode::InMemory {
                    reason: format!(
                        "explicit directory {} does not exist ({mode_label})",
                        explicit.display()
                    ),
                };
            }
            match open_dir_nofollow(explicit, None) {
                Ok((_, dev)) => StorageMode::Persistent {
                    data_dir: explicit.to_path_buf(),
                    mount_point: None,
                    backing_device: Some("explicit-dir".to_string()),
                    fstype: None,
                    read_only: access_mode == AccessMode::ReadOnly,
                    expected_st_dev: Some(dev),
                },
                Err(e) => {
                    let verb = if access_mode == AccessMode::ReadOnly {
                        "unreadable"
                    } else {
                        "inaccessible"
                    };
                    StorageMode::InMemory {
                        reason: format!("explicit directory {} {verb}: {e}", explicit.display()),
                    }
                }
            }
        }
        AccessMode::ReadWrite => {
            let (target, dev) = match create_suffix_on_dev(&res.ancestor, &res.suffix, None) {
                Ok(v) => v,
                Err(e) => {
                    return StorageMode::InMemory {
                        reason: format!(
                            "explicit directory {} could not be prepared: {e}",
                            explicit.display()
                        ),
                    };
                }
            };
            if probe_writable(&target, Some(dev)) {
                StorageMode::Persistent {
                    data_dir: explicit.to_path_buf(),
                    mount_point: None,
                    backing_device: Some("explicit-dir".to_string()),
                    fstype: None,
                    read_only: false,
                    expected_st_dev: Some(dev),
                }
            } else {
                StorageMode::InMemory {
                    reason: format!("explicit directory {} is not writable", explicit.display()),
                }
            }
        }
    }
}

fn discover_removable_explicit(
    explicit: &Path,
    access_mode: AccessMode,
    platform: &dyn StoragePlatform,
) -> StorageMode {
    let verified = match verify_removable_dir_internal(explicit, access_mode, platform) {
        Ok(v) => v,
        Err(e) => {
            return StorageMode::InMemory {
                reason: format!(
                    "explicit path {} rejected by zero-brick guard: {e}",
                    explicit.display()
                ),
            };
        }
    };

    let target_dir = verified.resolution.suffix.iter().fold(
        verified.resolution.canon_ancestor.clone(),
        |mut p, seg| {
            p.push(seg);
            p
        },
    );

    match access_mode {
        AccessMode::ReadOnly => StorageMode::Persistent {
            data_dir: target_dir,
            mount_point: Some(verified.entry.mount_point),
            backing_device: Some(verified.resolved_device),
            fstype: Some(verified.entry.fstype),
            read_only: true,
            expected_st_dev: Some(verified.mount_st_dev),
        },
        AccessMode::QuiesceFast => StorageMode::Persistent {
            data_dir: target_dir,
            mount_point: Some(verified.entry.mount_point),
            backing_device: Some(verified.resolved_device),
            fstype: Some(verified.entry.fstype),
            read_only: verified.entry.read_only,
            expected_st_dev: Some(verified.mount_st_dev),
        },
        AccessMode::ReadWrite => {
            let created = match create_suffix_on_dev(
                &verified.resolution.canon_ancestor,
                &verified.resolution.suffix,
                Some(verified.mount_st_dev),
            ) {
                Ok((p, _)) => p,
                Err(e) => {
                    return StorageMode::InMemory {
                        reason: format!(
                            "removable directory {} could not be prepared: {e}",
                            explicit.display()
                        ),
                    };
                }
            };
            if probe_writable(&created, Some(verified.mount_st_dev)) {
                StorageMode::Persistent {
                    data_dir: created,
                    mount_point: Some(verified.entry.mount_point),
                    backing_device: Some(verified.resolved_device),
                    fstype: Some(verified.entry.fstype),
                    read_only: false,
                    expected_st_dev: Some(verified.mount_st_dev),
                }
            } else {
                StorageMode::InMemory {
                    reason: format!("removable directory {} is not writable", explicit.display()),
                }
            }
        }
    }
}

/// Probe directory writability using a unique filename opened with `O_CREAT | O_EXCL | O_NOFOLLOW`
/// and verified against `expected_st_dev` (never truncates a pre-existing symlink).
fn probe_writable(dir: &Path, expected_st_dev: Option<u64>) -> bool {
    let Ok((_, dir_dev)) = open_dir_nofollow(dir, expected_st_dev) else {
        return false;
    };
    let seq = PROBE_SEQ.fetch_add(1, Ordering::Relaxed);
    let probe = dir.join(format!(".gl_write_probe.{}.{seq}", std::process::id()));
    let opened = OpenOptions::new()
        .create_new(true)
        .write(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(&probe);
    match opened {
        Ok(file) => {
            let dev_ok = file.metadata().map(|m| m.dev() == dir_dev).unwrap_or(false);
            drop(file);
            let _ = fs::remove_file(&probe);
            dev_ok
        }
        Err(_) => false,
    }
}
