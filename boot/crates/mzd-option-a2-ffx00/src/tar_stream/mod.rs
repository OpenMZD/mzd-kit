// SPDX-License-Identifier: GPL-3.0-or-later
//! Pure-safe streaming POSIX USTAR `.tar` archiver/extractor, multi-frame `.cpio.zst` /
//! SVR4 `newc` CPIO extractor, and canonical directory-tree SHA-256 verifier for FAT32-safe
//! `mmcblk0p1` (`/tmp/mnt/resources`) backup/restore and unified OS rootfs installation.
//!
//! Safety & embedded guarantees:
//! - `#![forbid(unsafe_code)]` pure-Rust implementation (tar/tree paths use `std` only; unified
//!   `.cpio.zst` decoding uses pure-Rust `ruzstd`).
//! - Uses a fixed 64 KiB heap buffer (never allocates large buffers on Stock 3.0.35 128 KiB stacks).
//! - Streams deterministic sorted directory trees into a single `.tar` file so FAT32 USB/SD
//!   scratch drives never mangle Unix permissions, symlinks, long filenames, or case sensitivity.
//! - Supports GNU LongName (`'L'`) and LongLink (`'K'`) extensions for paths > 100 bytes.
//! - Rejects absolute paths, `..` traversal, NUL bytes, special device/FIFO entries, and symlinks
//!   escaping the destination root fail-closed.
//! - Computes BOTH the archive `.tar` SHA-256 AND an independent canonical `tree_sha256` over
//!   every restored file/dir/symlink (readback verified AFTER `fsck.relfs`!).

#![forbid(unsafe_code)]

mod archive;
mod cpio_reader;
mod cpio_sink;
mod cpio_zst;
mod extract;
mod header;
mod pipeline;
mod tree;
mod writeback;

#[cfg(test)]
mod test_cpio_zst;
#[cfg(test)]
mod tests;

use crate::sha256::Digest;

pub use archive::{archive_dir_to_tar, archive_dir_to_tar_with_policy, verify_tar_file_sha256};
pub use cpio_zst::{
    CpioZstExtractReport, MAX_CPIO_ZST_COMPRESSED_BYTES, MAX_CPIO_ZST_UNCOMPRESSED_BYTES,
    MAX_INITRAMFS_FRAMES, MAX_ZSTD_WINDOW_BYTES, extract_cpio_zst_reader_to_dir_with_writeback,
    extract_cpio_zst_to_dir_with_writeback, has_cpio_zst_or_newc_magic, verify_cpio_zst_bytes,
    verify_cpio_zst_file, verify_cpio_zst_reader,
};
pub use extract::{
    extract_tar_to_dir, extract_tar_to_dir_with_policy, extract_tar_to_dir_with_writeback,
};
pub use header::validate_tar_file_header;
pub use tree::{
    hash_dir_tree, hash_dir_tree_with_policy, measure_dir_tree, verify_dir_tree_metadata_counts,
};

pub(crate) const TAR_BLOCK: usize = 512;
/// L2-hot 64 KiB streaming chunk size (empirically +35% faster than 1 MiB chunks on Cortex-A9).
pub(crate) const IO_CHUNK: usize = 64 * 1024;
/// 256 KiB userspace `BufWriter`/`BufReader` capacity to coalesce 512 B headers & pads on FAT32.
pub(crate) const BUF_IO_CAPACITY: usize = 256 * 1024;
/// Recycled 64 KiB buffer pool depth for 2-core pipelined SHA-256 (`6 * 64 KiB = 384 KiB`).
pub(crate) const SHA256_POOL_SLOTS: usize = 6;
/// Recycled 64 KiB buffer pool depth for concurrent `f_hasher` + `tree_sha256` (`4 * 64 KiB = 256 KiB`).
pub(crate) const TREE_HASH_POOL_SLOTS: usize = 4;
pub(crate) const MAX_LONG_NAME_BYTES: usize = 4096;
pub(crate) const MAX_PAX_HEADER_BYTES: usize = 64 * 1024;
/// Minimum incremental writeback batch (`64 KiB` — ensures small archives still exercise pacing).
pub(crate) const WRITEBACK_BATCH_MIN_BYTES: u64 = 64 * 1024;
/// Maximum incremental writeback batch (`512 KiB` = ~250 ms on Toshiba `MMC04G` ~2 MiB/s write).
pub(crate) const WRITEBACK_BATCH_MAX_BYTES: u64 = 512 * 1024;
/// Hard cap on open file descriptors per writeback batch (total open FDs across `inflight` +
/// `staging` + current output file <= `2 * WRITEBACK_MAX_BATCH_FILES` = 96).
pub(crate) const WRITEBACK_MAX_BATCH_FILES: usize = 48;

/// Controls whether tar extraction paces ext4 page writeback incrementally during extraction.
///
/// - `Disabled`: default for RelFS `mmcblk0p1` backup/restore and tests that do not need eMMC
///   writeback pacing.
/// - `Incremental`: double-buffered `sync_file_range` writeback for OS `rootfs.tar` extraction
///   onto `mmcblk0p4` (`ext4`), draining dirty data pages continuously in bounded batches without
///   per-file `jbd2` journal commit barriers while leaving clean pages warm in RAM for readback
///   tree verification.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TarWritebackMode {
    Disabled,
    Incremental,
}

/// Validation policy controlling symlink targets and device nodes during tar streaming.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TarTreePolicy {
    /// Strict policy for Stock `mmcblk0p1` RelFS backup/restore: forbids absolute symlinks,
    /// `..`-escaping symlinks, and all special file nodes (char/block/FIFO/socket).
    Strict,
    /// OS rootfs staging policy for `mmcblk0p4/mzd-boot/os/rootfs`: allows rootfs-internal
    /// absolute symlinks (e.g. `/lib/arm-linux-gnueabihf/ld-linux-armhf.so.3`, `/run/dbus`) while
    /// still rejecting `..` traversal & NULs, and skips special device nodes (since kernel
    /// `devtmpfs` populates `/dev` dynamically at boot, P0-4).
    OsRootfs,
}

/// Summary produced when archiving or hashing a directory tree.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TarBackupReport {
    pub tar_sha256: Digest,
    pub tar_bytes: u64,
    pub tree_sha256: Digest,
    pub file_count: u64,
    pub total_bytes: u64,
}

/// Summary produced when hashing a directory tree directly on disk (post-restore readback).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TreeHashReport {
    pub tree_sha256: Digest,
    pub file_count: u64,
    pub total_bytes: u64,
}

/// Summary produced when verifying committed directory-tree metadata after `fsck.relfs`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TreeMetadataReport {
    pub file_count: u64,
    pub dir_count: u64,
    pub symlink_count: u64,
    pub total_bytes: u64,
}

/// Summary produced when extracting a verified `.tar` archive.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TarExtractReport {
    pub tar_sha256: Digest,
    pub tar_bytes: u64,
    pub extracted_files: u64,
    pub extracted_bytes: u64,
}
