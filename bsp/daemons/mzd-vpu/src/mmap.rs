// SPDX-License-Identifier: GPL-3.0-or-later
//! `/run/mzd/video.shm` surface and optional H.264 flight ring backed by `mzd_media_sys::mmap`.

use crate::{DST_H, DST_W, SHM_FRAME_BYTES, SHM_HEADER_BYTES, SHM_MAGIC, SHM_TOTAL_BYTES, now_us};
use mzd_media_sys::mmap::{MmapRegion, open_rw_shm_file};
use std::io;
use std::os::fd::{AsRawFd, OwnedFd};
use std::path::Path;
use std::sync::atomic::{AtomicU32, Ordering, fence};

/// RAII wrapper for `/run/mzd/video.shm` (`64 B` atomic header + `800x480` BGRA8888 pixels).
pub struct ShmSurface {
    map: MmapRegion,
    _fd: OwnedFd,
}

impl ShmSurface {
    pub fn open(path: &str) -> io::Result<Self> {
        let fd = open_rw_shm_file(Path::new(path), 0o640, SHM_TOTAL_BYTES, false)?;
        let map = MmapRegion::map_rw_shared(fd.as_raw_fd(), SHM_TOTAL_BYTES, 0)?;
        let surface = Self { map, _fd: fd };
        surface.write_hdr(0, SHM_MAGIC);
        surface.write_hdr(1, 0);
        surface.write_hdr(2, 0);
        surface.write_hdr(3, DST_W as u32);
        surface.write_hdr(4, DST_H as u32);
        surface.write_hdr(5, 600);
        surface.write_hdr(6, 1);
        Ok(surface)
    }

    #[inline]
    fn header_words(&self) -> &[AtomicU32; SHM_HEADER_BYTES / 4] {
        // SAFETY: `mmap` is page-aligned (`>= 4096 B`) and `len == SHM_TOTAL_BYTES > 64`.
        unsafe {
            &*self
                .map
                .as_ptr()
                .cast::<[AtomicU32; SHM_HEADER_BYTES / 4]>()
        }
    }

    #[inline]
    fn write_hdr(&self, word_idx: usize, val: u32) {
        self.header_words()[word_idx].store(val, Ordering::Relaxed);
    }

    #[inline]
    pub fn read_hdr(&self, word_idx: usize) -> u32 {
        self.header_words()[word_idx].load(Ordering::Relaxed)
    }

    #[inline]
    pub fn set_fps_x10(&self, fps_x10: u32) {
        self.write_hdr(5, fps_x10);
    }

    #[inline]
    pub fn set_inactive(&self) {
        self.write_hdr(1, 0);
        fence(Ordering::SeqCst);
    }

    /// Borrow strictly the pixel payload slice (`64..`), never aliasing the atomic SHM header.
    #[inline]
    pub fn pixels_mut(&mut self) -> &mut [u8] {
        self.map
            .subslice_mut(SHM_HEADER_BYTES, SHM_FRAME_BYTES)
            .unwrap_or(&mut [])
    }

    #[inline]
    pub fn publish_frame(&self, seq: u32) {
        fence(Ordering::SeqCst);
        self.write_hdr(2, seq);
        self.write_hdr(1, 1);
    }
}

impl Drop for ShmSurface {
    fn drop(&mut self) {
        self.set_inactive();
    }
}

/// Optional lock-free 16 MiB `/dev/shm/mzd-vpu-h264.ring` bitstream ring (opt-in via
/// `MZD_ENABLE_H264_RING=1`, disabled if `MZD_DISABLE_H264_RING` is present).
pub struct H264RingWriter {
    map: Option<MmapRegion>,
    _fd: Option<OwnedFd>,
    write_pos: u32,
    write_epoch: u64,
    total_frames: u64,
}

impl Default for H264RingWriter {
    fn default() -> Self {
        Self::new()
    }
}

impl H264RingWriter {
    pub const RING_MAGIC: u32 = 0x3152_4C47; // "GLR1"
    pub const ENTRY_MAGIC: u32 = 0x4652_4C47; // "GLRF"
    pub const WRAP_MAGIC: u32 = 0x5752_4C47; // "GLRW"
    pub const HDR_BYTES: usize = 4096;
    pub const DATA_BYTES: usize = 16 * 1024 * 1024;
    pub const TOTAL_BYTES: usize = Self::HDR_BYTES + Self::DATA_BYTES;

    pub fn new() -> Self {
        Self {
            map: None,
            _fd: None,
            write_pos: 0,
            write_epoch: 0,
            total_frames: 0,
        }
    }

    pub fn open_from_env(&mut self) {
        if std::env::var_os("MZD_DISABLE_H264_RING").is_some()
            || std::env::var("MZD_ENABLE_H264_RING").ok().as_deref() != Some("1")
        {
            return;
        }
        let path = std::env::var("MZD_VPU_H264_RING")
            .ok()
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "/dev/shm/mzd-vpu-h264.ring".to_string());
        let _ = self.open_at(&path);
    }

    pub fn open_at(&mut self, ring_path: &str) -> io::Result<()> {
        let fd = open_rw_shm_file(Path::new(ring_path), 0o600, Self::TOTAL_BYTES, false)?;
        let mut map = MmapRegion::map_rw_shared(fd.as_raw_fd(), Self::TOTAL_BYTES, 0)?;
        let hdr = &mut map.as_mut_slice()[..Self::HDR_BYTES];
        hdr.fill(0);
        put_u32(hdr, 0, Self::RING_MAGIC);
        put_u32(hdr, 4, 1);
        put_u32(hdr, 8, Self::DATA_BYTES as u32);
        put_u32(hdr, 32, DST_W as u32);
        put_u32(hdr, 36, DST_H as u32);
        fence(Ordering::SeqCst);
        self.write_pos = 0;
        self.write_epoch = 0;
        self.total_frames = 0;
        self.map = Some(map);
        self._fd = Some(fd);
        Ok(())
    }

    pub fn update_sps(&mut self, data: &[u8]) {
        let Some(map) = self.map.as_mut() else {
            return;
        };
        if data.is_empty() {
            return;
        }
        let clen = data.len().min(2048);
        let buf = map.as_mut_slice();
        buf[48..48 + clen].copy_from_slice(&data[..clen]);
        fence(Ordering::SeqCst);
        put_u32(buf, 40, clen as u32);
    }

    pub fn push_frame(&mut self, seq: u32, flags: u32, p1: &[u8], p2: &[u8]) {
        let Some(map) = self.map.as_mut() else {
            return;
        };
        let payload = p1.len() + p2.len();
        if payload == 0 || payload > 1024 * 1024 {
            return;
        }
        let total = (24 + payload + 7) & !7usize;
        let buf = map.as_mut_slice();
        let ring = &mut buf[Self::HDR_BYTES..];

        let mut wp = self.write_pos as usize;
        if wp + total + 24 > Self::DATA_BYTES {
            if wp + 4 <= Self::DATA_BYTES {
                put_u32(ring, wp, Self::WRAP_MAGIC);
            }
            self.write_epoch += (Self::DATA_BYTES - wp) as u64;
            wp = 0;
        }

        let dst = &mut ring[wp..wp + 24 + payload];
        put_u32(dst, 0, Self::ENTRY_MAGIC);
        put_u32(dst, 4, payload as u32);
        put_u64(dst, 8, now_us());
        put_u32(dst, 16, seq);
        put_u32(dst, 20, flags);
        if !p1.is_empty() {
            dst[24..24 + p1.len()].copy_from_slice(p1);
        }
        if !p2.is_empty() {
            dst[24 + p1.len()..24 + payload].copy_from_slice(p2);
        }
        fence(Ordering::SeqCst);

        self.write_pos = (wp + total) as u32;
        self.write_epoch += total as u64;
        self.total_frames += 1;
        put_u32(buf, 12, self.write_pos);
        put_u64(buf, 16, self.write_epoch);
        put_u64(buf, 24, self.total_frames);
    }
}

#[inline]
fn put_u32(buf: &mut [u8], off: usize, v: u32) {
    buf[off..off + 4].copy_from_slice(&v.to_ne_bytes());
}

#[inline]
fn put_u64(buf: &mut [u8], off: usize, v: u64) {
    buf[off..off + 8].copy_from_slice(&v.to_ne_bytes());
}
