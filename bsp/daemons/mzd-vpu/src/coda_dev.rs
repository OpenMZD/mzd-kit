// SPDX-License-Identifier: GPL-3.0-or-later
//! RAII CODA960 V4L2 M2M device owner (`CodaDevice`), buffer allocation, and DMA-BUF export.

use crate::mmap::MmapRegion;
use crate::v4l2::{
    self, V4L2_BUF_TYPE_VIDEO_CAPTURE, V4L2_BUF_TYPE_VIDEO_OUTPUT, V4L2_EVENT_SOURCE_CHANGE,
    V4L2_FIELD_NONE, V4L2_MEMORY_MMAP, V4L2_PIX_FMT_H264, V4L2_PIX_FMT_NV12, V4L2_PIX_FMT_YUV420,
    V4l2Buffer, V4l2Capability, V4l2EventSubscription, V4l2Exportbuffer, V4l2Fmtdesc, V4l2Format,
    V4l2Requestbuffers, VIDIOC_ENUM_FMT, VIDIOC_EXPBUF, VIDIOC_G_FMT, VIDIOC_QBUF, VIDIOC_QUERYBUF,
    VIDIOC_QUERYCAP, VIDIOC_REQBUFS, VIDIOC_S_FMT, VIDIOC_SUBSCRIBE_EVENT, xioctl,
};
use crate::{DST_H, DST_W, vpu_log};
use std::ffi::CString;
use std::fs;
use std::io;
use std::mem::zeroed;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};

pub const N_OUT: usize = 4;
pub const N_CAP: usize = 8;

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum CapturePixFmt {
    Nv12,
    Yu12,
}

impl CapturePixFmt {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Nv12 => "NV12",
            Self::Yu12 => "YU12",
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum ZeroLagMode {
    UserspaceFiller,
    KernelFiller,
}

pub struct OutputBuf {
    pub map: MmapRegion,
    pub queued: bool,
}

pub struct CaptureBuf {
    pub map: MmapRegion,
    pub dmabuf: Option<OwnedFd>,
    pub in_display: bool,
}

/// Negotiated CODA960 capture geometry returned by `open_coda_device` / `start_capture_queue`.
#[derive(Clone, Copy)]
pub struct CaptureGeom {
    pub pixfmt: CapturePixFmt,
    pub width: usize,
    pub height: usize,
    pub stride: usize,
}

/// Owns the CODA960 `/dev/videoN` descriptor, every mapped OUTPUT/CAPTURE buffer, and every
/// exported DMA-BUF FD. `Drop` guarantees `STREAMOFF`, `munmap`, and `close` in strict kernel order.
pub struct CodaDevice {
    pub fd: OwnedFd,
    pub out_bufs: Vec<OutputBuf>,
    pub cap_bufs: Vec<CaptureBuf>,
    pub out_streaming: bool,
    pub cap_streaming: bool,
    pub cap_expbuf_ok: bool,
}

impl Drop for CodaDevice {
    fn drop(&mut self) {
        let raw = self.fd.as_raw_fd();
        let _ = v4l2::stream_off(raw, V4L2_BUF_TYPE_VIDEO_OUTPUT);
        let _ = v4l2::stream_off(raw, V4L2_BUF_TYPE_VIDEO_CAPTURE);
        // Unmap every V4L2 buffer and close every exported DMABUF BEFORE closing `/dev/videoN`.
        self.out_bufs.clear();
        self.cap_bufs.clear();
    }
}

impl CodaDevice {
    /// Discover `/dev/videoN` (CODA960), configure H.264 OUTPUT + NV12/YU12 CAPTURE, mmap OUTPUT
    /// buffers, and subscribe to `V4L2_EVENT_SOURCE_CHANGE`.
    pub fn open() -> Option<(Self, CaptureGeom, ZeroLagMode)> {
        let fd = find_coda_h264_dev()?;
        let raw = fd.as_raw_fd();
        let geom = configure_coda_formats(raw)?;
        let out_bufs = alloc_output_buffers(raw)?;

        let mut sub = V4l2EventSubscription {
            type_: V4L2_EVENT_SOURCE_CHANGE,
            ..V4l2EventSubscription::default()
        };
        // SAFETY: `VIDIOC_SUBSCRIBE_EVENT` takes `*mut V4l2EventSubscription`.
        if let Err(e) = unsafe { xioctl(raw, VIDIOC_SUBSCRIBE_EVENT, &raw mut sub) } {
            vpu_log!("CODA SUBSCRIBE_EVENT SOURCE_CHANGE: {e}");
        }

        let zero_lag = detect_kernel_zero_lag();
        let out_len = out_bufs.first().map_or(0, |b| b.map.len());
        vpu_log!(
            "CODA960_VPU_READY: out=H264 out_len={out_len} cap={} {}x{} stride={} async=1 zero_lag={}",
            geom.pixfmt.as_str(),
            geom.width,
            geom.height,
            geom.stride,
            usize::from(zero_lag == ZeroLagMode::KernelFiller)
        );
        Some((
            Self {
                fd,
                out_bufs,
                cap_bufs: Vec::new(),
                out_streaming: false,
                cap_streaming: false,
                cap_expbuf_ok: false,
            },
            geom,
            zero_lag,
        ))
    }

    /// Query post-SEQ_INIT capture format, allocate/mmap/export/queue CAPTURE buffers, and STREAMON.
    pub fn start_capture_queue(&mut self, geom: &mut CaptureGeom) -> bool {
        let raw = self.fd.as_raw_fd();
        let mut cap_fmt = V4l2Format {
            type_: V4L2_BUF_TYPE_VIDEO_CAPTURE,
            ..V4l2Format::default()
        };
        // SAFETY: `VIDIOC_G_FMT` takes `*mut V4l2Format`; `fmt.pix` is active for `VIDEO_CAPTURE`.
        if unsafe { xioctl(raw, VIDIOC_G_FMT, &raw mut cap_fmt) }.is_ok() {
            let pix = unsafe { cap_fmt.fmt.pix };
            geom.width = pix.width as usize;
            geom.height = pix.height as usize;
            geom.stride = pix.bytesperline as usize;
        }

        let mut req = V4l2Requestbuffers {
            count: N_CAP as u32,
            type_: V4L2_BUF_TYPE_VIDEO_CAPTURE,
            memory: V4L2_MEMORY_MMAP,
            ..V4l2Requestbuffers::default()
        };
        // SAFETY: `VIDIOC_REQBUFS` takes `*mut V4l2Requestbuffers`.
        if let Err(e) = unsafe { xioctl(raw, VIDIOC_REQBUFS, &raw mut req) } {
            vpu_log!("CODA REQBUFS CAP: {e}");
            return false;
        }
        if req.count < 3 {
            return false;
        }
        let count = (req.count as usize).min(N_CAP);
        self.cap_bufs.clear();
        self.cap_bufs.reserve(count);

        let mut all_expbuf_ok = true;
        for i in 0..count {
            let Ok((cap_buf, exp_ok)) = alloc_and_queue_capture_buf(raw, i as u32) else {
                return false;
            };
            all_expbuf_ok &= exp_ok;
            self.cap_bufs.push(cap_buf);
        }
        self.cap_expbuf_ok = all_expbuf_ok;

        if let Err(e) = v4l2::stream_on(raw, V4L2_BUF_TYPE_VIDEO_CAPTURE) {
            vpu_log!("CODA STREAMON CAP: {e}");
            return false;
        }
        self.cap_streaming = true;
        true
    }
}

fn cstr_bytes_to_str(bytes: &[u8]) -> &str {
    let end = bytes.iter().position(|&b| b == 0).unwrap_or(bytes.len());
    std::str::from_utf8(&bytes[..end]).unwrap_or("")
}

fn find_coda_h264_dev() -> Option<OwnedFd> {
    for idx in 0..24 {
        let path = format!("/dev/video{idx}");
        let Ok(c_path) = CString::new(path.as_str()) else {
            continue;
        };
        // SAFETY: Valid NUL-terminated `/dev/videoN` path with `O_NONBLOCK | O_CLOEXEC`.
        let raw = unsafe {
            libc::open(
                c_path.as_ptr(),
                libc::O_RDWR | libc::O_NONBLOCK | libc::O_CLOEXEC,
            )
        };
        if raw < 0 {
            continue;
        }
        // SAFETY: `raw >= 0` is a freshly opened unique descriptor.
        let fd = unsafe { OwnedFd::from_raw_fd(raw) };
        let mut cap: V4l2Capability = unsafe { zeroed() };
        if unsafe { xioctl(fd.as_raw_fd(), VIDIOC_QUERYCAP, &raw mut cap) }.is_err() {
            continue;
        }
        if !cstr_bytes_to_str(&cap.driver).contains("coda") {
            continue;
        }
        if has_v4l2_fmt(
            fd.as_raw_fd(),
            V4L2_BUF_TYPE_VIDEO_OUTPUT,
            V4L2_PIX_FMT_H264,
        ) && has_v4l2_fmt(
            fd.as_raw_fd(),
            V4L2_BUF_TYPE_VIDEO_CAPTURE,
            V4L2_PIX_FMT_YUV420,
        ) {
            vpu_log!(
                "CODA960_VPU_FOUND: {path} ({})",
                cstr_bytes_to_str(&cap.card)
            );
            return Some(fd);
        }
    }
    None
}

fn has_v4l2_fmt(fd: RawFd, buf_type: u32, target_fourcc: u32) -> bool {
    for i in 0..16u32 {
        let mut desc: V4l2Fmtdesc = unsafe { zeroed() };
        desc.index = i;
        desc.type_ = buf_type;
        // SAFETY: `VIDIOC_ENUM_FMT` takes `*mut V4l2Fmtdesc`.
        if unsafe { xioctl(fd, VIDIOC_ENUM_FMT, &raw mut desc) }.is_err() {
            break;
        }
        if desc.pixelformat == target_fourcc {
            return true;
        }
    }
    false
}

fn configure_coda_formats(raw: RawFd) -> Option<CaptureGeom> {
    let mut out_fmt = V4l2Format {
        type_: V4L2_BUF_TYPE_VIDEO_OUTPUT,
        ..V4l2Format::default()
    };
    out_fmt.fmt.pix.width = DST_W as u32;
    out_fmt.fmt.pix.height = DST_H as u32;
    out_fmt.fmt.pix.pixelformat = V4L2_PIX_FMT_H264;
    out_fmt.fmt.pix.field = V4L2_FIELD_NONE;
    out_fmt.fmt.pix.sizeimage = 512 * 1024;
    // SAFETY: `VIDIOC_S_FMT` takes `*mut V4l2Format`.
    unsafe { xioctl(raw, VIDIOC_S_FMT, &raw mut out_fmt) }.ok()?;

    let mut cap_fmt = V4l2Format {
        type_: V4L2_BUF_TYPE_VIDEO_CAPTURE,
        ..V4l2Format::default()
    };
    cap_fmt.fmt.pix.width = DST_W as u32;
    cap_fmt.fmt.pix.height = DST_H as u32;
    cap_fmt.fmt.pix.pixelformat = V4L2_PIX_FMT_NV12;
    cap_fmt.fmt.pix.field = V4L2_FIELD_NONE;

    // SAFETY: `VIDIOC_S_FMT` takes `*mut V4l2Format`; `fmt.pix` is active for `VIDEO_CAPTURE`.
    let pixfmt = if unsafe { xioctl(raw, VIDIOC_S_FMT, &raw mut cap_fmt) }.is_ok()
        && unsafe { cap_fmt.fmt.pix.pixelformat } == V4L2_PIX_FMT_NV12
    {
        CapturePixFmt::Nv12
    } else {
        cap_fmt.fmt.pix.pixelformat = V4L2_PIX_FMT_YUV420;
        unsafe { xioctl(raw, VIDIOC_S_FMT, &raw mut cap_fmt) }.ok()?;
        CapturePixFmt::Yu12
    };
    let pix = unsafe { cap_fmt.fmt.pix };
    Some(CaptureGeom {
        pixfmt,
        width: pix.width as usize,
        height: pix.height as usize,
        stride: pix.bytesperline as usize,
    })
}

fn alloc_output_buffers(raw: RawFd) -> Option<Vec<OutputBuf>> {
    let mut req = V4l2Requestbuffers {
        count: N_OUT as u32,
        type_: V4L2_BUF_TYPE_VIDEO_OUTPUT,
        memory: V4L2_MEMORY_MMAP,
        ..V4l2Requestbuffers::default()
    };
    // SAFETY: `VIDIOC_REQBUFS` takes `*mut V4l2Requestbuffers`.
    unsafe { xioctl(raw, VIDIOC_REQBUFS, &raw mut req) }.ok()?;
    if req.count < 2 {
        return None;
    }
    let count = (req.count as usize).min(N_OUT);
    let mut bufs = Vec::with_capacity(count);
    for i in 0..count {
        let mut b = V4l2Buffer {
            type_: V4L2_BUF_TYPE_VIDEO_OUTPUT,
            memory: V4L2_MEMORY_MMAP,
            index: i as u32,
            ..V4l2Buffer::default()
        };
        // SAFETY: `VIDIOC_QUERYBUF` takes `*mut V4l2Buffer`.
        unsafe { xioctl(raw, VIDIOC_QUERYBUF, &raw mut b) }.ok()?;
        let offset = unsafe { b.m.offset };
        let map = MmapRegion::map_rw_shared(raw, b.length as usize, offset as libc::off_t).ok()?;
        bufs.push(OutputBuf { map, queued: false });
    }
    Some(bufs)
}

fn alloc_and_queue_capture_buf(raw: RawFd, index: u32) -> io::Result<(CaptureBuf, bool)> {
    let mut b = V4l2Buffer {
        type_: V4L2_BUF_TYPE_VIDEO_CAPTURE,
        memory: V4L2_MEMORY_MMAP,
        index,
        ..V4l2Buffer::default()
    };
    // SAFETY: `VIDIOC_QUERYBUF` takes `*mut V4l2Buffer`.
    unsafe { xioctl(raw, VIDIOC_QUERYBUF, &raw mut b) }?;
    let offset = unsafe { b.m.offset };
    let map = MmapRegion::map_rw_shared(raw, b.length as usize, offset as libc::off_t)
        .map_err(|e| io::Error::other(e.to_string()))?;

    let mut exp = V4l2Exportbuffer {
        type_: V4L2_BUF_TYPE_VIDEO_CAPTURE,
        index,
        plane: 0,
        flags: (libc::O_RDWR | libc::O_CLOEXEC) as u32,
        ..V4l2Exportbuffer::default()
    };
    // SAFETY: `VIDIOC_EXPBUF` takes `*mut V4l2Exportbuffer`; returned `exp.fd >= 0` is a new fd.
    let dmabuf = if unsafe { xioctl(raw, VIDIOC_EXPBUF, &raw mut exp) }.is_ok() && exp.fd >= 0 {
        Some(unsafe { OwnedFd::from_raw_fd(exp.fd) })
    } else {
        None
    };
    let exp_ok = dmabuf.is_some();

    // Wrap `dmabuf` in `CaptureBuf` BEFORE `VIDIOC_QBUF` so any failure automatically closes it.
    let cap_buf = CaptureBuf {
        map,
        dmabuf,
        in_display: false,
    };
    // SAFETY: `VIDIOC_QBUF` takes `*mut V4l2Buffer`.
    unsafe { xioctl(raw, VIDIOC_QBUF, &raw mut b) }?;
    Ok((cap_buf, exp_ok))
}

fn detect_kernel_zero_lag() -> ZeroLagMode {
    if fs::read("/sys/module/coda_vpu/parameters/disable_reorder")
        .ok()
        .and_then(|b| b.first().copied())
        == Some(b'1')
    {
        ZeroLagMode::KernelFiller
    } else {
        ZeroLagMode::UserspaceFiller
    }
}
