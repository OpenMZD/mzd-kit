// SPDX-License-Identifier: GPL-3.0-or-later
//! Pure-safe (`#![forbid(unsafe_code)]`) path, symlink, and parent-directory extraction guards
//! for streaming OS-rootfs CPIO extraction.

#![forbid(unsafe_code)]

use crate::OptionA2Error;
use std::collections::HashSet;
use std::fs::{self, File, OpenOptions};
use std::io::ErrorKind;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Component, Path, PathBuf};

pub(super) fn open_extracted_file(target_path: &Path, mode: u32) -> Result<File, OptionA2Error> {
    match OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(mode)
        .open(target_path)
    {
        Ok(f) => Ok(f),
        Err(e) if e.kind() == ErrorKind::AlreadyExists => {
            let _ = fs::remove_file(target_path);
            OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(mode)
                .open(target_path)
                .map_err(|e2| OptionA2Error::Io(format!("create {}: {e2}", target_path.display())))
        }
        Err(e) => Err(OptionA2Error::Io(format!(
            "create {}: {e}",
            target_path.display()
        ))),
    }
}

pub(super) fn validate_extract_relpath(raw: &str) -> Result<PathBuf, OptionA2Error> {
    let trimmed = raw.trim_end_matches('/');
    if trimmed.is_empty() || trimmed == "." {
        return Ok(PathBuf::new());
    }
    if trimmed.starts_with('/') || trimmed.contains('\0') || trimmed.contains('\\') {
        return Err(OptionA2Error::InvalidInput(format!(
            "refusing unsafe archive path `{raw}`"
        )));
    }
    let mut out = PathBuf::new();
    for comp in Path::new(trimmed).components() {
        match comp {
            Component::CurDir => {}
            Component::Normal(seg) => {
                let s = seg.to_str().ok_or_else(|| {
                    OptionA2Error::InvalidInput("non-UTF-8 archive entry".to_string())
                })?;
                if s.is_empty() || s == "." || s == ".." {
                    return Err(OptionA2Error::InvalidInput(format!(
                        "refusing traversal archive path `{raw}`"
                    )));
                }
                out.push(s);
            }
            _ => {
                return Err(OptionA2Error::InvalidInput(format!(
                    "refusing non-normal archive path component `{raw}`"
                )));
            }
        }
    }
    Ok(out)
}

/// Validate a symlink target under the OS rootfs policy: allows clean rootfs-internal absolute
/// symlinks (resolved inside the guest rootfs after `switch_root`) while rejecting empty, NUL,
/// or `..`-escaping targets.
pub(super) fn validate_os_rootfs_symlink(
    rel_link: &Path,
    target: &str,
) -> Result<(), OptionA2Error> {
    if target.is_empty() || target.contains('\0') {
        return Err(OptionA2Error::InvalidInput(format!(
            "refusing empty or NUL symlink target `{target}`"
        )));
    }
    let mut depth: isize = if target.starts_with('/') {
        0
    } else {
        rel_link
            .parent()
            .map(|p| p.components().count() as isize)
            .unwrap_or(0)
    };
    for comp in Path::new(target).components() {
        match comp {
            Component::RootDir | Component::CurDir => {}
            Component::ParentDir => {
                depth -= 1;
                if depth < 0 {
                    return Err(OptionA2Error::InvalidInput(format!(
                        "refusing symlink `{}` escaping root via `{target}`",
                        rel_link.display()
                    )));
                }
            }
            Component::Normal(_) => depth += 1,
            _ => {
                return Err(OptionA2Error::InvalidInput(format!(
                    "refusing unsafe symlink target `{target}`"
                )));
            }
        }
    }
    Ok(())
}

/// Ensure all ancestor directories of `rel` under `dst_dir` exist as real non-symlink directories,
/// caching verified relative directory prefixes in `verified_dirs`.
pub(super) fn ensure_verified_parent_dir(
    dst_dir: &Path,
    rel: &Path,
    verified_dirs: &mut HashSet<PathBuf>,
) -> Result<(), OptionA2Error> {
    let Some(parent) = rel.parent() else {
        return Ok(());
    };
    if parent.as_os_str().is_empty() || verified_dirs.contains(parent) {
        return Ok(());
    }
    let mut cur = dst_dir.to_path_buf();
    for comp in parent.components() {
        if let Component::Normal(seg) = comp {
            cur.push(seg);
            if let Ok(meta) = fs::symlink_metadata(&cur)
                && meta.file_type().is_symlink()
            {
                return Err(OptionA2Error::InvalidInput(format!(
                    "refusing extraction through symlinked parent directory `{}`",
                    cur.display()
                )));
            }
        }
    }
    let abs_parent = dst_dir.join(parent);
    fs::create_dir_all(&abs_parent)
        .map_err(|e| OptionA2Error::Io(format!("mkdir {}: {e}", abs_parent.display())))?;
    let mut prefix = PathBuf::new();
    for comp in parent.components() {
        if let Component::Normal(seg) = comp {
            prefix.push(seg);
            if !verified_dirs.contains(&prefix) {
                let p_abs = dst_dir.join(&prefix);
                let meta = fs::symlink_metadata(&p_abs)
                    .map_err(|e| OptionA2Error::Io(format!("lstat {}: {e}", p_abs.display())))?;
                if meta.file_type().is_symlink() || !meta.file_type().is_dir() {
                    return Err(OptionA2Error::InvalidInput(format!(
                        "refusing extraction through non-directory parent `{}`",
                        p_abs.display()
                    )));
                }
                verified_dirs.insert(prefix.clone());
            }
        }
    }
    Ok(())
}
