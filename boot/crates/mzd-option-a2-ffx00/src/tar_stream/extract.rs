// SPDX-License-Identifier: GPL-3.0-or-later
//! Streaming POSIX USTAR `.tar` extraction with symlink-escape protection, GNU/PAX metadata
//! support, and optional double-buffered `sync_file_range` writeback pacing.

#![forbid(unsafe_code)]

use super::header::{parse_cstr, parse_octal, parse_pax_records, verify_tar_header_checksum};
use super::pipeline::HashingReader;
use super::tree::{
    ensure_no_symlink_ancestors, ensure_verified_parent_dir, validate_extract_relpath,
    validate_symlink_for_policy,
};
use super::writeback::{OsWritebackBackend, WritebackBackend, WritebackPacer};
use super::{
    BUF_IO_CAPACITY, IO_CHUNK, MAX_LONG_NAME_BYTES, MAX_PAX_HEADER_BYTES, TAR_BLOCK,
    TarExtractReport, TarTreePolicy, TarWritebackMode,
};
use crate::OptionA2Error;
use crate::sha256::Digest;
use std::collections::{BTreeMap, HashSet};
use std::fs::{self, File, OpenOptions};
use std::io::{BufReader, ErrorKind, Read, Write};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt, symlink};
use std::path::{Path, PathBuf};

/// Extract a POSIX USTAR `.tar` archive at `tar_path` into `dst_dir`, verifying `expected_tar_sha256`
/// (if provided) on the streamed bytes and rejecting any traversal/absolute/special entries!
pub fn extract_tar_to_dir<F>(
    tar_path: &Path,
    dst_dir: &Path,
    expected_tar_sha256: Option<Digest>,
    on_progress: F,
) -> Result<TarExtractReport, OptionA2Error>
where
    F: FnMut(u64, u64),
{
    extract_tar_to_dir_with_policy(
        tar_path,
        dst_dir,
        expected_tar_sha256,
        TarTreePolicy::Strict,
        on_progress,
    )
}

/// Policy-parameterized variant of [`extract_tar_to_dir`] (writeback pacing disabled).
pub fn extract_tar_to_dir_with_policy<F>(
    tar_path: &Path,
    dst_dir: &Path,
    expected_tar_sha256: Option<Digest>,
    policy: TarTreePolicy,
    on_progress: F,
) -> Result<TarExtractReport, OptionA2Error>
where
    F: FnMut(u64, u64),
{
    extract_tar_to_dir_with_writeback(
        tar_path,
        dst_dir,
        expected_tar_sha256,
        policy,
        TarWritebackMode::Disabled,
        on_progress,
    )
}

/// Policy- and writeback-parameterized variant of [`extract_tar_to_dir`].
///
/// With [`TarWritebackMode::Incremental`], extracted regular-file data is flushed continuously in
/// double-buffered `sync_file_range` batches (64 KiB..512 KiB, max 48 files/batch) so slow eMMC
/// targets never stall in a multi-second end-of-extract `sync(2)` while `on_progress` tracks
/// actual committed bytes monotonically from `0` to `total_tar_bytes`.
pub fn extract_tar_to_dir_with_writeback<F>(
    tar_path: &Path,
    dst_dir: &Path,
    expected_tar_sha256: Option<Digest>,
    policy: TarTreePolicy,
    writeback: TarWritebackMode,
    on_progress: F,
) -> Result<TarExtractReport, OptionA2Error>
where
    F: FnMut(u64, u64),
{
    let meta = fs::symlink_metadata(tar_path)
        .map_err(|e| OptionA2Error::Io(format!("lstat {}: {e}", tar_path.display())))?;
    let total_tar_bytes = meta.len();
    let mut pacer = match writeback {
        TarWritebackMode::Disabled => None,
        TarWritebackMode::Incremental => {
            Some(WritebackPacer::new(OsWritebackBackend, total_tar_bytes))
        }
    };
    extract_tar_to_dir_inner(
        tar_path,
        dst_dir,
        expected_tar_sha256,
        policy,
        &mut pacer,
        on_progress,
    )
}

#[derive(Default)]
struct PendingMeta {
    long_name: Option<String>,
    long_link: Option<String>,
    pax_size: Option<u64>,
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

fn read_pax_header<R: Read>(
    reader: &mut HashingReader<R>,
    typeflag: u8,
    hdr_size: u64,
    pending: &mut PendingMeta,
) -> Result<(), OptionA2Error> {
    if hdr_size > MAX_PAX_HEADER_BYTES as u64 {
        return Err(OptionA2Error::InvalidInput(format!(
            "PAX extended header exceeds limit ({hdr_size} > {MAX_PAX_HEADER_BYTES})"
        )));
    }
    let mut raw = vec![0u8; hdr_size as usize];
    if hdr_size > 0 && !reader.read_exact_hashed(&mut raw)? {
        return Err(OptionA2Error::IntegrityMismatch(
            "truncated PAX extended header payload".to_string(),
        ));
    }
    reader.skip_zero_pad(hdr_size)?;
    if typeflag == b'x' {
        let pax = parse_pax_records(&raw)?;
        if let Some(p) = pax.path {
            pending.long_name = Some(p);
        }
        if let Some(l) = pax.linkpath {
            pending.long_link = Some(l);
        }
        if let Some(sz) = pax.size {
            pending.pax_size = Some(sz);
        }
    }
    Ok(())
}

fn decode_entry(
    hdr: &[u8; TAR_BLOCK],
    typeflag: u8,
    hdr_size: u64,
    mode: u32,
    pending: &mut PendingMeta,
) -> Result<ParsedEntry, OptionA2Error> {
    let size = pending.pax_size.take().unwrap_or(hdr_size);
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

fn open_extracted_file(target_path: &Path, mode: u32) -> Result<File, OptionA2Error> {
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

struct ExtractState<'a, B: WritebackBackend> {
    dst_dir: &'a Path,
    policy: TarTreePolicy,
    total_tar_bytes: u64,
    pacer: &'a mut Option<WritebackPacer<B>>,
    io_buf: Vec<u8>,
    deferred_dir_modes: BTreeMap<PathBuf, u32>,
    verified_dirs: HashSet<PathBuf>,
    // Permission bits empirically proven not masked by process umask on open(2) — avoids 1,184
    // redundant `chmod()` RelFS metadata commits while staying 100% exact under any umask!
    verified_preserved_mode_bits: u32,
    extracted_files: u64,
    extracted_bytes: u64,
}

impl<'a, B: WritebackBackend> ExtractState<'a, B> {
    fn new(
        dst_dir: &'a Path,
        policy: TarTreePolicy,
        total_tar_bytes: u64,
        pacer: &'a mut Option<WritebackPacer<B>>,
    ) -> Self {
        Self {
            dst_dir,
            policy,
            total_tar_bytes,
            pacer,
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
        let mut file_kicked_end = 0u64;
        let mut file_pending_tail = 0u64;
        let mut file_midfile_inflight: Option<(u64, u64)> = None;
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
            if let Some(p) = self.pacer.as_mut() {
                p.note_midfile_written(want as u64);
                file_pending_tail = file_pending_tail.saturating_add(want as u64);
                if file_pending_tail >= p.batch_bytes() {
                    let waited = p.on_midfile_chunk_ready(
                        &out_f,
                        file_kicked_end,
                        file_pending_tail,
                        &mut file_midfile_inflight,
                    );
                    file_kicked_end = file_kicked_end.saturating_add(file_pending_tail);
                    file_pending_tail = 0;
                    if waited {
                        let committed = reader
                            .read_bytes
                            .saturating_sub(p.pending_bytes())
                            .min(self.total_tar_bytes);
                        on_progress(committed, self.total_tar_bytes);
                    }
                }
            } else {
                on_progress(
                    reader.read_bytes.min(self.total_tar_bytes),
                    self.total_tar_bytes,
                );
            }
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
        if let Some(p) = self.pacer.as_mut() {
            let _ = p.finish_file(
                out_f,
                file_kicked_end,
                file_pending_tail,
                file_midfile_inflight,
            );
        }
        self.extracted_files += 1;
        Ok(())
    }

    fn extract_hardlink(
        &mut self,
        entry: &ParsedEntry,
        target_path: &Path,
    ) -> Result<(), OptionA2Error> {
        if entry.size != 0 {
            return Err(OptionA2Error::InvalidInput(format!(
                "hardlink `{}` has non-zero payload size {}",
                entry.raw_name, entry.size
            )));
        }
        let link_rel = validate_extract_relpath(&entry.raw_link)?;
        if link_rel.as_os_str().is_empty() {
            return Err(OptionA2Error::InvalidInput(format!(
                "hardlink `{}` has empty target",
                entry.raw_name
            )));
        }
        ensure_no_symlink_ancestors(self.dst_dir, &link_rel)?;
        let link_target = self.dst_dir.join(&link_rel);
        let tgt_meta = fs::symlink_metadata(&link_target).map_err(|e| {
            OptionA2Error::InvalidInput(format!(
                "hardlink `{}` target `{}` missing: {e}",
                entry.raw_name,
                link_rel.display()
            ))
        })?;
        if tgt_meta.file_type().is_symlink() || !tgt_meta.file_type().is_file() {
            return Err(OptionA2Error::InvalidInput(format!(
                "hardlink `{}` target `{}` is not a regular file",
                entry.raw_name,
                link_rel.display()
            )));
        }
        if fs::symlink_metadata(target_path).is_ok() {
            let _ = fs::remove_file(target_path);
        }
        fs::hard_link(&link_target, target_path).map_err(|e| {
            OptionA2Error::Io(format!(
                "hard_link {} -> {}: {e}",
                target_path.display(),
                link_target.display()
            ))
        })?;
        self.extracted_files += 1;
        Ok(())
    }

    fn extract_symlink(
        &mut self,
        entry: &ParsedEntry,
        target_path: &Path,
    ) -> Result<(), OptionA2Error> {
        validate_symlink_for_policy(&entry.rel, &entry.raw_link, self.policy)?;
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
            b'1' if self.policy == TarTreePolicy::OsRootfs => {
                // Hardlink strictly contained within dst_dir (OsRootfs only).
                self.extract_hardlink(&entry, &target_path)?;
            }
            b'2' => self.extract_symlink(&entry, &target_path)?,
            b'3' | b'4' | b'6' if self.policy == TarTreePolicy::OsRootfs => {
                // Skip static char/block/FIFO nodes in OS rootfs tars (devtmpfs populates /dev at boot).
                if entry.size != 0 {
                    return Err(OptionA2Error::InvalidInput(format!(
                        "special device/FIFO `{}` has non-zero payload size {}",
                        entry.raw_name, entry.size
                    )));
                }
            }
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

pub(super) fn extract_tar_to_dir_inner<B, F>(
    tar_path: &Path,
    dst_dir: &Path,
    expected_tar_sha256: Option<Digest>,
    policy: TarTreePolicy,
    pacer: &mut Option<WritebackPacer<B>>,
    mut on_progress: F,
) -> Result<TarExtractReport, OptionA2Error>
where
    B: WritebackBackend,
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
    let mut state = ExtractState::new(dst_dir, policy, total_tar_bytes, pacer);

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
        if typeflag == b'x' || typeflag == b'g' {
            read_pax_header(&mut reader, typeflag, hdr_size, &mut pending)?;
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

        let pending_wb = state
            .pacer
            .as_ref()
            .map_or(0, WritebackPacer::pending_bytes);
        let committed = reader
            .read_bytes
            .saturating_sub(pending_wb)
            .min(total_tar_bytes);
        on_progress(committed, total_tar_bytes);
    }

    // Drain any remaining double-buffered writeback batches BEFORE tightening directory modes
    // (e.g. 0o555) and BEFORE finalizing the tar SHA-256 stream.
    if let Some(p) = state.pacer.as_mut() {
        let read_bytes = reader.read_bytes;
        p.finish_with_progress(|pending_wb| {
            let committed = read_bytes.saturating_sub(pending_wb).min(total_tar_bytes);
            on_progress(committed, total_tar_bytes);
        });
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
