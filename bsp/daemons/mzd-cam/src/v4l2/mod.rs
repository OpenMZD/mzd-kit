// SPDX-License-Identifier: GPL-3.0-or-later
//! RAII Linux V4L2 video capture session (`V4l2BufferPool`), format negotiation, MMAP, and EXPBUF.

pub mod subdev;

pub(crate) use subdev::cam_log;
pub use subdev::{
    Adv7182I2c, apply_env_no_vdic_override, configure_vdic_high_motion, mono_ms,
    query_prpvf_sink_field, trigger_vdic_weave_fallback,
};

use crate::dmabuf_ipc::{CAM_DMABUF_MAX_BUFS, CAM_DMABUF_MIN_V4L2_QUEUED};
use crate::pipeline::{CamPipelineConfig, capture_field_ok};
use crate::resync::drain_events_nonblocking;
use crate::shm::{
    CAM_MAX_HEIGHT, CAM_MAX_ROW_BYTES, CAM_MAX_WIDTH, CAM_RG16_HEIGHT, CAM_RG16_WIDTH,
    CAM_SHM_FALLBACK_W, MmapRegion, ShmFrameFormat,
};
use crate::v4l2::subdev::{
    configure_adv_fast_switch, configure_fim, open_dev_cloexec, set_prpvf_src_pad,
};
use crate::v4l2_sys::{
    MEDIA_BUS_FMT_ARGB8888_1X32, MEDIA_BUS_FMT_AYUV8_1X32, V4L2_BUF_TYPE_VIDEO_CAPTURE,
    V4L2_EVENT_IMX_FIM_ERR, V4L2_MEMORY_MMAP, V4L2_PIX_FMT_RGB565, V4L2_PIX_FMT_UYVY,
    V4L2_PIX_FMT_YUYV, V4L2_STD_NTSC, V4l2Buffer, V4l2Event, V4l2ExportBuffer, V4l2Format,
    V4l2PixFormat, V4l2RequestBuffers, VIDIOC_DQBUF, VIDIOC_DQEVENT, VIDIOC_EXPBUF, VIDIOC_G_FMT,
    VIDIOC_QBUF, VIDIOC_QUERYBUF, VIDIOC_REQBUFS, VIDIOC_S_FMT, VIDIOC_S_STD, VIDIOC_STREAMOFF,
    VIDIOC_STREAMON, xioctl_ptr,
};
use mzd_protocol::dmabuf::CAM_SHM_SLOT_STRIDE_BYTES;
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::sync::atomic::{AtomicBool, Ordering};

const REQ_SRC_W: u32 = 720;
const REQ_SRC_H: u32 = 480;

/// Negotiated V4L2 capture geometry and pixel format.
#[derive(Clone, Copy, Debug)]
pub struct CaptureGeometry {
    pub src_w: usize,
    pub src_h: usize,
    pub bpl: usize,
    pub sizeimage: u32,
    pub pixfmt: u32,
    pub field: u32,
    pub shm_out_w: usize,
    pub min_frame_bytes: usize,
    pub rg16_capture: bool,
    pub is_yuyv: bool,
}

impl CaptureGeometry {
    pub const fn shm_frame_format(&self) -> ShmFrameFormat {
        ShmFrameFormat {
            src_w: self.src_w,
            src_h: self.src_h,
            bpl: self.bpl,
            shm_out_w: self.shm_out_w,
            field: self.field,
            rg16_capture: self.rg16_capture,
            is_yuyv: self.is_yuyv,
        }
    }
}

/// RAII V4L2 capture session owning `/dev/video6`, all `MmapRegion`s, and all DMA-BUF `OwnedFd`s.
///
/// Field declaration order guarantees teardown order after `Drop::drop` issues `VIDIOC_STREAMOFF`:
/// exported DMA-BUF FDs close first, V4L2 MMAP regions unmap next, and `/dev/video6` closes last.
pub struct V4l2BufferPool {
    pub geom: CaptureGeometry,
    pub fim_enabled: bool,
    pub dmabuf_fds: Vec<OwnedFd>,
    pub bufs: Vec<MmapRegion>,
    fd: OwnedFd,
    streaming: bool,
}

impl V4l2BufferPool {
    pub fn open_and_setup(
        dev: &str,
        pipe: &CamPipelineConfig,
        no_dmabuf: bool,
        stop: &AtomicBool,
    ) -> Result<Self, &'static str> {
        let fd = open_dev_cloexec(dev, true, true).map_err(|e| {
            cam_log!("V4L2_CAM_ERR: open({dev}) failed: {e}");
            "capture_open_failed"
        })?;
        let (fmt, rg16_capture) =
            negotiate_capture_format(fd.as_raw_fd(), dev, pipe, no_dmabuf, stop)?;
        let pix = unsafe { fmt.fmt.pix };
        let fcc = pix.pixelformat.to_le_bytes();
        cam_log!(
            "V4L2_CAM_FMT: dev={dev} {}x{} bpl={} sizeimage={} field={} fmt={}{}{}{} rg16={} deint={}",
            pix.width,
            pix.height,
            pix.bytesperline,
            pix.sizeimage,
            pix.field,
            fcc[0] as char,
            fcc[1] as char,
            fcc[2] as char,
            fcc[3] as char,
            u8::from(rg16_capture),
            pipe.mode_name
        );

        if !capture_field_ok(pipe.mode, pix.field) {
            cam_log!(
                "V4L2_CAM_ERR: incompatible VDIC capture field={}",
                pix.field
            );
            return Err("incompatible_field");
        }
        let geom = validate_geometry(pix, rg16_capture)?;
        configure_adv_fast_switch(fd.as_raw_fd(), stop);
        let fim_enabled = configure_fim(fd.as_raw_fd(), stop);

        let mut req = V4l2RequestBuffers {
            count: pipe.num_mmap_bufs,
            type_: V4L2_BUF_TYPE_VIDEO_CAPTURE,
            memory: V4L2_MEMORY_MMAP,
            ..Default::default()
        };
        if let Err(e) = unsafe { xioctl_ptr(fd.as_raw_fd(), VIDIOC_REQBUFS, &mut req, stop) } {
            cam_log!(
                "V4L2_CAM_ERR: VIDIOC_REQBUFS({}) failed: {e}",
                pipe.num_mmap_bufs
            );
            return Err("reqbufs_failed");
        }
        if req.count == 0 {
            cam_log!("V4L2_CAM_ERR: VIDIOC_REQBUFS returned 0");
            return Err("reqbufs_failed");
        }
        let nbufs = (req.count as usize).min(CAM_DMABUF_MAX_BUFS);
        let (bufs, dmabuf_fds) = map_and_export_buffers(fd.as_raw_fd(), nbufs, &geom, stop)?;
        Ok(Self {
            fd,
            geom,
            fim_enabled,
            bufs,
            dmabuf_fds,
            streaming: false,
        })
    }

    pub fn raw_fd(&self) -> RawFd {
        self.fd.as_raw_fd()
    }

    pub fn nbufs(&self) -> u32 {
        self.bufs.len() as u32
    }

    pub fn dmabuf_ready(&self) -> bool {
        !self.dmabuf_fds.is_empty() && self.dmabuf_fds.len() == self.bufs.len()
    }

    pub const fn is_streaming(&self) -> bool {
        self.streaming
    }

    pub fn qbuf(&self, idx: u32, stop: &AtomicBool) -> io::Result<()> {
        let mut b = V4l2Buffer {
            type_: V4L2_BUF_TYPE_VIDEO_CAPTURE,
            memory: V4L2_MEMORY_MMAP,
            index: idx,
            ..Default::default()
        };
        unsafe { xioctl_ptr(self.fd.as_raw_fd(), VIDIOC_QBUF, &mut b, stop) }
    }

    pub fn qbuf_all(&self, stop: &AtomicBool) -> io::Result<()> {
        for i in 0..self.nbufs() {
            self.qbuf(i, stop)?;
        }
        Ok(())
    }

    pub fn dqbuf(&self, stop: &AtomicBool) -> io::Result<V4l2Buffer> {
        let mut b = V4l2Buffer {
            type_: V4L2_BUF_TYPE_VIDEO_CAPTURE,
            memory: V4L2_MEMORY_MMAP,
            ..Default::default()
        };
        unsafe { xioctl_ptr(self.fd.as_raw_fd(), VIDIOC_DQBUF, &mut b, stop) }?;
        Ok(b)
    }

    pub fn stream_on(&mut self, stop: &AtomicBool) -> io::Result<()> {
        let mut ty = V4L2_BUF_TYPE_VIDEO_CAPTURE as i32;
        unsafe { xioctl_ptr(self.fd.as_raw_fd(), VIDIOC_STREAMON, &mut ty, stop) }?;
        self.streaming = true;
        Ok(())
    }

    pub fn stream_off(&mut self, stop: &AtomicBool) -> io::Result<()> {
        let mut ty = V4L2_BUF_TYPE_VIDEO_CAPTURE as i32;
        let res = unsafe { xioctl_ptr(self.fd.as_raw_fd(), VIDIOC_STREAMOFF, &mut ty, stop) };
        if res.is_ok() {
            self.streaming = false;
        }
        res
    }

    pub fn restart_stream(&mut self, reason: &str, stop: &AtomicBool) -> io::Result<()> {
        cam_log!(
            "V4L2_CAM_RESYNC: reason={reason} (VIDIOC_STREAMOFF -> re-QBUF -> VIDIOC_STREAMON)"
        );
        self.stream_off(stop).inspect_err(|e| {
            cam_log!("V4L2_CAM_ERR: resync VIDIOC_STREAMOFF failed: {e}");
        })?;
        self.qbuf_all(stop)?;
        self.stream_on(stop)?;
        let _ = self.drain_fim_events(stop);
        Ok(())
    }

    pub fn drain_fim_events(&self, stop: &AtomicBool) -> bool {
        let raw_fd = self.fd.as_raw_fd();
        drain_events_nonblocking(
            || {
                let mut pfd = libc::pollfd {
                    fd: raw_fd,
                    events: libc::POLLPRI,
                    revents: 0,
                };
                loop {
                    let rc = unsafe { libc::poll(&mut pfd, 1, 0) };
                    if rc < 0
                        && io::Error::last_os_error().raw_os_error() == Some(libc::EINTR)
                        && !stop.load(Ordering::Relaxed)
                    {
                        continue;
                    }
                    return rc > 0 && (pfd.revents & libc::POLLPRI) != 0;
                }
            },
            || {
                let mut ev = V4l2Event::default();
                unsafe { xioctl_ptr(raw_fd, VIDIOC_DQEVENT, &mut ev, stop) }
                    .ok()
                    .map(|()| (ev.type_, ev.pending))
            },
            V4L2_EVENT_IMX_FIM_ERR,
        )
    }
}

impl Drop for V4l2BufferPool {
    fn drop(&mut self) {
        if self.streaming {
            let mut ty = V4L2_BUF_TYPE_VIDEO_CAPTURE as i32;
            unsafe {
                let _ = libc::ioctl(
                    self.fd.as_raw_fd(),
                    VIDIOC_STREAMOFF as libc::Ioctl,
                    &mut ty,
                );
            }
            self.streaming = false;
        }
    }
}

fn try_s_fmt(
    fd: RawFd,
    width: u32,
    height: u32,
    pixfmt: u32,
    field: u32,
    stop: &AtomicBool,
) -> io::Result<V4l2Format> {
    let mut fmt = V4l2Format {
        type_: V4L2_BUF_TYPE_VIDEO_CAPTURE,
        ..Default::default()
    };
    fmt.fmt.pix.width = width;
    fmt.fmt.pix.height = height;
    fmt.fmt.pix.pixelformat = pixfmt;
    fmt.fmt.pix.field = field;
    unsafe { xioctl_ptr(fd, VIDIOC_S_FMT, &mut fmt, stop) }?;
    Ok(fmt)
}

fn try_s_fmt_with_fallback(
    fd: RawFd,
    w: u32,
    h: u32,
    pixfmt: u32,
    pipe: &CamPipelineConfig,
    stop: &AtomicBool,
) -> io::Result<V4l2Format> {
    let first = try_s_fmt(fd, w, h, pixfmt, pipe.capture_field_primary, stop);
    if first.is_err() && pipe.capture_field_fallback != pipe.capture_field_primary {
        try_s_fmt(fd, w, h, pixfmt, pipe.capture_field_fallback, stop)
    } else {
        first
    }
}

fn negotiate_capture_format(
    fd: RawFd,
    dev: &str,
    pipe: &CamPipelineConfig,
    no_dmabuf: bool,
    stop: &AtomicBool,
) -> Result<(V4l2Format, bool), &'static str> {
    let mut std_id = V4L2_STD_NTSC;
    if let Err(e) = unsafe { xioctl_ptr(fd, VIDIOC_S_STD, &mut std_id, stop) }
        && !matches!(e.raw_os_error(), Some(libc::ENOTTY | libc::EINVAL))
    {
        cam_log!("V4L2_CAM_WARN: VIDIOC_S_STD(NTSC) failed: {e}");
    }

    if !no_dmabuf {
        if set_prpvf_src_pad(
            MEDIA_BUS_FMT_ARGB8888_1X32,
            CAM_RG16_WIDTH as u32,
            CAM_RG16_HEIGHT as u32,
            pipe.prpvf_src_field,
            stop,
        ) {
            match try_s_fmt_with_fallback(
                fd,
                CAM_RG16_WIDTH as u32,
                CAM_RG16_HEIGHT as u32,
                V4L2_PIX_FMT_RGB565,
                pipe,
                stop,
            ) {
                Ok(fmt) => {
                    let pix = unsafe { fmt.fmt.pix };
                    if pix.pixelformat == V4L2_PIX_FMT_RGB565
                        && pix.width == CAM_RG16_WIDTH as u32
                        && pix.height == CAM_RG16_HEIGHT as u32
                        && pix.bytesperline >= (CAM_RG16_WIDTH * 2) as u32
                        && capture_field_ok(pipe.mode, pix.field)
                    {
                        return Ok((fmt, true));
                    }
                    cam_log!(
                        "V4L2_CAM_WARN: RG16 S_FMT mismatch ({}x{} bpl={} fmt=0x{:08x} field={}); reverting to 720x480 UYVY",
                        pix.width,
                        pix.height,
                        pix.bytesperline,
                        pix.pixelformat,
                        pix.field
                    );
                }
                Err(_) => {
                    cam_log!(
                        "V4L2_CAM_WARN: RG16 S_FMT failed on {dev}; reverting to 720x480 UYVY"
                    );
                }
            }
            let _ = set_prpvf_src_pad(
                MEDIA_BUS_FMT_AYUV8_1X32,
                REQ_SRC_W,
                REQ_SRC_H,
                pipe.prpvf_src_field,
                stop,
            );
        } else {
            cam_log!(
                "V4L2_CAM_WARN: ipu2_ic_prpvf:1 ARGB8888_1X32/800x480 unavailable; using 720x480 UYVY SHM"
            );
        }
    } else {
        // Explicit A/B override (`MZD_CAM_NO_DMABUF=1`): restore `ipu2_ic_prpvf:1` to `AYUV 720x480`
        // so MC-centric imx-media link_validate does not reject UYVY capture with -EPIPE.
        let _ = set_prpvf_src_pad(
            MEDIA_BUS_FMT_AYUV8_1X32,
            REQ_SRC_W,
            REQ_SRC_H,
            pipe.prpvf_src_field,
            stop,
        );
    }

    if let Ok(fmt) =
        try_s_fmt_with_fallback(fd, REQ_SRC_W, REQ_SRC_H, V4L2_PIX_FMT_UYVY, pipe, stop)
    {
        return Ok((fmt, false));
    }
    let mut gfmt = V4l2Format {
        type_: V4L2_BUF_TYPE_VIDEO_CAPTURE,
        ..Default::default()
    };
    unsafe { xioctl_ptr(fd, VIDIOC_G_FMT, &mut gfmt, stop) }.map_err(|e| {
        cam_log!("V4L2_CAM_ERR: VIDIOC_G_FMT failed: {e}");
        "g_fmt_failed"
    })?;
    Ok((gfmt, false))
}

fn validate_geometry(
    pix: V4l2PixFormat,
    rg16_capture: bool,
) -> Result<CaptureGeometry, &'static str> {
    let (src_w, src_h, bpl) = (
        pix.width as usize,
        pix.height as usize,
        pix.bytesperline as usize,
    );
    let row_bytes = src_w.saturating_mul(2);
    let shm_out_w = if rg16_capture {
        CAM_SHM_FALLBACK_W
    } else {
        src_w
    };
    let frame_bytes = shm_out_w.saturating_mul(2).saturating_mul(src_h);
    if src_w == 0
        || src_h == 0
        || src_w > CAM_MAX_WIDTH
        || src_h > CAM_MAX_HEIGHT
        || bpl < row_bytes
        || row_bytes > CAM_MAX_ROW_BYTES
        || frame_bytes > CAM_SHM_SLOT_STRIDE_BYTES
    {
        cam_log!(
            "V4L2_CAM_ERR: invalid capture geometry ({src_w}x{src_h} bpl={bpl} frame={frame_bytes} stride={CAM_SHM_SLOT_STRIDE_BYTES})"
        );
        return Err("invalid_geometry");
    }
    if !rg16_capture && pix.pixelformat != V4L2_PIX_FMT_UYVY && pix.pixelformat != V4L2_PIX_FMT_YUYV
    {
        cam_log!(
            "V4L2_CAM_ERR: unsupported pixel format 0x{:08x} (need RGB565, UYVY, or YUYV)",
            pix.pixelformat
        );
        return Err("unsupported_pixfmt");
    }
    Ok(CaptureGeometry {
        src_w,
        src_h,
        bpl,
        sizeimage: pix.sizeimage,
        pixfmt: pix.pixelformat,
        field: pix.field,
        shm_out_w,
        min_frame_bytes: bpl.saturating_mul(src_h),
        rg16_capture,
        is_yuyv: pix.pixelformat == V4L2_PIX_FMT_YUYV,
    })
}

fn map_and_export_buffers(
    fd: RawFd,
    nbufs: usize,
    geom: &CaptureGeometry,
    stop: &AtomicBool,
) -> Result<(Vec<MmapRegion>, Vec<OwnedFd>), &'static str> {
    let mut bufs = Vec::with_capacity(nbufs);
    let mut dmabuf_fds = Vec::with_capacity(nbufs);
    let mut all_expbuf_ok = geom.rg16_capture && (nbufs as u32) > CAM_DMABUF_MIN_V4L2_QUEUED;
    for i in 0..nbufs {
        let mut b = V4l2Buffer {
            type_: V4L2_BUF_TYPE_VIDEO_CAPTURE,
            memory: V4L2_MEMORY_MMAP,
            index: i as u32,
            ..Default::default()
        };
        if let Err(e) = unsafe { xioctl_ptr(fd, VIDIOC_QUERYBUF, &mut b, stop) } {
            cam_log!("V4L2_CAM_ERR: VIDIOC_QUERYBUF[{i}] failed: {e}");
            return Err("buf_setup_failed");
        }
        if (b.length as usize) < geom.min_frame_bytes {
            cam_log!(
                "V4L2_CAM_ERR: buffer[{i}] length {} < required {}",
                b.length,
                geom.min_frame_bytes
            );
            return Err("buf_setup_failed");
        }
        let region = MmapRegion::map_rw(fd, b.length as usize, unsafe { b.m.offset }
            as libc::off_t)
        .map_err(|e| {
            cam_log!("V4L2_CAM_ERR: mmap buf[{i}] failed: {e}");
            "buf_setup_failed"
        })?;
        bufs.push(region);

        if all_expbuf_ok {
            let mut exp = V4l2ExportBuffer {
                type_: V4L2_BUF_TYPE_VIDEO_CAPTURE,
                index: i as u32,
                plane: 0,
                flags: (libc::O_RDWR | libc::O_CLOEXEC) as u32,
                fd: -1,
                ..Default::default()
            };
            match unsafe { xioctl_ptr(fd, VIDIOC_EXPBUF, &mut exp, stop) } {
                Ok(()) if exp.fd >= 0 => dmabuf_fds.push(unsafe { OwnedFd::from_raw_fd(exp.fd) }),
                Ok(()) => {
                    cam_log!("V4L2_CAM_WARN: VIDIOC_EXPBUF[{i}] invalid fd; falling back to SHM");
                    all_expbuf_ok = false;
                }
                Err(e) => {
                    cam_log!("V4L2_CAM_WARN: VIDIOC_EXPBUF[{i}] failed ({e}); falling back to SHM");
                    all_expbuf_ok = false;
                }
            }
        }
    }
    if !all_expbuf_ok {
        dmabuf_fds.clear();
    }
    Ok((bufs, dmabuf_fds))
}
