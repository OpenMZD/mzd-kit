// SPDX-License-Identifier: GPL-3.0-or-later
//! Pure-Rust (`#![forbid(unsafe_code)]`) streaming multi-frame RFC 8878 Zstandard + SVR4
//! `newc`/`crc` CPIO frame decoder for unified OS initramfs bundles.

#![forbid(unsafe_code)]

use super::cpio_reader::{BoundedCpioReader, PeekSource, ProgressTracker};
use super::cpio_sink::{CpioSink, DiskExtractor, VerifySink};
use super::writeback::{OsWritebackBackend, WritebackBackend, WritebackPacer};
use super::{MAX_LONG_NAME_BYTES, TarWritebackMode};
use crate::OptionA2Error;
use crate::sha256::Digest;
use ruzstd::decoding::{FrameDecoder, StreamingDecoder};
use std::cell::Cell;
use std::fs::{self, File};
use std::io::Read;
use std::path::Path;

/// Hard uncompressed decompression-bomb ceiling for unified OS initramfs extraction (`128 MiB`).
pub const MAX_CPIO_ZST_UNCOMPRESSED_BYTES: u64 = 128 * 1024 * 1024;
/// Hard compressed initramfs file ceiling (`64 MiB`, matching `MAX_LINUX_INITRD_BYTES`).
pub const MAX_CPIO_ZST_COMPRESSED_BYTES: u64 = 64 * 1024 * 1024;
/// Maximum permitted Zstandard window size per frame (`16 MiB`; packed frames use `wlog=21` = 2 MiB).
pub const MAX_ZSTD_WINDOW_BYTES: u64 = 16 * 1024 * 1024;
/// Hard ceiling on concatenated top-level initramfs frames/segments.
pub const MAX_INITRAMFS_FRAMES: usize = 32;

const ZSTD_FRAME_MAGIC: [u8; 4] = [0x28, 0xb5, 0x2f, 0xfd];
const CPIO_NEWC_MAGIC: [u8; 6] = *b"070701";
const CPIO_CRC_MAGIC: [u8; 6] = *b"070702";
const CPIO_HDR_LEN: usize = 110;
const CPIO_TRAILER: &str = "TRAILER!!!";

/// Summary produced when extracting or verifying a unified `.cpio.zst` / `.cpio` OS initramfs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CpioZstExtractReport {
    pub archive_sha256: Digest,
    pub archive_bytes: u64,
    pub uncompressed_bytes: u64,
    pub frame_count: usize,
    pub extracted_files: u64,
    pub extracted_bytes: u64,
    pub hardlinks_linked: u64,
}

/// Extract a unified OS initramfs (multi-frame RFC 8878 Zstandard and/or raw SVR4 `newc`/`crc`
/// CPIO) from any streaming [`Read`] source (e.g. a bounded `.mzd` ZIP entry) directly into
/// `dst_dir` with single-pass SHA-256 verification, hardlink 1-inode preservation, strict
/// path/device validation, and optional incremental eMMC writeback pacing.
pub fn extract_cpio_zst_reader_to_dir_with_writeback<R, F>(
    reader: R,
    label: &str,
    total_bytes: u64,
    dst_dir: &Path,
    expected_sha256: Option<Digest>,
    writeback: TarWritebackMode,
    on_progress: F,
) -> Result<CpioZstExtractReport, OptionA2Error>
where
    R: Read,
    F: FnMut(u64, u64),
{
    if total_bytes == 0 || total_bytes > MAX_CPIO_ZST_COMPRESSED_BYTES {
        return Err(OptionA2Error::InvalidInput(format!(
            "initramfs archive {label} size {total_bytes} outside 1..={MAX_CPIO_ZST_COMPRESSED_BYTES}"
        )));
    }
    fs::create_dir_all(dst_dir)
        .map_err(|e| OptionA2Error::Io(format!("create_dir_all {}: {e}", dst_dir.display())))?;
    let mut pacer = match writeback {
        TarWritebackMode::Disabled => None,
        TarWritebackMode::Incremental => Some(WritebackPacer::new(OsWritebackBackend, total_bytes)),
    };
    let mut sink = CpioSink::Disk(DiskExtractor::new(dst_dir, total_bytes, &mut pacer));
    run_cpio_zst_reader(
        reader,
        label,
        total_bytes,
        expected_sha256,
        MAX_CPIO_ZST_UNCOMPRESSED_BYTES,
        MAX_ZSTD_WINDOW_BYTES,
        &mut sink,
        on_progress,
    )
}

/// Extract a unified OS initramfs file directly into `dst_dir` with single-pass SHA-256
/// verification, hardlink 1-inode preservation, strict path/device validation, and optional
/// incremental eMMC writeback pacing.
pub fn extract_cpio_zst_to_dir_with_writeback<F>(
    archive_path: &Path,
    dst_dir: &Path,
    expected_sha256: Option<Digest>,
    writeback: TarWritebackMode,
    on_progress: F,
) -> Result<CpioZstExtractReport, OptionA2Error>
where
    F: FnMut(u64, u64),
{
    let total_bytes = validate_archive_regular_file(archive_path)?;
    let file = File::open(archive_path)
        .map_err(|e| OptionA2Error::Io(format!("open {}: {e}", archive_path.display())))?;
    extract_cpio_zst_reader_to_dir_with_writeback(
        file,
        &archive_path.display().to_string(),
        total_bytes,
        dst_dir,
        expected_sha256,
        writeback,
        on_progress,
    )
}

/// Stream-verify a unified OS initramfs (`.cpio.zst` / `.cpio`) end-to-end without writing to disk,
/// enforcing the exact same Zstd window/checksum/bomb ceilings, CPIO structure, path safety,
/// symlink policy, and benign `/dev` allowlist as Stage 2 extraction.
pub fn verify_cpio_zst_file(
    archive_path: &Path,
    expected_sha256: Option<Digest>,
) -> Result<CpioZstExtractReport, OptionA2Error> {
    let total_bytes = validate_archive_regular_file(archive_path)?;
    let file = File::open(archive_path)
        .map_err(|e| OptionA2Error::Io(format!("open {}: {e}", archive_path.display())))?;
    verify_cpio_zst_reader(
        file,
        total_bytes,
        &archive_path.display().to_string(),
        expected_sha256,
    )
}

/// Stream-verify unified OS initramfs bytes (`.cpio.zst` / `.cpio`) in memory without temp files.
pub fn verify_cpio_zst_bytes(
    bytes: &[u8],
    expected_sha256: Option<Digest>,
) -> Result<CpioZstExtractReport, OptionA2Error> {
    let total_bytes = bytes.len() as u64;
    if total_bytes == 0 || total_bytes > MAX_CPIO_ZST_COMPRESSED_BYTES {
        return Err(OptionA2Error::InvalidInput(format!(
            "initramfs archive size {total_bytes} outside 1..={MAX_CPIO_ZST_COMPRESSED_BYTES}"
        )));
    }
    verify_cpio_zst_reader(bytes, total_bytes, "initramfs", expected_sha256)
}

/// Stream-verify a unified OS initramfs from any [`Read`] source without buffering in RAM or
/// writing to disk, enforcing `<= MAX_CPIO_ZST_COMPRESSED_BYTES` and full Zstd/CPIO checks.
pub fn verify_cpio_zst_reader<R: Read>(
    reader: R,
    total_bytes: u64,
    label: &str,
    expected_sha256: Option<Digest>,
) -> Result<CpioZstExtractReport, OptionA2Error> {
    if total_bytes == 0 || total_bytes > MAX_CPIO_ZST_COMPRESSED_BYTES {
        return Err(OptionA2Error::InvalidInput(format!(
            "initramfs archive {label} size {total_bytes} outside 1..={MAX_CPIO_ZST_COMPRESSED_BYTES}"
        )));
    }
    let mut sink = CpioSink::<OsWritebackBackend>::VerifyOnly(VerifySink::default());
    let rep = run_cpio_zst_reader(
        reader,
        label,
        total_bytes,
        expected_sha256,
        MAX_CPIO_ZST_UNCOMPRESSED_BYTES,
        MAX_ZSTD_WINDOW_BYTES,
        &mut sink,
        |_, _| {},
    )?;
    if rep.extracted_files == 0 {
        return Err(OptionA2Error::InvalidInput(format!(
            "initramfs archive {label} contains zero regular files"
        )));
    }
    Ok(rep)
}

#[cfg(test)]
pub(super) fn extract_cpio_zst_with_limits<F>(
    archive_path: &Path,
    dst_dir: &Path,
    expected_sha256: Option<Digest>,
    max_uncompressed: u64,
    max_window: u64,
    on_progress: F,
) -> Result<CpioZstExtractReport, OptionA2Error>
where
    F: FnMut(u64, u64),
{
    let total_bytes = validate_archive_regular_file(archive_path)?;
    fs::create_dir_all(dst_dir)
        .map_err(|e| OptionA2Error::Io(format!("create_dir_all {}: {e}", dst_dir.display())))?;
    let mut pacer: Option<WritebackPacer<OsWritebackBackend>> = None;
    let mut sink = CpioSink::Disk(DiskExtractor::new(dst_dir, total_bytes, &mut pacer));
    let file = File::open(archive_path)
        .map_err(|e| OptionA2Error::Io(format!("open {}: {e}", archive_path.display())))?;
    run_cpio_zst_reader(
        file,
        &archive_path.display().to_string(),
        total_bytes,
        expected_sha256,
        max_uncompressed,
        max_window,
        &mut sink,
        on_progress,
    )
}

fn validate_archive_regular_file(archive_path: &Path) -> Result<u64, OptionA2Error> {
    let meta = fs::symlink_metadata(archive_path)
        .map_err(|e| OptionA2Error::Io(format!("lstat {}: {e}", archive_path.display())))?;
    if meta.file_type().is_symlink() || !meta.file_type().is_file() {
        return Err(OptionA2Error::InvalidInput(format!(
            "initramfs archive {} must be a regular non-symlink file",
            archive_path.display()
        )));
    }
    let len = meta.len();
    if len == 0 || len > MAX_CPIO_ZST_COMPRESSED_BYTES {
        return Err(OptionA2Error::InvalidInput(format!(
            "initramfs archive {} size {len} outside 1..={MAX_CPIO_ZST_COMPRESSED_BYTES}",
            archive_path.display()
        )));
    }
    Ok(len)
}

/// Quick fail-closed header check returning `true` iff `path` begins with RFC 8878 Zstandard
/// magic (`28 b5 2f fd`) or SVR4 `newc`/`crc` CPIO magic (`070701` / `070702`).
pub fn has_cpio_zst_or_newc_magic(path: &Path) -> Result<bool, OptionA2Error> {
    let mut f =
        File::open(path).map_err(|e| OptionA2Error::Io(format!("open {}: {e}", path.display())))?;
    let mut head = [0u8; 6];
    let mut filled = 0usize;
    while filled < head.len() {
        let n = f
            .read(&mut head[filled..])
            .map_err(|e| OptionA2Error::Io(format!("read {}: {e}", path.display())))?;
        if n == 0 {
            break;
        }
        filled += n;
    }
    Ok((filled >= 4 && head[..4] == ZSTD_FRAME_MAGIC)
        || (filled >= 6 && (head == CPIO_NEWC_MAGIC || head == CPIO_CRC_MAGIC)))
}

pub(super) struct CpioHeader {
    pub(super) ino: u32,
    pub(super) mode: u32,
    pub(super) nlink: u32,
    pub(super) filesize: u64,
    pub(super) devmajor: u32,
    pub(super) devminor: u32,
    pub(super) rdevmajor: u32,
    pub(super) rdevminor: u32,
}

fn parse_hex_u32(field: &[u8], label: &str) -> Result<u32, OptionA2Error> {
    let s = std::str::from_utf8(field)
        .map_err(|_| OptionA2Error::InvalidInput(format!("non-ASCII CPIO {label} field")))?;
    u32::from_str_radix(s, 16)
        .map_err(|_| OptionA2Error::InvalidInput(format!("invalid hex CPIO {label} `{s}`")))
}

fn read_cpio_header<R: Read>(
    reader: &mut BoundedCpioReader<'_, R>,
) -> Result<(CpioHeader, String), OptionA2Error> {
    let mut raw = [0u8; CPIO_HDR_LEN];
    reader.read_exact_required(&mut raw, "header")?;
    let magic = &raw[0..6];
    if magic != CPIO_NEWC_MAGIC && magic != CPIO_CRC_MAGIC {
        return Err(OptionA2Error::InvalidInput(format!(
            "unsupported CPIO magic {:02x} {:02x} {:02x} {:02x} {:02x} {:02x}",
            magic[0], magic[1], magic[2], magic[3], magic[4], magic[5]
        )));
    }
    let namesize = parse_hex_u32(&raw[94..102], "namesize")? as usize;
    if namesize == 0 || namesize > MAX_LONG_NAME_BYTES {
        return Err(OptionA2Error::InvalidInput(format!(
            "invalid CPIO namesize {namesize}"
        )));
    }
    let hdr = CpioHeader {
        ino: parse_hex_u32(&raw[6..14], "ino")?,
        mode: parse_hex_u32(&raw[14..22], "mode")?,
        nlink: parse_hex_u32(&raw[38..46], "nlink")?,
        filesize: u64::from(parse_hex_u32(&raw[54..62], "filesize")?),
        devmajor: parse_hex_u32(&raw[62..70], "devmajor")?,
        devminor: parse_hex_u32(&raw[70..78], "devminor")?,
        rdevmajor: parse_hex_u32(&raw[78..86], "rdevmajor")?,
        rdevminor: parse_hex_u32(&raw[86..94], "rdevminor")?,
    };

    let mut name_buf = vec![0u8; namesize];
    reader.read_exact_required(&mut name_buf, "filename")?;
    if name_buf.last() != Some(&0) {
        return Err(OptionA2Error::InvalidInput(
            "CPIO filename missing trailing NUL".to_string(),
        ));
    }
    reader.skip_align4(CPIO_HDR_LEN + namesize)?;
    let name = std::str::from_utf8(&name_buf[..namesize - 1])
        .map_err(|_| OptionA2Error::InvalidInput("non-UTF-8 CPIO entry filename".to_string()))?
        .to_string();
    Ok((hdr, name))
}

fn read_one_cpio_archive<R: Read, B: WritebackBackend, F: FnMut(u64, u64)>(
    reader: &mut BoundedCpioReader<'_, R>,
    sink: &mut CpioSink<'_, B>,
    progress: &mut ProgressTracker<'_, F>,
) -> Result<(), OptionA2Error> {
    loop {
        let (hdr, raw_name) = read_cpio_header(reader)?;
        if raw_name == CPIO_TRAILER {
            if hdr.filesize != 0 {
                return Err(OptionA2Error::InvalidInput(format!(
                    "CPIO TRAILER!!! has non-zero payload size {}",
                    hdr.filesize
                )));
            }
            sink.on_trailer();
            return Ok(());
        }
        sink.apply_entry(reader, &hdr, &raw_name, progress)?;
    }
}

fn decode_zstd_frame<R: Read, B: WritebackBackend, F: FnMut(u64, u64)>(
    source: &mut PeekSource<'_, R>,
    max_window: u64,
    uncompressed_bytes: &mut u64,
    max_uncompressed: u64,
    sink: &mut CpioSink<'_, B>,
    progress: &mut ProgressTracker<'_, F>,
) -> Result<(), OptionA2Error> {
    let mut frame_dec = FrameDecoder::new();
    frame_dec.set_max_window_size(max_window);
    {
        let mut dec = StreamingDecoder::new_with_decoder(source, &mut frame_dec).map_err(|e| {
            OptionA2Error::IntegrityMismatch(format!("zstd frame header decode failed: {e}"))
        })?;
        let declared_size = dec.decoder.content_size();
        if declared_size > max_uncompressed.saturating_sub(*uncompressed_bytes) {
            return Err(OptionA2Error::IntegrityMismatch(format!(
                "zstd frame content size {declared_size} exceeds remaining uncompressed safety cap"
            )));
        }

        let mut cpio_reader =
            BoundedCpioReader::new(&mut dec, uncompressed_bytes, max_uncompressed, 4096);
        let mut archives_in_frame = 0usize;
        while cpio_reader.skip_nuls_until_data_or_eof()? {
            read_one_cpio_archive(&mut cpio_reader, sink, progress)?;
            archives_in_frame += 1;
        }
        if archives_in_frame == 0 {
            return Err(OptionA2Error::InvalidInput(
                "zstd initramfs frame contains zero CPIO archives".to_string(),
            ));
        }
    }

    if !frame_dec.is_finished() {
        return Err(OptionA2Error::IntegrityMismatch(
            "truncated zstd initramfs frame".to_string(),
        ));
    }
    if let Some(expected_cksum) = frame_dec.get_checksum_from_data() {
        let actual_cksum = frame_dec.get_calculated_checksum().ok_or_else(|| {
            OptionA2Error::IntegrityMismatch("missing calculated zstd content checksum".to_string())
        })?;
        if actual_cksum != expected_cksum {
            return Err(OptionA2Error::IntegrityMismatch(format!(
                "zstd frame content checksum mismatch (expected 0x{expected_cksum:08x}, got 0x{actual_cksum:08x})"
            )));
        }
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn run_cpio_zst_reader<R, B, F>(
    reader: R,
    label: &str,
    total_archive_bytes: u64,
    expected_sha256: Option<Digest>,
    max_uncompressed: u64,
    max_window: u64,
    sink: &mut CpioSink<'_, B>,
    on_progress: F,
) -> Result<CpioZstExtractReport, OptionA2Error>
where
    R: Read,
    B: WritebackBackend,
    F: FnMut(u64, u64),
{
    let compressed_consumed = Cell::new(0u64);
    let mut source = PeekSource::new(reader, &compressed_consumed);
    let mut progress = ProgressTracker::new(&compressed_consumed, total_archive_bytes, on_progress);
    let mut uncompressed_bytes = 0u64;
    let mut frame_count = 0usize;

    progress.emit_start();

    loop {
        source.skip_nul_bytes()?;
        let magic = source.peek_up_to(6)?.to_vec();
        if magic.is_empty() {
            break;
        }
        frame_count += 1;
        if frame_count > MAX_INITRAMFS_FRAMES {
            return Err(OptionA2Error::InvalidInput(format!(
                "initramfs exceeds maximum {MAX_INITRAMFS_FRAMES} concatenated frames"
            )));
        }
        if magic.starts_with(&ZSTD_FRAME_MAGIC) {
            decode_zstd_frame(
                &mut source,
                max_window,
                &mut uncompressed_bytes,
                max_uncompressed,
                sink,
                &mut progress,
            )?;
        } else if magic.len() >= 6
            && (magic[..6] == CPIO_NEWC_MAGIC || magic[..6] == CPIO_CRC_MAGIC)
        {
            let mut raw_reader =
                BoundedCpioReader::new(&mut source, &mut uncompressed_bytes, max_uncompressed, 0);
            read_one_cpio_archive(&mut raw_reader, sink, &mut progress)?;
            raw_reader.assert_no_buffered_bytes()?;
        } else {
            return Err(OptionA2Error::InvalidInput(format!(
                "unsupported initramfs segment magic at byte {} (expected zstd or SVR4 newc/crc CPIO)",
                source.consumed_bytes()
            )));
        }
        progress.emit_midstream();
    }

    if frame_count == 0 {
        return Err(OptionA2Error::InvalidInput(format!(
            "initramfs archive {label} contains zero frames"
        )));
    }

    let (extracted_files, extracted_bytes, hardlinks_linked) = sink.finish(&mut progress);
    let (archive_sha256, archive_bytes) = source.finalize()?;
    if archive_bytes > MAX_CPIO_ZST_COMPRESSED_BYTES {
        return Err(OptionA2Error::InvalidInput(format!(
            "initramfs archive {label} compressed size {archive_bytes} exceeds cap {MAX_CPIO_ZST_COMPRESSED_BYTES}"
        )));
    }
    if let Some(exp) = expected_sha256.filter(|exp| archive_sha256 != *exp) {
        return Err(OptionA2Error::IntegrityMismatch(format!(
            "initramfs archive {label} SHA-256 mismatch during extract (expected {exp}, got {archive_sha256})"
        )));
    }
    progress.emit_complete();

    Ok(CpioZstExtractReport {
        archive_sha256,
        archive_bytes,
        uncompressed_bytes,
        frame_count,
        extracted_files,
        extracted_bytes,
        hardlinks_linked,
    })
}
