// SPDX-License-Identifier: GPL-3.0-or-later
//! RAII CODA960 V4L2 M2M device owner (`CodaDevice`), buffer allocation, and DMA-BUF export.

use crate::{DST_H, DST_W, vpu_log};
use mzd_media_sys::mmap::MmapRegion;
use mzd_media_sys::open_dev_cloexec;
use mzd_media_sys::v4l2::{
    self, V4L2_BUF_TYPE_VIDEO_CAPTURE, V4L2_BUF_TYPE_VIDEO_OUTPUT, V4L2_EVENT_SOURCE_CHANGE,
    V4L2_FIELD_NONE, V4L2_PIX_FMT_H264, V4L2_PIX_FMT_NV12, V4L2_PIX_FMT_YUV420, V4l2Capability,
    V4l2EventSubscription, V4l2Fmtdesc, V4l2Format, VIDIOC_ENUM_FMT, VIDIOC_G_FMT, VIDIOC_QBUF,
    VIDIOC_QUERYCAP, VIDIOC_S_FMT, VIDIOC_SUBSCRIBE_EVENT, export_dmabuf, query_and_mmap_buf,
    reqbufs_mmap, xioctl,
};
use std::fs;
use std::io;
use std::mem::zeroed;
use std::os::fd::{AsRawFd, OwnedFd, RawFd};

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
    pub dmabuf: OwnedFd,
    pub in_display: bool,
}

/// Negotiated CODA960 capture geometry returned by `CodaDevice::open` / `start_capture_queue`.
#[derive(Clone, Copy)]
pub struct CaptureGeom {
    pub pixfmt: CapturePixFmt,
    pub width: usize,
    pub height: usize,
    pub stride: usize,
}

/// Owns the CODA960 `/dev/videoN` descriptor, every mapped OUTPUT/CAPTURE buffer, and every
/// exported DMA-BUF FD. `Drop` guarantees `STREAMOFF`, `munmap`, and `close` in strict order.
pub struct CodaDevice {
    pub fd: OwnedFd,
    pub out_bufs: Vec<OutputBuf>,
    pub cap_bufs: Vec<CaptureBuf>,
    pub out_streaming: bool,
    pub cap_streaming: bool,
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
            ..Default::default()
        };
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
            ..Default::default()
        };
        match unsafe { xioctl(raw, VIDIOC_G_FMT, &raw mut cap_fmt) } {
            Ok(()) => {
                let pix = unsafe { cap_fmt.fmt.pix };
                geom.width = pix.width as usize;
                geom.height = pix.height as usize;
                geom.stride = pix.bytesperline as usize;
            }
            Err(e) => {
                vpu_log!("CODA G_FMT CAP failed: {e}");
                return false;
            }
        }

        let granted = match reqbufs_mmap(raw, V4L2_BUF_TYPE_VIDEO_CAPTURE, N_CAP as u32, None) {
            Ok(n) => n,
            Err(e) => {
                vpu_log!("CODA REQBUFS CAP: {e}");
                return false;
            }
        };
        if granted < 3 {
            return false;
        }
        let count = (granted as usize).min(N_CAP);
        self.cap_bufs.clear();
        self.cap_bufs.reserve(count);

        for i in 0..count {
            match alloc_and_queue_capture_buf(raw, i as u32) {
                Ok(cap_buf) => self.cap_bufs.push(cap_buf),
                Err(e) => {
                    vpu_log!("CODA capture buf {i} alloc/export/qbuf failed: {e}");
                    return false;
                }
            }
        }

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
        let Ok(fd) = open_dev_cloexec(&path, true, true) else {
            continue;
        };
        let mut cap: V4l2Capability = unsafe { zeroed() };
        if unsafe { xioctl(fd.as_raw_fd(), VIDIOC_QUERYCAP, &raw mut cap) }.is_err()
            || !cstr_bytes_to_str(&cap.driver).contains("coda")
        {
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
        ..Default::default()
    };
    out_fmt.fmt.pix.width = DST_W as u32;
    out_fmt.fmt.pix.height = DST_H as u32;
    out_fmt.fmt.pix.pixelformat = V4L2_PIX_FMT_H264;
    out_fmt.fmt.pix.field = V4L2_FIELD_NONE;
    out_fmt.fmt.pix.sizeimage = 512 * 1024;
    unsafe { xioctl(raw, VIDIOC_S_FMT, &raw mut out_fmt) }.ok()?;

    let mut cap_fmt = V4l2Format {
        type_: V4L2_BUF_TYPE_VIDEO_CAPTURE,
        ..Default::default()
    };
    cap_fmt.fmt.pix.width = DST_W as u32;
    cap_fmt.fmt.pix.height = DST_H as u32;
    cap_fmt.fmt.pix.pixelformat = V4L2_PIX_FMT_NV12;
    cap_fmt.fmt.pix.field = V4L2_FIELD_NONE;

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
    let granted = reqbufs_mmap(raw, V4L2_BUF_TYPE_VIDEO_OUTPUT, N_OUT as u32, None).ok()?;
    if granted < 2 {
        return None;
    }
    let count = (granted as usize).min(N_OUT);
    let mut bufs = Vec::with_capacity(count);
    for i in 0..count {
        let (_, map) =
            query_and_mmap_buf(raw, V4L2_BUF_TYPE_VIDEO_OUTPUT, i as u32, 0, None).ok()?;
        bufs.push(OutputBuf { map, queued: false });
    }
    Some(bufs)
}

fn alloc_and_queue_capture_buf(raw: RawFd, index: u32) -> io::Result<CaptureBuf> {
    let (mut b, map) = query_and_mmap_buf(raw, V4L2_BUF_TYPE_VIDEO_CAPTURE, index, 0, None)?;
    let dmabuf = export_dmabuf(raw, V4L2_BUF_TYPE_VIDEO_CAPTURE, index, None)?;

    // Wrap `dmabuf` in `CaptureBuf` BEFORE `VIDIOC_QBUF` so any failure automatically closes it.
    let cap_buf = CaptureBuf {
        map,
        dmabuf,
        in_display: false,
    };
    unsafe { xioctl(raw, VIDIOC_QBUF, &raw mut b) }?;
    Ok(cap_buf)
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
