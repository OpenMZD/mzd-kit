// SPDX-License-Identifier: GPL-3.0-or-later
//! Read-only factory `TOOB` backup extraction, bounded file reads, and eMMC user-area switching.

use super::{KexecStockError, MAX_TOOB_IMAGE_BYTES};
use std::io::Read;
use std::path::Path;

/// `TOOB` header magic (`"TOOB"` little-endian) for `--ffx00-image` read-only extraction.
const TOOB_MAGIC: u32 = 0x424f_4f54;
const TOOB_SECTOR_SIZE: usize = 512;
const TOOB_ENTRIES_OFF: usize = 0x40;
const TOOB_ENTRY_SIZE: usize = 20;

/// Extracted Stock 3.0.35 payloads from a read-only factory `ffx00` backup image.
#[derive(Debug, Clone)]
pub struct ExtractedToobStock {
    pub factory_sector0: [u8; TOOB_SECTOR_SIZE],
    pub zimage: Vec<u8>,
    pub initrd: Option<Vec<u8>>,
    pub cmdline: String,
}

/// Read-only extraction of Stock 3.0.35 `zImage`, optional `initrd`, and `cmdline` from an
/// off-device/SD factory `ffx00` backup image using its sector-0 `"TOOB"` header.
pub fn extract_stock_from_toob_image(path: &Path) -> Result<ExtractedToobStock, KexecStockError> {
    let raw = read_regular_bounded(path, MAX_TOOB_IMAGE_BYTES)?;
    extract_stock_from_toob_bytes(&raw)
}

/// Pure slice variant of [`extract_stock_from_toob_image`] for deterministic unit tests.
pub fn extract_stock_from_toob_bytes(image: &[u8]) -> Result<ExtractedToobStock, KexecStockError> {
    if image.len() < TOOB_SECTOR_SIZE || !image.len().is_multiple_of(TOOB_SECTOR_SIZE) {
        return Err(KexecStockError::InvalidInput(format!(
            "TOOB image size {} bytes is not a non-empty 512-byte multiple",
            image.len()
        )));
    }
    let magic = u32::from_le_bytes(image[0..4].try_into().unwrap());
    if magic != TOOB_MAGIC {
        return Err(KexecStockError::InvalidInput(format!(
            "sector 0 missing TOOB magic (got 0x{magic:08x}, expected 0x{TOOB_MAGIC:08x})"
        )));
    }
    let count = u32::from_le_bytes(image[4..8].try_into().unwrap()) as usize;
    let max_entries = (TOOB_SECTOR_SIZE - TOOB_ENTRIES_OFF) / TOOB_ENTRY_SIZE;
    if count == 0 || count > max_entries {
        return Err(KexecStockError::InvalidInput(format!(
            "invalid TOOB entry count {count} (must be 1..={max_entries})"
        )));
    }

    let total_sectors = image.len() / TOOB_SECTOR_SIZE;
    let mut zimage: Option<Vec<u8>> = None;
    let mut initrd: Option<Vec<u8>> = None;
    let mut cmdline: Option<String> = None;

    for i in 0..count {
        let off = TOOB_ENTRIES_OFF + i * TOOB_ENTRY_SIZE;
        let kind = u32::from_le_bytes(image[off..off + 4].try_into().unwrap());
        let entry_sz = u32::from_le_bytes(image[off + 4..off + 8].try_into().unwrap()) as usize;
        let payload_bytes =
            u32::from_le_bytes(image[off + 8..off + 12].try_into().unwrap()) as usize;
        let start_sector =
            u32::from_le_bytes(image[off + 12..off + 16].try_into().unwrap()) as usize;
        let num_sectors =
            u32::from_le_bytes(image[off + 16..off + 20].try_into().unwrap()) as usize;

        if entry_sz != TOOB_ENTRY_SIZE {
            return Err(KexecStockError::InvalidInput(format!(
                "TOOB entry[{i}] invalid entry_size {entry_sz} (expected {TOOB_ENTRY_SIZE})"
            )));
        }
        let end_sector = start_sector
            .checked_add(num_sectors)
            .ok_or_else(|| KexecStockError::InvalidInput("TOOB sector overflow".to_string()))?;
        if start_sector == 0 || num_sectors == 0 || end_sector > total_sectors {
            return Err(KexecStockError::InvalidInput(format!(
                "TOOB entry[{i}] sectors [{start_sector}..{end_sector}) outside 1..{total_sectors}"
            )));
        }
        let max_bytes = num_sectors * TOOB_SECTOR_SIZE;
        if payload_bytes == 0 || payload_bytes > max_bytes {
            return Err(KexecStockError::InvalidInput(format!(
                "TOOB entry[{i}] payload_bytes {payload_bytes} outside [1, {max_bytes}]"
            )));
        }
        let byte_start = start_sector * TOOB_SECTOR_SIZE;
        let slice = &image[byte_start..byte_start + payload_bytes];

        match kind {
            0 => {
                if zimage.is_some() {
                    return Err(KexecStockError::InvalidInput(
                        "duplicate TOOB type=0 (kernel) entry".to_string(),
                    ));
                }
                zimage = Some(slice.to_vec());
            }
            1 => {
                if initrd.is_some() {
                    return Err(KexecStockError::InvalidInput(
                        "duplicate TOOB type=1 (initrd) entry".to_string(),
                    ));
                }
                initrd = Some(slice.to_vec());
            }
            2 => {
                if cmdline.is_some() {
                    return Err(KexecStockError::InvalidInput(
                        "duplicate TOOB type=2 (cmdline) entry".to_string(),
                    ));
                }
                let end = slice.iter().position(|&b| b == 0).unwrap_or(slice.len());
                let s = std::str::from_utf8(&slice[..end]).map_err(|e| {
                    KexecStockError::InvalidInput(format!("non-UTF-8 cmdline: {e}"))
                })?;
                cmdline = Some(s.trim_end_matches(['\r', '\n']).to_string());
            }
            _ => {}
        }
    }

    let zimage = zimage.ok_or_else(|| {
        KexecStockError::InvalidInput("TOOB image missing type=0 kernel entry".to_string())
    })?;
    let mut factory_sector0 = [0u8; TOOB_SECTOR_SIZE];
    factory_sector0.copy_from_slice(&image[..TOOB_SECTOR_SIZE]);
    Ok(ExtractedToobStock {
        factory_sector0,
        zimage,
        initrd,
        cmdline: cmdline.unwrap_or_default(),
    })
}

/// Read a bounded regular file with `O_NOFOLLOW | O_CLOEXEC` (rejects symlinks/devices).
pub fn read_regular_bounded(path: &Path, max_bytes: u64) -> Result<Vec<u8>, KexecStockError> {
    use std::os::unix::fs::OpenOptionsExt;

    let file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(path)
        .map_err(|e| KexecStockError::Io(format!("open {}: {e}", path.display())))?;
    let meta = file
        .metadata()
        .map_err(|e| KexecStockError::Io(format!("stat {}: {e}", path.display())))?;
    if !meta.file_type().is_file() {
        return Err(KexecStockError::InvalidInput(format!(
            "{} is not a regular file",
            path.display()
        )));
    }
    if meta.len() > max_bytes {
        return Err(KexecStockError::InvalidInput(format!(
            "{} is {} bytes (exceeds limit {max_bytes})",
            path.display(),
            meta.len()
        )));
    }
    let mut out = Vec::with_capacity(meta.len() as usize);
    let mut limited = file.take(max_bytes + 1);
    limited
        .read_to_end(&mut out)
        .map_err(|e| KexecStockError::Io(format!("read {}: {e}", path.display())))?;
    if out.len() as u64 > max_bytes {
        return Err(KexecStockError::InvalidInput(format!(
            "{} grew beyond {max_bytes} bytes during read",
            path.display()
        )));
    }
    Ok(out)
}

/// Perform a read-only 1-sector (`512 B`) cache-dropped read on `dev_path` (normally
/// `/dev/mmcblk0`) so Linux's `mmc_blk_part_switch()` switches eMMC `EXT_CSD[179]
/// PARTITION_ACCESS` back from `2` (`mmcblk0boot1`) to `0` (user area) before jumping into
/// Stock 3.0.35.
pub fn switch_emmc_to_user_area(dev_path: &Path) -> Result<bool, KexecStockError> {
    use std::os::unix::fs::{FileTypeExt, OpenOptionsExt};

    let sym = match std::fs::symlink_metadata(dev_path) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(e) => {
            return Err(KexecStockError::Io(format!(
                "lstat {}: {e}",
                dev_path.display()
            )));
        }
    };
    if sym.file_type().is_symlink() {
        return Err(KexecStockError::InvalidInput(format!(
            "refusing symlink eMMC path {}",
            dev_path.display()
        )));
    }

    let mut file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(dev_path)
        .map_err(|e| KexecStockError::Io(format!("open {} RO: {e}", dev_path.display())))?;
    let meta = file
        .metadata()
        .map_err(|e| KexecStockError::Io(format!("fstat {}: {e}", dev_path.display())))?;
    let ft = meta.file_type();
    if !ft.is_block_device() && !ft.is_file() {
        return Err(KexecStockError::InvalidInput(format!(
            "{} is neither a block device nor a regular file",
            dev_path.display()
        )));
    }

    #[cfg(target_os = "linux")]
    if ft.is_block_device() {
        use std::os::fd::AsRawFd;
        // Linux UAPI `BLKFLSBUF` = `_IO(0x12, 97)` = `0x1261` (read-only cache invalidation so
        // the 512 B read below bypasses clean page cache and issues a real hardware CMD17 ->
        // `mmc_blk_part_switch(card, 0)`!).
        const BLKFLSBUF: libc::c_ulong = 0x1261;
        // SAFETY: `file` is a valid open block device FD; `BLKFLSBUF` takes no pointer argument.
        let rc = unsafe { libc::ioctl(file.as_raw_fd(), BLKFLSBUF as _, 0) };
        if rc != 0 {
            let err = std::io::Error::last_os_error();
            return Err(KexecStockError::Io(format!(
                "BLKFLSBUF {} failed: {err}",
                dev_path.display()
            )));
        }
    }

    let mut sector = [0u8; TOOB_SECTOR_SIZE];
    file.read_exact(&mut sector).map_err(|e| {
        KexecStockError::Io(format!(
            "read 512 B from {} to switch eMMC PARTITION_ACCESS=0: {e}",
            dev_path.display()
        ))
    })?;
    Ok(true)
}
