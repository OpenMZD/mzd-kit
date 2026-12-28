// SPDX-License-Identifier: GPL-3.0-or-later
//! Double-buffered `sync_file_range` writeback pacer for bounded-FD incremental eMMC flushing.

#![forbid(unsafe_code)]

use super::{WRITEBACK_BATCH_MAX_BYTES, WRITEBACK_BATCH_MIN_BYTES, WRITEBACK_MAX_BATCH_FILES};
use std::fs::File;

pub(super) trait WritebackBackend {
    fn kick_async(&mut self, file: &File, offset: u64, len: u64);
    fn wait_range(&mut self, file: &File, offset: u64, len: u64);
}

pub(super) struct OsWritebackBackend;

impl WritebackBackend for OsWritebackBackend {
    fn kick_async(&mut self, file: &File, offset: u64, len: u64) {
        crate::sync_file_range_writeback(file, offset, len, false);
    }

    fn wait_range(&mut self, file: &File, offset: u64, len: u64) {
        crate::sync_file_range_writeback(file, offset, len, true);
    }
}

struct PendingWritebackSlice {
    file: File,
    offset: u64,
    len: u64,
}

pub(super) struct WritebackPacer<B: WritebackBackend> {
    pub(super) backend: B,
    batch_bytes: u64,
    max_batch_files: usize,
    inflight: Vec<PendingWritebackSlice>,
    inflight_bytes: u64,
    staging: Vec<PendingWritebackSlice>,
    staging_bytes: u64,
    midfile_bytes: u64,
}

impl<B: WritebackBackend> WritebackPacer<B> {
    pub(super) fn new(backend: B, total_tar_bytes: u64) -> Self {
        let batch_bytes =
            (total_tar_bytes / 16).clamp(WRITEBACK_BATCH_MIN_BYTES, WRITEBACK_BATCH_MAX_BYTES);
        Self::with_limits(backend, batch_bytes, WRITEBACK_MAX_BATCH_FILES)
    }

    pub(super) fn with_limits(backend: B, batch_bytes: u64, max_batch_files: usize) -> Self {
        Self {
            backend,
            batch_bytes: batch_bytes.max(1),
            max_batch_files: max_batch_files.max(1),
            inflight: Vec::new(),
            inflight_bytes: 0,
            staging: Vec::new(),
            staging_bytes: 0,
            midfile_bytes: 0,
        }
    }

    pub(super) fn batch_bytes(&self) -> u64 {
        self.batch_bytes
    }

    pub(super) fn pending_bytes(&self) -> u64 {
        self.inflight_bytes
            .saturating_add(self.staging_bytes)
            .saturating_add(self.midfile_bytes)
    }

    pub(super) fn note_midfile_written(&mut self, n: u64) {
        self.midfile_bytes = self.midfile_bytes.saturating_add(n);
    }

    fn drain_inflight(&mut self) -> bool {
        if self.inflight.is_empty() {
            return false;
        }
        for slice in self.inflight.drain(..) {
            self.backend
                .wait_range(&slice.file, slice.offset, slice.len);
            self.inflight_bytes = self.inflight_bytes.saturating_sub(slice.len);
        }
        debug_assert_eq!(self.inflight_bytes, 0);
        true
    }

    fn drain_staging(&mut self) -> bool {
        if self.staging.is_empty() {
            return false;
        }
        for slice in self.staging.drain(..) {
            self.backend
                .wait_range(&slice.file, slice.offset, slice.len);
            self.staging_bytes = self.staging_bytes.saturating_sub(slice.len);
        }
        debug_assert_eq!(self.staging_bytes, 0);
        true
    }

    pub(super) fn on_midfile_chunk_ready(
        &mut self,
        file: &File,
        chunk_off: u64,
        chunk_len: u64,
        prev_inflight: &mut Option<(u64, u64)>,
    ) -> bool {
        self.backend.kick_async(file, chunk_off, chunk_len);
        if let Some((prev_off, prev_len)) = prev_inflight.replace((chunk_off, chunk_len)) {
            self.backend.wait_range(file, prev_off, prev_len);
            self.midfile_bytes = self.midfile_bytes.saturating_sub(prev_len);
            true
        } else if !self.inflight.is_empty() {
            let waited = self.drain_inflight();
            if !self.staging.is_empty() {
                std::mem::swap(&mut self.inflight, &mut self.staging);
                std::mem::swap(&mut self.inflight_bytes, &mut self.staging_bytes);
            }
            waited
        } else {
            self.drain_staging()
        }
    }

    pub(super) fn finish_file(
        &mut self,
        file: File,
        tail_off: u64,
        tail_len: u64,
        prev_inflight: Option<(u64, u64)>,
    ) -> bool {
        let mut waited = false;
        if tail_len > 0 {
            self.backend.kick_async(&file, tail_off, tail_len);
            if let Some((prev_off, prev_len)) = prev_inflight {
                self.backend.wait_range(&file, prev_off, prev_len);
                self.midfile_bytes = self.midfile_bytes.saturating_sub(prev_len);
                waited = true;
            }
            self.midfile_bytes = self.midfile_bytes.saturating_sub(tail_len);
            self.staging_bytes = self.staging_bytes.saturating_add(tail_len);
            self.staging.push(PendingWritebackSlice {
                file,
                offset: tail_off,
                len: tail_len,
            });
        } else if let Some((last_off, last_len)) = prev_inflight {
            // File size was an exact multiple of `batch_bytes`; final chunk was already kicked async.
            self.midfile_bytes = self.midfile_bytes.saturating_sub(last_len);
            self.staging_bytes = self.staging_bytes.saturating_add(last_len);
            self.staging.push(PendingWritebackSlice {
                file,
                offset: last_off,
                len: last_len,
            });
        } else {
            drop(file);
        }

        if self.staging_bytes >= self.batch_bytes || self.staging.len() >= self.max_batch_files {
            if self.drain_inflight() {
                waited = true;
            }
            std::mem::swap(&mut self.inflight, &mut self.staging);
            std::mem::swap(&mut self.inflight_bytes, &mut self.staging_bytes);
        }
        waited
    }

    pub(super) fn finish_with_progress<F: FnMut(u64)>(&mut self, mut on_pending_changed: F) {
        debug_assert_eq!(self.midfile_bytes, 0);
        if self.drain_inflight() {
            on_pending_changed(self.pending_bytes());
        }
        if self.drain_staging() {
            on_pending_changed(self.pending_bytes());
        }
        debug_assert_eq!(self.pending_bytes(), 0);
    }
}
