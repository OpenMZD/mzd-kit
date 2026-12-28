// SPDX-License-Identifier: GPL-3.0-or-later
//! TOCTOU-free runtime directory snapshot capture into deterministic sorted [`VaultSnapshot`]s.

use super::{
    MAX_VAULT_ENTRIES, MAX_VAULT_RECURSION_DEPTH, VaultError, VaultFileEntry, VaultKind,
    VaultSnapshot, compute_snapshot_fingerprint, validate_vault_rel_path,
};
use crate::integrity::{ZeroizingBytes, b64_encode, crc32, open_dir_nofollow};
use std::fs::{self, OpenOptions};
use std::io::{self, Read};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

/// Capture all regular files under `runtime_dir` into a deterministic, sorted [`VaultSnapshot`].
///
/// Rejects symlinks (including dangling symlinks), non-regular entries (FIFOs/sockets/devices),
/// enforces `MAX_VAULT_RECURSION_DEPTH`, propagates all `read_dir` errors, and enforces `max_raw_bytes`.
pub fn capture_runtime_dir(
    kind: &VaultKind,
    runtime_dir: &Path,
    max_raw_bytes: u64,
) -> Result<Option<VaultSnapshot>, VaultError> {
    kind.validate()?;
    let root_meta = match fs::symlink_metadata(runtime_dir) {
        Ok(m) => m,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => {
            return Err(VaultError::Io {
                path: runtime_dir.to_path_buf(),
                source: e.to_string(),
            });
        }
    };
    if root_meta.file_type().is_symlink() {
        return Err(VaultError::SymlinkRejected(runtime_dir.to_path_buf()));
    }
    if !root_meta.file_type().is_dir() {
        return Err(VaultError::Io {
            path: runtime_dir.to_path_buf(),
            source: "runtime vault path is not a directory".to_string(),
        });
    }
    // Verify via O_DIRECTORY | O_NOFOLLOW to eliminate TOCTOU on root.
    let _ = open_dir_nofollow(runtime_dir, None)?;

    let mut files = Vec::new();
    let mut total_bytes = 0u64;
    walk_dir_capture(
        runtime_dir,
        runtime_dir,
        0,
        max_raw_bytes,
        &mut total_bytes,
        &mut files,
    )?;

    if files.is_empty() {
        return Ok(None);
    }

    files.sort_by(|a, b| a.rel_path.cmp(&b.rel_path));
    let content_crc32 = compute_snapshot_fingerprint(&files);

    Ok(Some(VaultSnapshot {
        vault_name: kind.vault_name().to_string(),
        content_crc32,
        total_raw_bytes: total_bytes,
        files,
    }))
}

fn walk_dir_capture(
    root: &Path,
    cur: &Path,
    depth: usize,
    max_raw_bytes: u64,
    total_bytes: &mut u64,
    out: &mut Vec<VaultFileEntry>,
) -> Result<(), VaultError> {
    let mut entries: Vec<PathBuf> = Vec::new();
    for item in fs::read_dir(cur).map_err(|e| VaultError::Io {
        path: cur.to_path_buf(),
        source: e.to_string(),
    })? {
        let de = item.map_err(|e| VaultError::Io {
            path: cur.to_path_buf(),
            source: e.to_string(),
        })?;
        entries.push(de.path());
    }
    entries.sort();

    for path in entries {
        let meta = fs::symlink_metadata(&path).map_err(|e| VaultError::Io {
            path: path.clone(),
            source: e.to_string(),
        })?;
        if meta.file_type().is_symlink() {
            return Err(VaultError::SymlinkRejected(path));
        }
        if meta.file_type().is_dir() {
            if depth >= MAX_VAULT_RECURSION_DEPTH {
                return Err(VaultError::DepthLimitExceeded {
                    limit: MAX_VAULT_RECURSION_DEPTH,
                });
            }
            // Verify child dir with O_DIRECTORY | O_NOFOLLOW before descending.
            let _ = open_dir_nofollow(&path, None)?;
            walk_dir_capture(root, &path, depth + 1, max_raw_bytes, total_bytes, out)?;
            continue;
        }
        if !meta.file_type().is_file() {
            continue;
        }

        // Ignore transient `.tmp` staging files during capture.
        if path
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| n.ends_with(".tmp"))
        {
            continue;
        }

        if out.len() >= MAX_VAULT_ENTRIES {
            return Err(VaultError::EntryLimitExceeded {
                limit: MAX_VAULT_ENTRIES,
            });
        }

        let rel = path.strip_prefix(root).map_err(|e| VaultError::Io {
            path: path.clone(),
            source: e.to_string(),
        })?;
        let rel_str = rel
            .to_str()
            .ok_or_else(|| VaultError::InvalidEntryPath {
                rel_path: rel.display().to_string(),
                reason: "non-UTF-8 path".to_string(),
            })?
            .to_string();
        validate_vault_rel_path(&rel_str)?;

        let remaining = max_raw_bytes.saturating_sub(*total_bytes);

        // TOCTOU-free open: O_NOFOLLOW | O_NONBLOCK, then inspect fstat on the open FD.
        let f = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(&path)
            .map_err(|e| {
                if e.raw_os_error() == Some(libc::ELOOP) {
                    VaultError::SymlinkRejected(path.clone())
                } else {
                    VaultError::Io {
                        path: path.clone(),
                        source: e.to_string(),
                    }
                }
            })?;
        let fd_meta = f.metadata().map_err(|e| VaultError::Io {
            path: path.clone(),
            source: e.to_string(),
        })?;
        if !fd_meta.file_type().is_file() {
            continue;
        }
        if fd_meta.len() > remaining {
            return Err(VaultError::SizeLimitExceeded {
                limit: max_raw_bytes,
            });
        }

        let cap = usize::try_from(fd_meta.len().min(remaining)).unwrap_or(0);
        let mut raw = ZeroizingBytes::with_capacity(cap);
        f.take(remaining.saturating_add(1))
            .read_to_end(raw.as_mut_vec())
            .map_err(|e| VaultError::Io {
                path: path.clone(),
                source: e.to_string(),
            })?;
        if raw.len() as u64 > remaining {
            return Err(VaultError::SizeLimitExceeded {
                limit: max_raw_bytes,
            });
        }

        *total_bytes = total_bytes.saturating_add(raw.len() as u64);
        let mode = fd_meta.permissions().mode() & 0o777;

        out.push(VaultFileEntry {
            rel_path: rel_str,
            mode,
            size_bytes: raw.len() as u64,
            crc32: crc32(&raw),
            data_b64: b64_encode(&raw),
        });
    }
    Ok(())
}
