// SPDX-License-Identifier: GPL-3.0-or-later
//! Step-by-step `openat(O_NOFOLLOW | O_CLOEXEC)` containment and streaming header capture.

use super::{VerifyError, open_contained_file_err};
use crate::manifest::{BootManifest, PayloadKind, SafeRelPath};
use crate::sha256::{Digest, Sha256};
use crate::stager::{MAX_STAGED_PAYLOAD_BYTES, MIN_STAGED_PAYLOAD_BYTES, plan_staged_payload};
use std::ffi::CString;
use std::fs::{self, File};
use std::io::{self, Read};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::path::{Path, PathBuf};

/// Stream-hash a reader while capturing up to the first 64 header bytes in a single pass.
pub(super) fn hash_reader_with_header<R: Read>(
    reader: &mut R,
) -> io::Result<(Digest, u64, [u8; 64], usize)> {
    let mut hasher = Sha256::new();
    // Heap-allocated to stay well inside Stock Linux 3.0.35's 128 KiB `RLIMIT_STACK`.
    let mut buf = vec![0u8; 64 * 1024];
    let mut header = [0u8; 64];
    let mut header_len = 0usize;
    let mut total = 0u64;
    loop {
        let n = reader.read(&mut buf)?;
        if n == 0 {
            break;
        }
        if header_len < header.len() {
            let take = (header.len() - header_len).min(n);
            header[header_len..header_len + take].copy_from_slice(&buf[..take]);
            header_len += take;
        }
        hasher.update(&buf[..n]);
        total = total.saturating_add(n as u64);
    }
    Ok((hasher.finalize(), total, header, header_len))
}

/// Open `rel` strictly inside `boot_dir` via step-by-step `openat(O_NOFOLLOW | O_CLOEXEC)`
/// with zero check-then-open symlink TOCTOU window, returning `(File, canonical_path)`.
pub fn open_contained_file(
    boot_dir: &Path,
    kind: PayloadKind,
    rel: &SafeRelPath,
) -> Result<(File, PathBuf), VerifyError> {
    let canon_root = fs::canonicalize(boot_dir)
        .map_err(|e| open_contained_file_err(kind, boot_dir, e.to_string()))?;

    let c_root = CString::new(canon_root.to_string_lossy().as_bytes())
        .map_err(|_| open_contained_file_err(kind, &canon_root, "boot_dir contains NUL"))?;
    // SAFETY: `c_root` is a valid NUL-terminated path and flags open a read-only directory FD.
    let root_raw = unsafe {
        libc::open(
            c_root.as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC,
        )
    };
    if root_raw < 0 {
        return Err(open_contained_file_err(
            kind,
            &canon_root,
            io::Error::last_os_error().to_string(),
        ));
    }
    // SAFETY: `root_raw >= 0` is a freshly opened unique directory file descriptor.
    let mut dir_fd = unsafe { OwnedFd::from_raw_fd(root_raw) };

    let segments: Vec<&str> = rel.segments().collect();
    let mut cur_path = canon_root.clone();

    for (idx, seg) in segments.iter().enumerate() {
        cur_path.push(seg);
        let is_last = idx + 1 == segments.len();
        let c_seg = CString::new(*seg)
            .map_err(|_| open_contained_file_err(kind, &cur_path, "segment contains NUL"))?;

        let flags = if is_last {
            libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_CLOEXEC
        } else {
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC
        };

        // SAFETY: `dir_fd` is an open directory FD and `c_seg` is a NUL-terminated single segment.
        let next_raw = unsafe { libc::openat(dir_fd.as_raw_fd(), c_seg.as_ptr(), flags) };
        if next_raw < 0 {
            let err = io::Error::last_os_error();
            return Err(classify_openat_error(kind, &cur_path, &err));
        }

        if is_last {
            // SAFETY: `next_raw >= 0` is a freshly opened unique file descriptor.
            let file = unsafe { File::from_raw_fd(next_raw) };
            let meta = file
                .metadata()
                .map_err(|e| open_contained_file_err(kind, &cur_path, e.to_string()))?;
            if !meta.file_type().is_file() {
                return Err(VerifyError::NotRegularFile {
                    kind,
                    path: cur_path,
                });
            }
            if !cur_path.starts_with(&canon_root) {
                return Err(VerifyError::EscapesBootDir {
                    kind,
                    path: cur_path,
                });
            }
            return Ok((file, cur_path));
        }
        // SAFETY: `next_raw >= 0` is a freshly opened unique directory descriptor.
        dir_fd = unsafe { OwnedFd::from_raw_fd(next_raw) };
    }

    Err(VerifyError::Missing {
        kind,
        path: cur_path,
    })
}

fn classify_openat_error(kind: PayloadKind, path: &Path, err: &io::Error) -> VerifyError {
    match err.raw_os_error() {
        Some(libc::ENOENT) => VerifyError::Missing {
            kind,
            path: path.to_path_buf(),
        },
        Some(libc::ELOOP) => VerifyError::SymlinkRejected {
            kind,
            path: path.to_path_buf(),
        },
        Some(libc::ENOTDIR) => {
            if fs::symlink_metadata(path)
                .map(|m| m.file_type().is_symlink())
                .unwrap_or(false)
            {
                VerifyError::SymlinkRejected {
                    kind,
                    path: path.to_path_buf(),
                }
            } else {
                VerifyError::NotRegularFile {
                    kind,
                    path: path.to_path_buf(),
                }
            }
        }
        _ => VerifyError::Io {
            kind,
            path: path.to_path_buf(),
            detail: err.to_string(),
        },
    }
}

/// Resolve `rel` strictly inside `boot_dir`, rejecting symlinks, non-files, and escapes.
pub fn resolve_contained_file(
    boot_dir: &Path,
    kind: PayloadKind,
    rel: &SafeRelPath,
) -> Result<PathBuf, VerifyError> {
    let (_file, path) = open_contained_file(boot_dir, kind, rel)?;
    Ok(path)
}

pub(super) fn map_staged_preflight_error(
    boot_dir: &Path,
    manifest: &BootManifest,
    err: crate::stager::StageError,
) -> VerifyError {
    match err {
        crate::stager::StageError::InvalidSize { payload_bytes, .. } => {
            if payload_bytes > MAX_STAGED_PAYLOAD_BYTES as u64 {
                VerifyError::TooLarge {
                    kind: PayloadKind::Kernel,
                    size: payload_bytes,
                    limit: MAX_STAGED_PAYLOAD_BYTES as u64,
                }
            } else {
                VerifyError::InvalidMagic {
                    kind: PayloadKind::Kernel,
                    rel_path: manifest.kernel.as_str().to_string(),
                    expected: "staged zImage+dtb payload >= 4096 bytes",
                }
            }
        }
        crate::stager::StageError::InvalidZimageHeader(_) => VerifyError::InvalidMagic {
            kind: PayloadKind::Kernel,
            rel_path: manifest.kernel.as_str().to_string(),
            expected: "ARM zImage magic (0x016f2818 @ 0x24) required by oc_kexec_jump.ko",
        },
        other => VerifyError::Io {
            kind: PayloadKind::Kernel,
            path: manifest.kernel.join_under(boot_dir),
            detail: format!(
                "{other} (staged payload must be {MIN_STAGED_PAYLOAD_BYTES}..={MAX_STAGED_PAYLOAD_BYTES} bytes)"
            ),
        },
    }
}

/// Validate `zImage` + `dtb` staging compatibility in `KexecMode::Staged` before Step 5
/// (zero `/dev/mem` touches; catches non-ARM-zImage or >64 MiB / <4 KiB combined payload early).
pub(super) fn validate_staged_preflight(
    boot_dir: &Path,
    manifest: &BootManifest,
) -> Result<(), VerifyError> {
    let (mut kfile, _) = open_contained_file(boot_dir, PayloadKind::Kernel, &manifest.kernel)?;
    let (mut dfile, _) = open_contained_file(boot_dir, PayloadKind::Dtb, &manifest.dtb)?;
    plan_staged_payload(&mut kfile, &mut dfile)
        .map(|_| ())
        .map_err(|err| map_staged_preflight_error(boot_dir, manifest, err))
}
