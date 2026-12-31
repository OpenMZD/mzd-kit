// SPDX-License-Identifier: GPL-3.0-or-later
//! Vault snapshot validation, `.bak` fallback recovery, and permission-preserving runtime restore.

use super::{
    MAX_VAULT_ENCODED_BYTES, MAX_VAULT_ENTRIES, VAULT_SCHEMA_V1, VAULTS_SUBDIR, VaultBinding,
    VaultError, VaultFileEntry, VaultRestoreOutcome, VaultSnapshot, clamp_vault_file_mode,
    compute_snapshot_fingerprint_refs, validate_vault_rel_path,
};
use crate::integrity::{
    DoubleBufferLoad, IntegrityError, ZeroizingBytes, atomic_write_file, b64_decode, crc32,
    is_non_posix_chmod_error, load_double_buffered_validated, open_dir_nofollow,
};
use std::collections::BTreeSet;
use std::ffi::OsString;
use std::fs::{self, DirBuilder};
use std::io;
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::path::{Component, Path, PathBuf};

struct DecodedVaultFile {
    rel_path: String,
    mode: u32,
    bytes: ZeroizingBytes,
}

/// Validate a vault snapshot completely (vault_name, entry count, relative paths, path-prefix
/// conflicts, base64, per-file CRC32 & size, total_raw_bytes, and content_crc32) BEFORE touching
/// `runtime_dir`.
fn decode_and_validate_snapshot(
    snapshot: &VaultSnapshot,
    binding: &VaultBinding,
) -> Result<(Vec<DecodedVaultFile>, u64), VaultError> {
    if snapshot.vault_name != binding.kind.vault_name() {
        return Err(VaultError::CorruptEntry {
            rel_path: String::new(),
            reason: format!(
                "vault_name mismatch: expected {:?}, got {:?}",
                binding.kind.vault_name(),
                snapshot.vault_name
            ),
        });
    }
    if snapshot.files.len() > MAX_VAULT_ENTRIES {
        return Err(VaultError::EntryLimitExceeded {
            limit: MAX_VAULT_ENTRIES,
        });
    }

    let mut file_paths: BTreeSet<&str> = BTreeSet::new();
    let mut dir_prefixes: BTreeSet<String> = BTreeSet::new();
    let mut decoded_files: Vec<DecodedVaultFile> = Vec::with_capacity(snapshot.files.len());
    let mut total_bytes = 0u64;

    for entry in &snapshot.files {
        validate_vault_rel_path(&entry.rel_path)?;
        if !file_paths.insert(entry.rel_path.as_str()) {
            return Err(VaultError::CorruptEntry {
                rel_path: entry.rel_path.clone(),
                reason: "duplicate relative path in vault".to_string(),
            });
        }
        // Reject path-prefix conflict where this file collides with an ancestor dir of another entry.
        if dir_prefixes.contains(entry.rel_path.as_str()) {
            return Err(VaultError::CorruptEntry {
                rel_path: entry.rel_path.clone(),
                reason: "path prefix conflict between file and directory".to_string(),
            });
        }
        // Record every ancestor directory prefix of this entry and reject collision with an existing file.
        let mut prefix = String::new();
        let segs: Vec<&str> = entry.rel_path.split('/').collect();
        for seg in &segs[..segs.len() - 1] {
            if !prefix.is_empty() {
                prefix.push('/');
            }
            prefix.push_str(seg);
            if file_paths.contains(prefix.as_str()) {
                return Err(VaultError::CorruptEntry {
                    rel_path: entry.rel_path.clone(),
                    reason: format!("path prefix conflict with file {prefix:?}"),
                });
            }
            dir_prefixes.insert(prefix.clone());
        }

        let raw_vec = b64_decode(&entry.data_b64).map_err(|reason| VaultError::CorruptEntry {
            rel_path: entry.rel_path.clone(),
            reason,
        })?;
        let raw = ZeroizingBytes::from_vec(raw_vec);
        if raw.len() as u64 != entry.size_bytes {
            return Err(VaultError::CorruptEntry {
                rel_path: entry.rel_path.clone(),
                reason: format!(
                    "decoded size {} != recorded size {}",
                    raw.len(),
                    entry.size_bytes
                ),
            });
        }
        let actual_crc = crc32(&raw);
        if actual_crc != entry.crc32 {
            return Err(VaultError::CorruptEntry {
                rel_path: entry.rel_path.clone(),
                reason: format!(
                    "per-file CRC32 mismatch: expected {:08x}, got {:08x}",
                    entry.crc32, actual_crc
                ),
            });
        }
        total_bytes = total_bytes.saturating_add(raw.len() as u64);
        if total_bytes > binding.max_raw_bytes {
            return Err(VaultError::SizeLimitExceeded {
                limit: binding.max_raw_bytes,
            });
        }
        decoded_files.push(DecodedVaultFile {
            rel_path: entry.rel_path.clone(),
            mode: clamp_vault_file_mode(entry.mode),
            bytes: raw,
        });
    }

    if total_bytes != snapshot.total_raw_bytes {
        return Err(VaultError::CorruptEntry {
            rel_path: String::new(),
            reason: format!(
                "snapshot total_raw_bytes {} != computed sum {total_bytes}",
                snapshot.total_raw_bytes
            ),
        });
    }

    let mut sorted_refs: Vec<&VaultFileEntry> = snapshot.files.iter().collect();
    sorted_refs.sort_by(|a, b| a.rel_path.cmp(&b.rel_path));
    let expected_fp = compute_snapshot_fingerprint_refs(&sorted_refs);
    if expected_fp != snapshot.content_crc32 {
        return Err(VaultError::CorruptEntry {
            rel_path: String::new(),
            reason: format!(
                "snapshot content_crc32 mismatch: recorded {:08x}, computed {:08x}",
                snapshot.content_crc32, expected_fp
            ),
        });
    }

    Ok((decoded_files, total_bytes))
}

pub(super) fn validate_snapshot_metadata(
    snapshot: &VaultSnapshot,
    binding: &VaultBinding,
) -> Result<(), VaultError> {
    let _ = decode_and_validate_snapshot(snapshot, binding)?;
    Ok(())
}

/// Safely verify and atomically create `dir` with `0o700` permissions without following symlinks
/// or creating `0755`-then-`chmod` race windows.
fn ensure_runtime_dir_0700(runtime_dir: &Path) -> Result<(), VaultError> {
    if runtime_dir.as_os_str().is_empty() {
        return Err(VaultError::Io {
            path: runtime_dir.to_path_buf(),
            detail: "empty runtime_dir".to_string(),
        });
    }
    for comp in runtime_dir.components() {
        if matches!(comp, Component::ParentDir) {
            return Err(VaultError::InvalidEntryPath {
                rel_path: runtime_dir.display().to_string(),
                reason: "runtime_dir must not contain `..`".to_string(),
            });
        }
    }

    // Walk up using `symlink_metadata` so existing or dangling symlinks anywhere at or
    // above a non-existent suffix are rejected immediately.
    let mut cur = runtime_dir.to_path_buf();
    let mut rev_suffix: Vec<OsString> = Vec::new();
    let ancestor = loop {
        match fs::symlink_metadata(&cur) {
            Ok(meta) => {
                if meta.file_type().is_symlink() {
                    return Err(VaultError::SymlinkRejected(cur));
                }
                if !meta.file_type().is_dir() {
                    return Err(VaultError::Io {
                        path: cur,
                        detail: "runtime_dir ancestor is not a directory".to_string(),
                    });
                }
                break cur;
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                let Some(name) = cur.file_name() else {
                    return Err(VaultError::Io {
                        path: runtime_dir.to_path_buf(),
                        detail: "no existing ancestor for runtime_dir".to_string(),
                    });
                };
                rev_suffix.push(name.to_os_string());
                let Some(parent) = cur.parent() else {
                    return Err(VaultError::Io {
                        path: runtime_dir.to_path_buf(),
                        detail: "no parent directory for runtime_dir".to_string(),
                    });
                };
                cur = if parent.as_os_str().is_empty() {
                    PathBuf::from(".")
                } else {
                    parent.to_path_buf()
                };
            }
            Err(e) => {
                return Err(VaultError::Io {
                    path: cur,
                    detail: e.to_string(),
                });
            }
        }
    };

    // On Linux, also check intermediate components of `ancestor` itself for symlinks so
    // `/tmp/evil_link/existing_sub` cannot sneak past `symlink_metadata(leaf)`.
    #[cfg(target_os = "linux")]
    {
        let mut walk = PathBuf::new();
        for comp in ancestor.components() {
            walk.push(comp);
            if matches!(comp, Component::RootDir) {
                continue;
            }
            if let Ok(m) = fs::symlink_metadata(&walk)
                && m.file_type().is_symlink()
            {
                return Err(VaultError::SymlinkRejected(walk));
            }
        }
    }

    let _ = open_dir_nofollow(&ancestor, None)?;
    rev_suffix.reverse();

    let mut path = ancestor;
    for seg in rev_suffix {
        path.push(&seg);
        match fs::symlink_metadata(&path) {
            Ok(meta) => {
                if meta.file_type().is_symlink() {
                    return Err(VaultError::SymlinkRejected(path));
                }
                if !meta.file_type().is_dir() {
                    return Err(VaultError::Io {
                        path,
                        detail: "path component is not a directory".to_string(),
                    });
                }
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                DirBuilder::new()
                    .mode(0o700)
                    .create(&path)
                    .map_err(|e| VaultError::Io {
                        path: path.clone(),
                        detail: e.to_string(),
                    })?;
            }
            Err(e) => {
                return Err(VaultError::Io {
                    path,
                    detail: e.to_string(),
                });
            }
        }
        let _ = open_dir_nofollow(&path, None)?;
    }

    let (dir_fd, _) = open_dir_nofollow(runtime_dir, None)?;
    if let Err(e) = dir_fd.set_permissions(fs::Permissions::from_mode(0o700))
        && !is_non_posix_chmod_error(&e)
    {
        return Err(VaultError::Io {
            path: runtime_dir.to_path_buf(),
            detail: format!("fchmod(0700) on runtime_dir failed: {e}"),
        });
    }
    Ok(())
}

fn check_existing_dir_on_dev(
    dir: &Path,
    expected_st_dev: Option<u64>,
    not_dir_msg: &str,
) -> Result<bool, VaultError> {
    match fs::symlink_metadata(dir) {
        Ok(meta) => {
            if meta.file_type().is_symlink() {
                return Err(VaultError::SymlinkRejected(dir.to_path_buf()));
            }
            if !meta.file_type().is_dir() {
                return Err(VaultError::Io {
                    path: dir.to_path_buf(),
                    detail: not_dir_msg.to_string(),
                });
            }
            let _ = open_dir_nofollow(dir, expected_st_dev)?;
            Ok(true)
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(VaultError::Io {
            path: dir.to_path_buf(),
            detail: e.to_string(),
        }),
    }
}

/// Restore `<data_dir>/vaults/<name>.vault` (or `.bak`) into `binding.runtime_dir`.
///
/// Validates `vaults_dir`, `vault_name`, `total_raw_bytes`, `content_crc32`, path-prefix
/// disjointness, base64 payloads, and per-file CRC32 BEFORE touching `binding.runtime_dir`
/// (falling back automatically to `.bak` if primary fails semantic validation).
pub fn restore_vault_from_disk(
    data_dir: &Path,
    binding: &VaultBinding,
) -> Result<VaultRestoreOutcome, VaultError> {
    restore_vault_from_disk_on_dev(data_dir, binding, None)
}

/// Same as [`restore_vault_from_disk`], verifying `data_dir` and `vaults/` reside on `expected_st_dev`.
pub fn restore_vault_from_disk_on_dev(
    data_dir: &Path,
    binding: &VaultBinding,
    expected_st_dev: Option<u64>,
) -> Result<VaultRestoreOutcome, VaultError> {
    binding.kind.validate()?;

    if !check_existing_dir_on_dev(data_dir, expected_st_dev, "data_dir is not a directory")? {
        return Ok(VaultRestoreOutcome::NoPersistedVault {
            vault: binding.kind.clone(),
        });
    }

    let vaults_dir = data_dir.join(VAULTS_SUBDIR);
    if !check_existing_dir_on_dev(
        &vaults_dir,
        expected_st_dev,
        "vaults path is not a directory",
    )? {
        return Ok(VaultRestoreOutcome::NoPersistedVault {
            vault: binding.kind.clone(),
        });
    }

    let filename = binding.kind.filename();
    let mut validation_err: Option<VaultError> = None;

    let (snapshot, recovered_from_backup) = match load_double_buffered_validated::<VaultSnapshot, _>(
        &vaults_dir,
        &filename,
        VAULT_SCHEMA_V1,
        MAX_VAULT_ENCODED_BYTES,
        |snap| match validate_snapshot_metadata(snap, binding) {
            Ok(()) => Ok(()),
            Err(err) => {
                let msg = err.to_string();
                validation_err = Some(err);
                Err(msg)
            }
        },
    ) {
        Ok(DoubleBufferLoad::Primary { value, .. }) => (value, false),
        Ok(DoubleBufferLoad::RecoveredFromBackup { value, .. }) => (value, true),
        Ok(DoubleBufferLoad::NotFound) => {
            return Ok(VaultRestoreOutcome::NoPersistedVault {
                vault: binding.kind.clone(),
            });
        }
        Err(IntegrityError::ValidationFailed { .. }) => {
            if let Some(ve) = validation_err {
                return Err(ve);
            }
            return Err(VaultError::CorruptEntry {
                rel_path: String::new(),
                reason: "vault snapshot validation failed".to_string(),
            });
        }
        Err(e) => return Err(VaultError::from(e)),
    };

    let (file_count, total_bytes) = restore_snapshot_to_runtime_dir(&snapshot, binding)?;

    Ok(VaultRestoreOutcome::Restored {
        vault: binding.kind.clone(),
        file_count,
        raw_bytes: total_bytes,
        recovered_from_backup,
    })
}

/// Validate and restore an in-memory [`VaultSnapshot`] atomically into `binding.runtime_dir`
/// with symlink rejection and `0700`/`0600` POSIX permissions preserved (shared by SD/Live-USB
/// `.vault` files).
pub fn restore_snapshot_to_runtime_dir(
    snapshot: &VaultSnapshot,
    binding: &VaultBinding,
) -> Result<(usize, u64), VaultError> {
    binding.kind.validate()?;
    validate_snapshot_metadata(snapshot, binding)?;

    // Decode and re-verify completely BEFORE touching `binding.runtime_dir`.
    let (decoded_files, total_bytes) = decode_and_validate_snapshot(snapshot, binding)?;

    ensure_runtime_dir_0700(&binding.runtime_dir)?;

    for file in &decoded_files {
        let mut target = binding.runtime_dir.clone();
        let segs: Vec<&str> = file.rel_path.split('/').collect();
        for dir_seg in &segs[..segs.len() - 1] {
            target.push(dir_seg);
            match fs::symlink_metadata(&target) {
                Ok(meta) => {
                    if meta.file_type().is_symlink() {
                        return Err(VaultError::SymlinkRejected(target));
                    }
                    if !meta.file_type().is_dir() {
                        return Err(VaultError::Io {
                            path: target,
                            detail: "restore target parent is not a directory".to_string(),
                        });
                    }
                }
                Err(e) if e.kind() == io::ErrorKind::NotFound => {
                    DirBuilder::new()
                        .mode(0o700)
                        .create(&target)
                        .map_err(|e| VaultError::Io {
                            path: target.clone(),
                            detail: e.to_string(),
                        })?;
                }
                Err(e) => {
                    return Err(VaultError::Io {
                        path: target,
                        detail: e.to_string(),
                    });
                }
            }
            let (sub_fd, _) = open_dir_nofollow(&target, None)?;
            if let Err(e) = sub_fd.set_permissions(fs::Permissions::from_mode(0o700))
                && !is_non_posix_chmod_error(&e)
            {
                return Err(VaultError::Io {
                    path: target,
                    detail: format!("fchmod(0700) failed: {e}"),
                });
            }
        }
        let file_name = segs[segs.len() - 1];
        let full_file = target.join(file_name);
        if let Ok(meta) = fs::symlink_metadata(&full_file)
            && meta.file_type().is_symlink()
        {
            return Err(VaultError::SymlinkRejected(full_file));
        }
        atomic_write_file(&target, file_name, &file.bytes, file.mode)?;
    }

    Ok((decoded_files.len(), total_bytes))
}
