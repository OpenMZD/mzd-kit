// SPDX-License-Identifier: GPL-3.0-or-later
//! Archive and compression primitives powered by standard crates (`tar`, `zstd`, `flate2`,
//! `lz4_flex`, `zip`, `walkdir`).

#![forbid(unsafe_code)]

use crate::PackError;
use flate2::read::MultiGzDecoder;
use flate2::{Compression, GzBuilder};
use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::{Cursor, Read, Write};
use std::path::Path;
use tar::{Archive, Builder, EntryType, Header};
use walkdir::WalkDir;
use zip::write::SimpleFileOptions;
use zip::{CompressionMethod, DateTime, ZipWriter};

/// Maximum permitted uncompressed base tarball or archive payload size (128 MiB).
pub const MAX_BASE_TAR_BYTES: usize = 128 * 1024 * 1024;
/// Linux `CONFIG_RD_LZ4` / `CONFIG_KERNEL_LZ4` legacy frame magic (`0x184C2102` LE).
pub const LZ4_LEGACY_MAGIC: [u8; 4] = [0x02, 0x21, 0x4c, 0x18];
/// Maximum uncompressed block size per Linux legacy LZ4 chunk (8 MiB).
pub const LZ4_LEGACY_CHUNK_BYTES: usize = 8 * 1024 * 1024;
/// Maximum plausible compressed legacy LZ4 block size (9 MiB).
const MAX_LZ4_LEGACY_COMP_BLOCK: usize = 9 * 1024 * 1024;

#[derive(Debug, thiserror::Error)]
#[error("{0}")]
pub struct TarError(pub String);

/// Regular file extracted from a USTAR/PAX tarball with its POSIX permission bits.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TarFile {
    pub mode: u32,
    pub data: Vec<u8>,
}

/// Map of normalized tar entry paths to their regular-file payloads and permission bits.
pub type TarFileEntries = BTreeMap<String, TarFile>;

/// Map of normalized tar entry paths to their regular-file payloads.
pub type TarEntries = BTreeMap<String, Vec<u8>>;

pub(crate) fn normalize_tar_rel_path(raw: &str) -> Result<String, TarError> {
    let trimmed = raw.strip_prefix("./").unwrap_or(raw);
    if trimmed.is_empty()
        || trimmed.starts_with('/')
        || trimmed.contains('\\')
        || trimmed.contains('\0')
        || trimmed
            .split('/')
            .any(|seg| seg.is_empty() || seg == "." || seg == "..")
    {
        return Err(TarError(format!(
            "unsafe path in tarball rejected fail-closed: `{raw}`"
        )));
    }
    Ok(trimmed.to_string())
}

/// Compress `input` deterministically into a single RFC 8878 Zstandard frame using `zstd`.
pub fn compress_zstd(
    input: &[u8],
    level: i32,
    window_log: Option<u32>,
) -> Result<Vec<u8>, TarError> {
    let mut enc = zstd::stream::write::Encoder::new(Vec::new(), level)
        .map_err(|e| TarError(format!("zstd encoder init failed: {e}")))?;
    enc.set_pledged_src_size(Some(input.len() as u64))
        .map_err(|e| TarError(format!("zstd pledged size failed: {e}")))?;
    if let Some(wl) = window_log {
        enc.window_log(wl)
            .map_err(|e| TarError(format!("zstd window_log({wl}) failed: {e}")))?;
    }
    enc.write_all(input)
        .map_err(|e| TarError(format!("zstd encode write failed: {e}")))?;
    enc.finish()
        .map_err(|e| TarError(format!("zstd encode finish failed: {e}")))
}

/// Compress `input` deterministically at level 19 with a 2 MiB window (`wlog=21`) for zero-gap
/// RFC 8878 multi-frame initramfs overlays.
pub fn compress_zstd_wlog21(input: &[u8]) -> Result<Vec<u8>, TarError> {
    compress_zstd(input, 19, Some(21))
}

/// Compress `input` quickly (level 3, `wlog=21`) for local developer iteration (`--fast`).
pub fn compress_zstd_wlog21_fast(input: &[u8]) -> Result<Vec<u8>, TarError> {
    compress_zstd(input, 3, Some(21))
}

/// Decompress single- or multi-frame RFC 8878 Zstandard bytes with an explicit output cap.
pub fn decompress_zstd_bounded(raw: &[u8], max_bytes: usize) -> Result<Vec<u8>, TarError> {
    let dec = zstd::stream::read::Decoder::new(Cursor::new(raw))
        .map_err(|e| TarError(format!("zstd decoder init failed: {e}")))?;
    let mut out = Vec::new();
    dec.take((max_bytes + 1) as u64)
        .read_to_end(&mut out)
        .map_err(|e| TarError(format!("zstd decompression failed: {e}")))?;
    if out.len() > max_bytes {
        return Err(TarError(format!(
            "zstd output exceeds maximum {max_bytes} bytes"
        )));
    }
    Ok(out)
}

/// Compress `input` deterministically with `flate2` gzip (`mtime = 0`, level 9).
pub fn compress_gzip_deterministic(input: &[u8]) -> Result<Vec<u8>, TarError> {
    let mut enc = GzBuilder::new()
        .mtime(0)
        .write(Vec::new(), Compression::best());
    enc.write_all(input)
        .map_err(|e| TarError(format!("gzip encode write failed: {e}")))?;
    enc.finish()
        .map_err(|e| TarError(format!("gzip encode finish failed: {e}")))
}

/// Decompress single- or multi-member gzip bytes with an explicit output cap.
pub fn decompress_gzip_bounded(raw: &[u8], max_bytes: usize) -> Result<Vec<u8>, TarError> {
    let mut out = Vec::new();
    MultiGzDecoder::new(Cursor::new(raw))
        .take((max_bytes + 1) as u64)
        .read_to_end(&mut out)
        .map_err(|e| TarError(format!("gzip decompression failed: {e}")))?;
    if out.len() > max_bytes {
        return Err(TarError(format!(
            "gzip output exceeds maximum {max_bytes} bytes"
        )));
    }
    Ok(out)
}

/// Encode `input` in Linux `CONFIG_RD_LZ4` legacy frame format (`0x184C2102` + 8 MiB chunks)
/// using `lz4_flex::block::compress`.
pub fn compress_lz4_legacy(input: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(input.len() / 2 + 16);
    out.extend_from_slice(&LZ4_LEGACY_MAGIC);
    for chunk in input.chunks(LZ4_LEGACY_CHUNK_BYTES) {
        let compressed = lz4_flex::block::compress(chunk);
        out.extend_from_slice(&(compressed.len() as u32).to_le_bytes());
        out.extend_from_slice(&compressed);
    }
    out
}

/// Decode a Linux legacy LZ4 frame (`0x184C2102` + `[u32 LE csize][raw LZ4 block]`) using
/// `lz4_flex::block::decompress`, returning `(decompressed_bytes, bytes_consumed)`.
pub fn decompress_lz4_legacy_bounded(
    raw: &[u8],
    max_bytes: usize,
) -> Result<(Vec<u8>, usize), TarError> {
    if raw.len() < 4 || raw[..4] != LZ4_LEGACY_MAGIC {
        return Err(TarError("invalid LZ4 legacy frame magic".to_string()));
    }
    let mut pos = 4usize;
    let mut out = Vec::new();
    let mut blocks = 0usize;
    while pos + 4 <= raw.len() {
        if blocks > 0 && raw[pos..pos + 4] == LZ4_LEGACY_MAGIC {
            pos += 4;
            continue;
        }
        let blk_len =
            u32::from_le_bytes([raw[pos], raw[pos + 1], raw[pos + 2], raw[pos + 3]]) as usize;
        if blk_len == 0 || blk_len > MAX_LZ4_LEGACY_COMP_BLOCK || pos + 4 + blk_len > raw.len() {
            break;
        }
        let block = &raw[pos + 4..pos + 4 + blk_len];
        let dec = match lz4_flex::block::decompress(block, LZ4_LEGACY_CHUNK_BYTES) {
            Ok(d) => d,
            Err(_) if blocks > 0 => break,
            Err(e) => return Err(TarError(format!("LZ4 legacy block decode failed: {e}"))),
        };
        if out.len().saturating_add(dec.len()) > max_bytes {
            return Err(TarError(format!(
                "LZ4 legacy output exceeds maximum {max_bytes} bytes"
            )));
        }
        out.extend_from_slice(&dec);
        pos += 4 + blk_len;
        blocks += 1;
    }
    if blocks == 0 {
        return Err(TarError(
            "LZ4 legacy stream contained zero valid blocks".to_string(),
        ));
    }
    Ok((out, pos))
}

/// Parse an uncompressed USTAR/PAX tar stream into a map of relative paths -> file mode + bytes
/// using the standard `tar` crate. Rejects symlinks, hardlinks, devices, and traversal paths.
pub fn read_tar_files(tar_bytes: &[u8]) -> Result<TarFileEntries, TarError> {
    if tar_bytes.len() > MAX_BASE_TAR_BYTES {
        return Err(TarError(format!(
            "tarball exceeds maximum {MAX_BASE_TAR_BYTES} bytes"
        )));
    }
    let mut archive = Archive::new(Cursor::new(tar_bytes));
    let mut entries = BTreeMap::new();
    let mut total_bytes = 0usize;

    for raw_entry in archive
        .entries()
        .map_err(|e| TarError(format!("invalid tar archive: {e}")))?
    {
        let mut entry = raw_entry.map_err(|e| TarError(format!("corrupt tar entry: {e}")))?;
        let etype = entry.header().entry_type();
        match etype {
            EntryType::Directory => continue,
            EntryType::Regular => {
                let raw_path = entry
                    .path()
                    .map_err(|e| TarError(format!("invalid tar entry path: {e}")))?;
                let raw_str = raw_path
                    .to_str()
                    .ok_or_else(|| TarError("non-UTF-8 tar entry path".to_string()))?;
                let norm = normalize_tar_rel_path(raw_str)?;
                let mode = entry
                    .header()
                    .mode()
                    .map_err(|e| TarError(format!("invalid tar mode for `{norm}`: {e}")))?
                    & 0o7777;
                let mut data = Vec::new();
                let remaining = MAX_BASE_TAR_BYTES.saturating_sub(total_bytes);
                entry
                    .by_ref()
                    .take((remaining + 1) as u64)
                    .read_to_end(&mut data)
                    .map_err(|e| TarError(format!("failed reading tar entry `{norm}`: {e}")))?;
                if data.len() > remaining {
                    return Err(TarError(format!(
                        "tarball extracted contents exceed maximum {MAX_BASE_TAR_BYTES} bytes"
                    )));
                }
                total_bytes = total_bytes.saturating_add(data.len());
                if entries
                    .insert(norm.clone(), TarFile { mode, data })
                    .is_some()
                {
                    return Err(TarError(format!("duplicate entry `{norm}` in tarball")));
                }
            }
            other => {
                return Err(TarError(format!(
                    "unsupported tar entry type {:?} rejected fail-closed",
                    other
                )));
            }
        }
    }
    Ok(entries)
}

/// Parse an uncompressed USTAR/PAX tar stream into a map of relative paths -> file bytes.
pub fn read_tar_entries(tar_bytes: &[u8]) -> Result<TarEntries, TarError> {
    Ok(read_tar_files(tar_bytes)?
        .into_iter()
        .map(|(k, f)| (k, f.data))
        .collect())
}

/// Decompress `.tar.zst`, `.tar.gz`, or raw `.tar` bytes already verified by SHA-256 (zero TOCTOU)
/// and return normalized paths with POSIX permission bits.
pub fn parse_tarball_files_bytes(raw: &[u8]) -> Result<TarFileEntries, TarError> {
    let decompressed;
    let slice: &[u8] = if raw.starts_with(&[0x28, 0xB5, 0x2F, 0xFD]) {
        decompressed = decompress_zstd_bounded(raw, MAX_BASE_TAR_BYTES)?;
        &decompressed
    } else if raw.starts_with(&[0x1F, 0x8B, 0x08]) {
        decompressed = decompress_gzip_bounded(raw, MAX_BASE_TAR_BYTES)?;
        &decompressed
    } else {
        raw
    };
    read_tar_files(slice)
}

/// Decompress `.tar.zst`, `.tar.gz`, or raw `.tar` bytes already verified by SHA-256 (zero TOCTOU).
pub fn parse_base_tarball_bytes(raw: &[u8]) -> Result<TarEntries, TarError> {
    Ok(parse_tarball_files_bytes(raw)?
        .into_iter()
        .map(|(k, f)| (k, f.data))
        .collect())
}

/// Build a deterministic tar archive (`uid=0`, `gid=0`, `mtime=0`, `root:root`) from sorted
/// `(path, mode, bytes)` tuples using the standard `tar` crate.
pub fn build_deterministic_tar(entries: &[(String, u32, &[u8])]) -> Result<Vec<u8>, TarError> {
    let mut sorted: Vec<(&str, u32, &[u8])> = entries
        .iter()
        .map(|(p, m, d)| (p.as_str(), *m, *d))
        .collect();
    sorted.sort_by(|a, b| a.0.cmp(b.0));

    let mut builder = Builder::new(Vec::new());
    for (rel, mode, data) in sorted {
        let mut hdr = Header::new_gnu();
        hdr.set_entry_type(EntryType::Regular);
        hdr.set_size(data.len() as u64);
        hdr.set_mode(mode & 0o7777);
        hdr.set_mtime(0);
        hdr.set_uid(0);
        hdr.set_gid(0);
        hdr.set_username("root")
            .map_err(|e| TarError(format!("set tar username failed: {e}")))?;
        hdr.set_groupname("root")
            .map_err(|e| TarError(format!("set tar groupname failed: {e}")))?;
        hdr.set_cksum();
        builder
            .append_data(&mut hdr, rel, Cursor::new(data))
            .map_err(|e| TarError(format!("append tar entry `{rel}` failed: {e}")))?;
    }
    builder
        .into_inner()
        .map_err(|e| TarError(format!("finalize tar archive failed: {e}")))
}

fn collect_regular_files_sorted(
    src_dir: &Path,
) -> Result<Vec<(String, std::path::PathBuf, u32)>, PackError> {
    let mut out = Vec::new();
    for ent in WalkDir::new(src_dir)
        .follow_links(false)
        .sort_by_file_name()
    {
        let ent = ent.map_err(|e| PackError::Io(format!("walk {}: {e}", src_dir.display())))?;
        if ent.path() == src_dir {
            continue;
        }
        if ent.file_type().is_symlink() {
            return Err(PackError::Safety(format!(
                "refusing symlink while archiving directory: {}",
                ent.path().display()
            )));
        }
        if !ent.file_type().is_file() {
            continue;
        }
        let rel = ent
            .path()
            .strip_prefix(src_dir)
            .map_err(|e| PackError::Io(format!("strip_prefix: {e}")))?
            .to_str()
            .ok_or_else(|| PackError::Safety("non-UTF-8 archive path".to_string()))?
            .replace('\\', "/");
        #[cfg(unix)]
        let mode = {
            use std::os::unix::fs::PermissionsExt;
            if (ent
                .metadata()
                .map_err(|e| PackError::Io(format!("stat {}: {e}", ent.path().display())))?
                .permissions()
                .mode()
                & 0o111)
                != 0
            {
                0o755
            } else {
                0o644
            }
        };
        #[cfg(not(unix))]
        let mode = 0o644u32;
        out.push((rel, ent.into_path(), mode));
    }
    out.sort_by(|a, b| a.0.cmp(&b.0));
    Ok(out)
}

fn is_precompressed_path(rel: &str) -> bool {
    let base = rel.rsplit('/').next().unwrap_or(rel);
    if base == "zImage" || base.starts_with("zImage-") {
        return true;
    }
    let lower = base.to_ascii_lowercase();
    [
        ".zst", ".gz", ".lz4", ".xz", ".bz2", ".zip", ".png", ".jpg", ".jpeg",
    ]
    .iter()
    .any(|ext| lower.ends_with(ext))
}

fn prepare_atomic_output(dest: &Path) -> Result<std::path::PathBuf, PackError> {
    if let Ok(meta) = fs::symlink_metadata(dest) {
        if meta.file_type().is_symlink() {
            return Err(PackError::Safety(format!(
                "refusing to write through symlink destination: {}",
                dest.display()
            )));
        }
        if meta.is_dir() {
            return Err(PackError::Safety(format!(
                "refusing to overwrite directory: {}",
                dest.display()
            )));
        }
    }
    if let Some(parent) = dest.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent)
            .map_err(|e| PackError::Io(format!("mkdir {}: {e}", parent.display())))?;
    }
    let fname = dest
        .file_name()
        .and_then(|s| s.to_str())
        .ok_or_else(|| PackError::Safety(format!("invalid output filename: {}", dest.display())))?;
    let tmp = dest.with_file_name(format!(".{fname}.tmp.{}", std::process::id()));
    let _ = fs::remove_file(&tmp);
    Ok(tmp)
}

fn zip_entry_options(rel: &str, mode: u32) -> SimpleFileOptions {
    let method = if is_precompressed_path(rel) {
        CompressionMethod::Stored
    } else {
        CompressionMethod::Deflated
    };
    SimpleFileOptions::default()
        .compression_method(method)
        .last_modified_time(DateTime::default())
        .unix_permissions(mode)
}

fn write_zip_atomic(
    out_zip: &Path,
    write_entries: impl FnOnce(&mut ZipWriter<File>) -> Result<(), PackError>,
) -> Result<(), PackError> {
    let tmp = prepare_atomic_output(out_zip)?;
    let res = (|| -> Result<(), PackError> {
        let f = File::create(&tmp)
            .map_err(|e| PackError::Io(format!("create {}: {e}", tmp.display())))?;
        let mut zw = ZipWriter::new(f);
        write_entries(&mut zw)?;
        zw.finish()
            .map_err(|e| PackError::Io(format!("zip finish {}: {e}", out_zip.display())))?;
        fs::rename(&tmp, out_zip).map_err(|e| {
            PackError::Io(format!(
                "rename {} -> {}: {e}",
                tmp.display(),
                out_zip.display()
            ))
        })
    })();
    if res.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    res
}

/// Write in-memory `(rel_path, bytes)` entries into a deterministic `.zip` / `.mzd` archive
/// using `zip`. Pre-compressed payloads (`zImage*`, `.zst`, `.gz`, `.lz4`, `.xz`, etc.) are
/// stored without double-compression; the output file is written atomically without following
/// symlinks.
pub fn write_entries_to_zip(entries: &[(&str, &[u8])], out_zip: &Path) -> Result<(), PackError> {
    let mut sorted: Vec<(&str, &[u8])> = entries.to_vec();
    sorted.sort_by(|a, b| a.0.cmp(b.0));
    if let Some(dup) = sorted.windows(2).find(|w| w[0].0 == w[1].0) {
        return Err(PackError::Safety(format!(
            "duplicate ZIP entry path `{}` rejected",
            dup[0].0
        )));
    }
    write_zip_atomic(out_zip, |zw| {
        for (rel, data) in sorted {
            zw.start_file(rel, zip_entry_options(rel, 0o644))
                .map_err(|e| PackError::Io(format!("zip start `{rel}`: {e}")))?;
            zw.write_all(data)
                .map_err(|e| PackError::Io(format!("zip write `{rel}`: {e}")))?;
        }
        Ok(())
    })
}

/// Write all regular files in `src_dir` into a deterministic flat `.zip` archive using `zip`.
/// Pre-compressed payloads (`zImage*`, `.zst`, `.gz`, `.lz4`, `.xz`, etc.) are stored without
/// double-compression; the output file is written atomically and never follows symlinks.
pub fn write_dir_to_zip(src_dir: &Path, out_zip: &Path) -> Result<(), PackError> {
    let files = collect_regular_files_sorted(src_dir)?;
    write_zip_atomic(out_zip, |zw| {
        for (rel, full, mode) in files {
            zw.start_file(&rel, zip_entry_options(&rel, mode))
                .map_err(|e| PackError::Io(format!("zip start `{rel}`: {e}")))?;
            let mut src = File::open(&full)
                .map_err(|e| PackError::Io(format!("open {}: {e}", full.display())))?;
            std::io::copy(&mut src, zw)
                .map_err(|e| PackError::Io(format!("zip copy `{rel}`: {e}")))?;
        }
        Ok(())
    })
}

/// Write all regular files in `src_dir` into a deterministic `.tar.zst` archive using `tar` + `zstd`.
pub fn write_dir_to_tar_zst(
    src_dir: &Path,
    out_tar_zst: &Path,
    level: i32,
) -> Result<(), PackError> {
    let tmp = prepare_atomic_output(out_tar_zst)?;
    let files = collect_regular_files_sorted(src_dir)?;
    let res = (|| -> Result<(), PackError> {
        let out_file = File::create(&tmp)
            .map_err(|e| PackError::Io(format!("create {}: {e}", tmp.display())))?;
        let enc = zstd::stream::write::Encoder::new(out_file, level)
            .map_err(|e| PackError::Io(format!("zstd encoder init: {e}")))?;
        let mut builder = Builder::new(enc);
        for (rel, full, mode) in files {
            let meta = fs::symlink_metadata(&full)
                .map_err(|e| PackError::Io(format!("stat {}: {e}", full.display())))?;
            let mut hdr = Header::new_gnu();
            hdr.set_entry_type(EntryType::Regular);
            hdr.set_size(meta.len());
            hdr.set_mode(mode);
            hdr.set_mtime(0);
            hdr.set_uid(0);
            hdr.set_gid(0);
            hdr.set_username("root")
                .map_err(|e| PackError::Io(format!("tar username: {e}")))?;
            hdr.set_groupname("root")
                .map_err(|e| PackError::Io(format!("tar groupname: {e}")))?;
            hdr.set_cksum();
            let mut f = File::open(&full)
                .map_err(|e| PackError::Io(format!("open {}: {e}", full.display())))?;
            builder
                .append_data(&mut hdr, &rel, &mut f)
                .map_err(|e| PackError::Io(format!("tar append `{rel}`: {e}")))?;
        }
        let enc = builder
            .into_inner()
            .map_err(|e| PackError::Io(format!("tar finalize: {e}")))?;
        enc.finish()
            .map_err(|e| PackError::Io(format!("zstd finish {}: {e}", out_tar_zst.display())))?;
        fs::rename(&tmp, out_tar_zst).map_err(|e| {
            PackError::Io(format!(
                "rename {} -> {}: {e}",
                tmp.display(),
                out_tar_zst.display()
            ))
        })
    })();
    if res.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    res
}
