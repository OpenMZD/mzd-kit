// SPDX-License-Identifier: GPL-3.0-or-later
//! Zero-brick `/dev/ffx00` target path gating, TOCTOU-checked block/file opening, Linux
//! `BLKGETSIZE64`/`BLKFLSBUF` ioctls, sector-aligned I/O, and protected-range hashing.

use crate::sha256::{Digest, Sha256};
use crate::sys_io::{OS_O_CLOEXEC, OS_O_NOFOLLOW, read_bounded_regular};
use crate::toob::validate_factory_sector0_for_total;
use crate::{
    FFX00_MAX_TOTAL_BYTES, FFX00_MIN_TOTAL_BYTES, OptionA2Error, SECTOR_SIZE,
    STOCK_PROTECTED_FIRST_SECTOR, WriteSafetyAuth,
};
use std::fs::{File, OpenOptions};
use std::io::{Seek, SeekFrom};
use std::os::unix::fs::{FileExt, FileTypeExt, MetadataExt, OpenOptionsExt};
use std::path::Path;

#[cfg(target_os = "linux")]
const BLKFLSBUF: usize = 0x1261; // _IO(0x12, 97) verified linux-7.3.7 include/uapi/linux/fs.h
/// Linux `BLKGETSIZE64`: `_IOR(0x12, 114, size_t)` — note kernel UAPI encodes `sizeof(size_t)`
/// (4 on ARM32 -> `0x80041272`, 8 on 64-bit -> `0x80081272`) while always writing a `u64` byte size!
#[cfg(target_os = "linux")]
const BLKGETSIZE64: usize = 0x8000_1272 | (std::mem::size_of::<usize>() << 16);

#[cfg(target_os = "linux")]
unsafe extern "C" {
    fn ioctl(fd: i32, request: usize, ...) -> i32;
}

pub(crate) struct OpenedTarget {
    pub(crate) file: File,
    pub(crate) size_bytes: u64,
    pub(crate) total_sectors: u32,
    pub(crate) is_block_device: bool,
}

/// Unconditionally refuse any path targeting forbidden flash/eFuse/eMMC/physical-memory devices
/// (`mtd*`, `ocotp`, `nvmem`, `mmcblk*`, `spidev*`, `mem`, `kmem`, `port`).
pub fn validate_target_path(path: &Path) -> Result<(), OptionA2Error> {
    let raw = path.to_string_lossy();
    let lower_full = raw.to_ascii_lowercase();
    for forbidden_substr in ["ocotp", "nvmem", "mtdblock", "spidev", "mmcblk"] {
        if lower_full.contains(forbidden_substr) {
            return Err(OptionA2Error::ForbiddenTarget(format!(
                "refusing forbidden path containing `{forbidden_substr}`: {}",
                path.display()
            )));
        }
    }

    let Some(base) = path.file_name().and_then(|n| n.to_str()) else {
        return Err(OptionA2Error::ForbiddenTarget(format!(
            "target path has no valid file name: {}",
            path.display()
        )));
    };
    let lower_base = base.to_ascii_lowercase();
    if lower_base.starts_with("mtd")
        || matches!(lower_base.as_str(), "mem" | "kmem" | "port" | "full")
        || lower_base.starts_with("nvme")
        || (lower_full.starts_with("/dev/")
            && (lower_base.starts_with("sd")
                || lower_base.starts_with("hd")
                || lower_base.starts_with("disk")
                || lower_base.starts_with("rdisk")))
    {
        return Err(OptionA2Error::ForbiddenTarget(format!(
            "refusing forbidden device target `{base}`: {}",
            path.display()
        )));
    }

    Ok(())
}

fn probe_opened_size_bytes(
    file: &mut File,
    path: &Path,
    is_block_device: bool,
) -> Result<u64, OptionA2Error> {
    #[cfg(target_os = "linux")]
    if is_block_device {
        use std::os::fd::AsRawFd;
        let mut blk_bytes: u64 = 0;
        // SAFETY: Valid open block-device fd and aligned `u64` output pointer for `BLKGETSIZE64`.
        let rc = unsafe { ioctl(file.as_raw_fd(), BLKGETSIZE64, &mut blk_bytes as *mut u64) };
        if rc == 0 && blk_bytes > 0 {
            return Ok(blk_bytes);
        }
        if let Some(name) = path.file_name().and_then(|n| n.to_str()) {
            let sys_size = Path::new("/sys/block").join(name).join("size");
            if let Ok(txt) = std::fs::read_to_string(&sys_size)
                && let Ok(sectors) = txt.trim().parse::<u64>()
                && sectors > 0
                && let Some(bytes) = sectors.checked_mul(SECTOR_SIZE as u64)
            {
                return Ok(bytes);
            }
        }
    }
    let _ = is_block_device;
    file.seek(SeekFrom::End(0))
        .map_err(|e| OptionA2Error::Io(format!("seek(END) {}: {e}", path.display())))
}

/// Strictly read-only block-device / regular-file size discovery (no `/dev/ffx00` `[8, 128] MiB`
/// range gate), used for read-only `/dev/mmcblk0` and Guard #3 `/dev/ffx00` geometry probing so
/// out-of-range `/dev/ffx00` sizes surface as `CMU-FFX-02` (`Ffx00Geometry`) rather than
/// `CMU-FFX-01` (`Ffx00Unreadable`).
pub(crate) fn probe_block_device_size_bytes_ro(path: &Path) -> Result<u64, OptionA2Error> {
    let sym_meta = std::fs::symlink_metadata(path)
        .map_err(|e| OptionA2Error::Io(format!("lstat {}: {e}", path.display())))?;
    if sym_meta.file_type().is_symlink() {
        return Err(OptionA2Error::ForbiddenTarget(format!(
            "refusing symlink target: {}",
            path.display()
        )));
    }
    let mut file = OpenOptions::new()
        .read(true)
        .custom_flags(OS_O_NOFOLLOW | OS_O_CLOEXEC)
        .open(path)
        .map_err(|e| OptionA2Error::Io(format!("open {}: {e}", path.display())))?;
    let fd_meta = file
        .metadata()
        .map_err(|e| OptionA2Error::Io(format!("fstat {}: {e}", path.display())))?;
    if fd_meta.dev() != sym_meta.dev() || fd_meta.ino() != sym_meta.ino() {
        return Err(OptionA2Error::ForbiddenTarget(format!(
            "TOCTOU target identity changed between lstat and open: {}",
            path.display()
        )));
    }
    let ft = fd_meta.file_type();
    let is_block = ft.is_block_device();
    if !is_block && !ft.is_file() {
        return Err(OptionA2Error::ForbiddenTarget(format!(
            "refusing non-block/non-regular target: {}",
            path.display()
        )));
    }
    probe_opened_size_bytes(&mut file, path, is_block)
}

/// Strictly read-only live `/dev/ffx00` (or mock image) capacity discovery using Linux
/// `BLKGETSIZE64`, `/sys/block/<name>/size` fallback, and `lseek(SEEK_END)`.
pub fn probe_ffx00_size_bytes(path: &Path) -> Result<u64, OptionA2Error> {
    Ok(open_target(path, false, None)?.size_bytes)
}

pub(crate) fn open_target(
    path: &Path,
    writable: bool,
    auth: Option<WriteSafetyAuth>,
) -> Result<OpenedTarget, OptionA2Error> {
    validate_target_path(path)?;

    let sym_meta = std::fs::symlink_metadata(path)
        .map_err(|e| OptionA2Error::Io(format!("lstat {}: {e}", path.display())))?;
    if sym_meta.file_type().is_symlink() {
        return Err(OptionA2Error::ForbiddenTarget(format!(
            "refusing symlink target: {}",
            path.display()
        )));
    }

    let mut opts = OpenOptions::new();
    opts.read(true)
        .write(writable)
        .custom_flags(OS_O_NOFOLLOW | OS_O_CLOEXEC);
    let mut file = opts
        .open(path)
        .map_err(|e| OptionA2Error::Io(format!("open {}: {e}", path.display())))?;

    let fd_meta = file
        .metadata()
        .map_err(|e| OptionA2Error::Io(format!("fstat {}: {e}", path.display())))?;
    if fd_meta.dev() != sym_meta.dev() || fd_meta.ino() != sym_meta.ino() {
        return Err(OptionA2Error::ForbiddenTarget(format!(
            "TOCTOU target identity changed between lstat and open: {}",
            path.display()
        )));
    }

    let ft = fd_meta.file_type();
    let is_block_device = ft.is_block_device();
    let is_regular_file = ft.is_file();
    if !is_block_device && !is_regular_file {
        return Err(OptionA2Error::ForbiddenTarget(format!(
            "refusing non-block/non-regular target (char/FIFO/socket/dir forbidden): {}",
            path.display()
        )));
    }

    let size_bytes = probe_opened_size_bytes(&mut file, path, is_block_device)?;
    if !(FFX00_MIN_TOTAL_BYTES..=FFX00_MAX_TOTAL_BYTES).contains(&size_bytes)
        || !size_bytes.is_multiple_of(SECTOR_SIZE as u64)
    {
        return Err(OptionA2Error::InvalidInput(format!(
            "target {} size {size_bytes} bytes is invalid (must be a 512-byte multiple in [{FFX00_MIN_TOTAL_BYTES}, {FFX00_MAX_TOTAL_BYTES}])",
            path.display()
        )));
    }
    let total_sectors = (size_bytes / (SECTOR_SIZE as u64)) as u32;

    if writable {
        let auth = auth.unwrap_or_default();
        if is_block_device {
            if !auth.human_signoff_and_backup {
                return Err(OptionA2Error::SafetyInterlock(
                    "live block-device write requires explicit `--i-have-human-signoff-and-backup`"
                        .to_string(),
                ));
            }
            if auth.confirmed_device_size != Some(size_bytes) {
                return Err(OptionA2Error::SafetyInterlock(format!(
                    "live block-device write requires `--confirm-device-size {size_bytes}`"
                )));
            }
        } else if !auth.allow_regular_file {
            return Err(OptionA2Error::SafetyInterlock(
                "writing to a regular file requires explicit `--allow-regular-file` (offline mock mode)"
                    .to_string(),
            ));
        }
    }

    Ok(OpenedTarget {
        file,
        size_bytes,
        total_sectors,
        is_block_device,
    })
}

pub(crate) fn flush_file_and_blkdev_cache(
    file: &File,
    is_block_device: bool,
) -> Result<(), OptionA2Error> {
    file.sync_all()
        .map_err(|e| OptionA2Error::Io(format!("fsync target failed: {e}")))?;
    #[cfg(target_os = "linux")]
    if is_block_device {
        use std::os::fd::AsRawFd;
        // SAFETY: Valid open block-device fd; `BLKFLSBUF` takes no extra pointer argument.
        let rc = unsafe { ioctl(file.as_raw_fd(), BLKFLSBUF) };
        if rc != 0 {
            let err = std::io::Error::last_os_error();
            return Err(OptionA2Error::Io(format!(
                "ioctl(BLKFLSBUF) on block device failed: {err}"
            )));
        }
    }
    let _ = is_block_device;
    Ok(())
}

pub(crate) fn flush_and_drop_cache(target: &OpenedTarget) -> Result<(), OptionA2Error> {
    flush_file_and_blkdev_cache(&target.file, target.is_block_device)
}

pub(crate) fn read_exact_at_offset(
    file: &File,
    mut buf: &mut [u8],
    mut off: u64,
) -> Result<(), OptionA2Error> {
    while !buf.is_empty() {
        let n = file
            .read_at(buf, off)
            .map_err(|e| OptionA2Error::Io(format!("pread at offset {off}: {e}")))?;
        if n == 0 {
            return Err(OptionA2Error::Io(format!(
                "unexpected EOF during pread at offset {off}"
            )));
        }
        buf = &mut buf[n..];
        off += n as u64;
    }
    Ok(())
}

pub(crate) fn write_all_at_offset(
    file: &File,
    mut buf: &[u8],
    mut off: u64,
) -> Result<(), OptionA2Error> {
    while !buf.is_empty() {
        let n = file
            .write_at(buf, off)
            .map_err(|e| OptionA2Error::Io(format!("pwrite at offset {off}: {e}")))?;
        if n == 0 {
            return Err(OptionA2Error::Io(format!(
                "zero-byte pwrite at offset {off}"
            )));
        }
        buf = &buf[n..];
        off += n as u64;
    }
    Ok(())
}

pub(crate) fn hash_range(
    file: &File,
    start_byte: u64,
    byte_len: u64,
) -> Result<Digest, OptionA2Error> {
    let mut hasher = Sha256::new();
    // Heap-allocated: Stock Linux 3.0.35 defaults to `ulimit -s 128` (128 KiB stack), so
    // inlining multiple 64 KiB stack buffers into `inspect_target`/`revert_to_factory` SIGSEGVs.
    let mut buf = vec![0u8; 65_536];
    let mut remaining = byte_len;
    let mut off = start_byte;
    while remaining > 0 {
        let chunk = (remaining as usize).min(buf.len());
        read_exact_at_offset(file, &mut buf[..chunk], off)?;
        hasher.update(&buf[..chunk]);
        off += chunk as u64;
        remaining -= chunk as u64;
    }
    Ok(hasher.finalize())
}

pub(crate) fn hash_stock_protected_range(
    file: &File,
    stock_protected_end_excl: u32,
) -> Result<Digest, OptionA2Error> {
    if stock_protected_end_excl <= STOCK_PROTECTED_FIRST_SECTOR {
        return Err(OptionA2Error::InvalidInput(format!(
            "invalid stock_protected_end_excl {stock_protected_end_excl}"
        )));
    }
    let count = stock_protected_end_excl - STOCK_PROTECTED_FIRST_SECTOR;
    hash_range(
        file,
        (STOCK_PROTECTED_FIRST_SECTOR as u64) * (SECTOR_SIZE as u64),
        (count as u64) * (SECTOR_SIZE as u64),
    )
}

pub(crate) fn check_range_is_all_byte(
    file: &File,
    start_byte: u64,
    byte_len: u64,
    expected: u8,
) -> Result<bool, OptionA2Error> {
    // Heap-allocated to stay well inside Stock Linux 3.0.35's 128 KiB `RLIMIT_STACK`.
    let mut buf = vec![0u8; 65_536];
    let mut remaining = byte_len;
    let mut off = start_byte;
    while remaining > 0 {
        let chunk = (remaining as usize).min(buf.len());
        read_exact_at_offset(file, &mut buf[..chunk], off)?;
        if buf[..chunk].iter().any(|&b| b != expected) {
            return Ok(false);
        }
        off += chunk as u64;
        remaining -= chunk as u64;
    }
    Ok(true)
}

pub(crate) fn open_target_ro(path: &Path) -> Result<File, OptionA2Error> {
    Ok(open_target(path, false, None)?.file)
}

pub(crate) fn read_exact_at_offset_pub(
    file: &File,
    buf: &mut [u8],
    off: u64,
) -> Result<(), OptionA2Error> {
    read_exact_at_offset(file, buf, off)
}

pub(crate) fn write_sector_aligned_chunks(
    file: &File,
    start_offset: u64,
    parts: &[&[u8]],
) -> Result<(), OptionA2Error> {
    let mut off = start_offset;
    let mut carry = [0u8; SECTOR_SIZE];
    let mut carry_len = 0usize;

    for &part in parts {
        let mut rem = part;
        if carry_len > 0 {
            let take = (SECTOR_SIZE - carry_len).min(rem.len());
            carry[carry_len..carry_len + take].copy_from_slice(&rem[..take]);
            carry_len += take;
            rem = &rem[take..];
            if carry_len == SECTOR_SIZE {
                write_all_at_offset(file, &carry, off)?;
                off += SECTOR_SIZE as u64;
                carry_len = 0;
            }
        }
        let full = rem.len() & !(SECTOR_SIZE - 1);
        if full > 0 {
            write_all_at_offset(file, &rem[..full], off)?;
            off += full as u64;
            rem = &rem[full..];
        }
        if !rem.is_empty() {
            carry[..rem.len()].copy_from_slice(rem);
            carry_len = rem.len();
        }
    }
    if carry_len > 0 {
        carry[carry_len..].fill(0);
        write_all_at_offset(file, &carry, off)?;
    }
    Ok(())
}

/// Read the user's own factory Stock 3.0.35 image (`sectors 0..=7,783` = `3,985,408 B`) by
/// combining the validated 512 B `factory_sector0` with live `/dev/ffx00` sectors `1..=7,783`.
///
/// Even when live sector 0 currently holds Greenlight's Option A2 / Split-TOOB table (during
/// `--allow-upgrade`), the returned `3,985,408 B` buffer always begins with the verified
/// factory Stock sector 0 so `/lib/stock/ffx00-stock.bin` remains self-contained for both
/// `Reboot to Stock` and `Uninstall`.
pub fn extract_stock_toob_image(
    target_path: &Path,
    factory_sector0_path: &Path,
) -> Result<(Vec<u8>, Digest), OptionA2Error> {
    let factory_sec0 = read_bounded_regular(factory_sector0_path, SECTOR_SIZE as u64)?;
    let opened = open_target(target_path, false, None)?;
    let (_tbl, layout) = validate_factory_sector0_for_total(&factory_sec0, opened.total_sectors)?;
    let stock_protected_sha =
        hash_stock_protected_range(&opened.file, layout.stock_protected_end_excl)?;

    let mut out = vec![0u8; layout.stock_embed_bytes()];
    out[..SECTOR_SIZE].copy_from_slice(&factory_sec0);
    read_exact_at_offset(&opened.file, &mut out[SECTOR_SIZE..], SECTOR_SIZE as u64)?;
    Ok((out, stock_protected_sha))
}
