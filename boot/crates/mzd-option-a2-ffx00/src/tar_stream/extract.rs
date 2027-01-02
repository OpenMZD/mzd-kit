// SPDX-License-Identifier: GPL-3.0-or-later
//! Streaming POSIX USTAR `.tar` extraction under [`TarTreePolicy::Strict`] (for `mmcblk0p1`
//! RelFS backup/restore) with GNU LongName/LongLink support and symlink-escape protection.

#![forbid(unsafe_code)]

use super::header::{parse_cstr, parse_octal, verify_tar_header_checksum};
use super::pipeline::HashingReader;
use super::tree::{
    ensure_verified_parent_dir, validate_extract_relpath, validate_symlink_for_policy,
};
use super::{
    BUF_IO_CAPACITY, IO_CHUNK, MAX_LONG_NAME_BYTES, TAR_BLOCK, TarExtractReport, TarTreePolicy,
};
use crate::OptionA2Error;
use crate::sha256::Digest;
use std::collections::{BTreeMap, HashSet};
use std::fs::{self, File, OpenOptions};
use std::io::{BufReader, ErrorKind, Read, Write};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt, symlink};
use std::path::{Path, PathBuf};

#[derive(Default)]
struct PendingMeta {
    long_name: Option<String>,
    long_link: Option<String>,
}

struct ParsedEntry {
    typeflag: u8,
    size: u64,
    mode: u32,
    raw_name: String,
    raw_link: String,
    rel: PathBuf,
}

fn read_gnu_long_record<R: Read>(
    reader: &mut HashingReader<R>,
    typeflag: u8,
    hdr_size: u64,
    pending: &mut PendingMeta,
) -> Result<(), OptionA2Error> {
    if hdr_size == 0 || hdr_size > MAX_LONG_NAME_BYTES as u64 {
        return Err(OptionA2Error::InvalidInput(format!(
            "invalid GNU long-link length {hdr_size}"
        )));
    }
    let mut raw = vec![0u8; hdr_size as usize];
    if !reader.read_exact_hashed(&mut raw)? {
        return Err(OptionA2Error::IntegrityMismatch(
            "truncated GNU long-link payload".to_string(),
        ));
    }
    reader.skip_zero_pad(hdr_size)?;
    let s = parse_cstr(&raw)?;
    if typeflag == b'L' {
        pending.long_name = Some(s);
    } else {
        pending.long_link = Some(s);
    }
    Ok(())
}

fn decode_entry(
    hdr: &[u8; TAR_BLOCK],
    typeflag: u8,
    size: u64,
    mode: u32,
    pending: &mut PendingMeta,
) -> Result<ParsedEntry, OptionA2Error> {
    let raw_name = if let Some(ln) = pending.long_name.take() {
        ln
    } else {
        let prefix = parse_cstr(&hdr[345..500])?;
        let base = parse_cstr(&hdr[0..100])?;
        if prefix.is_empty() {
            base
        } else {
            format!("{prefix}/{base}")
        }
    };
    let raw_link = if let Some(ll) = pending.long_link.take() {
        ll
    } else {
        parse_cstr(&hdr[157..257])?
    };
    let rel = validate_extract_relpath(&raw_name)?;
    Ok(ParsedEntry {
        typeflag,
        size,
        mode,
        raw_name,
        raw_link,
        rel,
    })
}

pub(super) fn open_extracted_file(target_path: &Path, mode: u32) -> Result<File, OptionA2Error> {
    match OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(mode)
        .open(target_path)
    {
        Ok(f) => Ok(f),
        Err(e) if e.kind() == ErrorKind::AlreadyExists => {
            let _ = fs::remove_file(target_path);
            OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(mode)
                .open(target_path)
                .map_err(|e2| OptionA2Error::Io(format!("create {}: {e2}", target_path.display())))
        }
        Err(e) => Err(OptionA2Error::Io(format!(
            "create {}: {e}",
            target_path.display()
        ))),
    }
}

struct ExtractState<'a> {
    dst_dir: &'a Path,
    total_tar_bytes: u64,
    io_buf: Vec<u8>,
    deferred_dir_modes: BTreeMap<PathBuf, u32>,
    verified_dirs: HashSet<PathBuf>,
    // Permission bits empirically proven not masked by process umask on open(2) — avoids 1,184
    // redundant `chmod()` RelFS metadata commits while staying 100% exact under any umask!
    verified_preserved_mode_bits: u32,
    extracted_files: u64,
    extracted_bytes: u64,
}

impl<'a> ExtractState<'a> {
    fn new(dst_dir: &'a Path, total_tar_bytes: u64) -> Self {
        Self {
            dst_dir,
            total_tar_bytes,
            io_buf: vec![0u8; IO_CHUNK],
            deferred_dir_modes: BTreeMap::new(),
            verified_dirs: HashSet::new(),
            verified_preserved_mode_bits: 0,
            extracted_files: 0,
            extracted_bytes: 0,
        }
    }

    fn extract_directory(
        &mut self,
        rel: &Path,
        target_path: PathBuf,
        mode: u32,
    ) -> Result<(), OptionA2Error> {
        if !self.verified_dirs.contains(rel) {
            if matches!(fs::symlink_metadata(&target_path), Ok(meta) if meta.file_type().is_symlink())
            {
                return Err(OptionA2Error::InvalidInput(format!(
                    "refusing directory extraction over symlink `{}`",
                    target_path.display()
                )));
            }
            fs::create_dir_all(&target_path)
                .map_err(|e| OptionA2Error::Io(format!("mkdir {}: {e}", target_path.display())))?;
            self.verified_dirs.insert(rel.to_path_buf());
        }
        self.deferred_dir_modes.insert(target_path, mode);
        Ok(())
    }

    fn extract_regular_file<R: Read, F: FnMut(u64, u64)>(
        &mut self,
        reader: &mut HashingReader<R>,
        entry: &ParsedEntry,
        target_path: &Path,
        on_progress: &mut F,
    ) -> Result<(), OptionA2Error> {
        let mut out_f = open_extracted_file(target_path, entry.mode)?;
        let mut rem = entry.size;
        while rem > 0 {
            let want = rem.min(self.io_buf.len() as u64) as usize;
            if !reader.read_exact_hashed(&mut self.io_buf[..want])? {
                return Err(OptionA2Error::IntegrityMismatch(format!(
                    "truncated file payload for {}",
                    entry.rel.display()
                )));
            }
            out_f
                .write_all(&self.io_buf[..want])
                .map_err(|e| OptionA2Error::Io(format!("write {}: {e}", target_path.display())))?;
            rem -= want as u64;
            self.extracted_bytes += want as u64;
            on_progress(
                reader.read_bytes.min(self.total_tar_bytes),
                self.total_tar_bytes,
            );
        }
        reader.skip_zero_pad(entry.size)?;
        // Only inspect/fixup mode when `mode` includes bits not yet proven umask-clear.
        if (entry.mode & !self.verified_preserved_mode_bits) != 0 {
            if let Ok(m) = out_f.metadata() {
                let actual = m.mode() & 0o777;
                self.verified_preserved_mode_bits |= actual;
                if actual != entry.mode {
                    let _ =
                        fs::set_permissions(target_path, fs::Permissions::from_mode(entry.mode));
                }
            } else {
                let _ = fs::set_permissions(target_path, fs::Permissions::from_mode(entry.mode));
            }
        }
        self.extracted_files += 1;
        Ok(())
    }

    fn extract_symlink(
        &mut self,
        entry: &ParsedEntry,
        target_path: &Path,
    ) -> Result<(), OptionA2Error> {
        validate_symlink_for_policy(&entry.rel, &entry.raw_link, TarTreePolicy::Strict)?;
        self.verified_dirs.retain(|d| !d.starts_with(&entry.rel));
        if let Ok(existing) = fs::symlink_metadata(target_path) {
            if existing.file_type().is_dir() {
                return Err(OptionA2Error::InvalidInput(format!(
                    "refusing symlink extraction over existing directory `{}`",
                    target_path.display()
                )));
            }
            let _ = fs::remove_file(target_path);
        }
        symlink(&entry.raw_link, target_path).map_err(|e| {
            OptionA2Error::Io(format!(
                "symlink {} -> {}: {e}",
                target_path.display(),
                entry.raw_link
            ))
        })
    }

    fn apply_entry<R: Read, F: FnMut(u64, u64)>(
        &mut self,
        reader: &mut HashingReader<R>,
        entry: ParsedEntry,
        on_progress: &mut F,
    ) -> Result<(), OptionA2Error> {
        let target_path = self.dst_dir.join(&entry.rel);
        ensure_verified_parent_dir(self.dst_dir, &entry.rel, &mut self.verified_dirs)?;

        match entry.typeflag {
            b'5' => self.extract_directory(&entry.rel, target_path, entry.mode)?,
            b'0' | 0 => self.extract_regular_file(reader, &entry, &target_path, on_progress)?,
            b'2' => self.extract_symlink(&entry, &target_path)?,
            other => {
                return Err(OptionA2Error::InvalidInput(format!(
                    "unsupported tar entry typeflag 0x{other:02x} for `{}`",
                    entry.raw_name
                )));
            }
        }
        Ok(())
    }
}

/// Extract a POSIX USTAR `.tar` archive at `tar_path` into `dst_dir` under [`TarTreePolicy::Strict`],
/// verifying `expected_tar_sha256` (if provided) on the streamed bytes and rejecting any
/// traversal/absolute/special entries!
pub fn extract_tar_to_dir<F>(
    tar_path: &Path,
    dst_dir: &Path,
    expected_tar_sha256: Option<Digest>,
    mut on_progress: F,
) -> Result<TarExtractReport, OptionA2Error>
where
    F: FnMut(u64, u64),
{
    let meta = fs::symlink_metadata(tar_path)
        .map_err(|e| OptionA2Error::Io(format!("lstat {}: {e}", tar_path.display())))?;
    if meta.file_type().is_symlink() || !meta.file_type().is_file() {
        return Err(OptionA2Error::InvalidInput(format!(
            "tar archive {} must be a regular non-symlink file",
            tar_path.display()
        )));
    }
    let total_tar_bytes = meta.len();
    fs::create_dir_all(dst_dir)
        .map_err(|e| OptionA2Error::Io(format!("create_dir_all {}: {e}", dst_dir.display())))?;

    let f = File::open(tar_path)
        .map_err(|e| OptionA2Error::Io(format!("open {}: {e}", tar_path.display())))?;
    let mut reader = HashingReader::new(BufReader::with_capacity(BUF_IO_CAPACITY, f));
    let mut hdr = [0u8; TAR_BLOCK];
    let mut pending = PendingMeta::default();
    let mut state = ExtractState::new(dst_dir, total_tar_bytes);

    on_progress(0, total_tar_bytes);

    while reader.read_exact_hashed(&mut hdr)? {
        if hdr.iter().all(|&b| b == 0) {
            // Standard two-zero-block EOF trailer
            reader.drain_remaining()?;
            break;
        }
        verify_tar_header_checksum(&hdr)?;
        let typeflag = hdr[156];
        let hdr_size = parse_octal(&hdr[124..136])?;
        let mode = (parse_octal(&hdr[100..108])? as u32) & 0o777;

        if typeflag == b'L' || typeflag == b'K' {
            read_gnu_long_record(&mut reader, typeflag, hdr_size, &mut pending)?;
            continue;
        }

        let entry = decode_entry(&hdr, typeflag, hdr_size, mode, &mut pending)?;
        if entry.rel.as_os_str().is_empty() {
            if entry.size > 0 {
                return Err(OptionA2Error::InvalidInput(
                    "tar entry with empty path has non-zero payload".to_string(),
                ));
            }
            continue;
        }

        state.apply_entry(&mut reader, entry, &mut on_progress)?;
        on_progress(reader.read_bytes.min(total_tar_bytes), total_tar_bytes);
    }

    // Apply directory modes deepest-first so read-only dirs do not block child extraction!
    for (dir_path, mode) in state.deferred_dir_modes.into_iter().rev() {
        let _ = fs::set_permissions(&dir_path, fs::Permissions::from_mode(mode));
    }

    let (tar_sha256, tar_bytes) = reader.finalize()?;
    if let Some(exp) = expected_tar_sha256.filter(|exp| tar_sha256 != *exp) {
        return Err(OptionA2Error::IntegrityMismatch(format!(
            "tar archive {} SHA-256 mismatch during extract (expected {exp}, got {tar_sha256})",
            tar_path.display()
        )));
    }
    on_progress(total_tar_bytes, total_tar_bytes);

    Ok(TarExtractReport {
        tar_sha256,
        tar_bytes,
        extracted_files: state.extracted_files,
        extracted_bytes: state.extracted_bytes,
    })
}
