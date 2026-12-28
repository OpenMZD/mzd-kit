// SPDX-License-Identifier: GPL-3.0-or-later
//! OS-verified POSIX file flags (`O_NOFOLLOW`, `O_CLOEXEC`, `O_DIRECTORY`), durable directory
//! `fsync`, incremental `sync_file_range` page-writeback pacing, and symlink-safe atomic regular
//! file read/write helpers (zero external crate dependencies).

use crate::OptionA2Error;
use crate::sha256::{Digest, Sha256};
use std::fs::{File, OpenOptions};
use std::io::Read;
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;

// Verified in Linux 7.3.7 UAPI:
// - arch/arm/include/uapi/asm/fcntl.h:6    -> O_NOFOLLOW = 0100000 (1 << 15)
// - arch/arm64/include/uapi/asm/fcntl.h:24 -> O_NOFOLLOW = 0100000 (1 << 15)
// - include/uapi/asm-generic/fcntl.h       -> O_NOFOLLOW = 0400000 (1 << 17) (x86/x86_64/riscv64)
#[cfg(all(target_os = "linux", any(target_arch = "arm", target_arch = "aarch64")))]
pub(crate) const OS_O_NOFOLLOW: i32 = 1 << 15;
#[cfg(all(
    target_os = "linux",
    any(target_arch = "x86_64", target_arch = "x86", target_arch = "riscv64")
))]
pub(crate) const OS_O_NOFOLLOW: i32 = 1 << 17;
#[cfg(target_os = "macos")]
pub(crate) const OS_O_NOFOLLOW: i32 = 0x0100;

#[cfg(target_os = "linux")]
pub(crate) const OS_O_CLOEXEC: i32 = 1 << 19;
#[cfg(target_os = "macos")]
pub(crate) const OS_O_CLOEXEC: i32 = 0x0100_0000;

// Verified against Linux UAPI headers & macOS <sys/fcntl.h>:
// - arch/arm/include/uapi/asm/fcntl.h & arm64 -> O_DIRECTORY = 040000 (1 << 14)
// - include/uapi/asm-generic/fcntl.h (x86/x86_64/riscv64) -> O_DIRECTORY = 0200000 (1 << 16)
// - macOS <sys/fcntl.h> -> O_DIRECTORY = 0x0010_0000
#[cfg(all(target_os = "linux", any(target_arch = "arm", target_arch = "aarch64")))]
const OS_O_DIRECTORY: i32 = 1 << 14;
#[cfg(all(
    target_os = "linux",
    any(target_arch = "x86_64", target_arch = "x86", target_arch = "riscv64")
))]
const OS_O_DIRECTORY: i32 = 1 << 16;
#[cfg(target_os = "macos")]
const OS_O_DIRECTORY: i32 = 0x0010_0000;

#[cfg(target_os = "linux")]
const SYNC_FILE_RANGE_WAIT_BEFORE: u32 = 1;
#[cfg(target_os = "linux")]
const SYNC_FILE_RANGE_WRITE: u32 = 2;
#[cfg(target_os = "linux")]
const SYNC_FILE_RANGE_WAIT_AFTER: u32 = 4;
#[cfg(target_os = "linux")]
const ENOSYS_ERRNO: i32 = 38;

#[cfg(target_os = "linux")]
unsafe extern "C" {
    fn sync_file_range(fd: i32, offset: i64, nbytes: i64, flags: u32) -> i32;
}

/// Chunk size for incremental double-buffered `sync_file_range` writeback on large atomic files
/// (`512 KiB` = ~250 ms per chunk at Toshiba `MMC04G` ~2 MiB/s sequential write speed).
const ATOMIC_WRITE_CHUNK_BYTES: usize = 512 * 1024;

pub(crate) const fn os_o_nofollow() -> i32 {
    OS_O_NOFOLLOW
}

pub(crate) const fn os_o_cloexec() -> i32 {
    OS_O_CLOEXEC
}

/// Durably `fsync(2)` the parent directory of `path` (strictly `O_RDONLY | O_DIRECTORY | O_CLOEXEC`)
/// so a preceding `rename()` or `unlink()` is committed to the ext4/vfat journal immediately
/// (critical under Stock Linux 3.0.35 ext4 `commit=5` on abrupt power cuts).
pub(crate) fn sync_parent_dir_durable(path: &Path) -> Result<(), OptionA2Error> {
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let dir = OpenOptions::new()
        .read(true)
        .custom_flags(OS_O_DIRECTORY | OS_O_CLOEXEC)
        .open(parent)
        .map_err(|e| {
            OptionA2Error::Io(format!(
                "open parent dir {} for fsync: {e}",
                parent.display()
            ))
        })?;
    dir.sync_all()
        .map_err(|e| OptionA2Error::Io(format!("fsync parent dir {}: {e}", parent.display())))
}

/// Hint Linux VFS/ext4 page writeback for a byte range `[offset, offset + nbytes)` without
/// forcing a per-file `jbd2` journal commit barrier:
/// - `wait == false`: non-blocking `SYNC_FILE_RANGE_WRITE` (starts asynchronous eMMC DMA right
///   away so writeback overlaps with USB tar reading / SHA-256 hashing).
/// - `wait == true`: `SYNC_FILE_RANGE_WAIT_BEFORE | SYNC_FILE_RANGE_WRITE | SYNC_FILE_RANGE_WAIT_AFTER`
///   (waits for previously kicked data pages in `[offset, offset + nbytes)` to land on eMMC,
///   falling back to `File::sync_data()` only if the kernel returns `ENOSYS`).
///
/// Strictly an incremental writeback pacer — callers MUST still execute full `fsync` / `sync`
/// durability barriers before atomic renames or bootloader metadata commits.
pub(crate) fn sync_file_range_writeback(file: &File, offset: u64, nbytes: u64, wait: bool) {
    if nbytes == 0 {
        return;
    }
    #[cfg(target_os = "linux")]
    {
        use std::os::fd::AsRawFd;
        let Ok(off_i64) = i64::try_from(offset) else {
            return;
        };
        let Ok(len_i64) = i64::try_from(nbytes) else {
            return;
        };
        let flags = if wait {
            SYNC_FILE_RANGE_WAIT_BEFORE | SYNC_FILE_RANGE_WRITE | SYNC_FILE_RANGE_WAIT_AFTER
        } else {
            SYNC_FILE_RANGE_WRITE
        };
        // SAFETY: Valid open file descriptor and non-negative 64-bit byte range; both glibc
        // (`__off64_t`) and ARMv7 musl (`SYS_arm_sync_file_range` #341) accept `(i32, i64, i64, u32)`.
        let rc = unsafe { sync_file_range(file.as_raw_fd(), off_i64, len_i64, flags) };
        if rc != 0 && wait && std::io::Error::last_os_error().raw_os_error() == Some(ENOSYS_ERRNO) {
            let _ = file.sync_data();
        }
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (file, offset, nbytes, wait);
    }
}

/// Read a regular input file safely (rejects symlinks and oversized files).
pub fn read_bounded_regular(path: &Path, max_bytes: u64) -> Result<Vec<u8>, OptionA2Error> {
    let sym = std::fs::symlink_metadata(path)
        .map_err(|e| OptionA2Error::Io(format!("lstat {}: {e}", path.display())))?;
    if sym.file_type().is_symlink() {
        return Err(OptionA2Error::ForbiddenTarget(format!(
            "refusing symlink input: {}",
            path.display()
        )));
    }
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(OS_O_NOFOLLOW | OS_O_CLOEXEC)
        .open(path)
        .map_err(|e| OptionA2Error::Io(format!("open {}: {e}", path.display())))?;
    let meta = file
        .metadata()
        .map_err(|e| OptionA2Error::Io(format!("fstat {}: {e}", path.display())))?;
    if !meta.file_type().is_file() {
        return Err(OptionA2Error::InvalidInput(format!(
            "{} is not a regular file",
            path.display()
        )));
    }
    if meta.len() > max_bytes {
        return Err(OptionA2Error::InvalidInput(format!(
            "{} is {} bytes (exceeds limit {max_bytes})",
            path.display(),
            meta.len()
        )));
    }
    let mut out = Vec::with_capacity(meta.len() as usize);
    file.take(max_bytes + 1)
        .read_to_end(&mut out)
        .map_err(|e| OptionA2Error::Io(format!("read {}: {e}", path.display())))?;
    if out.len() as u64 > max_bytes {
        return Err(OptionA2Error::InvalidInput(format!(
            "{} grew beyond {max_bytes} bytes during read",
            path.display()
        )));
    }
    Ok(out)
}

/// Atomically write a regular backup file (`O_NOFOLLOW | O_CLOEXEC`, `fsync(file)`, `rename`,
/// `fsync(parent_dir)`, and full SHA-256 readback verification), refusing symlinks and directories
/// at destination or temp path.
pub fn write_atomic_regular_backup(path: &Path, bytes: &[u8]) -> Result<Digest, OptionA2Error> {
    write_atomic_regular_backup_with_progress(path, bytes, |_, _| {})
}

/// Progress-reporting variant of [`write_atomic_regular_backup`]: streams payloads larger than
/// `512 KiB` (e.g. `4.7 MiB` `zImage` or `3.2 MiB` `stock-zimage`) with double-buffered
/// `sync_file_range` writeback so `/dev/fb0` progress glides smoothly during slow eMMC writes
/// while keeping the exact same `fsync(file)` + `rename` + `fsync(parent_dir)` + SHA-256 readback
/// durability contract.
pub fn write_atomic_regular_backup_with_progress<F>(
    path: &Path,
    bytes: &[u8],
    mut on_progress: F,
) -> Result<Digest, OptionA2Error>
where
    F: FnMut(u64, u64),
{
    use std::io::Write;

    if let Ok(sym) = std::fs::symlink_metadata(path)
        && (sym.file_type().is_symlink() || sym.file_type().is_dir())
    {
        return Err(OptionA2Error::ForbiddenTarget(format!(
            "refusing symlink or directory backup output: {}",
            path.display()
        )));
    }
    let expected = Sha256::hash_bytes(bytes);
    let tmp_path = path.with_extension("tmp-a2");
    if let Ok(sym) = std::fs::symlink_metadata(&tmp_path)
        && (sym.file_type().is_symlink() || sym.file_type().is_dir())
    {
        return Err(OptionA2Error::ForbiddenTarget(format!(
            "refusing symlink or directory temp backup path: {}",
            tmp_path.display()
        )));
    }
    let mut f = OpenOptions::new()
        .create(true)
        .truncate(true)
        .write(true)
        .custom_flags(OS_O_NOFOLLOW | OS_O_CLOEXEC)
        .open(&tmp_path)
        .map_err(|e| OptionA2Error::Io(format!("create backup {}: {e}", tmp_path.display())))?;

    let total = bytes.len() as u64;
    on_progress(0, total);
    let write_res: Result<(), OptionA2Error> = (|| {
        if bytes.len() <= ATOMIC_WRITE_CHUNK_BYTES {
            f.write_all(bytes).map_err(|e| {
                OptionA2Error::Io(format!("write backup {}: {e}", tmp_path.display()))
            })?;
        } else {
            let mut prev_inflight: Option<(u64, u64)> = None;
            let mut committed = 0u64;
            let mut off = 0usize;
            while off < bytes.len() {
                let len = (bytes.len() - off).min(ATOMIC_WRITE_CHUNK_BYTES);
                f.write_all(&bytes[off..off + len]).map_err(|e| {
                    OptionA2Error::Io(format!("write backup {}: {e}", tmp_path.display()))
                })?;
                sync_file_range_writeback(&f, off as u64, len as u64, false);
                if let Some((prev_off, prev_len)) = prev_inflight.replace((off as u64, len as u64))
                {
                    sync_file_range_writeback(&f, prev_off, prev_len, true);
                    committed = committed.saturating_add(prev_len);
                    on_progress(committed.min(total), total);
                }
                off += len;
            }
            if let Some((last_off, last_len)) = prev_inflight.take() {
                sync_file_range_writeback(&f, last_off, last_len, true);
                committed = committed.saturating_add(last_len);
                on_progress(committed.min(total), total);
            }
        }
        f.sync_all()
            .map_err(|e| OptionA2Error::Io(format!("fsync backup {}: {e}", tmp_path.display())))?;
        Ok(())
    })();
    if let Err(e) = write_res {
        drop(f);
        let _ = std::fs::remove_file(&tmp_path);
        return Err(e);
    }
    drop(f);
    if let Err(e) = std::fs::rename(&tmp_path, path) {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(OptionA2Error::Io(format!(
            "rename backup {} -> {}: {e}",
            tmp_path.display(),
            path.display()
        )));
    }
    // Commit the renamed directory entry to the backing ext4/vfat journal immediately so an abrupt
    // power cut before umount cannot revert the rename and leave an orphaned `.tmp-a2` file.
    sync_parent_dir_durable(path)?;
    on_progress(total, total);
    let verify_bytes = read_bounded_regular(path, (bytes.len() as u64) + 1)?;
    let actual = Sha256::hash_bytes(&verify_bytes);
    if actual != expected {
        return Err(OptionA2Error::IntegrityMismatch(format!(
            "backup {} readback SHA-256 mismatch (got {actual}, expected {expected})",
            path.display()
        )));
    }
    Ok(actual)
}
