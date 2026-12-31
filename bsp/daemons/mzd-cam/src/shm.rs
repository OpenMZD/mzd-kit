// SPDX-License-Identifier: GPL-3.0-or-later
//! Lock-free 2-slot ping-pong RGB565 `/run/mzd/camera.shm` writer and RAII `MmapRegion` guard.

use crate::dmabuf_ipc::downsample_rgb565_row;
use crate::pipeline::{V4L2_FIELD_SEQ_BT, V4L2_FIELD_SEQ_TB};
use crate::pixel::CamYuvLut;
use mzd_protocol::dmabuf::{
    CAM_PIXFMT_RGB565_PINGPONG, CAM_SHM_HEADER_SIZE, CAM_SHM_MAGIC, CAM_SHM_PROVIDER_MZD_CAM,
    CAM_SHM_SLOT_STRIDE_BYTES, CAM_SHM_SLOT0_OFFSET, CAM_SHM_TOTAL_BYTES,
};
use std::fs::{self, OpenOptions};
use std::io;
use std::os::fd::AsRawFd;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::Path;
use std::ptr;
use std::slice;
use std::sync::atomic::{AtomicU32, Ordering, fence};

pub const CAM_SHM_FALLBACK_W: usize = 720;
pub const CAM_SHM_FALLBACK_H: usize = 480;
pub const CAM_SHM_DEFAULT_FPS_X10: u32 = 300;
pub const CAM_SHM_SLOT1_OFFSET: usize = CAM_SHM_SLOT0_OFFSET + CAM_SHM_SLOT_STRIDE_BYTES;

pub const CAM_RG16_WIDTH: usize = 800;
pub const CAM_RG16_HEIGHT: usize = 480;
pub const CAM_MAX_WIDTH: usize = 800;
pub const CAM_MAX_HEIGHT: usize = 480;
pub const CAM_MAX_ROW_BYTES: usize = CAM_MAX_WIDTH * 2;

const HDR_W_MAGIC: usize = 0;
const HDR_W_ACTIVE: usize = 1;
const HDR_W_FRAME_SEQ: usize = 2;
const HDR_W_WIDTH: usize = 3;
const HDR_W_HEIGHT: usize = 4;
const HDR_W_FPS_X10: usize = 5;
const HDR_W_PROVIDER_KIND: usize = 6;
const HDR_W_DEMAND: usize = 7;
const HDR_W_SIG_STATE: usize = 9;
const HDR_W_ACTIVE_SLOT: usize = 10;
const HDR_W_PIXFMT: usize = 11;
const HDR_W_SLOT_STRIDE: usize = 12;
const HDR_W_CAPTURE_MODE: usize = 13;

pub const fn slot_offset(slot: u32) -> usize {
    CAM_SHM_SLOT0_OFFSET + ((slot & 1) as usize) * CAM_SHM_SLOT_STRIDE_BYTES
}

pub const fn next_slot(current_slot: u32) -> u32 {
    (current_slot & 1) ^ 1
}

pub const fn measure_fps_x10(frames: u32, elapsed_ms: u64) -> u32 {
    if frames == 0 || elapsed_ms == 0 {
        return 0;
    }
    (((frames as u64) * 10_000 + (elapsed_ms / 2)) / elapsed_ms) as u32
}

/// RAII wrapper over a `libc::mmap` region that always unmaps on `Drop`.
pub struct MmapRegion {
    ptr: *mut u8,
    len: usize,
}

impl MmapRegion {
    pub fn map_rw(fd: i32, len: usize, offset: libc::off_t) -> io::Result<Self> {
        if len == 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "mmap length must be non-zero",
            ));
        }
        let mapped = unsafe {
            libc::mmap(
                ptr::null_mut(),
                len,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_SHARED,
                fd,
                offset,
            )
        };
        if mapped == libc::MAP_FAILED {
            return Err(io::Error::last_os_error());
        }
        Ok(Self {
            ptr: mapped as *mut u8,
            len,
        })
    }

    pub const fn len(&self) -> usize {
        self.len
    }

    pub const fn is_empty(&self) -> bool {
        self.len == 0
    }

    pub const fn as_ptr(&self) -> *const u8 {
        self.ptr
    }

    pub fn as_slice(&self) -> &[u8] {
        unsafe { slice::from_raw_parts(self.ptr, self.len) }
    }

    /// Borrow a strictly bounded mutable subslice `[start .. start + len]` inside this mapping.
    pub fn subslice_mut(&mut self, start: usize, len: usize) -> Option<&mut [u8]> {
        let end = start.checked_add(len)?;
        if end > self.len {
            return None;
        }
        Some(unsafe { slice::from_raw_parts_mut(self.ptr.add(start), len) })
    }
}

impl Drop for MmapRegion {
    fn drop(&mut self) {
        if !self.ptr.is_null() && self.len > 0 {
            unsafe {
                let _ = libc::munmap(self.ptr as *mut libc::c_void, self.len);
            }
        }
    }
}

/// Ensure parent directory exists without following a symlink on the parent path.
pub fn ensure_parent_dir_safe(path: &Path) -> io::Result<()> {
    let Some(parent) = path.parent() else {
        return Ok(());
    };
    if parent.as_os_str().is_empty() || parent == Path::new("/") {
        return Ok(());
    }
    match fs::symlink_metadata(parent) {
        Ok(meta) if meta.file_type().is_dir() => Ok(()),
        Ok(_) => Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("parent {} is not a real directory", parent.display()),
        )),
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            fs::create_dir_all(parent)?;
            let _ = fs::set_permissions(parent, fs::Permissions::from_mode(0o750));
            Ok(())
        }
        Err(e) => Err(e),
    }
}

/// Publish header fields for an inactive ping-pong slot into a 16-word atomic header array.
pub fn publish_header_words(
    words: &[AtomicU32; 16],
    slot: u32,
    width: u32,
    height: u32,
    fps_x10: u32,
    sig_state: u32,
    seq: &mut u32,
) {
    *seq = seq.wrapping_add(1);
    let effective_fps = if fps_x10 != 0 {
        fps_x10
    } else {
        CAM_SHM_DEFAULT_FPS_X10
    };
    words[HDR_W_MAGIC].store(CAM_SHM_MAGIC, Ordering::Relaxed);
    words[HDR_W_WIDTH].store(width, Ordering::Relaxed);
    words[HDR_W_HEIGHT].store(height, Ordering::Relaxed);
    words[HDR_W_FPS_X10].store(effective_fps, Ordering::Relaxed);
    words[HDR_W_PROVIDER_KIND].store(CAM_SHM_PROVIDER_MZD_CAM, Ordering::Relaxed);
    words[HDR_W_SIG_STATE].store(sig_state, Ordering::Relaxed);
    words[HDR_W_ACTIVE_SLOT].store(slot & 1, Ordering::Relaxed);
    words[HDR_W_PIXFMT].store(CAM_PIXFMT_RGB565_PINGPONG, Ordering::Relaxed);
    words[HDR_W_SLOT_STRIDE].store(CAM_SHM_SLOT_STRIDE_BYTES as u32, Ordering::Relaxed);
    // ARMv7 SMP publish barrier: pixel slot writes and metadata MUST be globally visible before
    // either `frame_seq` or `active = 1` becomes observable to readers.
    fence(Ordering::Release);
    words[HDR_W_FRAME_SEQ].store(*seq, Ordering::Release);
    words[HDR_W_ACTIVE].store(1, Ordering::Release);
}

/// Publish a slot directly inside a byte-backed SHM buffer (used by host unit tests).
pub fn publish_slot_in_buffer(
    buf: &mut [u8],
    slot: u32,
    width: u32,
    height: u32,
    fps_x10: u32,
    sig_state: u32,
    seq: &mut u32,
) {
    assert!(buf.len() >= CAM_SHM_HEADER_SIZE);
    assert!((buf.as_ptr() as usize).is_multiple_of(align_of::<AtomicU32>()));
    let words: &[AtomicU32; 16] = unsafe { &*(buf.as_ptr() as *const [AtomicU32; 16]) };
    publish_header_words(words, slot, width, height, fps_x10, sig_state, seq);
}

/// Preallocated L1-cached row buffers reused across frames (zero per-frame heap allocations).
pub struct ShmScratchRows {
    pub line_bytes: [u8; CAM_MAX_ROW_BYTES],
    pub line_u16: [u16; CAM_MAX_WIDTH],
    pub rgb565_row: [u16; CAM_MAX_WIDTH],
}

impl ShmScratchRows {
    pub const fn new() -> Self {
        Self {
            line_bytes: [0; CAM_MAX_ROW_BYTES],
            line_u16: [0; CAM_MAX_WIDTH],
            rgb565_row: [0; CAM_MAX_WIDTH],
        }
    }
}

impl Default for ShmScratchRows {
    fn default() -> Self {
        Self::new()
    }
}

/// Parameters describing how to copy/convert one captured V4L2 frame into a ping-pong SHM slot.
#[derive(Clone, Copy, Debug)]
pub struct ShmFrameFormat {
    pub src_w: usize,
    pub src_h: usize,
    pub bpl: usize,
    pub shm_out_w: usize,
    pub field: u32,
    pub rg16_capture: bool,
    pub is_yuyv: bool,
}

#[derive(Clone, Copy, Debug)]
pub struct ShmPublishMeta {
    pub slot: u32,
    pub fps_x10: u32,
    pub sig_state: u32,
}

/// RAII writer for `/run/mzd/camera.shm` (`1,388,544` bytes).
pub struct CamShmMap {
    region: MmapRegion,
}

impl CamShmMap {
    /// Open or create `path` without `O_TRUNC` (preserving live `demand`), expand to
    /// `CAM_SHM_TOTAL_BYTES`, and map RW.
    pub fn open_or_create(path: &Path) -> io::Result<Self> {
        ensure_parent_dir_safe(path)?;
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
            .mode(0o640)
            .open(path)?;
        unsafe {
            let _ = libc::fchmod(file.as_raw_fd(), 0o640);
        }
        let meta = file.metadata()?;
        if !meta.file_type().is_file() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "camera.shm is not a regular file",
            ));
        }
        if meta.len() < CAM_SHM_TOTAL_BYTES as u64 {
            file.set_len(CAM_SHM_TOTAL_BYTES as u64)?;
        }
        let shm = Self {
            region: MmapRegion::map_rw(file.as_raw_fd(), CAM_SHM_TOTAL_BYTES, 0)?,
        };
        shm.set_capture_mode(0);
        Ok(shm)
    }

    fn header_words(&self) -> &[AtomicU32; 16] {
        unsafe { &*(self.region.as_ptr() as *const [AtomicU32; 16]) }
    }

    pub fn init_metadata(&self, width: u32, height: u32, fps_x10: u32, sig_state: u32) {
        let w = self.header_words();
        w[HDR_W_MAGIC].store(CAM_SHM_MAGIC, Ordering::Relaxed);
        w[HDR_W_ACTIVE].store(0, Ordering::Relaxed);
        w[HDR_W_WIDTH].store(width, Ordering::Relaxed);
        w[HDR_W_HEIGHT].store(height, Ordering::Relaxed);
        w[HDR_W_FPS_X10].store(fps_x10, Ordering::Relaxed);
        w[HDR_W_PROVIDER_KIND].store(CAM_SHM_PROVIDER_MZD_CAM, Ordering::Relaxed);
        w[HDR_W_SIG_STATE].store(sig_state, Ordering::Relaxed);
        w[HDR_W_ACTIVE_SLOT].store(0, Ordering::Relaxed);
        w[HDR_W_PIXFMT].store(CAM_PIXFMT_RGB565_PINGPONG, Ordering::Relaxed);
        w[HDR_W_SLOT_STRIDE].store(CAM_SHM_SLOT_STRIDE_BYTES as u32, Ordering::Relaxed);
        fence(Ordering::SeqCst);
    }

    pub fn demand(&self) -> u32 {
        self.header_words()[HDR_W_DEMAND].load(Ordering::Acquire)
    }

    pub fn set_capture_mode(&self, mode: u32) {
        self.header_words()[HDR_W_CAPTURE_MODE].store(mode, Ordering::Release);
    }

    pub fn set_signal_state(&self, sig_state: u32) {
        self.header_words()[HDR_W_SIG_STATE].store(sig_state, Ordering::Release);
        fence(Ordering::SeqCst);
    }

    pub fn set_inactive_and_signal(&self, sig_state: u32) {
        let w = self.header_words();
        w[HDR_W_ACTIVE].store(0, Ordering::Relaxed);
        w[HDR_W_SIG_STATE].store(sig_state, Ordering::Relaxed);
        fence(Ordering::SeqCst);
    }

    /// Write one captured frame into `meta.slot` using caller-owned L1 row buffers (zero allocs).
    ///
    /// Validates all geometry and buffer bounds up front and borrows strictly the inactive pixel
    /// slot slice (never aliasing the `0..64` header concurrently accessed by `mzdd`). Returns
    /// `false` without writing if geometry or source length is invalid.
    pub fn write_and_publish_frame(
        &mut self,
        src: &[u8],
        fmt: ShmFrameFormat,
        yuv_lut: &CamYuvLut,
        scratch: &mut ShmScratchRows,
        meta: ShmPublishMeta,
        seq: &mut u32,
    ) -> bool {
        let Some(row_bytes) = fmt.src_w.checked_mul(2) else {
            return false;
        };
        let Some(out_row_bytes) = fmt.shm_out_w.checked_mul(2) else {
            return false;
        };
        let Some(src_min_bytes) = fmt.bpl.checked_mul(fmt.src_h) else {
            return false;
        };
        let Some(dst_frame_bytes) = out_row_bytes.checked_mul(fmt.src_h) else {
            return false;
        };
        if fmt.src_w == 0
            || fmt.src_h == 0
            || fmt.shm_out_w == 0
            || fmt.src_w > CAM_MAX_WIDTH
            || fmt.shm_out_w > CAM_MAX_WIDTH
            || fmt.bpl < row_bytes
            || src.len() < src_min_bytes
            || dst_frame_bytes > CAM_SHM_SLOT_STRIDE_BYTES
        {
            return false;
        }

        let half_h = fmt.src_h / 2;
        let slot_base = slot_offset(meta.slot);
        let Some(slot_bytes) = self
            .region
            .subslice_mut(slot_base, CAM_SHM_SLOT_STRIDE_BYTES)
        else {
            return false;
        };

        for dy in 0..fmt.src_h {
            let sy = match fmt.field {
                V4L2_FIELD_SEQ_TB => {
                    if (dy & 1) != 0 {
                        half_h + (dy >> 1)
                    } else {
                        dy >> 1
                    }
                }
                V4L2_FIELD_SEQ_BT => {
                    if (dy & 1) != 0 {
                        dy >> 1
                    } else {
                        half_h + (dy >> 1)
                    }
                }
                _ => dy,
            }
            .min(fmt.src_h - 1);

            let line_buf = &mut scratch.line_bytes[..row_bytes];
            line_buf.copy_from_slice(&src[sy * fmt.bpl..sy * fmt.bpl + row_bytes]);
            if fmt.rg16_capture {
                let (pairs, _) = line_buf.as_chunks::<2>();
                for (dst_px, &pair) in scratch.line_u16[..fmt.src_w].iter_mut().zip(pairs) {
                    *dst_px = u16::from_ne_bytes(pair);
                }
                downsample_rgb565_row(
                    &scratch.line_u16[..fmt.src_w],
                    &mut scratch.rgb565_row[..fmt.shm_out_w],
                );
            } else {
                yuv_lut.convert_yuv422_row_to_rgb565(
                    line_buf,
                    &mut scratch.rgb565_row[..fmt.shm_out_w],
                    fmt.is_yuyv,
                );
            }
            let dst_off = dy * out_row_bytes;
            let (dst_pairs, _) = slot_bytes[dst_off..dst_off + out_row_bytes].as_chunks_mut::<2>();
            for (dst_pair, &px) in dst_pairs
                .iter_mut()
                .zip(&scratch.rgb565_row[..fmt.shm_out_w])
            {
                *dst_pair = px.to_ne_bytes();
            }
        }
        publish_header_words(
            self.header_words(),
            meta.slot,
            fmt.shm_out_w as u32,
            fmt.src_h as u32,
            meta.fps_x10,
            meta.sig_state,
            seq,
        );
        true
    }
}

impl Drop for CamShmMap {
    fn drop(&mut self) {
        self.set_capture_mode(0);
    }
}
