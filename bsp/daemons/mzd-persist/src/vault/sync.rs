// SPDX-License-Identifier: GPL-3.0-or-later
//! Atomic double-buffered vault disk sync and explicit clear operations.

use super::capture::capture_runtime_dir;
use super::restore::validate_snapshot_metadata;
use super::{
    MAX_VAULT_ENCODED_BYTES, VAULT_SCHEMA_V1, VAULTS_SUBDIR, VaultBinding, VaultError, VaultKind,
    VaultSnapshot, VaultSyncOutcome, compute_snapshot_fingerprint,
};
use crate::integrity::{
    DoubleBufferLoad, DoubleBufferSpec, is_non_posix_chmod_error, load_double_buffered_validated,
    open_dir_nofollow, save_double_buffered_on_dev,
};
use std::fs::{self, DirBuilder};
use std::io;
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::path::{Path, PathBuf};

/// Verify `<data_dir>` and atomically ensure `<data_dir>/vaults` exists with `0o700` mode,
/// rejecting symlinks and enforcing `expected_st_dev`.
fn ensure_vaults_dir_0700(
    data_dir: &Path,
    expected_st_dev: Option<u64>,
) -> Result<(PathBuf, u64), VaultError> {
    let (_, data_dev) = open_dir_nofollow(data_dir, expected_st_dev)?;
    let enforced_dev = expected_st_dev.unwrap_or(data_dev);
    let vaults_dir = data_dir.join(VAULTS_SUBDIR);

    match fs::symlink_metadata(&vaults_dir) {
        Ok(meta) => {
            if meta.file_type().is_symlink() {
                return Err(VaultError::SymlinkRejected(vaults_dir));
            }
            if !meta.file_type().is_dir() {
                return Err(VaultError::Io {
                    path: vaults_dir,
                    source: "vaults path is not a directory".to_string(),
                });
            }
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            DirBuilder::new()
                .mode(0o700)
                .create(&vaults_dir)
                .map_err(|e| VaultError::Io {
                    path: vaults_dir.clone(),
                    source: e.to_string(),
                })?;
        }
        Err(e) => {
            return Err(VaultError::Io {
                path: vaults_dir,
                source: e.to_string(),
            });
        }
    }

    let (dir_fd, vaults_dev) = open_dir_nofollow(&vaults_dir, Some(enforced_dev))?;
    if let Err(e) = dir_fd.set_permissions(fs::Permissions::from_mode(0o700))
        && !is_non_posix_chmod_error(&e)
    {
        return Err(VaultError::Io {
            path: vaults_dir,
            source: format!("fchmod(0700) on vaults dir failed: {e}"),
        });
    }
    Ok((vaults_dir, vaults_dev))
}

/// Sync a live runtime directory (e.g., `/var/lib/bluetooth`) into `<data_dir>/vaults/<name>.vault`.
///
/// Skips writing to SD/USB when the runtime content matches the already-persisted snapshot.
pub fn sync_vault_to_disk(
    data_dir: &Path,
    binding: &VaultBinding,
) -> Result<VaultSyncOutcome, VaultError> {
    sync_vault_to_disk_on_dev(data_dir, binding, None)
}

/// Same as [`sync_vault_to_disk`], additionally enforcing `expected_st_dev` on `data_dir` and `vaults/`.
pub fn sync_vault_to_disk_on_dev(
    data_dir: &Path,
    binding: &VaultBinding,
    expected_st_dev: Option<u64>,
) -> Result<VaultSyncOutcome, VaultError> {
    binding.kind.validate()?;
    let Some(snapshot) =
        capture_runtime_dir(&binding.kind, &binding.runtime_dir, binding.max_raw_bytes)?
    else {
        return Ok(VaultSyncOutcome::RuntimeEmpty {
            vault: binding.kind.clone(),
        });
    };

    let (vaults_dir, vaults_dev) = ensure_vaults_dir_0700(data_dir, expected_st_dev)?;
    let filename = binding.kind.filename();

    let next_gen = match load_double_buffered_validated::<VaultSnapshot, _>(
        &vaults_dir,
        &filename,
        VAULT_SCHEMA_V1,
        MAX_VAULT_ENCODED_BYTES,
        |snap| validate_snapshot_metadata(snap, binding).map_err(|e| e.to_string()),
    ) {
        Ok(DoubleBufferLoad::Primary { header, value })
        | Ok(DoubleBufferLoad::RecoveredFromBackup { header, value, .. }) => {
            if value.content_crc32 == snapshot.content_crc32
                && value.total_raw_bytes == snapshot.total_raw_bytes
                && value.files == snapshot.files
            {
                return Ok(VaultSyncOutcome::Unchanged {
                    vault: binding.kind.clone(),
                    file_count: snapshot.files.len(),
                });
            }
            header.generation.saturating_add(1)
        }
        Ok(DoubleBufferLoad::NotFound) | Err(_) => 1,
    };

    let spec = DoubleBufferSpec {
        filename: &filename,
        schema: VAULT_SCHEMA_V1,
        mode: 0o600,
        max_bytes: MAX_VAULT_ENCODED_BYTES,
    };
    let header =
        save_double_buffered_on_dev(&vaults_dir, spec, next_gen, &snapshot, Some(vaults_dev))?;

    Ok(VaultSyncOutcome::Synced {
        vault: binding.kind.clone(),
        file_count: snapshot.files.len(),
        raw_bytes: snapshot.total_raw_bytes,
        generation: header.generation,
    })
}

/// Explicitly persist an intentional empty vault snapshot (e.g. after unpairing the last
/// Bluetooth or CarPlay device) so old pairings are never resurrected on next boot.
pub fn clear_vault_on_disk(
    data_dir: &Path,
    kind: &VaultKind,
) -> Result<VaultSyncOutcome, VaultError> {
    clear_vault_on_disk_on_dev(data_dir, kind, None)
}

/// Same as [`clear_vault_on_disk`], enforcing `expected_st_dev`.
pub fn clear_vault_on_disk_on_dev(
    data_dir: &Path,
    kind: &VaultKind,
    expected_st_dev: Option<u64>,
) -> Result<VaultSyncOutcome, VaultError> {
    kind.validate()?;
    let (vaults_dir, vaults_dev) = ensure_vaults_dir_0700(data_dir, expected_st_dev)?;
    let filename = kind.filename();

    let next_gen = match load_double_buffered_validated::<VaultSnapshot, _>(
        &vaults_dir,
        &filename,
        VAULT_SCHEMA_V1,
        MAX_VAULT_ENCODED_BYTES,
        |_| Ok(()),
    ) {
        Ok(DoubleBufferLoad::Primary { header, .. })
        | Ok(DoubleBufferLoad::RecoveredFromBackup { header, .. }) => {
            header.generation.saturating_add(1)
        }
        Ok(DoubleBufferLoad::NotFound) | Err(_) => 1,
    };

    let empty_snapshot = VaultSnapshot {
        vault_name: kind.vault_name().to_string(),
        content_crc32: compute_snapshot_fingerprint(&[]),
        total_raw_bytes: 0,
        files: Vec::new(),
    };

    let spec = DoubleBufferSpec {
        filename: &filename,
        schema: VAULT_SCHEMA_V1,
        mode: 0o600,
        max_bytes: MAX_VAULT_ENCODED_BYTES,
    };
    let header = save_double_buffered_on_dev(
        &vaults_dir,
        spec,
        next_gen,
        &empty_snapshot,
        Some(vaults_dev),
    )?;

    Ok(VaultSyncOutcome::Cleared {
        vault: kind.clone(),
        generation: header.generation,
    })
}
