// SPDX-License-Identifier: GPL-3.0-or-later
//! RAII `mmap` guard (`MmapRegion`), `/run/mzd/video.shm` surface, and optional H.264 flight ring.

use crate::ipc::ensure_parent_dir_no_symlink;
use crate::{DST_H, DST_W, SHM_HEADER_BYTES, SHM_MAGIC, SHM_TOTAL_BYTES, VpuError, now_us};
use std::ffi::CString;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::ptr::{self, NonNull};
use std::slice;
use std::sync::atomic::{AtomicU32, Ordering, fence};

/// RAII memory-mapped region guaranteeing `munmap` on every exit or error path.
pub struct MmapRegion {
    ptr: NonNull<u8>,
    len: usize,
}

impl MmapRegion {
    /// Map `len` bytes from `fd` at byte offset `offset` with `PROT_READ | PROT_WRITE`, `MAP_SHARED`.
    pub fn map_rw_shared(fd: RawFd, len: usize, offset: libc::off_t) -> Result<Self, VpuError> {
        if len == 0 {
            return Err(VpuError::Invalid("mmap length must be non-zero".into()));
        }
        // SAFETY: Valid `fd` and non-zero `len`; return value checked against `MAP_FAILED` and null.
        let addr = unsafe {
            libc::mmap(
                ptr::null_mut(),
                len,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_SHARED,
                fd,
                offset,
            )
        };
        if addr == libc::MAP_FAILED {
            return Err(VpuError::last_os("mmap"));
        }
        let ptr = NonNull::new(addr.cast::<u8>())
            .ok_or_else(|| VpuError::Invalid("mmap returned null pointer".into()))?;
        Ok(Self { ptr, len })
    }

    #[inline]
    pub fn len(&self) -> usize {
        self.len
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    #[inline]
    pub fn as_slice(&self) -> &[u8] {
        // SAFETY: `self.ptr` is valid for `self.len` readable bytes for `&self` lifetime.
        unsafe { slice::from_raw_parts(self.ptr.as_ptr(), self.len) }
    }

    #[inline]
    pub fn as_mut_slice(&mut self) -> &mut [u8] {
        // SAFETY: `self.ptr` is uniquely borrowed and valid for `self.len` writable bytes.
        unsafe { slice::from_raw_parts_mut(self.ptr.as_ptr(), self.len) }
    }
}

impl Drop for MmapRegion {
    fn drop(&mut self) {
        // SAFETY: `self.ptr` and `self.len` come from a successful `libc::mmap` call.
        unsafe {
            libc::munmap(self.ptr.as_ptr().cast(), self.len);
        }
    }
}

fn open_rw_shm_file(
    path: &str,
    mode: libc::mode_t,
    total_bytes: usize,
) -> Result<OwnedFd, VpuError> {
    let c_path =
        CString::new(path).map_err(|_| VpuError::Invalid(format!("interior NUL in {path}")))?;
    // SAFETY: Valid NUL-terminated path with `O_NOFOLLOW | O_CLOEXEC`.
    let raw = unsafe {
        libc::open(
            c_path.as_ptr(),
            libc::O_RDWR | libc::O_CREAT | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            libc::c_uint::from(mode),
        )
    };
    if raw < 0 {
        return Err(VpuError::last_os("open shm"));
    }
    // SAFETY: `raw >= 0` is a freshly opened unique descriptor.
    let fd = unsafe { OwnedFd::from_raw_fd(raw) };
    // SAFETY: `fd` is open and valid.
    unsafe {
        let _ = libc::fchmod(fd.as_raw_fd(), mode);
        if libc::ftruncate(fd.as_raw_fd(), total_bytes as libc::off_t) < 0 {
            return Err(VpuError::last_os("ftruncate shm"));
        }
    }
    Ok(fd)
}

/// RAII wrapper for `/run/mzd/video.shm` (`64 B` atomic header + `800x480` BGRA8888 pixels).
pub struct ShmSurface {
    map: MmapRegion,
    _fd: OwnedFd,
}

impl ShmSurface {
    pub fn open(path: &str) -> Result<Self, VpuError> {
        if !ensure_parent_dir_no_symlink(path, 0o750) {
            return Err(VpuError::Invalid(format!(
                "invalid parent directory for shm path {path}"
            )));
        }
        let fd = open_rw_shm_file(path, 0o640, SHM_TOTAL_BYTES)?;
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
    fn write_hdr(&self, word_idx: usize, val: u32) {
        debug_assert!(word_idx < SHM_HEADER_BYTES / 4);
        // SAFETY: `mmap` returns page-aligned memory (`>= 4096 B` aligned); `word_idx * 4` is
        // strictly inside the 64-byte header and properly aligned for `AtomicU32`.
        unsafe {
            let slot = &*(self.map.ptr.as_ptr().add(word_idx * 4).cast::<AtomicU32>());
            slot.store(val, Ordering::Relaxed);
        }
    }

    #[inline]
    pub fn read_hdr(&self, word_idx: usize) -> u32 {
        debug_assert!(word_idx < SHM_HEADER_BYTES / 4);
        // SAFETY: Same alignment and bounds guarantee as `write_hdr`.
        unsafe {
            let slot = &*(self.map.ptr.as_ptr().add(word_idx * 4).cast::<AtomicU32>());
            slot.load(Ordering::Relaxed)
        }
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

    #[inline]
    pub fn pixels_mut(&mut self) -> &mut [u8] {
        &mut self.map.as_mut_slice()[SHM_HEADER_BYTES..]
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
        if std::env::var_os("MZD_DISABLE_H264_RING").is_some() {
            return;
        }
        if std::env::var("MZD_ENABLE_H264_RING").ok().as_deref() != Some("1") {
            return;
        }
        let path = std::env::var("MZD_VPU_H264_RING")
            .ok()
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "/dev/shm/mzd-vpu-h264.ring".to_string());
        let _ = self.open_at(&path);
    }

    pub fn open_at(&mut self, ring_path: &str) -> Result<(), VpuError> {
        if !ensure_parent_dir_no_symlink(ring_path, 0o750) {
            return Err(VpuError::Invalid("invalid h264 ring parent dir".into()));
        }
        let fd = open_rw_shm_file(ring_path, 0o600, Self::TOTAL_BYTES)?;
        let mut map = MmapRegion::map_rw_shared(fd.as_raw_fd(), Self::TOTAL_BYTES, 0)?;
        let hdr = &mut map.as_mut_slice()[..Self::HDR_BYTES];
        hdr.fill(0);
        put_u32(hdr, 0, Self::RING_MAGIC);
        put_u32(hdr, 4, 1);
        put_u32(hdr, 8, Self::DATA_BYTES as u32);
        put_u32(hdr, 12, 0);
        put_u64(hdr, 16, 0);
        put_u64(hdr, 24, 0);
        put_u32(hdr, 32, DST_W as u32);
        put_u32(hdr, 36, DST_H as u32);
        put_u32(hdr, 40, 0);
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
