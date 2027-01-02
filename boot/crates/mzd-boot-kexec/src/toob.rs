// SPDX-License-Identifier: GPL-3.0-or-later
//! Pure safe Rust read-only hardware preflight and `"TOOB"` Stock extractor.
//!
//! Strictly read-only (`O_RDONLY | O_NOFOLLOW | O_CLOEXEC`):
//! - Extracts Stock 3.0.35 `zImage`, optional `initrd`, and `cmdline` from a factory
//!   `ffx00` backup image (`"TOOB"` sector-0 header).
//! - Verifies SPI-NOR `mtd0` (64 KiB), `mtd2` (128 KiB), and `mtd3` (128 KiB) against the
//!   multi-region SHA-256 allowlist in `mzd-boot-layout` (read-only!).
//! - Parses `mmcblk0` MBR sector 0 into [`mzd_boot_layout::FactoryMbrLayout`].

#![forbid(unsafe_code)]

use crate::sha256::{Digest, Sha256};
use mzd_boot_layout::classifier::{
    classify_ffx00_toob, Ffx00ToobKind, MAX_PLAUSIBLE_FFX00_SECTORS,
};
use mzd_boot_layout::{
    is_allowlisted_bootloader_sha256, BootloaderPartition, DiskGeometry, FactoryMbrLayout,
    MbrPartition, MBR_ENTRY_SIZE, MBR_SIGNATURE, MBR_SIG_OFFSET, MBR_TABLE_OFFSET, SECTOR_SIZE,
};
use std::fs::{File, OpenOptions};
use std::io::{BufRead, BufReader, Read};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};

/// `"TOOB"` little-endian magic in sector 0 of `/dev/ffx00`.
pub const TOOB_MAGIC: u32 = 0x424f_4f54;
/// Logical sector size in bytes (`512`).
pub const TOOB_SECTOR_SIZE: usize = 512;
const TOOB_ENTRIES_OFF: usize = 0x40;
const TOOB_ENTRY_SIZE: usize = 20;

/// Maximum readable `ffx00` backup image size (`32 MiB`).
pub const MAX_TOOB_IMAGE_BYTES: u64 = 32 * 1024 * 1024;

/// Expected byte lengths of SPI-NOR bootloader partitions (0xFF-padded to full partition size).
pub const MTD0_BOOTSTRAP_BYTES: usize = 64 * 1024;
pub const MTD2_IBC_BYTES: usize = 128 * 1024;
pub const MTD3_IBC_BYTES: usize = 128 * 1024;
/// Expected first byte of SPI-NOR `mtd1` (`boot_select` flag): `0xff` selects normal `mtd2`
/// (`ibc1`) boot rather than `mtd3` (`ibc2`) recovery mode.
pub const MTD1_BOOT_SELECT_NORMAL_BYTE: u8 = 0xff;

/// Architecture-exact `O_NOFOLLOW` constant (zero external crates).
#[cfg(all(target_os = "linux", any(target_arch = "arm", target_arch = "aarch64")))]
pub(crate) const O_NOFOLLOW_FLAG: i32 = 0o100_000;
#[cfg(all(
    target_os = "linux",
    not(any(target_arch = "arm", target_arch = "aarch64"))
))]
pub(crate) const O_NOFOLLOW_FLAG: i32 = 0o400_000;
#[cfg(target_os = "macos")]
pub(crate) const O_NOFOLLOW_FLAG: i32 = 0x0100;

/// Architecture-exact `O_CLOEXEC` constant (zero external crates).
#[cfg(target_os = "linux")]
pub(crate) const O_CLOEXEC_FLAG: i32 = 0o2_000_000;
#[cfg(target_os = "macos")]
pub(crate) const O_CLOEXEC_FLAG: i32 = 0x0100_0000;

/// Architecture-exact `O_NONBLOCK` constant (zero external crates).
#[cfg(target_os = "linux")]
pub(crate) const O_NONBLOCK_FLAG: i32 = 0o4000;

/// Errors from read-only TOOB extraction, MBR parsing, or bootloader preflight.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{0}")]
pub struct ToobError(pub String);

/// Extracted Stock 3.0.35 payloads from a factory `ffx00` `"TOOB"` backup image.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExtractedToobStock {
    pub factory_sector0: [u8; TOOB_SECTOR_SIZE],
    pub zimage: Vec<u8>,
    pub initrd: Option<Vec<u8>>,
    pub cmdline: String,
}

/// Read-only bootloader allowlist verification report for one SPI-NOR partition.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BootloaderCheckReport {
    pub partition: BootloaderPartition,
    pub bytes_read: usize,
    pub sha256: Digest,
    pub allowlisted: bool,
}

/// Combined read-only preflight result for `mtd0`, `mtd1`, `mtd2`, `mtd3`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BootloaderPreflightReport {
    pub mtd0: BootloaderCheckReport,
    /// First byte read strictly `O_RDONLY` from `mtd1` (`0xff` = normal `mtd2-ibc1` boot).
    pub mtd1_first_byte: u8,
    pub mtd2: BootloaderCheckReport,
    pub mtd3: BootloaderCheckReport,
}

impl BootloaderPreflightReport {
    /// True iff `mtd1[0] == 0xff` (normal `mtd2` `ibc1` boot; not in `mtd3` recovery mode).
    pub const fn mtd1_normal_boot(&self) -> bool {
        self.mtd1_first_byte == MTD1_BOOT_SELECT_NORMAL_BYTE
    }

    pub fn all_allowlisted(&self) -> bool {
        self.mtd0.allowlisted
            && self.mtd1_normal_boot()
            && self.mtd2.allowlisted
            && self.mtd3.allowlisted
    }

    /// Return a concise diagnostic reason when any `mtd0..mtd3` check failed, or `None` on pass.
    pub fn mismatch_summary(&self) -> Option<String> {
        if !self.mtd0.allowlisted {
            return Some(format!(
                "unrecognized mtd0 (IBS) sha256={}",
                self.mtd0.sha256
            ));
        }
        if !self.mtd1_normal_boot() {
            return Some(format!(
                "mtd1[0]=0x{:02x} (expected 0x{:02x} for normal mtd2-ibc1 boot; CMU appears in recovery mode)",
                self.mtd1_first_byte, MTD1_BOOT_SELECT_NORMAL_BYTE
            ));
        }
        if !self.mtd2.allowlisted {
            return Some(format!(
                "unrecognized mtd2 (IBC1) sha256={}",
                self.mtd2.sha256
            ));
        }
        if !self.mtd3.allowlisted {
            return Some(format!(
                "unrecognized mtd3 (IBC2) sha256={}",
                self.mtd3.sha256
            ));
        }
        None
    }
}

pub(crate) fn open_regular_file_ro(path: &Path) -> Result<(File, u64), ToobError> {
    #[cfg(unix)]
    let file = {
        use std::os::unix::fs::OpenOptionsExt;
        OpenOptions::new()
            .read(true)
            .custom_flags(O_NOFOLLOW_FLAG | O_CLOEXEC_FLAG)
            .open(path)
            .map_err(|e| ToobError(format!("open {} RO: {e}", path.display())))?
    };
    #[cfg(not(unix))]
    let file = OpenOptions::new()
        .read(true)
        .open(path)
        .map_err(|e| ToobError(format!("open {} RO: {e}", path.display())))?;

    let meta = file
        .metadata()
        .map_err(|e| ToobError(format!("fstat {}: {e}", path.display())))?;
    if !meta.file_type().is_file() {
        return Err(ToobError(format!(
            "{} is not a regular file",
            path.display()
        )));
    }
    Ok((file, meta.len()))
}

fn open_regular_bounded_ro(path: &Path, max_bytes: u64) -> Result<(File, u64), ToobError> {
    let (file, len) = open_regular_file_ro(path)?;
    if len > max_bytes {
        return Err(ToobError(format!(
            "{} is {len} bytes (exceeds limit {max_bytes})",
            path.display()
        )));
    }
    Ok((file, len))
}

/// Read one chunk from `reader`, retrying on `ErrorKind::Interrupted` (`EINTR`) while checking
/// `cancel` between retries. Returns `Ok(None)` iff cancelled before a chunk completes.
pub(crate) fn read_chunk_retry_eintr<R: Read>(
    reader: &mut R,
    buf: &mut [u8],
    cancel: &AtomicBool,
) -> std::io::Result<Option<usize>> {
    loop {
        if cancel.load(Ordering::Relaxed) {
            return Ok(None);
        }
        match reader.read(buf) {
            Ok(n) => return Ok(Some(n)),
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
    }
}

/// Open and read a bounded regular file with `O_RDONLY | O_NOFOLLOW | O_CLOEXEC`, polling
/// `cancel` every 64 KiB so interactive UI cancellation aborts slow USB reads in `< 5 ms`.
/// Returns `Ok(None)` iff cancelled before completion.
pub fn read_regular_bounded_cancellable(
    path: &Path,
    max_bytes: u64,
    cancel: &AtomicBool,
) -> Result<Option<Vec<u8>>, ToobError> {
    if cancel.load(Ordering::Relaxed) {
        return Ok(None);
    }
    let (mut file, initial_len) = open_regular_bounded_ro(path, max_bytes)?;
    let mut out = Vec::with_capacity(initial_len as usize);
    // Heap-allocated to stay safely within Stock Linux 3.0.35's 128 KiB `RLIMIT_STACK`.
    let mut chunk = vec![0u8; 64 * 1024];
    loop {
        let Some(n) = read_chunk_retry_eintr(&mut file, &mut chunk, cancel)
            .map_err(|e| ToobError(format!("read {}: {e}", path.display())))?
        else {
            return Ok(None);
        };
        if n == 0 {
            break;
        }
        if (out.len() as u64).saturating_add(n as u64) > max_bytes {
            return Err(ToobError(format!(
                "{} grew past {max_bytes} bytes during read",
                path.display()
            )));
        }
        out.extend_from_slice(&chunk[..n]);
    }
    Ok(Some(out))
}

/// Streaming summary returned by [`stream_hash_regular_bounded_cancellable`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StreamedArtifactHash {
    pub bytes: usize,
    pub digest: Digest,
    pub prefix: [u8; 16],
    pub prefix_len: usize,
}

/// Stream-hash a bounded regular file (`O_RDONLY | O_NOFOLLOW | O_CLOEXEC`) in 64 KiB chunks
/// without buffering multi-MiB payloads in RAM, polling `cancel` between every chunk.
/// Returns `Ok(None)` iff cancelled before completion.
pub fn stream_hash_regular_bounded_cancellable(
    path: &Path,
    max_bytes: u64,
    cancel: &AtomicBool,
) -> Result<Option<StreamedArtifactHash>, ToobError> {
    if cancel.load(Ordering::Relaxed) {
        return Ok(None);
    }
    let (mut file, _initial_len) = open_regular_bounded_ro(path, max_bytes)?;
    let mut hasher = Sha256::new();
    // Heap-allocated to stay safely within Stock Linux 3.0.35's 128 KiB `RLIMIT_STACK`.
    let mut chunk = vec![0u8; 64 * 1024];
    let mut total: u64 = 0;
    let mut prefix = [0u8; 16];
    let mut prefix_len = 0usize;
    loop {
        let Some(n) = read_chunk_retry_eintr(&mut file, &mut chunk, cancel)
            .map_err(|e| ToobError(format!("read {}: {e}", path.display())))?
        else {
            return Ok(None);
        };
        if n == 0 {
            break;
        }
        total = total.saturating_add(n as u64);
        if total > max_bytes {
            return Err(ToobError(format!(
                "{} grew past {max_bytes} bytes during read",
                path.display()
            )));
        }
        if prefix_len < prefix.len() {
            let take = (prefix.len() - prefix_len).min(n);
            prefix[prefix_len..prefix_len + take].copy_from_slice(&chunk[..take]);
            prefix_len += take;
        }
        hasher.update(&chunk[..n]);
    }
    let bytes = usize::try_from(total)
        .map_err(|_| ToobError(format!("{} exceeds addressable size", path.display())))?;
    Ok(Some(StreamedArtifactHash {
        bytes,
        digest: hasher.finalize(),
        prefix,
        prefix_len,
    }))
}

/// Open and read a bounded regular file with `O_RDONLY | O_NOFOLLOW | O_CLOEXEC`.
pub fn read_regular_bounded(path: &Path, max_bytes: u64) -> Result<Vec<u8>, ToobError> {
    let never_cancel = AtomicBool::new(false);
    read_regular_bounded_cancellable(path, max_bytes, &never_cancel)?
        .ok_or_else(|| ToobError(format!("read {} unexpectedly cancelled", path.display())))
}

/// Open and read a bounded Linux virtual file (`/sys/*` kernfs or `/proc/*` procfs) with
/// `O_RDONLY | O_NOFOLLOW | O_CLOEXEC`.
///
/// Unlike [`read_regular_bounded`], this does NOT reject `stat().st_size > max_bytes`,
/// because Linux kernfs/sysfs attributes report `st_size == PAGE_SIZE (4096)` even for
/// 2-byte GPIO values (`"0\n"`/`"1\n"`). Instead, it enforces the exact byte cap on the
/// actual bytes read via `.take(max_bytes + 1)`.
pub fn read_virtual_file_bounded(path: &Path, max_bytes: u64) -> Result<Vec<u8>, ToobError> {
    let (file, _) = open_regular_file_ro(path)?;

    let mut out = Vec::with_capacity((max_bytes as usize).min(4096));
    let cap = max_bytes
        .checked_add(1)
        .ok_or_else(|| ToobError("virtual file max_bytes overflow".to_string()))?;
    file.take(cap)
        .read_to_end(&mut out)
        .map_err(|e| ToobError(format!("read {}: {e}", path.display())))?;
    if out.len() as u64 > max_bytes {
        return Err(ToobError(format!(
            "{} payload exceeded {max_bytes} bytes",
            path.display()
        )));
    }
    Ok(out)
}

/// Read up to `exact_size` bytes strictly `O_RDONLY | O_NOFOLLOW | O_CLOEXEC` (supports both
/// regular files and character/block device nodes for read-only preflight), `0xFF`-padding
/// any trailing erased flash bytes up to `exact_size`. Rejects inputs larger than `exact_size`.
pub fn read_ro_padded(path: &Path, exact_size: usize) -> Result<(Vec<u8>, usize), ToobError> {
    #[cfg(unix)]
    let mut file = {
        use std::os::unix::fs::OpenOptionsExt;
        OpenOptions::new()
            .read(true)
            .custom_flags(O_NOFOLLOW_FLAG | O_CLOEXEC_FLAG)
            .open(path)
            .map_err(|e| ToobError(format!("open {} RO: {e}", path.display())))?
    };
    #[cfg(not(unix))]
    let mut file = OpenOptions::new()
        .read(true)
        .open(path)
        .map_err(|e| ToobError(format!("open {} RO: {e}", path.display())))?;

    let mut buf = Vec::with_capacity(exact_size + 1);
    let read_n = (&mut file)
        .take(exact_size as u64 + 1)
        .read_to_end(&mut buf)
        .map_err(|e| ToobError(format!("read {} RO: {e}", path.display())))?;
    if read_n == 0 {
        return Err(ToobError(format!("{} returned 0 bytes", path.display())));
    }
    if read_n > exact_size {
        return Err(ToobError(format!(
            "{} exceeds expected size {exact_size} bytes",
            path.display()
        )));
    }
    buf.resize(exact_size, 0xFF);
    Ok((buf, read_n))
}

/// Read an exact fixed-size prefix (e.g., 512-byte MBR sector 0 from `/dev/mmcblk0`) strictly
/// `O_RDONLY | O_NOFOLLOW | O_CLOEXEC`.
pub fn read_ro_prefix_exact(path: &Path, len: usize) -> Result<Vec<u8>, ToobError> {
    #[cfg(unix)]
    let mut file = {
        use std::os::unix::fs::OpenOptionsExt;
        OpenOptions::new()
            .read(true)
            .custom_flags(O_NOFOLLOW_FLAG | O_CLOEXEC_FLAG)
            .open(path)
            .map_err(|e| ToobError(format!("open {} RO: {e}", path.display())))?
    };
    #[cfg(not(unix))]
    let mut file = OpenOptions::new()
        .read(true)
        .open(path)
        .map_err(|e| ToobError(format!("open {} RO: {e}", path.display())))?;

    let mut buf = vec![0u8; len];
    file.read_exact(&mut buf).map_err(|e| {
        ToobError(format!(
            "read {len} B prefix from {} RO: {e}",
            path.display()
        ))
    })?;
    Ok(buf)
}

/// Read-only allowlist check for a single SPI-NOR bootloader partition (regular dump or char dev).
pub fn check_bootloader_partition_ro(
    partition: BootloaderPartition,
    path: &Path,
) -> Result<BootloaderCheckReport, ToobError> {
    let expected_len = match partition {
        BootloaderPartition::Mtd0Bootstrap => MTD0_BOOTSTRAP_BYTES,
        BootloaderPartition::Mtd2Ibc1 => MTD2_IBC_BYTES,
        BootloaderPartition::Mtd3Ibc2 => MTD3_IBC_BYTES,
    };
    let (padded, bytes_read) = read_ro_padded(path, expected_len)?;
    let sha256 = Sha256::hash_bytes(&padded);
    let allowlisted = is_allowlisted_bootloader_sha256(partition, &sha256.to_hex());
    Ok(BootloaderCheckReport {
        partition,
        bytes_read,
        sha256,
        allowlisted,
    })
}

/// Run the single canonical read-only SPI-NOR bootloader allowlist check across `mtd0..mtd3`
/// (`mtd0` 64 KiB IBS SHA-256, `mtd1[0] == 0xff` normal boot-select prefix, `mtd2` 128 KiB IBC1
/// SHA-256, `mtd3` 128 KiB IBC2 SHA-256), strictly `O_RDONLY | O_NOFOLLOW | O_CLOEXEC`.
pub fn verify_bootloader_preflight_ro(
    mtd0_path: &Path,
    mtd1_path: &Path,
    mtd2_path: &Path,
    mtd3_path: &Path,
) -> Result<BootloaderPreflightReport, ToobError> {
    let mtd0 = check_bootloader_partition_ro(BootloaderPartition::Mtd0Bootstrap, mtd0_path)?;
    let mtd1_first_byte = read_ro_prefix_exact(mtd1_path, 1)?[0];
    let mtd2 = check_bootloader_partition_ro(BootloaderPartition::Mtd2Ibc1, mtd2_path)?;
    let mtd3 = check_bootloader_partition_ro(BootloaderPartition::Mtd3Ibc2, mtd3_path)?;
    Ok(BootloaderPreflightReport {
        mtd0,
        mtd1_first_byte,
        mtd2,
        mtd3,
    })
}

/// Parse a 512-byte MBR sector 0 into a [`FactoryMbrLayout`] (read-only).
pub fn parse_mbr_sector0(
    sector0: &[u8],
    total_sectors: u64,
) -> Result<FactoryMbrLayout, ToobError> {
    if sector0.len() < TOOB_SECTOR_SIZE {
        return Err(ToobError(format!(
            "MBR sector 0 too short ({} bytes; need {TOOB_SECTOR_SIZE})",
            sector0.len()
        )));
    }
    if sector0[MBR_SIG_OFFSET..MBR_SIG_OFFSET + 2] != MBR_SIGNATURE {
        return Err(ToobError(
            "MBR sector 0 missing 0x55 0xAA signature".to_string(),
        ));
    }

    let mut parts: [Option<MbrPartition>; 4] = [None, None, None, None];
    for (idx, slot) in parts.iter_mut().enumerate() {
        let off = MBR_TABLE_OFFSET + idx * MBR_ENTRY_SIZE;
        let status = sector0[off];
        let ptype = sector0[off + 4];
        let start = u32::from_le_bytes([
            sector0[off + 8],
            sector0[off + 9],
            sector0[off + 10],
            sector0[off + 11],
        ]);
        let count = u32::from_le_bytes([
            sector0[off + 12],
            sector0[off + 13],
            sector0[off + 14],
            sector0[off + 15],
        ]);
        if ptype != 0 || count != 0 {
            *slot = Some(MbrPartition {
                index: (idx + 1) as u8,
                start_sector: u64::from(start),
                sector_count: u64::from(count),
                partition_type: ptype,
                bootable: status == 0x80,
            });
        }
    }

    let p1 = parts[0].ok_or_else(|| ToobError("MBR missing partition 1".to_string()))?;
    let p2 = parts[1].ok_or_else(|| ToobError("MBR missing partition 2".to_string()))?;

    let layout = FactoryMbrLayout {
        disk: DiskGeometry {
            sector_size: SECTOR_SIZE,
            total_sectors,
        },
        p1,
        p2,
        p3: parts[2],
        p4: parts[3],
    };
    layout
        .validate()
        .map_err(|e| ToobError(format!("MBR layout validation failed: {e}")))?;
    Ok(layout)
}

/// Read-only extraction of Stock 3.0.35 payloads from a factory `ffx00` backup image on disk.
pub fn extract_stock_from_toob_image(path: &Path) -> Result<ExtractedToobStock, ToobError> {
    let raw = read_regular_bounded(path, MAX_TOOB_IMAGE_BYTES)?;
    extract_stock_from_toob_bytes(&raw)
}

/// Pure slice variant of [`extract_stock_from_toob_image`].
pub fn extract_stock_from_toob_bytes(image: &[u8]) -> Result<ExtractedToobStock, ToobError> {
    if image.len() < TOOB_SECTOR_SIZE || image.len() % TOOB_SECTOR_SIZE != 0 {
        return Err(ToobError(format!(
            "TOOB image size {} bytes is not a non-empty 512-byte multiple",
            image.len()
        )));
    }
    let magic = u32::from_le_bytes([image[0], image[1], image[2], image[3]]);
    if magic != TOOB_MAGIC {
        return Err(ToobError(format!(
            "sector 0 missing TOOB magic (got 0x{magic:08x}, expected 0x{TOOB_MAGIC:08x})"
        )));
    }
    let count = u32::from_le_bytes([image[4], image[5], image[6], image[7]]) as usize;
    let max_entries = (TOOB_SECTOR_SIZE - TOOB_ENTRIES_OFF) / TOOB_ENTRY_SIZE;
    if count == 0 || count > max_entries {
        return Err(ToobError(format!(
            "invalid TOOB entry count {count} (must be 1..={max_entries})"
        )));
    }

    let total_sectors = image.len() / TOOB_SECTOR_SIZE;
    let mut zimage: Option<Vec<u8>> = None;
    let mut initrd: Option<Vec<u8>> = None;
    let mut cmdline: Option<String> = None;

    for i in 0..count {
        let off = TOOB_ENTRIES_OFF + i * TOOB_ENTRY_SIZE;
        let kind = u32::from_le_bytes([image[off], image[off + 1], image[off + 2], image[off + 3]]);
        let entry_sz = u32::from_le_bytes([
            image[off + 4],
            image[off + 5],
            image[off + 6],
            image[off + 7],
        ]) as usize;
        let payload_bytes = u32::from_le_bytes([
            image[off + 8],
            image[off + 9],
            image[off + 10],
            image[off + 11],
        ]) as usize;
        let start_sector = u32::from_le_bytes([
            image[off + 12],
            image[off + 13],
            image[off + 14],
            image[off + 15],
        ]) as usize;
        let num_sectors = u32::from_le_bytes([
            image[off + 16],
            image[off + 17],
            image[off + 18],
            image[off + 19],
        ]) as usize;

        if entry_sz != TOOB_ENTRY_SIZE {
            return Err(ToobError(format!(
                "TOOB entry[{i}] invalid entry_size {entry_sz} (expected {TOOB_ENTRY_SIZE})"
            )));
        }
        let end_sector = start_sector
            .checked_add(num_sectors)
            .ok_or_else(|| ToobError("TOOB sector overflow".to_string()))?;
        if start_sector == 0 || num_sectors == 0 || end_sector > total_sectors {
            return Err(ToobError(format!(
                "TOOB entry[{i}] sectors [{start_sector}..{end_sector}) outside 1..{total_sectors}"
            )));
        }
        let max_bytes = num_sectors * TOOB_SECTOR_SIZE;
        if payload_bytes == 0 || payload_bytes > max_bytes {
            return Err(ToobError(format!(
                "TOOB entry[{i}] payload_bytes {payload_bytes} outside [1, {max_bytes}]"
            )));
        }
        let byte_start = start_sector * TOOB_SECTOR_SIZE;
        let slice = &image[byte_start..byte_start + payload_bytes];

        match kind {
            0 => {
                if zimage.is_some() {
                    return Err(ToobError("duplicate TOOB type=0 kernel entry".to_string()));
                }
                zimage = Some(slice.to_vec());
            }
            1 => {
                if initrd.is_some() {
                    return Err(ToobError("duplicate TOOB type=1 initrd entry".to_string()));
                }
                initrd = Some(slice.to_vec());
            }
            2 => {
                if cmdline.is_some() {
                    return Err(ToobError("duplicate TOOB type=2 cmdline entry".to_string()));
                }
                let end = slice.iter().position(|&b| b == 0).unwrap_or(slice.len());
                let s = std::str::from_utf8(&slice[..end])
                    .map_err(|e| ToobError(format!("non-UTF-8 TOOB cmdline: {e}")))?;
                cmdline = Some(s.trim_end_matches(['\r', '\n']).to_string());
            }
            _ => {}
        }
    }

    let zimage =
        zimage.ok_or_else(|| ToobError("TOOB image missing type=0 kernel entry".to_string()))?;
    let mut factory_sector0 = [0u8; TOOB_SECTOR_SIZE];
    factory_sector0.copy_from_slice(&image[..TOOB_SECTOR_SIZE]);
    Ok(ExtractedToobStock {
        factory_sector0,
        zimage,
        initrd,
        cmdline: cmdline.unwrap_or_default(),
    })
}

/// Canonical Sector-0 `TOOB` factory Stock validator delegating directly to
/// [`mzd_boot_layout::classifier::classify_ffx00_toob`] (accepts NA/EU `74.00.324A` `7,784`
/// sectors, 4A ADR `74.00.333A` `7,786` / `7,791` sectors, and rejects Stage 1 / Option A2 tables).
pub fn validate_factory_stock_toob_sector0(
    sector0: &[u8; TOOB_SECTOR_SIZE],
) -> Result<(), ToobError> {
    match classify_ffx00_toob(sector0, MAX_PLAUSIBLE_FFX00_SECTORS) {
        Ok(Ffx00ToobKind::FactoryStock) => Ok(()),
        Ok(Ffx00ToobKind::Stage1TwoEntry) => Err(ToobError(
            "factory sector 0 is a Stage 1 2-entry TOOB, not a factory Stock TOOB".to_string(),
        )),
        Err(reason) => Err(ToobError(format!("factory sector 0 invalid: {reason}"))),
    }
}

/// Hardcoded Stock Linux `3.0.35` kernel symbol addresses required by `oc_kexec_jump.ko`
/// (verified verbatim in `bsp/mazda-gen1/kexec/oc_kexec_jump.c` and Stock `74.00.324A` `vmlinux`).
/// `printk` is `0x8035_0534` on all `74.x` regions (NA/EU/4A/JP) and `0x8035_020c` on `70.00.367A`;
/// the remaining 8 symbols are bit-identical across `70.00.367A` and all `74.x` regions.
const OC_KEXEC_PRINTK_ADDRS: [u32; 2] = [0x8035_0534, 0x8035_020c];
const OC_KEXEC_REQUIRED_KSYMS: [(&str, u32); 8] = [
    ("__arm_ioremap", 0x8004_f3e4),
    ("__iounmap", 0x8004_f174),
    ("__copy_from_user", 0x801a_df10),
    ("smp_send_stop", 0x8004_c3a4),
    ("setup_mm_for_reboot", 0x8004_f0d8),
    ("v7_flush_kern_cache_all", 0x8005_09cc),
    ("l2x0_flush_all", 0x8005_1374),
    ("l2x0_disable", 0x8005_1324),
];

/// Fail-closed pre-`SYS_init_module(oc_kexec_jump.ko)` Stock kernel ABI gate: streams
/// `kallsyms_path` (heap-allocated 8 KiB reader, safe within Stock `3.0.35`'s `128 KiB`
/// `RLIMIT_STACK`) with `O_NOFOLLOW | O_CLOEXEC` and requires an exact match for all 9
/// `oc_kexec_jump.c` kernel text symbol addresses.
pub fn verify_stock_kernel_compatible_at(kallsyms_path: &Path) -> Result<(), ToobError> {
    let (file, _) = open_regular_file_ro(kallsyms_path)?;
    let mut reader = BufReader::with_capacity(8 * 1024, file);
    let mut line = String::with_capacity(128);
    let mut printk_ok = false;
    let mut matched_mask: u16 = 0;
    let all_required_mask: u16 = (1u16 << OC_KEXEC_REQUIRED_KSYMS.len()) - 1;

    loop {
        line.clear();
        let n = reader
            .read_line(&mut line)
            .map_err(|e| ToobError(format!("read {}: {e}", kallsyms_path.display())))?;
        if n == 0 {
            break;
        }
        let mut parts = line.split_whitespace();
        let (Some(addr_hex), Some(sym_type), Some(sym_name), None) =
            (parts.next(), parts.next(), parts.next(), parts.next())
        else {
            continue;
        };
        if sym_type != "T" && sym_type != "t" {
            continue;
        }
        if sym_name == "printk" {
            let addr = u32::from_str_radix(addr_hex, 16)
                .map_err(|e| ToobError(format!("invalid printk address `{addr_hex}`: {e}")))?;
            if !OC_KEXEC_PRINTK_ADDRS.contains(&addr) {
                return Err(ToobError(format!(
                    "incompatible Stock kernel: printk=0x{addr:08x} (expected 0x{:08x} or 0x{:08x})",
                    OC_KEXEC_PRINTK_ADDRS[0], OC_KEXEC_PRINTK_ADDRS[1]
                )));
            }
            printk_ok = true;
        } else if let Some((idx, &(_, expected))) = OC_KEXEC_REQUIRED_KSYMS
            .iter()
            .enumerate()
            .find(|(_, (name, _))| *name == sym_name)
        {
            let addr = u32::from_str_radix(addr_hex, 16)
                .map_err(|e| ToobError(format!("invalid {sym_name} address `{addr_hex}`: {e}")))?;
            if addr != expected {
                return Err(ToobError(format!(
                    "incompatible Stock kernel: {sym_name}=0x{addr:08x} (expected 0x{expected:08x})"
                )));
            }
            matched_mask |= 1u16 << idx;
        }
        if printk_ok && matched_mask == all_required_mask {
            return Ok(());
        }
    }

    if !printk_ok {
        return Err(ToobError(
            "incompatible Stock kernel: missing printk in /proc/kallsyms".to_string(),
        ));
    }
    let missing: Vec<&str> = OC_KEXEC_REQUIRED_KSYMS
        .iter()
        .enumerate()
        .filter(|(idx, _)| (matched_mask & (1u16 << idx)) == 0)
        .map(|(_, (name, _))| *name)
        .collect();
    Err(ToobError(format!(
        "incompatible Stock kernel: missing required symbols in /proc/kallsyms: {}",
        missing.join(", ")
    )))
}

/// Convenience wrapper verifying `<root>/proc/kallsyms` via [`verify_stock_kernel_compatible_at`].
pub fn verify_stock_kernel_compatible(root: &Path) -> Result<(), ToobError> {
    verify_stock_kernel_compatible_at(&root.join("proc/kallsyms"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::zimage::ARM_ZIMAGE_MAGIC_LE;
    use mzd_boot_layout::{
        HARDWARE_EMMC_TOTAL_SECTORS, HARDWARE_FACTORY_P1_SECTORS, HARDWARE_FACTORY_P1_START_SECTOR,
        HARDWARE_FACTORY_P2_SECTORS, HARDWARE_FACTORY_P2_START_SECTOR, MBR_TYPE_LINUX,
    };

    #[test]
    fn extracts_synthetic_toob_stock_image() {
        let mut img = vec![0u8; 4 * TOOB_SECTOR_SIZE];
        img[0..4].copy_from_slice(&TOOB_MAGIC.to_le_bytes());
        img[4..8].copy_from_slice(&3u32.to_le_bytes());

        // Entry 0: kernel at sector 1 (64 bytes)
        let mut z = vec![0u8; 64];
        z[0x24..0x28].copy_from_slice(&ARM_ZIMAGE_MAGIC_LE);
        img[0x40..0x44].copy_from_slice(&0u32.to_le_bytes());
        img[0x44..0x48].copy_from_slice(&20u32.to_le_bytes());
        img[0x48..0x4c].copy_from_slice(&64u32.to_le_bytes());
        img[0x4c..0x50].copy_from_slice(&1u32.to_le_bytes());
        img[0x50..0x54].copy_from_slice(&1u32.to_le_bytes());
        img[512..512 + 64].copy_from_slice(&z);

        // Entry 1: initrd at sector 2 (32 bytes)
        img[0x54..0x58].copy_from_slice(&1u32.to_le_bytes());
        img[0x58..0x5c].copy_from_slice(&20u32.to_le_bytes());
        img[0x5c..0x60].copy_from_slice(&32u32.to_le_bytes());
        img[0x60..0x64].copy_from_slice(&2u32.to_le_bytes());
        img[0x64..0x68].copy_from_slice(&1u32.to_le_bytes());
        img[1024..1024 + 32].fill(0x5A);

        // Entry 2: cmdline at sector 3
        let cmd = b"console=ttymxc1,115200\0";
        img[0x68..0x6c].copy_from_slice(&2u32.to_le_bytes());
        img[0x6c..0x70].copy_from_slice(&20u32.to_le_bytes());
        img[0x70..0x74].copy_from_slice(&(cmd.len() as u32).to_le_bytes());
        img[0x74..0x78].copy_from_slice(&3u32.to_le_bytes());
        img[0x78..0x7c].copy_from_slice(&1u32.to_le_bytes());
        img[1536..1536 + cmd.len()].copy_from_slice(cmd);

        let extracted = extract_stock_from_toob_bytes(&img).expect("extract ok");
        assert_eq!(extracted.zimage, z);
        assert_eq!(extracted.initrd.as_deref(), Some(&[0x5Au8; 32][..]));
        assert_eq!(extracted.cmdline, "console=ttymxc1,115200");
    }

    #[test]
    fn parses_factory_mbr_sector0_and_rejects_bad_signature() {
        let mut s0 = [0u8; 512];
        // p1
        let p1_off = MBR_TABLE_OFFSET;
        s0[p1_off + 4] = MBR_TYPE_LINUX;
        s0[p1_off + 8..p1_off + 12]
            .copy_from_slice(&(HARDWARE_FACTORY_P1_START_SECTOR as u32).to_le_bytes());
        s0[p1_off + 12..p1_off + 16]
            .copy_from_slice(&(HARDWARE_FACTORY_P1_SECTORS as u32).to_le_bytes());
        // p2
        let p2_off = MBR_TABLE_OFFSET + MBR_ENTRY_SIZE;
        s0[p2_off + 4] = MBR_TYPE_LINUX;
        s0[p2_off + 8..p2_off + 12]
            .copy_from_slice(&(HARDWARE_FACTORY_P2_START_SECTOR as u32).to_le_bytes());
        s0[p2_off + 12..p2_off + 16]
            .copy_from_slice(&(HARDWARE_FACTORY_P2_SECTORS as u32).to_le_bytes());
        s0[MBR_SIG_OFFSET..MBR_SIG_OFFSET + 2].copy_from_slice(&MBR_SIGNATURE);

        let parsed = parse_mbr_sector0(&s0, HARDWARE_EMMC_TOTAL_SECTORS).expect("mbr ok");
        assert_eq!(parsed, FactoryMbrLayout::hardware_factory());

        s0[MBR_SIG_OFFSET] = 0x00;
        assert!(parse_mbr_sector0(&s0, HARDWARE_EMMC_TOTAL_SECTORS).is_err());
    }

    #[test]
    fn read_chunk_retries_eintr_and_respects_cancel() {
        struct FlakyReader {
            eintr_left: usize,
            payload: &'static [u8],
            pos: usize,
        }
        impl Read for FlakyReader {
            fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
                if self.eintr_left > 0 {
                    self.eintr_left -= 1;
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::Interrupted,
                        "simulated EINTR",
                    ));
                }
                let rem = &self.payload[self.pos..];
                let n = rem.len().min(buf.len());
                buf[..n].copy_from_slice(&rem[..n]);
                self.pos += n;
                Ok(n)
            }
        }

        let cancel = AtomicBool::new(false);
        let mut r = FlakyReader {
            eintr_left: 3,
            payload: b"hello-eintr",
            pos: 0,
        };
        let mut buf = [0u8; 32];
        let n = read_chunk_retry_eintr(&mut r, &mut buf, &cancel)
            .expect("retries EINTR cleanly")
            .expect("not cancelled");
        assert_eq!(&buf[..n], b"hello-eintr");
        assert_eq!(r.eintr_left, 0);

        let cancel_now = AtomicBool::new(true);
        let mut r2 = FlakyReader {
            eintr_left: 5,
            payload: b"ignored",
            pos: 0,
        };
        assert_eq!(
            read_chunk_retry_eintr(&mut r2, &mut buf, &cancel_now).unwrap(),
            None
        );
    }

    #[test]
    fn read_regular_bounded_and_extract_stock_fit_under_128kib_stack() {
        let dir = std::env::temp_dir().join(format!(
            "mzd-kexec-128k-stack-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let toob_path = dir.join("stock-toob.bin");

        // Synthetic 160 KiB TOOB image (> 64 KiB read chunk so multi-chunk loop executes).
        let mut img = vec![0u8; 320 * TOOB_SECTOR_SIZE];
        img[0..4].copy_from_slice(&TOOB_MAGIC.to_le_bytes());
        img[4..8].copy_from_slice(&2u32.to_le_bytes());
        let kernel_len = 128 * 1024usize;
        let kernel_sectors = (kernel_len / TOOB_SECTOR_SIZE) as u32;
        img[0x40..0x44].copy_from_slice(&0u32.to_le_bytes());
        img[0x44..0x48].copy_from_slice(&20u32.to_le_bytes());
        img[0x48..0x4c].copy_from_slice(&(kernel_len as u32).to_le_bytes());
        img[0x4c..0x50].copy_from_slice(&1u32.to_le_bytes());
        img[0x50..0x54].copy_from_slice(&kernel_sectors.to_le_bytes());
        img[512 + 0x24..512 + 0x28].copy_from_slice(&ARM_ZIMAGE_MAGIC_LE);

        let cmd = b"console=ttymxc1,115200\0";
        let cmd_sec = 1 + kernel_sectors;
        img[0x54..0x58].copy_from_slice(&2u32.to_le_bytes());
        img[0x58..0x5c].copy_from_slice(&20u32.to_le_bytes());
        img[0x5c..0x60].copy_from_slice(&(cmd.len() as u32).to_le_bytes());
        img[0x60..0x64].copy_from_slice(&cmd_sec.to_le_bytes());
        img[0x64..0x68].copy_from_slice(&1u32.to_le_bytes());
        let cmd_off = (cmd_sec as usize) * TOOB_SECTOR_SIZE;
        img[cmd_off..cmd_off + cmd.len()].copy_from_slice(cmd);
        std::fs::write(&toob_path, &img).unwrap();

        let expected_sha = Sha256::hash_bytes(&img);
        let p = toob_path.clone();
        let handle = std::thread::Builder::new()
            .name("toob-128k-stack".to_string())
            .stack_size(128 * 1024)
            .spawn(move || {
                let raw = read_regular_bounded(&p, MAX_TOOB_IMAGE_BYTES).unwrap();
                assert_eq!(raw.len(), img.len());
                let cancel = AtomicBool::new(false);
                let hashed =
                    stream_hash_regular_bounded_cancellable(&p, MAX_TOOB_IMAGE_BYTES, &cancel)
                        .unwrap()
                        .unwrap();
                assert_eq!(hashed.digest, expected_sha);
                let extracted = extract_stock_from_toob_image(&p).unwrap();
                assert_eq!(extracted.zimage.len(), kernel_len);
                assert_eq!(extracted.cmdline, "console=ttymxc1,115200");
            })
            .expect("spawn 128 KiB stack thread");
        handle.join().expect("128 KiB stack thread panicked");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn verify_bootloader_preflight_ro_checks_mtd1_prefix_and_fits_128kib_stack() {
        let dir = std::env::temp_dir().join(format!(
            "mzd-kexec-mtd-128k-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let m0 = dir.join("mtd0");
        let m1 = dir.join("mtd1");
        let m2 = dir.join("mtd2");
        let m3 = dir.join("mtd3");
        std::fs::write(&m0, vec![0x11u8; MTD0_BOOTSTRAP_BYTES]).unwrap();
        // Multi-byte mtd1 image where only byte 0 is read (prefix-only check).
        let mut m1_bytes = vec![0x00u8; 64 * 1024];
        m1_bytes[0] = 0xff;
        std::fs::write(&m1, &m1_bytes).unwrap();
        std::fs::write(&m2, vec![0x22u8; MTD2_IBC_BYTES]).unwrap();
        std::fs::write(&m3, vec![0x33u8; MTD3_IBC_BYTES]).unwrap();

        let (p0, p1, p2, p3) = (m0.clone(), m1.clone(), m2.clone(), m3.clone());
        let rep = std::thread::Builder::new()
            .name("mtd-preflight-128k".to_string())
            .stack_size(128 * 1024)
            .spawn(move || verify_bootloader_preflight_ro(&p0, &p1, &p2, &p3).unwrap())
            .expect("spawn 128 KiB stack thread")
            .join()
            .expect("128 KiB stack thread panicked");
        assert!(rep.mtd1_normal_boot());
        assert_eq!(rep.mtd1_first_byte, 0xff);
        assert!(!rep.all_allowlisted());
        assert!(rep
            .mismatch_summary()
            .unwrap()
            .contains("unrecognized mtd0"));

        // Flip mtd1[0] to 0x00 (ibc2 recovery mode) -> mtd1_normal_boot() fails closed.
        m1_bytes[0] = 0x00;
        std::fs::write(&m1, &m1_bytes).unwrap();
        let mut rep_rec = verify_bootloader_preflight_ro(&m0, &m1, &m2, &m3).unwrap();
        assert!(!rep_rec.mtd1_normal_boot());
        assert_eq!(rep_rec.mtd1_first_byte, 0x00);
        // Even if mtd0/mtd2/mtd3 hashes matched, mtd1[0] != 0xff MUST fail all_allowlisted()!
        rep_rec.mtd0.allowlisted = true;
        rep_rec.mtd2.allowlisted = true;
        rep_rec.mtd3.allowlisted = true;
        assert!(!rep_rec.all_allowlisted());
        assert!(rep_rec.mismatch_summary().unwrap().contains("mtd1[0]=0x00"));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn reads_linux_kernfs_sysfs_file_despite_4096_st_size() {
        let candidates = ["/sys/class/net/lo/type", "/sys/kernel/uevent_seqnum"];
        let path = candidates
            .iter()
            .map(Path::new)
            .find(|p| p.exists())
            .expect("expected at least one readable Linux sysfs attribute");
        let meta = std::fs::metadata(path).unwrap();
        assert_eq!(meta.len(), 4096, "expected kernfs st_size == 4096");
        let bytes = read_virtual_file_bounded(path, 64)
            .expect("read_virtual_file_bounded must succeed on 4096-byte kernfs file");
        assert!(!bytes.is_empty() && bytes.len() <= 64);
    }

    #[test]
    fn verify_stock_kernel_compatible_enforces_kallsyms_on_128kib_stack() {
        let dir = std::env::temp_dir().join(format!(
            "mzd-toob-kallsyms-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        std::fs::create_dir_all(dir.join("proc")).unwrap();
        let ks = dir.join("proc/kallsyms");
        std::fs::write(
            &ks,
            "8004c3a4 T smp_send_stop\n\
             8004f0d8 T setup_mm_for_reboot\n\
             8004f174 T __iounmap\n\
             8004f3e4 T __arm_ioremap\n\
             800509cc T v7_flush_kern_cache_all\n\
             80051324 t l2x0_disable\n\
             80051374 t l2x0_flush_all\n\
             801adf10 T __copy_from_user\n\
             80350534 T printk\n",
        )
        .unwrap();

        let dir_clone = dir.clone();
        std::thread::Builder::new()
            .name("toob-kallsyms-128k".to_string())
            .stack_size(128 * 1024)
            .spawn(move || verify_stock_kernel_compatible(&dir_clone).unwrap())
            .unwrap()
            .join()
            .unwrap();

        std::fs::write(&ks, "80340000 T printk\n8004f3e4 T __arm_ioremap\n").unwrap();
        assert!(verify_stock_kernel_compatible(&dir).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
