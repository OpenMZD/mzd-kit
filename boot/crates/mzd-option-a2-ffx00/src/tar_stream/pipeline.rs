// SPDX-License-Identifier: GPL-3.0-or-later
//! 2-core pipelined SHA-256 and canonical directory-tree hashing wrappers over streaming tar I/O.

#![forbid(unsafe_code)]

use super::header::build_ustar_header;
use super::tree::update_tree_hash_entry;
use super::{IO_CHUNK, SHA256_POOL_SLOTS, TAR_BLOCK, TREE_HASH_POOL_SLOTS};
use crate::OptionA2Error;
use crate::sha256::{Digest, Sha256};
use std::io::{Read, Write};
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
        // Reserve 1 buffer for `cur` and place `slots - 1` buffers into `free_tx`.
        // Total buffers in flight == `slots`, so neither `work_tx` nor `free_tx` can ever deadlock!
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

    /// Acquire a recycled `IO_CHUNK` buffer for zero-copy direct `Read::read` (used by
    /// [`super::verify_tar_file_sha256`]). Must be paired with [`submit_buf`].
    pub(super) fn acquire_buf(&mut self) -> Result<Vec<u8>, OptionA2Error> {
        match &mut self.inner {
            PipelinedSha256Inner::Inline(_) => Ok(vec![0u8; IO_CHUNK]),
            PipelinedSha256Inner::Worker {
                work_tx,
                free_rx,
                cur,
                cur_len,
                ..
            } => {
                Self::flush_cur_worker(work_tx, free_rx, cur, cur_len)?;
                free_rx
                    .as_ref()
                    .ok_or_else(|| OptionA2Error::Io("sha256 pool channel closed".to_string()))?
                    .recv()
                    .map_err(|_| OptionA2Error::Io("sha256 worker exited unexpectedly".to_string()))
            }
        }
    }

    pub(super) fn submit_buf(&mut self, buf: Vec<u8>, len: usize) -> Result<(), OptionA2Error> {
        match &mut self.inner {
            PipelinedSha256Inner::Inline(h) => {
                h.update(&buf[..len]);
                Ok(())
            }
            PipelinedSha256Inner::Worker { work_tx, .. } => work_tx
                .as_ref()
                .ok_or_else(|| OptionA2Error::Io("sha256 worker channel closed".to_string()))?
                .send((buf, len))
                .map_err(|_| {
                    OptionA2Error::Io("sha256 worker stopped accepting chunks".to_string())
                }),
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
                // Drop sender first so worker drains queued chunks and exits cleanly.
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

/// Concurrent per-file + canonical directory-tree SHA-256 worker used by
/// [`super::archive_dir_to_tar_with_policy`] so `f_hasher` + `tree_sha256` run in parallel with
/// `tar_sha256` and RelFS/FAT32 I/O without per-chunk heap allocation.
enum TreeHashMsg {
    Dir {
        rel_posix: String,
        mode: u32,
    },
    Symlink {
        rel_posix: String,
        target: String,
    },
    FileChunk(Vec<u8>, usize),
    EndFile {
        rel_posix: String,
        mode: u32,
        size: u64,
    },
}

pub(super) struct PipelinedTreeHasher {
    inner: PipelinedTreeHasherInner,
}

enum PipelinedTreeHasherInner {
    Inline {
        tree_hasher: Sha256,
        f_hasher: Sha256,
    },
    Worker {
        work_tx: Option<SyncSender<TreeHashMsg>>,
        free_rx: Option<Receiver<Vec<u8>>>,
        handle: Option<JoinHandle<Digest>>,
    },
}

impl PipelinedTreeHasher {
    pub(super) fn new() -> Self {
        let slots = TREE_HASH_POOL_SLOTS;
        let (work_tx, work_rx) = mpsc::sync_channel::<TreeHashMsg>(slots + 16);
        let (free_tx, free_rx) = mpsc::sync_channel::<Vec<u8>>(slots);
        for _ in 0..slots {
            let _ = free_tx.send(vec![0u8; IO_CHUNK]);
        }
        let spawned = thread::Builder::new()
            .name("mzd-tree-sha".to_string())
            .spawn(move || {
                let mut tree_hasher = Sha256::new();
                let mut f_hasher = Sha256::new();
                while let Ok(msg) = work_rx.recv() {
                    match msg {
                        TreeHashMsg::Dir { rel_posix, mode } => {
                            update_tree_hash_entry(&mut tree_hasher, &rel_posix, b"D", mode, &[]);
                        }
                        TreeHashMsg::Symlink { rel_posix, target } => {
                            update_tree_hash_entry(
                                &mut tree_hasher,
                                &rel_posix,
                                b"L",
                                0o777,
                                target.as_bytes(),
                            );
                        }
                        TreeHashMsg::FileChunk(buf, len) => {
                            f_hasher.update(&buf[..len]);
                            let _ = free_tx.send(buf);
                        }
                        TreeHashMsg::EndFile {
                            rel_posix,
                            mode,
                            size,
                        } => {
                            let f_digest = std::mem::take(&mut f_hasher).finalize();
                            let mut extra = [0u8; 40];
                            extra[..8].copy_from_slice(&size.to_le_bytes());
                            extra[8..40].copy_from_slice(&f_digest.0);
                            update_tree_hash_entry(
                                &mut tree_hasher,
                                &rel_posix,
                                b"F",
                                mode,
                                &extra,
                            );
                        }
                    }
                }
                tree_hasher.finalize()
            });
        match spawned {
            Ok(handle) => Self {
                inner: PipelinedTreeHasherInner::Worker {
                    work_tx: Some(work_tx),
                    free_rx: Some(free_rx),
                    handle: Some(handle),
                },
            },
            Err(_) => Self {
                inner: PipelinedTreeHasherInner::Inline {
                    tree_hasher: Sha256::new(),
                    f_hasher: Sha256::new(),
                },
            },
        }
    }

    pub(super) fn push_dir(&mut self, rel_posix: &str, mode: u32) -> Result<(), OptionA2Error> {
        match &mut self.inner {
            PipelinedTreeHasherInner::Inline { tree_hasher, .. } => {
                update_tree_hash_entry(tree_hasher, rel_posix, b"D", mode, &[]);
                Ok(())
            }
            PipelinedTreeHasherInner::Worker { work_tx, .. } => work_tx
                .as_ref()
                .ok_or_else(|| OptionA2Error::Io("tree-hash worker channel closed".to_string()))?
                .send(TreeHashMsg::Dir {
                    rel_posix: rel_posix.to_string(),
                    mode,
                })
                .map_err(|_| OptionA2Error::Io("tree-hash worker stopped".to_string())),
        }
    }

    pub(super) fn push_symlink(
        &mut self,
        rel_posix: &str,
        target: &str,
    ) -> Result<(), OptionA2Error> {
        match &mut self.inner {
            PipelinedTreeHasherInner::Inline { tree_hasher, .. } => {
                update_tree_hash_entry(tree_hasher, rel_posix, b"L", 0o777, target.as_bytes());
                Ok(())
            }
            PipelinedTreeHasherInner::Worker { work_tx, .. } => work_tx
                .as_ref()
                .ok_or_else(|| OptionA2Error::Io("tree-hash worker channel closed".to_string()))?
                .send(TreeHashMsg::Symlink {
                    rel_posix: rel_posix.to_string(),
                    target: target.to_string(),
                })
                .map_err(|_| OptionA2Error::Io("tree-hash worker stopped".to_string())),
        }
    }

    pub(super) fn push_file_chunk(&mut self, data: &[u8]) -> Result<(), OptionA2Error> {
        match &mut self.inner {
            PipelinedTreeHasherInner::Inline { f_hasher, .. } => {
                f_hasher.update(data);
                Ok(())
            }
            PipelinedTreeHasherInner::Worker {
                work_tx, free_rx, ..
            } => {
                let tx = work_tx.as_ref().ok_or_else(|| {
                    OptionA2Error::Io("tree-hash worker channel closed".to_string())
                })?;
                let rx = free_rx.as_ref().ok_or_else(|| {
                    OptionA2Error::Io("tree-hash pool channel closed".to_string())
                })?;
                let mut rem = data;
                while !rem.is_empty() {
                    let take = rem.len().min(IO_CHUNK);
                    let mut buf = rx
                        .recv()
                        .map_err(|_| OptionA2Error::Io("tree-hash worker exited".to_string()))?;
                    buf[..take].copy_from_slice(&rem[..take]);
                    tx.send(TreeHashMsg::FileChunk(buf, take))
                        .map_err(|_| OptionA2Error::Io("tree-hash worker stopped".to_string()))?;
                    rem = &rem[take..];
                }
                Ok(())
            }
        }
    }

    pub(super) fn end_file(
        &mut self,
        rel_posix: &str,
        mode: u32,
        size: u64,
    ) -> Result<(), OptionA2Error> {
        match &mut self.inner {
            PipelinedTreeHasherInner::Inline {
                tree_hasher,
                f_hasher,
            } => {
                let f_digest = std::mem::take(f_hasher).finalize();
                let mut extra = [0u8; 40];
                extra[..8].copy_from_slice(&size.to_le_bytes());
                extra[8..40].copy_from_slice(&f_digest.0);
                update_tree_hash_entry(tree_hasher, rel_posix, b"F", mode, &extra);
                Ok(())
            }
            PipelinedTreeHasherInner::Worker { work_tx, .. } => work_tx
                .as_ref()
                .ok_or_else(|| OptionA2Error::Io("tree-hash worker channel closed".to_string()))?
                .send(TreeHashMsg::EndFile {
                    rel_posix: rel_posix.to_string(),
                    mode,
                    size,
                })
                .map_err(|_| OptionA2Error::Io("tree-hash worker stopped".to_string())),
        }
    }

    pub(super) fn finalize(mut self) -> Result<Digest, OptionA2Error> {
        match &mut self.inner {
            PipelinedTreeHasherInner::Inline { tree_hasher, .. } => {
                Ok(std::mem::take(tree_hasher).finalize())
            }
            PipelinedTreeHasherInner::Worker {
                work_tx,
                free_rx,
                handle,
            } => {
                let _ = work_tx.take();
                let _ = free_rx.take();
                let h = handle.take().ok_or_else(|| {
                    OptionA2Error::Io("tree-hash worker already joined".to_string())
                })?;
                h.join()
                    .map_err(|_| OptionA2Error::Io("tree-hash worker thread panicked".to_string()))
            }
        }
    }
}

impl Drop for PipelinedTreeHasher {
    fn drop(&mut self) {
        if let PipelinedTreeHasherInner::Worker {
            work_tx,
            free_rx,
            handle,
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

pub(super) struct HashingWriter<W: Write> {
    inner: W,
    hasher: PipelinedSha256,
    written: u64,
}

impl<W: Write> HashingWriter<W> {
    pub(super) fn new(inner: W) -> Self {
        Self {
            inner,
            hasher: PipelinedSha256::new(SHA256_POOL_SLOTS),
            written: 0,
        }
    }

    pub(super) fn write_all_hashed(&mut self, buf: &[u8]) -> Result<(), OptionA2Error> {
        self.inner
            .write_all(buf)
            .map_err(|e| OptionA2Error::Io(format!("tar write failed: {e}")))?;
        self.hasher.update(buf)?;
        self.written = self.written.saturating_add(buf.len() as u64);
        Ok(())
    }

    pub(super) fn write_zero_pad(&mut self, unaligned_len: u64) -> Result<(), OptionA2Error> {
        let rem = (unaligned_len % (TAR_BLOCK as u64)) as usize;
        if rem != 0 {
            let pad = [0u8; TAR_BLOCK];
            self.write_all_hashed(&pad[..TAR_BLOCK - rem])?;
        }
        Ok(())
    }

    pub(super) fn write_gnu_long_record(
        &mut self,
        typeflag: u8,
        text: &str,
    ) -> Result<(), OptionA2Error> {
        let mut payload = text.as_bytes().to_vec();
        payload.push(0);
        let hdr = build_ustar_header(
            "././@LongLink",
            0o644,
            payload.len() as u64,
            0,
            typeflag,
            "",
        )?;
        self.write_all_hashed(&hdr)?;
        self.write_all_hashed(&payload)?;
        self.write_zero_pad(payload.len() as u64)
    }

    pub(super) fn finish(mut self) -> Result<(W, Digest, u64), OptionA2Error> {
        let eof = [0u8; TAR_BLOCK * 2];
        self.write_all_hashed(&eof)?;
        let digest = self.hasher.finalize()?;
        Ok((self.inner, digest, self.written))
    }
}

pub(super) struct HashingReader<R: Read> {
    inner: R,
    hasher: PipelinedSha256,
    pub(super) read_bytes: u64,
}

impl<R: Read> HashingReader<R> {
    pub(super) fn new(inner: R) -> Self {
        Self {
            inner,
            hasher: PipelinedSha256::new(SHA256_POOL_SLOTS),
            read_bytes: 0,
        }
    }

    pub(super) fn read_exact_hashed(&mut self, buf: &mut [u8]) -> Result<bool, OptionA2Error> {
        let mut off = 0usize;
        while off < buf.len() {
            let n = self
                .inner
                .read(&mut buf[off..])
                .map_err(|e| OptionA2Error::Io(format!("tar read failed: {e}")))?;
            if n == 0 {
                if off == 0 {
                    return Ok(false);
                }
                return Err(OptionA2Error::IntegrityMismatch(
                    "truncated tar stream".to_string(),
                ));
            }
            self.hasher.update(&buf[off..off + n])?;
            self.read_bytes += n as u64;
            off += n;
        }
        Ok(true)
    }

    pub(super) fn skip_zero_pad(&mut self, unaligned_len: u64) -> Result<(), OptionA2Error> {
        let rem = (unaligned_len % (TAR_BLOCK as u64)) as usize;
        if rem != 0 {
            let mut pad = [0u8; TAR_BLOCK];
            if !self.read_exact_hashed(&mut pad[..TAR_BLOCK - rem])? {
                return Err(OptionA2Error::IntegrityMismatch(
                    "truncated tar padding block".to_string(),
                ));
            }
        }
        Ok(())
    }

    pub(super) fn drain_remaining(&mut self) -> Result<(), OptionA2Error> {
        let mut buf = [0u8; 4096];
        loop {
            let n = self
                .inner
                .read(&mut buf)
                .map_err(|e| OptionA2Error::Io(format!("tar tail read failed: {e}")))?;
            if n == 0 {
                break;
            }
            self.hasher.update(&buf[..n])?;
            self.read_bytes += n as u64;
        }
        Ok(())
    }

    pub(super) fn finalize(self) -> Result<(Digest, u64), OptionA2Error> {
        let read_bytes = self.read_bytes;
        let digest = self.hasher.finalize()?;
        Ok((digest, read_bytes))
    }
}
