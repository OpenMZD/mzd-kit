// SPDX-License-Identifier: GPL-3.0-or-later
//! Shared pure-safe (`#![forbid(unsafe_code)]`) helpers for OS-rootfs CPIO extraction and
//! canonical readback tree hashing (`PipelinedSha256`, path/symlink validation, safe parent
//! directory verification, and `hash_os_rootfs_tree`).

#![forbid(unsafe_code)]

use super::{IO_CHUNK, TreeHashReport};
use crate::OptionA2Error;
use crate::sha256::{Digest, Sha256};
use std::collections::HashSet;
use std::fs::{self, File, OpenOptions};
use std::io::{ErrorKind, Read};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Component, Path, PathBuf};
use std::sync::mpsc::{self, Receiver, SyncSender};
use std::thread::{self, JoinHandle};

/// 2-core pipelined SHA-256 hasher using bounded `std::sync::mpsc::sync_channel` with a fixed pool
/// of recycled 64 KiB `Vec<u8>` buffers (zero per-chunk heap allocation, zero external crates).
///
/// Falls back gracefully to inline hashing if thread creation fails, and unconditionally drops the
/// channel + joins the worker thread in [`Drop`] so early `?` error returns never leak threads.
pub(super) struct PipelinedSha256 {
    inner: PipelinedSha256Inner,
}

enum PipelinedSha256Inner {
    Inline(Sha256),
    Worker {
        work_tx: Option<SyncSender<(Vec<u8>, usize)>>,
        free_rx: Option<Receiver<Vec<u8>>>,
        handle: Option<JoinHandle<Digest>>,
        cur: Vec<u8>,
        cur_len: usize,
    },
}

impl PipelinedSha256 {
    pub(super) fn new(pool_slots: usize) -> Self {
        let slots = pool_slots.max(2);
        let (work_tx, work_rx) = mpsc::sync_channel::<(Vec<u8>, usize)>(slots);
        let (free_tx, free_rx) = mpsc::sync_channel::<Vec<u8>>(slots);
        for _ in 0..(slots - 1) {
            let _ = free_tx.send(vec![0u8; IO_CHUNK]);
        }
        let spawned = thread::Builder::new()
            .name("mzd-sha256".to_string())
            .spawn(move || {
                let mut h = Sha256::new();
                while let Ok((buf, len)) = work_rx.recv() {
                    h.update(&buf[..len]);
                    let _ = free_tx.send(buf);
                }
                h.finalize()
            });
        match spawned {
            Ok(handle) => Self {
                inner: PipelinedSha256Inner::Worker {
                    work_tx: Some(work_tx),
                    free_rx: Some(free_rx),
                    handle: Some(handle),
                    cur: vec![0u8; IO_CHUNK],
                    cur_len: 0,
                },
            },
            Err(_) => Self {
                inner: PipelinedSha256Inner::Inline(Sha256::new()),
            },
        }
    }

    fn flush_cur_worker(
        work_tx: &Option<SyncSender<(Vec<u8>, usize)>>,
        free_rx: &Option<Receiver<Vec<u8>>>,
        cur: &mut Vec<u8>,
        cur_len: &mut usize,
    ) -> Result<(), OptionA2Error> {
        if *cur_len == 0 {
            return Ok(());
        }
        let tx = work_tx
            .as_ref()
            .ok_or_else(|| OptionA2Error::Io("sha256 worker channel closed".to_string()))?;
        let rx = free_rx
            .as_ref()
            .ok_or_else(|| OptionA2Error::Io("sha256 pool channel closed".to_string()))?;
        let next_buf = rx
            .recv()
            .map_err(|_| OptionA2Error::Io("sha256 worker exited unexpectedly".to_string()))?;
        let full = std::mem::replace(cur, next_buf);
        let len = *cur_len;
        *cur_len = 0;
        tx.send((full, len))
            .map_err(|_| OptionA2Error::Io("sha256 worker stopped accepting chunks".to_string()))
    }

    pub(super) fn update(&mut self, mut data: &[u8]) -> Result<(), OptionA2Error> {
        match &mut self.inner {
            PipelinedSha256Inner::Inline(h) => {
                h.update(data);
                Ok(())
            }
            PipelinedSha256Inner::Worker {
                work_tx,
                free_rx,
                cur,
                cur_len,
                ..
            } => {
                while !data.is_empty() {
                    let space = IO_CHUNK - *cur_len;
                    let take = space.min(data.len());
                    cur[*cur_len..*cur_len + take].copy_from_slice(&data[..take]);
                    *cur_len += take;
                    data = &data[take..];
                    if *cur_len == IO_CHUNK {
                        Self::flush_cur_worker(work_tx, free_rx, cur, cur_len)?;
                    }
                }
                Ok(())
            }
        }
    }

    pub(super) fn finalize(mut self) -> Result<Digest, OptionA2Error> {
        match &mut self.inner {
            PipelinedSha256Inner::Inline(h) => Ok(std::mem::take(h).finalize()),
            PipelinedSha256Inner::Worker {
                work_tx,
                free_rx,
                handle,
                cur,
                cur_len,
            } => {
                if *cur_len > 0 {
                    let tx = work_tx.as_ref().ok_or_else(|| {
                        OptionA2Error::Io("sha256 worker channel closed".to_string())
                    })?;
                    let tail = std::mem::take(cur);
                    let len = *cur_len;
                    *cur_len = 0;
                    tx.send((tail, len)).map_err(|_| {
                        OptionA2Error::Io("sha256 worker stopped accepting final chunk".to_string())
                    })?;
                }
                let _ = work_tx.take();
                let _ = free_rx.take();
                let h = handle
                    .take()
                    .ok_or_else(|| OptionA2Error::Io("sha256 worker already joined".to_string()))?;
                h.join()
                    .map_err(|_| OptionA2Error::Io("sha256 worker thread panicked".to_string()))
            }
        }
    }
}

impl Drop for PipelinedSha256 {
    fn drop(&mut self) {
        if let PipelinedSha256Inner::Worker {
            work_tx,
            free_rx,
            handle,
            ..
        } = &mut self.inner
        {
            let _ = work_tx.take();
            let _ = free_rx.take();
            if let Some(h) = handle.take() {
                let _ = h.join();
            }
        }
    }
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

pub(super) fn validate_extract_relpath(raw: &str) -> Result<PathBuf, OptionA2Error> {
    let trimmed = raw.trim_end_matches('/');
    if trimmed.is_empty() || trimmed == "." {
        return Ok(PathBuf::new());
    }
    if trimmed.starts_with('/') || trimmed.contains('\0') || trimmed.contains('\\') {
        return Err(OptionA2Error::InvalidInput(format!(
            "refusing unsafe archive path `{raw}`"
        )));
    }
    let mut out = PathBuf::new();
    for comp in Path::new(trimmed).components() {
        match comp {
            Component::CurDir => {}
            Component::Normal(seg) => {
                let s = seg.to_str().ok_or_else(|| {
                    OptionA2Error::InvalidInput("non-UTF-8 archive entry".to_string())
                })?;
                if s.is_empty() || s == "." || s == ".." {
                    return Err(OptionA2Error::InvalidInput(format!(
                        "refusing traversal archive path `{raw}`"
                    )));
                }
                out.push(s);
            }
            _ => {
                return Err(OptionA2Error::InvalidInput(format!(
                    "refusing non-normal archive path component `{raw}`"
                )));
            }
        }
    }
    Ok(out)
}

/// Validate a symlink target under the OS rootfs policy: allows clean rootfs-internal absolute
/// symlinks (resolved inside the guest rootfs after `switch_root`) while rejecting empty, NUL,
/// or `..`-escaping targets.
pub(super) fn validate_os_rootfs_symlink(
    rel_link: &Path,
    target: &str,
) -> Result<(), OptionA2Error> {
    if target.is_empty() || target.contains('\0') {
        return Err(OptionA2Error::InvalidInput(format!(
            "refusing empty or NUL symlink target `{target}`"
        )));
    }
    let mut depth: isize = if target.starts_with('/') {
        0
    } else {
        rel_link
            .parent()
            .map(|p| p.components().count() as isize)
            .unwrap_or(0)
    };
    for comp in Path::new(target).components() {
        match comp {
            Component::RootDir | Component::CurDir => {}
            Component::ParentDir => {
                depth -= 1;
                if depth < 0 {
                    return Err(OptionA2Error::InvalidInput(format!(
                        "refusing symlink `{}` escaping root via `{target}`",
                        rel_link.display()
                    )));
                }
            }
            Component::Normal(_) => depth += 1,
            _ => {
                return Err(OptionA2Error::InvalidInput(format!(
                    "refusing unsafe symlink target `{target}`"
                )));
            }
        }
    }
    Ok(())
}

/// Ensure all ancestor directories of `rel` under `dst_dir` exist as real non-symlink directories,
/// caching verified relative directory prefixes in `verified_dirs`.
pub(super) fn ensure_verified_parent_dir(
    dst_dir: &Path,
    rel: &Path,
    verified_dirs: &mut HashSet<PathBuf>,
) -> Result<(), OptionA2Error> {
    let Some(parent) = rel.parent() else {
        return Ok(());
    };
    if parent.as_os_str().is_empty() || verified_dirs.contains(parent) {
        return Ok(());
    }
    let mut cur = dst_dir.to_path_buf();
    for comp in parent.components() {
        if let Component::Normal(seg) = comp {
            cur.push(seg);
            if let Ok(meta) = fs::symlink_metadata(&cur)
                && meta.file_type().is_symlink()
            {
                return Err(OptionA2Error::InvalidInput(format!(
                    "refusing extraction through symlinked parent directory `{}`",
                    cur.display()
                )));
            }
        }
    }
    let abs_parent = dst_dir.join(parent);
    fs::create_dir_all(&abs_parent)
        .map_err(|e| OptionA2Error::Io(format!("mkdir {}: {e}", abs_parent.display())))?;
    let mut prefix = PathBuf::new();
    for comp in parent.components() {
        if let Component::Normal(seg) = comp {
            prefix.push(seg);
            if !verified_dirs.contains(&prefix) {
                let p_abs = dst_dir.join(&prefix);
                let meta = fs::symlink_metadata(&p_abs)
                    .map_err(|e| OptionA2Error::Io(format!("lstat {}: {e}", p_abs.display())))?;
                if meta.file_type().is_symlink() || !meta.file_type().is_dir() {
                    return Err(OptionA2Error::InvalidInput(format!(
                        "refusing extraction through non-directory parent `{}`",
                        p_abs.display()
                    )));
                }
                verified_dirs.insert(prefix.clone());
            }
        }
    }
    Ok(())
}

enum WalkKind {
    Dir,
    File { size: u64 },
    Symlink { target: String },
}

struct WalkEntry {
    rel_posix: String,
    abs_path: PathBuf,
    mode: u32,
    kind: WalkKind,
}

fn path_to_clean_posix(rel: &Path) -> Result<String, OptionA2Error> {
    let mut segs = Vec::new();
    for comp in rel.components() {
        match comp {
            Component::Normal(s) => {
                let s = s
                    .to_str()
                    .ok_or_else(|| OptionA2Error::InvalidInput("non-UTF-8 path".to_string()))?;
                if s.is_empty() || s == "." || s == ".." || s.contains('\0') {
                    return Err(OptionA2Error::InvalidInput(format!(
                        "forbidden path segment `{s}`"
                    )));
                }
                segs.push(s);
            }
            _ => {
                return Err(OptionA2Error::InvalidInput(format!(
                    "non-relative path component in {}",
                    rel.display()
                )));
            }
        }
    }
    if segs.is_empty() {
        return Err(OptionA2Error::InvalidInput("empty path".to_string()));
    }
    Ok(segs.join("/"))
}

fn walk_os_rootfs(root: &Path, rel: &Path, out: &mut Vec<WalkEntry>) -> Result<(), OptionA2Error> {
    let abs_dir = if rel.as_os_str().is_empty() {
        root.to_path_buf()
    } else {
        root.join(rel)
    };
    let mut children: Vec<(String, PathBuf)> = Vec::new();
    for ent in fs::read_dir(&abs_dir)
        .map_err(|e| OptionA2Error::Io(format!("read_dir {}: {e}", abs_dir.display())))?
    {
        let ent = ent.map_err(|e| OptionA2Error::Io(format!("dir entry: {e}")))?;
        let fname = ent.file_name();
        let name_str = fname.to_str().ok_or_else(|| {
            OptionA2Error::InvalidInput(format!("non-UTF-8 entry under {}", abs_dir.display()))
        })?;
        if name_str == "."
            || name_str == ".."
            || (rel.as_os_str().is_empty() && name_str == "lost+found")
        {
            continue;
        }
        children.push((name_str.to_string(), ent.path()));
    }
    children.sort_by(|a, b| a.0.cmp(&b.0));

    for (name, abs_path) in children {
        let child_rel = if rel.as_os_str().is_empty() {
            PathBuf::from(&name)
        } else {
            rel.join(&name)
        };
        let rel_posix = path_to_clean_posix(&child_rel)?;
        let meta = fs::symlink_metadata(&abs_path)
            .map_err(|e| OptionA2Error::Io(format!("lstat {}: {e}", abs_path.display())))?;
        let mode = meta.mode() & 0o7777;
        let ft = meta.file_type();
        if ft.is_dir() {
            out.push(WalkEntry {
                rel_posix,
                abs_path,
                mode,
                kind: WalkKind::Dir,
            });
            walk_os_rootfs(root, &child_rel, out)?;
        } else if ft.is_file() {
            out.push(WalkEntry {
                rel_posix,
                abs_path,
                mode,
                kind: WalkKind::File { size: meta.len() },
            });
        } else if ft.is_symlink() {
            let target_os = fs::read_link(&abs_path)
                .map_err(|e| OptionA2Error::Io(format!("read_link {}: {e}", abs_path.display())))?;
            let target = target_os
                .to_str()
                .ok_or_else(|| {
                    OptionA2Error::InvalidInput(format!(
                        "non-UTF-8 symlink target at {}",
                        abs_path.display()
                    ))
                })?
                .to_string();
            out.push(WalkEntry {
                rel_posix,
                abs_path,
                mode,
                kind: WalkKind::Symlink { target },
            });
        }
    }
    Ok(())
}

fn update_tree_hash_entry(
    tree_hasher: &mut Sha256,
    rel_posix: &str,
    kind_tag: &[u8],
    mode: u32,
    extra: &[u8],
) {
    tree_hasher.update(kind_tag);
    tree_hasher.update(b"\0");
    tree_hasher.update(rel_posix.as_bytes());
    tree_hasher.update(b"\0");
    tree_hasher.update(&(mode & 0o777).to_le_bytes());
    tree_hasher.update(extra);
    tree_hasher.update(b"\n");
}

/// Walk an extracted OS rootfs directory on disk and compute its deterministic canonical
/// `tree_sha256` over every file, directory, and symlink.
pub fn hash_os_rootfs_tree<F>(
    root: &Path,
    mut on_progress: F,
) -> Result<TreeHashReport, OptionA2Error>
where
    F: FnMut(u64, u64),
{
    let meta = fs::symlink_metadata(root)
        .map_err(|e| OptionA2Error::Io(format!("lstat {}: {e}", root.display())))?;
    if !meta.file_type().is_dir() {
        return Err(OptionA2Error::InvalidInput(format!(
            "rootfs path {} is not a directory",
            root.display()
        )));
    }
    let mut entries = Vec::new();
    walk_os_rootfs(root, Path::new(""), &mut entries)?;
    entries.sort_by(|a, b| a.rel_posix.cmp(&b.rel_posix));

    let total_bytes: u64 = entries
        .iter()
        .map(|e| match e.kind {
            WalkKind::File { size } => size,
            _ => 0,
        })
        .sum();
    let mut tree_hasher = Sha256::new();
    let mut io_buf = vec![0u8; IO_CHUNK];
    let mut file_count = 0u64;
    let mut bytes_done = 0u64;
    on_progress(0, total_bytes);

    for entry in &entries {
        match &entry.kind {
            WalkKind::Dir => {
                update_tree_hash_entry(&mut tree_hasher, &entry.rel_posix, b"D", entry.mode, &[]);
            }
            WalkKind::Symlink { target } => {
                update_tree_hash_entry(
                    &mut tree_hasher,
                    &entry.rel_posix,
                    b"L",
                    0o777,
                    target.as_bytes(),
                );
            }
            WalkKind::File { size } => {
                let mut f = File::open(&entry.abs_path).map_err(|e| {
                    OptionA2Error::Io(format!("open {}: {e}", entry.abs_path.display()))
                })?;
                let mut f_hasher = Sha256::new();
                let mut read_total = 0u64;
                loop {
                    let n = f.read(&mut io_buf).map_err(|e| {
                        OptionA2Error::Io(format!("read {}: {e}", entry.abs_path.display()))
                    })?;
                    if n == 0 {
                        break;
                    }
                    f_hasher.update(&io_buf[..n]);
                    read_total += n as u64;
                    bytes_done = bytes_done.saturating_add(n as u64);
                    on_progress(bytes_done.min(total_bytes), total_bytes);
                }
                if read_total != *size {
                    return Err(OptionA2Error::IntegrityMismatch(format!(
                        "file {} size changed during readback ({read_total} != {size})",
                        entry.abs_path.display()
                    )));
                }
                let f_digest = f_hasher.finalize();
                let mut extra = [0u8; 40];
                extra[..8].copy_from_slice(&size.to_le_bytes());
                extra[8..40].copy_from_slice(&f_digest.0);
                update_tree_hash_entry(
                    &mut tree_hasher,
                    &entry.rel_posix,
                    b"F",
                    entry.mode,
                    &extra,
                );
                file_count += 1;
            }
        }
    }
    on_progress(total_bytes, total_bytes);
    Ok(TreeHashReport {
        tree_sha256: tree_hasher.finalize(),
        file_count,
        total_bytes,
    })
}
