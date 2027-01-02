// SPDX-License-Identifier: GPL-3.0-or-later
//! Streaming I/O adapters (`ProgressTracker`, `PeekSource`, `BoundedCpioReader`) for
//! single-pass SHA-256 hashing, lookahead framing, and decompression-bomb budget enforcement.

#![forbid(unsafe_code)]

use super::rootfs_io::PipelinedSha256;
use super::{BUF_IO_CAPACITY, SHA256_POOL_SLOTS};
use crate::OptionA2Error;
use crate::sha256::Digest;
use std::cell::Cell;
use std::io::{self, BufReader, Read};

pub(super) struct ProgressTracker<'a, F: FnMut(u64, u64)> {
    consumed: &'a Cell<u64>,
    total: u64,
    last_emitted: u64,
    emit: F,
}

impl<'a, F: FnMut(u64, u64)> ProgressTracker<'a, F> {
    pub(super) fn new(consumed: &'a Cell<u64>, total: u64, emit: F) -> Self {
        Self {
            consumed,
            total,
            last_emitted: 0,
            emit,
        }
    }

    pub(super) fn emit_start(&mut self) {
        self.last_emitted = 0;
        (self.emit)(0, self.total);
    }

    pub(super) fn emit_midstream(&mut self) {
        let cap = self.total.saturating_sub(1);
        let cur = self.consumed.get().min(cap).max(self.last_emitted);
        self.last_emitted = cur;
        (self.emit)(cur, self.total);
    }

    pub(super) fn emit_complete(&mut self) {
        self.last_emitted = self.total;
        (self.emit)(self.total, self.total);
    }
}

struct HashingRawReader<R: Read> {
    inner: R,
    hasher: PipelinedSha256,
    hashed_bytes: u64,
}

impl<R: Read> HashingRawReader<R> {
    fn new(inner: R) -> Self {
        Self {
            inner,
            hasher: PipelinedSha256::new(SHA256_POOL_SLOTS),
            hashed_bytes: 0,
        }
    }

    fn finalize(self) -> Result<(Digest, u64), OptionA2Error> {
        let total = self.hashed_bytes;
        let digest = self.hasher.finalize()?;
        Ok((digest, total))
    }
}

impl<R: Read> Read for HashingRawReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = self.inner.read(buf)?;
        if n > 0 {
            self.hasher
                .update(&buf[..n])
                .map_err(|e| io::Error::other(e.to_string()))?;
            self.hashed_bytes = self.hashed_bytes.saturating_add(n as u64);
        }
        Ok(n)
    }
}

pub(super) struct PeekSource<'a, R: Read> {
    inner: BufReader<HashingRawReader<R>>,
    stash: [u8; 8],
    stash_pos: usize,
    stash_len: usize,
    consumed_bytes: &'a Cell<u64>,
}

impl<'a, R: Read> PeekSource<'a, R> {
    pub(super) fn new(reader: R, consumed_bytes: &'a Cell<u64>) -> Self {
        Self {
            inner: BufReader::with_capacity(BUF_IO_CAPACITY, HashingRawReader::new(reader)),
            stash: [0u8; 8],
            stash_pos: 0,
            stash_len: 0,
            consumed_bytes,
        }
    }

    fn note_consumed(&self, delta: u64) {
        self.consumed_bytes
            .set(self.consumed_bytes.get().saturating_add(delta));
    }

    fn compact_stash(&mut self) {
        if self.stash_pos > 0 {
            let rem = self.stash_len - self.stash_pos;
            self.stash.copy_within(self.stash_pos..self.stash_len, 0);
            self.stash_pos = 0;
            self.stash_len = rem;
        }
    }

    pub(super) fn peek_up_to(&mut self, want: usize) -> Result<&[u8], OptionA2Error> {
        let target = want.min(self.stash.len());
        self.compact_stash();
        while self.stash_len < target {
            let n = self
                .inner
                .read(&mut self.stash[self.stash_len..target])
                .map_err(|e| OptionA2Error::Io(format!("initramfs read failed: {e}")))?;
            if n == 0 {
                break;
            }
            self.stash_len += n;
        }
        Ok(&self.stash[self.stash_pos..self.stash_len])
    }

    pub(super) fn skip_nul_bytes(&mut self) -> Result<u64, OptionA2Error> {
        let mut skipped = 0u64;
        loop {
            while self.stash_pos < self.stash_len && self.stash[self.stash_pos] == 0 {
                self.stash_pos += 1;
                self.note_consumed(1);
                skipped = skipped.saturating_add(1);
            }
            if self.stash_pos < self.stash_len {
                return Ok(skipped);
            }
            self.stash_pos = 0;
            self.stash_len = 0;
            let n = self
                .inner
                .read(&mut self.stash)
                .map_err(|e| OptionA2Error::Io(format!("initramfs pad read failed: {e}")))?;
            if n == 0 {
                return Ok(skipped);
            }
            self.stash_len = n;
        }
    }

    pub(super) fn consumed_bytes(&self) -> u64 {
        self.consumed_bytes.get()
    }

    pub(super) fn finalize(self) -> Result<(Digest, u64), OptionA2Error> {
        self.inner.into_inner().finalize()
    }
}

impl<R: Read> Read for PeekSource<'_, R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        if self.stash_pos < self.stash_len {
            let avail = self.stash_len - self.stash_pos;
            let take = avail.min(buf.len());
            buf[..take].copy_from_slice(&self.stash[self.stash_pos..self.stash_pos + take]);
            self.stash_pos += take;
            if self.stash_pos == self.stash_len {
                self.stash_pos = 0;
                self.stash_len = 0;
            }
            self.note_consumed(take as u64);
            return Ok(take);
        }
        let n = self.inner.read(buf)?;
        self.note_consumed(n as u64);
        Ok(n)
    }
}

pub(super) struct BoundedCpioReader<'a, R: Read> {
    inner: &'a mut R,
    buf: Vec<u8>,
    pos: usize,
    len: usize,
    budget_used: &'a mut u64,
    budget_max: u64,
}

impl<'a, R: Read> BoundedCpioReader<'a, R> {
    pub(super) fn new(
        inner: &'a mut R,
        budget_used: &'a mut u64,
        budget_max: u64,
        buf_len: usize,
    ) -> Self {
        Self {
            inner,
            buf: vec![0u8; buf_len],
            pos: 0,
            len: 0,
            budget_used,
            budget_max,
        }
    }

    fn charge_bytes(&mut self, n: usize) -> Result<(), OptionA2Error> {
        let next = self
            .budget_used
            .checked_add(n as u64)
            .ok_or_else(|| OptionA2Error::IntegrityMismatch("uncompressed size overflow".into()))?;
        if next > self.budget_max {
            return Err(OptionA2Error::IntegrityMismatch(format!(
                "initramfs uncompressed payload exceeds {} byte safety cap",
                self.budget_max
            )));
        }
        *self.budget_used = next;
        Ok(())
    }

    fn refill(&mut self) -> Result<usize, OptionA2Error> {
        self.pos = 0;
        let n = self.inner.read(&mut self.buf).map_err(|e| {
            OptionA2Error::IntegrityMismatch(format!("initramfs decode failed: {e}"))
        })?;
        self.len = n;
        if n > 0 {
            self.charge_bytes(n)?;
        }
        Ok(n)
    }

    fn read_chunk(&mut self, out: &mut [u8]) -> Result<usize, OptionA2Error> {
        if out.is_empty() {
            return Ok(0);
        }
        if self.pos < self.len {
            let avail = self.len - self.pos;
            let take = avail.min(out.len());
            out[..take].copy_from_slice(&self.buf[self.pos..self.pos + take]);
            self.pos += take;
            return Ok(take);
        }
        let n = self.inner.read(out).map_err(|e| {
            OptionA2Error::IntegrityMismatch(format!("initramfs decode failed: {e}"))
        })?;
        if n > 0 {
            self.charge_bytes(n)?;
        }
        Ok(n)
    }

    pub(super) fn read_exact_required(
        &mut self,
        out: &mut [u8],
        ctx: &str,
    ) -> Result<(), OptionA2Error> {
        let mut off = 0usize;
        while off < out.len() {
            let n = self.read_chunk(&mut out[off..])?;
            if n == 0 {
                return Err(OptionA2Error::IntegrityMismatch(format!(
                    "truncated CPIO stream while reading {ctx}"
                )));
            }
            off += n;
        }
        Ok(())
    }

    pub(super) fn skip_align4(&mut self, unaligned: usize) -> Result<(), OptionA2Error> {
        let rem = unaligned & 3;
        if rem != 0 {
            let mut pad = [0u8; 4];
            self.read_exact_required(&mut pad[..4 - rem], "4-byte alignment pad")?;
        }
        Ok(())
    }

    pub(super) fn skip_nuls_until_data_or_eof(&mut self) -> Result<bool, OptionA2Error> {
        loop {
            while self.pos < self.len && self.buf[self.pos] == 0 {
                self.pos += 1;
            }
            if self.pos < self.len {
                return Ok(true);
            }
            if self.refill()? == 0 {
                return Ok(false);
            }
        }
    }

    pub(super) fn assert_no_buffered_bytes(&self) -> Result<(), OptionA2Error> {
        if self.pos < self.len {
            return Err(OptionA2Error::IntegrityMismatch(
                "unexpected buffered lookahead bytes in raw CPIO member".to_string(),
            ));
        }
        Ok(())
    }
}
