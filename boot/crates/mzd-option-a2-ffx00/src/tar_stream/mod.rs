// SPDX-License-Identifier: GPL-3.0-or-later
//! Pure-safe (`#![forbid(unsafe_code)]`) streaming multi-frame RFC 8878 Zstandard + SVR4
//! `newc`/`crc` CPIO extractor and canonical OS-rootfs SHA-256 verifier for unified OS
//! initramfs bundles (`p4:/mzd-boot/os/rootfs`).

#![forbid(unsafe_code)]

mod cpio_reader;
mod cpio_sink;
mod cpio_zst;
mod rootfs_io;
mod writeback;

#[cfg(test)]
mod test_cpio_zst;

use crate::sha256::Digest;

pub use cpio_zst::{
    CpioZstExtractReport, MAX_CPIO_ZST_COMPRESSED_BYTES, MAX_CPIO_ZST_UNCOMPRESSED_BYTES,
    MAX_INITRAMFS_FRAMES, MAX_ZSTD_WINDOW_BYTES, extract_cpio_zst_reader_to_dir_with_writeback,
    extract_cpio_zst_to_dir_with_writeback, has_cpio_zst_or_newc_magic, verify_cpio_zst_bytes,
    verify_cpio_zst_file, verify_cpio_zst_reader,
};
pub use rootfs_io::hash_os_rootfs_tree;

/// L2-hot 64 KiB streaming chunk size (empirically +35% faster than 1 MiB chunks on Cortex-A9).
pub(crate) const IO_CHUNK: usize = 64 * 1024;
/// 256 KiB userspace `BufReader` capacity to coalesce streaming reads.
pub(crate) const BUF_IO_CAPACITY: usize = 256 * 1024;
/// Recycled 64 KiB buffer pool depth for 2-core pipelined SHA-256 (`6 * 64 KiB = 384 KiB`).
pub(crate) const SHA256_POOL_SLOTS: usize = 6;
pub(crate) const MAX_LONG_NAME_BYTES: usize = 4096;
/// Minimum incremental writeback batch (`64 KiB` — ensures small archives still exercise pacing).
pub(crate) const WRITEBACK_BATCH_MIN_BYTES: u64 = 64 * 1024;
/// Maximum incremental writeback batch (`512 KiB` = ~250 ms on Toshiba `MMC04G` ~2 MiB/s write).
pub(crate) const WRITEBACK_BATCH_MAX_BYTES: u64 = 512 * 1024;
/// Hard cap on open file descriptors per writeback batch (total open FDs across `inflight` +
/// `staging` + current output file <= `2 * WRITEBACK_MAX_BATCH_FILES` = 96).
pub(crate) const WRITEBACK_MAX_BATCH_FILES: usize = 48;

/// Controls whether OS rootfs extraction paces ext4 page writeback incrementally during extraction.
///
/// - `Disabled`: default for offline verification and tests that do not need eMMC pacing.
/// - `Incremental`: double-buffered `sync_file_range` writeback for OS rootfs extraction onto
///   `mmcblk0p4` (`ext4`), draining dirty data pages continuously in bounded batches without
///   per-file `jbd2` journal commit barriers while leaving clean pages warm in RAM for readback
///   tree verification.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TarWritebackMode {
    Disabled,
    Incremental,
}

/// Summary produced when hashing an extracted OS rootfs directory tree on disk.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TreeHashReport {
    pub tree_sha256: Digest,
    pub file_count: u64,
    pub total_bytes: u64,
}
