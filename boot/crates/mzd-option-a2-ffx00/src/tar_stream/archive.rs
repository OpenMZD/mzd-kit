// SPDX-License-Identifier: GPL-3.0-or-later
//! Streaming POSIX USTAR `.tar` archiving and independent SHA-256 readback verification.

#![forbid(unsafe_code)]

use super::header::build_ustar_header;
use super::pipeline::{HashingWriter, PipelinedSha256, PipelinedTreeHasher};
use super::tree::{EntryKind, collect_sorted_entries, validate_symlink_for_policy};
use super::{BUF_IO_CAPACITY, IO_CHUNK, SHA256_POOL_SLOTS, TarBackupReport, TarTreePolicy};
use crate::OptionA2Error;
use crate::sha256::Digest;
use std::fs::{self, File, OpenOptions};
use std::io::{BufWriter, Read};
use std::path::Path;

fn stream_file_into_tar<W: std::io::Write, F: FnMut(u64)>(
    writer: &mut HashingWriter<W>,
    tree_hasher: &mut PipelinedTreeHasher,
    io_buf: &mut [u8],
    abs_path: &Path,
    size: u64,
    mut on_chunk: F,
) -> Result<(), OptionA2Error> {
    let mut src = File::open(abs_path)
        .map_err(|e| OptionA2Error::Io(format!("open {}: {e}", abs_path.display())))?;
    let mut copied = 0u64;
    while copied < size {
        let want = (size - copied).min(io_buf.len() as u64) as usize;
        let n = src
            .read(&mut io_buf[..want])
            .map_err(|e| OptionA2Error::Io(format!("read {}: {e}", abs_path.display())))?;
        if n == 0 {
            return Err(OptionA2Error::Io(format!(
                "unexpected EOF reading {} ({copied}/{size} B)",
                abs_path.display()
            )));
        }
        tree_hasher.push_file_chunk(&io_buf[..n])?;
        writer.write_all_hashed(&io_buf[..n])?;
        copied += n as u64;
        on_chunk(n as u64);
    }
    writer.write_zero_pad(size)
}

/// Stream directory `src_dir` into a single POSIX USTAR `.tar` archive at `tar_path` atomically
/// (`tmp -> fsync -> rename`) under [`TarTreePolicy::Strict`] (for `mmcblk0p1` RelFS backup/restore),
/// returning BOTH `tar_sha256` and canonical `tree_sha256`.
///
/// Calls `on_progress(bytes_done, total_bytes)` during streaming so UI/watchdog callers stay live.
pub fn archive_dir_to_tar<F>(
    src_dir: &Path,
    tar_path: &Path,
    mut on_progress: F,
) -> Result<TarBackupReport, OptionA2Error>
where
    F: FnMut(u64, u64),
{
    let entries = collect_sorted_entries(src_dir, TarTreePolicy::Strict)?;
    let total_bytes: u64 = entries
        .iter()
        .map(|e| match e.kind {
            EntryKind::File { size } => size,
            _ => 0,
        })
        .sum();
    let file_count: u64 = entries
        .iter()
        .filter(|e| matches!(e.kind, EntryKind::File { .. }))
        .count() as u64;

    let parent = tar_path.parent().ok_or_else(|| {
        OptionA2Error::InvalidInput(format!("tar path {} has no parent", tar_path.display()))
    })?;
    fs::create_dir_all(parent)
        .map_err(|e| OptionA2Error::Io(format!("create_dir_all {}: {e}", parent.display())))?;
    let tmp_path = parent.join(format!(
        ".{}.tmp.{}",
        tar_path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("p1-backup.tar"),
        std::process::id()
    ));
    let _ = fs::remove_file(&tmp_path);

    let file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&tmp_path)
        .map_err(|e| OptionA2Error::Io(format!("create {}: {e}", tmp_path.display())))?;
    let mut writer = HashingWriter::new(BufWriter::with_capacity(BUF_IO_CAPACITY, file));
    let mut tree_hasher = PipelinedTreeHasher::new();
    let mut io_buf = vec![0u8; IO_CHUNK];
    let mut bytes_done = 0u64;
    on_progress(0, total_bytes);

    for entry in &entries {
        match &entry.kind {
            EntryKind::Dir => {
                let dir_name = format!("{}/", entry.rel_posix);
                if dir_name.len() > 100 {
                    writer.write_gnu_long_record(b'L', &dir_name)?;
                }
                let hdr = build_ustar_header(&dir_name, entry.mode, 0, entry.mtime, b'5', "")?;
                writer.write_all_hashed(&hdr)?;
                tree_hasher.push_dir(&entry.rel_posix, entry.mode)?;
            }
            EntryKind::Symlink { target } => {
                validate_symlink_for_policy(
                    Path::new(&entry.rel_posix),
                    target,
                    TarTreePolicy::Strict,
                )?;
                if entry.rel_posix.len() > 100 {
                    writer.write_gnu_long_record(b'L', &entry.rel_posix)?;
                }
                if target.len() > 100 {
                    writer.write_gnu_long_record(b'K', target)?;
                }
                let hdr =
                    build_ustar_header(&entry.rel_posix, entry.mode, 0, entry.mtime, b'2', target)?;
                writer.write_all_hashed(&hdr)?;
                tree_hasher.push_symlink(&entry.rel_posix, target)?;
            }
            EntryKind::File { size } => {
                if entry.rel_posix.len() > 100 {
                    writer.write_gnu_long_record(b'L', &entry.rel_posix)?;
                }
                let hdr =
                    build_ustar_header(&entry.rel_posix, entry.mode, *size, entry.mtime, b'0', "")?;
                writer.write_all_hashed(&hdr)?;
                stream_file_into_tar(
                    &mut writer,
                    &mut tree_hasher,
                    &mut io_buf,
                    &entry.abs_path,
                    *size,
                    |n| {
                        bytes_done = bytes_done.saturating_add(n);
                        on_progress(bytes_done, total_bytes);
                    },
                )?;
                tree_hasher.end_file(&entry.rel_posix, entry.mode, *size)?;
            }
        }
    }

    let (buf_writer, tar_sha256, tar_bytes) = writer.finish()?;
    let file = buf_writer
        .into_inner()
        .map_err(|e| OptionA2Error::Io(format!("flush {}: {}", tmp_path.display(), e.error())))?;
    let tree_sha256 = tree_hasher.finalize()?;
    file.sync_all()
        .map_err(|e| OptionA2Error::Io(format!("fsync {}: {e}", tmp_path.display())))?;
    drop(file);
    fs::rename(&tmp_path, tar_path).map_err(|e| {
        let _ = fs::remove_file(&tmp_path);
        OptionA2Error::Io(format!(
            "rename {} -> {}: {e}",
            tmp_path.display(),
            tar_path.display()
        ))
    })?;
    if let Ok(df) = File::open(parent) {
        let _ = df.sync_all();
    }
    on_progress(total_bytes, total_bytes);

    Ok(TarBackupReport {
        tar_sha256,
        tar_bytes,
        tree_sha256,
        file_count,
        total_bytes,
    })
}

/// Independently read back a `.tar` file from disk to verify its SHA-256 matches `expected`
/// BEFORE making any destructive write on the vehicle (2-core pipelined I/O + SHA-256).
pub fn verify_tar_file_sha256<F>(
    tar_path: &Path,
    expected: Digest,
    mut on_progress: F,
) -> Result<u64, OptionA2Error>
where
    F: FnMut(u64, u64),
{
    let meta = fs::symlink_metadata(tar_path)
        .map_err(|e| OptionA2Error::Io(format!("lstat {}: {e}", tar_path.display())))?;
    if meta.file_type().is_symlink() || !meta.file_type().is_file() {
        return Err(OptionA2Error::InvalidInput(format!(
            "tar backup {} must be a regular non-symlink file",
            tar_path.display()
        )));
    }
    let total = meta.len();
    let mut f = File::open(tar_path)
        .map_err(|e| OptionA2Error::Io(format!("open {}: {e}", tar_path.display())))?;
    let mut hasher = PipelinedSha256::new(SHA256_POOL_SLOTS);
    let mut done = 0u64;
    on_progress(0, total);
    loop {
        let mut buf = hasher.acquire_buf()?;
        let n = f
            .read(&mut buf)
            .map_err(|e| OptionA2Error::Io(format!("read {}: {e}", tar_path.display())))?;
        if n == 0 {
            break;
        }
        hasher.submit_buf(buf, n)?;
        done += n as u64;
        on_progress(done, total);
    }
    let actual = hasher.finalize()?;
    if actual != expected {
        return Err(OptionA2Error::IntegrityMismatch(format!(
            "tar backup {} SHA-256 mismatch (expected {expected}, got {actual})",
            tar_path.display()
        )));
    }
    Ok(done)
}
