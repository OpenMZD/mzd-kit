// SPDX-License-Identifier: GPL-3.0-or-later
//! FD-verified directory checks, bounded regular-file reads, and atomic double-buffered disk I/O.

use super::framing::{decode_framed, encode_framed, now_epoch_s, verify_frame_raw};
use super::{DoubleBufferLoad, FrameHeader, IntegrityError, ZeroizingBytes, zeroize_bytes};
use serde::Serialize;
use serde::de::DeserializeOwned;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

static TMP_FILE_SEQ: AtomicU64 = AtomicU64::new(1);

/// Static file format descriptor for a double-buffered `GLP1` record on disk.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DoubleBufferSpec<'a> {
    pub filename: &'a str,
    pub schema: u32,
    pub mode: u32,
    pub max_bytes: u64,
}

/// Open a directory with `O_RDONLY | O_DIRECTORY | O_NOFOLLOW` and verify its `st_dev`.
pub(crate) fn open_dir_nofollow(
    dir: &Path,
    expected_st_dev: Option<u64>,
) -> Result<(File, u64), IntegrityError> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_DIRECTORY)
        .open(dir)
        .map_err(|e| {
            let is_symlink_err = e.raw_os_error() == Some(libc::ELOOP)
                || (e.raw_os_error() == Some(libc::ENOTDIR)
                    && fs::symlink_metadata(dir).is_ok_and(|m| m.file_type().is_symlink()));
            if is_symlink_err {
                IntegrityError::SymlinkRejected {
                    path: dir.to_path_buf(),
                }
            } else {
                IntegrityError::Io {
                    path: dir.to_path_buf(),
                    source: e.to_string(),
                }
            }
        })?;
    let meta = file.metadata().map_err(|e| IntegrityError::Io {
        path: dir.to_path_buf(),
        source: e.to_string(),
    })?;
    if !meta.file_type().is_dir() {
        return Err(IntegrityError::Io {
            path: dir.to_path_buf(),
            source: "path is not a directory".to_string(),
        });
    }
    let actual_dev = meta.dev();
    if let Some(expected_dev) = expected_st_dev
        && actual_dev != expected_dev
    {
        return Err(IntegrityError::MountBoundaryViolation {
            path: dir.to_path_buf(),
            expected_dev,
            actual_dev,
        });
    }
    Ok((file, actual_dev))
}

/// Verify via `O_DIRECTORY | O_NOFOLLOW` + `fstat` that `dir` is still a non-symlink directory
/// on `expected_st_dev` (zero TOCTOU).
pub fn verify_dir_st_dev(dir: &Path, expected_st_dev: u64) -> Result<(), IntegrityError> {
    let _ = open_dir_nofollow(dir, Some(expected_st_dev))?;
    Ok(())
}

/// Read a regular non-symlink file with a hard byte cap using `O_NOFOLLOW | O_NONBLOCK`
/// and `fstat` on the open descriptor (zero check-then-open TOCTOU).
pub fn read_regular_bounded(
    path: &Path,
    max_bytes: u64,
) -> Result<Option<Vec<u8>>, IntegrityError> {
    let file = match OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
    {
        Ok(f) => f,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) if e.raw_os_error() == Some(libc::ELOOP) => {
            return Err(IntegrityError::SymlinkRejected {
                path: path.to_path_buf(),
            });
        }
        Err(e) => {
            return Err(IntegrityError::Io {
                path: path.to_path_buf(),
                source: e.to_string(),
            });
        }
    };

    let meta = file.metadata().map_err(|e| IntegrityError::Io {
        path: path.to_path_buf(),
        source: e.to_string(),
    })?;
    if !meta.file_type().is_file() {
        return Err(IntegrityError::InvalidFrame {
            path: path.to_path_buf(),
            reason: "path is not a regular file".to_string(),
        });
    }
    if meta.len() > max_bytes {
        return Err(IntegrityError::TooLarge {
            path: path.to_path_buf(),
            size: meta.len(),
            limit: max_bytes,
        });
    }

    let cap = usize::try_from(meta.len().min(max_bytes)).unwrap_or(0);
    let mut buf = Vec::with_capacity(cap);
    file.take(max_bytes.saturating_add(1))
        .read_to_end(&mut buf)
        .map_err(|e| IntegrityError::Io {
            path: path.to_path_buf(),
            source: e.to_string(),
        })?;
    if buf.len() as u64 > max_bytes {
        zeroize_bytes(&mut buf);
        return Err(IntegrityError::TooLarge {
            path: path.to_path_buf(),
            size: buf.len() as u64,
            limit: max_bytes,
        });
    }
    Ok(Some(buf))
}

struct TempFileGuard {
    path: PathBuf,
    armed: bool,
}

impl TempFileGuard {
    fn new(path: PathBuf) -> Self {
        Self { path, armed: true }
    }

    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for TempFileGuard {
    fn drop(&mut self) {
        if self.armed {
            let _ = fs::remove_file(&self.path);
        }
    }
}

/// Atomically write `bytes` to `dir/filename`:
/// verify `dir` (`O_DIRECTORY | O_NOFOLLOW`) -> `open(.{filename}.{pid}.{seq}.tmp, O_CREAT|O_EXCL|O_NOFOLLOW)`
/// -> `fchmod(mode)` -> `write_all` -> `flush` -> `fsync(tmp)` -> `rename` -> `fsync(dir_fd)`.
///
/// Never calls `create_dir_all` (callers must create directories explicitly after verifying mount
/// boundaries) and always unlinks the staging temp file via an RAII guard on any failure.
pub fn atomic_write_file(
    dir: &Path,
    filename: &str,
    bytes: &[u8],
    mode: u32,
) -> Result<(), IntegrityError> {
    atomic_write_file_on_dev(dir, filename, bytes, mode, None)
}

/// Same as [`atomic_write_file`], additionally enforcing `fstat(dir_fd).st_dev == expected_st_dev`
/// before creating the temp file and before `rename` (prevents writing onto rootfs if removable
/// storage is hot-unplugged or unmounted).
pub fn atomic_write_file_on_dev(
    dir: &Path,
    filename: &str,
    bytes: &[u8],
    mode: u32,
    expected_st_dev: Option<u64>,
) -> Result<(), IntegrityError> {
    if filename.is_empty()
        || filename == "."
        || filename == ".."
        || filename.contains('/')
        || filename.contains('\0')
    {
        return Err(IntegrityError::Io {
            path: dir.join(filename),
            source: format!("invalid filename {filename:?}"),
        });
    }

    let (dir_fd, dir_dev) = open_dir_nofollow(dir, expected_st_dev)?;
    let final_path = dir.join(filename);
    if let Ok(meta) = fs::symlink_metadata(&final_path)
        && meta.file_type().is_symlink()
    {
        return Err(IntegrityError::SymlinkRejected { path: final_path });
    }

    let seq = TMP_FILE_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp_path = dir.join(format!(".{filename}.{}.{seq}.tmp", std::process::id()));

    let mut f = OpenOptions::new()
        .create_new(true)
        .write(true)
        .mode(mode)
        .custom_flags(libc::O_NOFOLLOW)
        .open(&tmp_path)
        .map_err(|e| {
            if e.raw_os_error() == Some(libc::ELOOP) {
                IntegrityError::SymlinkRejected {
                    path: tmp_path.clone(),
                }
            } else {
                IntegrityError::Io {
                    path: tmp_path.clone(),
                    source: e.to_string(),
                }
            }
        })?;
    let mut tmp_guard = TempFileGuard::new(tmp_path.clone());

    let tmp_meta = f.metadata().map_err(|e| IntegrityError::Io {
        path: tmp_path.clone(),
        source: e.to_string(),
    })?;
    if tmp_meta.dev() != dir_dev {
        return Err(IntegrityError::MountBoundaryViolation {
            path: tmp_path,
            expected_dev: dir_dev,
            actual_dev: tmp_meta.dev(),
        });
    }

    // Explicitly apply permissions even if process umask intervened.
    // Ignore ONLY non-POSIX filesystem errors (e.g. FAT32 vfat returns EPERM/EINVAL/ENOTSUP).
    if let Err(e) = f.set_permissions(fs::Permissions::from_mode(mode))
        && !is_non_posix_chmod_error(&e)
    {
        return Err(IntegrityError::Io {
            path: tmp_path,
            source: format!("fchmod({mode:#o}) failed: {e}"),
        });
    }

    f.write_all(bytes).map_err(|e| IntegrityError::Io {
        path: tmp_path.clone(),
        source: e.to_string(),
    })?;
    f.flush().map_err(|e| IntegrityError::Io {
        path: tmp_path.clone(),
        source: e.to_string(),
    })?;
    fsync_file(&f).map_err(|e| IntegrityError::Io {
        path: tmp_path.clone(),
        source: format!("fsync failed: {e}"),
    })?;
    drop(f);

    // Re-verify target directory is still the exact same device before rename.
    let _ = open_dir_nofollow(dir, Some(dir_dev))?;

    fs::rename(&tmp_path, &final_path).map_err(|e| IntegrityError::Io {
        path: final_path.clone(),
        source: format!("rename failed: {e}"),
    })?;
    tmp_guard.disarm();

    fsync_fd(&dir_fd).map_err(|e| IntegrityError::Io {
        path: dir.to_path_buf(),
        source: format!("fsync parent dir failed: {e}"),
    })?;

    Ok(())
}

/// Double-buffered power-loss-safe save:
/// 1. Encode framed payload and enforce `encoded.len() <= max_bytes` BEFORE touching disk.
/// 2. If an existing valid `filename` is present, rotate it atomically into `filename.bak`
///    (so the previous known-good state survives even if power drops during step 3).
/// 3. Atomically write & fsync the new framed payload to `filename`.
pub fn save_double_buffered<T: Serialize>(
    dir: &Path,
    filename: &str,
    schema: u32,
    generation: u64,
    value: &T,
    mode: u32,
    max_bytes: u64,
) -> Result<FrameHeader, IntegrityError> {
    save_double_buffered_on_dev(
        dir,
        DoubleBufferSpec {
            filename,
            schema,
            mode,
            max_bytes,
        },
        generation,
        value,
        None,
    )
}

/// Same as [`save_double_buffered`], enforcing `expected_st_dev` on every directory/file write.
pub fn save_double_buffered_on_dev<T: Serialize>(
    dir: &Path,
    spec: DoubleBufferSpec<'_>,
    generation: u64,
    value: &T,
    expected_st_dev: Option<u64>,
) -> Result<FrameHeader, IntegrityError> {
    let (header, encoded_vec) = encode_framed(spec.schema, generation, now_epoch_s(), value)?;
    let encoded = ZeroizingBytes::from_vec(encoded_vec);
    let primary_path = dir.join(spec.filename);

    // Enforce write-side size cap BEFORE rotating `.bak` or writing primary.
    if encoded.len() as u64 > spec.max_bytes {
        return Err(IntegrityError::TooLarge {
            path: primary_path,
            size: encoded.len() as u64,
            limit: spec.max_bytes,
        });
    }

    // Verify target directory and device boundary before touching `.bak` or primary.
    let (_, dir_dev) = open_dir_nofollow(dir, expected_st_dev)?;
    let enforced_dev = Some(expected_st_dev.unwrap_or(dir_dev));
    let bak_name = format!("{}.bak", spec.filename);

    // Rotate existing valid primary into `.bak` before replacing primary.
    if let Ok(Some(prev_vec)) = read_regular_bounded(&primary_path, spec.max_bytes) {
        let prev_bytes = ZeroizingBytes::from_vec(prev_vec);
        if verify_frame_raw(&primary_path, spec.schema, &prev_bytes).is_ok() {
            atomic_write_file_on_dev(dir, &bak_name, &prev_bytes, spec.mode, enforced_dev)?;
        }
    }

    atomic_write_file_on_dev(dir, spec.filename, &encoded, spec.mode, enforced_dev)?;
    Ok(header)
}

/// Load a double-buffered `GLP1` file, automatically falling back to `.bak` on corruption.
pub fn load_double_buffered<T: DeserializeOwned>(
    dir: &Path,
    filename: &str,
    expected_schema: u32,
    max_bytes: u64,
) -> Result<DoubleBufferLoad<T>, IntegrityError> {
    load_double_buffered_validated(dir, filename, expected_schema, max_bytes, |_| Ok(()))
}

/// Load a double-buffered `GLP1` file with caller-supplied semantic validation `validate`.
///
/// If the primary file passes CRC32 + JSON parsing but fails `validate(&value)`, recovery
/// automatically falls back to `.bak` and validates `.bak` as well.
pub fn load_double_buffered_validated<T, F>(
    dir: &Path,
    filename: &str,
    expected_schema: u32,
    max_bytes: u64,
    mut validate: F,
) -> Result<DoubleBufferLoad<T>, IntegrityError>
where
    T: DeserializeOwned,
    F: FnMut(&T) -> Result<(), String>,
{
    let primary_path = dir.join(filename);
    let bak_path = dir.join(format!("{filename}.bak"));

    let primary_err = match read_regular_bounded(&primary_path, max_bytes) {
        Ok(Some(raw)) => {
            let bytes = ZeroizingBytes::from_vec(raw);
            match decode_framed::<T>(&primary_path, expected_schema, &bytes) {
                Ok((header, value)) => match validate(&value) {
                    Ok(()) => return Ok(DoubleBufferLoad::Primary { header, value }),
                    Err(reason) => Some(IntegrityError::ValidationFailed {
                        path: primary_path.clone(),
                        reason,
                    }),
                },
                Err(e) => Some(e),
            }
        }
        Ok(None) => None,
        Err(e) => Some(e),
    };

    match read_regular_bounded(&bak_path, max_bytes) {
        Ok(Some(raw)) => {
            let bak_bytes = ZeroizingBytes::from_vec(raw);
            let (header, value) = decode_framed::<T>(&bak_path, expected_schema, &bak_bytes)?;
            validate(&value).map_err(|reason| IntegrityError::ValidationFailed {
                path: bak_path.clone(),
                reason,
            })?;
            let reason = primary_err
                .map(|e| e.to_string())
                .unwrap_or_else(|| "primary file missing".to_string());
            Ok(DoubleBufferLoad::RecoveredFromBackup {
                header,
                value,
                primary_error: reason,
            })
        }
        Ok(None) => match primary_err {
            Some(e) => Err(e),
            None => Ok(DoubleBufferLoad::NotFound),
        },
        Err(bak_err) => Err(primary_err.unwrap_or(bak_err)),
    }
}

/// Flush a regular file descriptor to stable storage.
pub fn fsync_file(file: &File) -> io::Result<()> {
    match file.sync_all() {
        Ok(()) => Ok(()),
        Err(e) if is_fullfsync_unsupported(&e) => fsync_fd(file),
        Err(e) => Err(e),
    }
}

pub(crate) fn fsync_fd(file: &File) -> io::Result<()> {
    let rc = unsafe { libc::fsync(file.as_raw_fd()) };
    if rc == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

/// Flush a directory file descriptor to stable storage (rejects symlink directories).
pub fn fsync_dir(dir: &Path) -> io::Result<()> {
    let d = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_DIRECTORY)
        .open(dir)?;
    fsync_fd(&d)
}

fn is_fullfsync_unsupported(err: &io::Error) -> bool {
    err.raw_os_error().is_some_and(|code| {
        code == libc::EINVAL || code == libc::ENOTSUP || code == libc::EOPNOTSUPP
    })
}

pub(crate) fn is_non_posix_chmod_error(err: &io::Error) -> bool {
    err.raw_os_error().is_some_and(|code| {
        code == libc::EPERM
            || code == libc::ENOTSUP
            || code == libc::EOPNOTSUPP
            || code == libc::ENOSYS
            || code == libc::EINVAL
    })
}
