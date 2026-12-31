// SPDX-License-Identifier: GPL-3.0-or-later
//! Non-blocking `[u32 LE len][len bytes H.264 Annex-B]` frame reader with zero-alloc buffer pool.

use std::collections::VecDeque;
use std::io;
use std::os::fd::RawFd;

#[derive(Clone, Copy, PartialEq, Eq)]
enum ReadState {
    Len,
    Body,
}

/// Non-blocking length-prefixed stream frame accumulator with a 16-buffer reuse pool so
/// steady-state 60 fps decode performs zero heap allocations per frame.
pub struct StreamFrameReader {
    state: ReadState,
    len_buf: [u8; 4],
    len_got: usize,
    body_got: usize,
    cur: Vec<u8>,
    ready: VecDeque<Vec<u8>>,
    free_pool: Vec<Vec<u8>>,
    eof: bool,
}

impl Default for StreamFrameReader {
    fn default() -> Self {
        Self::new()
    }
}

impl StreamFrameReader {
    pub const MAX_QUEUED: usize = 16;
    pub const MAX_FRAME_BYTES: usize = 4 * 1024 * 1024;
    const POOL_RETAIN_MAX_CAP: usize = 512 * 1024;

    pub fn new() -> Self {
        Self {
            state: ReadState::Len,
            len_buf: [0; 4],
            len_got: 0,
            body_got: 0,
            cur: Vec::new(),
            ready: VecDeque::with_capacity(Self::MAX_QUEUED),
            free_pool: Vec::with_capacity(Self::MAX_QUEUED),
            eof: false,
        }
    }

    #[inline]
    pub fn is_eof(&self) -> bool {
        self.eof
    }
    #[inline]
    pub fn ready_len(&self) -> usize {
        self.ready.len()
    }
    #[inline]
    pub fn is_empty(&self) -> bool {
        self.ready.is_empty()
    }
    #[inline]
    pub fn front(&self) -> Option<&[u8]> {
        self.ready.front().map(Vec::as_slice)
    }
    #[inline]
    pub fn pooled_buf_count(&self) -> usize {
        self.free_pool.len()
    }

    pub fn pop_and_recycle(&mut self) {
        if let Some(buf) = self.ready.pop_front() {
            self.recycle_buf(buf);
        }
    }

    pub fn reset(&mut self) {
        self.state = ReadState::Len;
        self.len_got = 0;
        self.body_got = 0;
        self.eof = false;
        let cur = std::mem::take(&mut self.cur);
        self.recycle_buf(cur);
        while let Some(buf) = self.ready.pop_front() {
            self.recycle_buf(buf);
        }
    }

    fn recycle_buf(&mut self, mut buf: Vec<u8>) {
        buf.clear();
        if buf.capacity() > 0
            && buf.capacity() <= Self::POOL_RETAIN_MAX_CAP
            && self.free_pool.len() < Self::MAX_QUEUED
        {
            self.free_pool.push(buf);
        }
    }

    fn take_buf(&mut self, len: usize) -> Vec<u8> {
        let mut buf = self.free_pool.pop().unwrap_or_default();
        buf.clear();
        buf.resize(len, 0);
        buf
    }

    pub fn poll_read(&mut self, fd: RawFd) {
        while !self.eof && self.ready.len() < Self::MAX_QUEUED {
            let (buf, got) = match self.state {
                ReadState::Len => (&mut self.len_buf[..], &mut self.len_got),
                ReadState::Body => (self.cur.as_mut_slice(), &mut self.body_got),
            };
            if *got >= buf.len() {
                self.eof = true;
                break;
            }
            match read_into(fd, &mut buf[*got..]) {
                ReadAction::Retry => continue,
                ReadAction::WouldBlock => break,
                ReadAction::Eof => {
                    self.eof = true;
                    break;
                }
                ReadAction::Got(n) => *got += n,
            }
            match self.state {
                ReadState::Len if self.len_got == self.len_buf.len() => {
                    let body_len = u32::from_le_bytes(self.len_buf) as usize;
                    self.len_got = 0;
                    if body_len == 0 {
                        continue;
                    }
                    if body_len > Self::MAX_FRAME_BYTES {
                        self.eof = true;
                        break;
                    }
                    self.cur = self.take_buf(body_len);
                    self.body_got = 0;
                    self.state = ReadState::Body;
                }
                ReadState::Body if self.body_got == self.cur.len() => {
                    let pkt = std::mem::take(&mut self.cur);
                    self.ready.push_back(pkt);
                    self.body_got = 0;
                    self.state = ReadState::Len;
                }
                _ => {}
            }
        }
    }
}

enum ReadAction {
    Retry,
    WouldBlock,
    Eof,
    Got(usize),
}

fn read_into(fd: RawFd, dst: &mut [u8]) -> ReadAction {
    let r = unsafe { libc::read(fd, dst.as_mut_ptr().cast(), dst.len()) };
    if r < 0 {
        return match io::Error::last_os_error().raw_os_error() {
            Some(libc::EINTR) => ReadAction::Retry,
            Some(e) if e == libc::EAGAIN || e == libc::EWOULDBLOCK => ReadAction::WouldBlock,
            _ => ReadAction::Eof,
        };
    }
    if r == 0 || (r as usize) > dst.len() {
        return ReadAction::Eof;
    }
    ReadAction::Got(r as usize)
}
