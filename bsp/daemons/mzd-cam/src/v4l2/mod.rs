// SPDX-License-Identifier: GPL-3.0-or-later
//! RAII single-path Linux V4L2 pipeline: `ipu2_csi1 capture` (`720x486 UYVY INTERLACED_TB`) ->
//! zero-copy DMA-BUF -> `ipu2_vdic_m2m` (`MED_MOTION`, 486->480 crop, 1:1 progressive) -> `800x480 RGB565`.

pub mod subdev;

pub(crate) use subdev::cam_log;
pub use subdev::{Adv7182I2c, find_v4l_video_by_names, mono_ms};

use crate::dmabuf_ipc::{CAM_DMABUF_MAX_BUFS, CAM_DMABUF_MIN_V4L2_QUEUED};
use crate::resync::drain_events_nonblocking;
use crate::shm::{CAM_RG16_HEIGHT, CAM_RG16_WIDTH, CAM_SHM_FALLBACK_W, MmapRegion, ShmFrameFormat};
use crate::v4l2::subdev::{configure_adv_fast_switch, configure_fim, open_dev_cloexec};
use mzd_media_sys::v4l2::{
    V4L2_BUF_TYPE_VIDEO_CAPTURE, V4L2_BUF_TYPE_VIDEO_OUTPUT, V4L2_COLORSPACE_SMPTE170M,
    V4L2_EVENT_IMX_FIM_ERR, V4L2_FIELD_INTERLACED_BT, V4L2_FIELD_INTERLACED_TB, V4L2_FIELD_NONE,
    V4L2_FIELD_SEQ_BT, V4L2_FIELD_SEQ_TB, V4L2_MEMORY_DMABUF, V4L2_PIX_FMT_RGB565,
    V4L2_PIX_FMT_UYVY, V4L2_STD_NTSC, V4l2Buffer, V4l2Event, V4l2Format, V4l2PixFormat,
    VIDIOC_DQBUF, VIDIOC_DQEVENT, VIDIOC_QBUF, VIDIOC_QUERYBUF, VIDIOC_S_FMT, VIDIOC_S_STD,
    dmabuf_buffer, export_dmabuf, mmap_buffer, query_and_mmap_buf, reqbufs_dmabuf, reqbufs_mmap,
    stream_off, stream_off_stop, stream_on_stop, xioctl_stop as xioctl_ptr,
};
use mzd_protocol::dmabuf::CAM_SHM_SLOT_STRIDE_BYTES;
use std::io;
use std::os::fd::{AsRawFd, OwnedFd, RawFd};
use std::sync::atomic::{AtomicBool, Ordering};

const REQ_CSI_W: u32 = 720;
const REQ_CSI_H: u32 = 486;
pub const CSI_RAW_BUFS: u32 = 5;
pub const VDIC_OUT_BUFS: u32 = 4;
pub const NOMINAL_FPS_X10: u32 = 300;
pub const POST_RESTART_DROP_FRAMES: i32 = 2;
pub const LOG_FRAME_INTERVAL: u32 = 150;
pub const WARM_DMA_LOG_INTERVAL: u32 = 300;

const CSI_CAPTURE_NAMES: &[&str] = &["ipu2_csi1 capture"];
const VDIC_M2M_NAMES: &[&str] = &["ipu2_vdic_m2m", "ipu1_vdic_m2m"];

/// Negotiated VDIC output geometry (`800x480` progressive `RGB565`).
#[derive(Clone, Copy, Debug)]
pub struct OutputGeometry {
    pub width: usize,
    pub height: usize,
    pub bpl: usize,
    pub sizeimage: u32,
    pub shm_out_w: usize,
    pub min_frame_bytes: usize,
}

impl OutputGeometry {
    pub const fn shm_frame_format(&self) -> ShmFrameFormat {
        ShmFrameFormat {
            src_w: self.width,
            src_h: self.height,
            bpl: self.bpl,
            shm_out_w: self.shm_out_w,
        }
    }
}

/// RAII capture + mem2mem VDIC pipeline owning both V4L2 devices and all DMA-BUF / MMAP buffers.
///
/// Field declaration order guarantees safe teardown after `Drop::drop` issues `VIDIOC_STREAMOFF`:
/// 1. `out_dmabuf_fds` (exported from `vdic_fd` CAPTURE)
/// 2. `out_bufs` (mmap'd from `vdic_fd` CAPTURE)
/// 3. `vdic_fd` (releases kernel vb2 references to imported `raw_dmabuf_fds`)
/// 4. `raw_dmabuf_fds` (exported from `csi_fd` CAPTURE)
/// 5. `csi_fd` (frees raw CSI CMA buffers last)
pub struct V4l2Pipeline {
    pub csi_dev: String,
    pub vdic_dev: String,
    pub raw_min_bytes: usize,
    pub raw_field: u32,
    pub raw_buf_lens: Vec<u32>,
    pub out_geom: OutputGeometry,
    pub fim_enabled: bool,
    pub out_dmabuf_fds: Vec<OwnedFd>,
    pub out_bufs: Vec<MmapRegion>,
    vdic_fd: OwnedFd,
    raw_dmabuf_fds: Vec<OwnedFd>,
    csi_fd: OwnedFd,
    streaming: bool,
    vdic_queued_src: usize,
}

impl V4l2Pipeline {
    pub fn open_and_setup(
        csi_override: Option<&str>,
        vdic_override: Option<&str>,
        no_dmabuf: bool,
        stop: &AtomicBool,
    ) -> Result<Self, &'static str> {
        let csi_dev = match csi_override {
            Some(p) => p.to_string(),
            None => find_v4l_video_by_names(CSI_CAPTURE_NAMES).ok_or_else(|| {
                cam_log!("V4L2_CAM_ERR: capture device 'ipu2_csi1 capture' not found in sysfs");
                "csi_not_found"
            })?,
        };
        let vdic_dev = match vdic_override {
            Some(p) => p.to_string(),
            None => find_v4l_video_by_names(VDIC_M2M_NAMES).ok_or_else(|| {
                cam_log!(
                    "V4L2_CAM_ERR: mem2mem VDIC device 'ipu{{2,1}}_vdic_m2m' not found in sysfs"
                );
                "vdic_not_found"
            })?,
        };

        let csi_fd = open_dev_cloexec(&csi_dev, true, true).map_err(|e| {
            cam_log!("V4L2_CAM_ERR: open({csi_dev}) failed: {e}");
            "csi_open_failed"
        })?;
        let vdic_fd = open_dev_cloexec(&vdic_dev, true, true).map_err(|e| {
            cam_log!("V4L2_CAM_ERR: open({vdic_dev}) failed: {e}");
            "vdic_open_failed"
        })?;

        let csi_pix = negotiate_csi_format(csi_fd.as_raw_fd(), &csi_dev, stop)?;
        let raw_min_bytes = (csi_pix.bytesperline as usize).saturating_mul(csi_pix.height as usize);
        configure_adv_fast_switch(csi_fd.as_raw_fd(), stop);
        let fim_enabled = configure_fim(csi_fd.as_raw_fd(), stop);

        let raw_granted = reqbufs_mmap(
            csi_fd.as_raw_fd(),
            V4L2_BUF_TYPE_VIDEO_CAPTURE,
            CSI_RAW_BUFS,
            Some(stop),
        )
        .map_err(|e| {
            cam_log!("V4L2_CAM_ERR: CSI VIDIOC_REQBUFS({CSI_RAW_BUFS}) failed: {e}");
            "csi_reqbufs_failed"
        })?;
        if raw_granted < 4 {
            cam_log!("V4L2_CAM_ERR: CSI VIDIOC_REQBUFS returned {raw_granted} (need >= 4)");
            return Err("csi_reqbufs_failed");
        }
        let raw_nbufs = (raw_granted as usize).min(CAM_DMABUF_MAX_BUFS);
        let (raw_buf_lens, raw_dmabuf_fds) =
            export_csi_dmabufs(csi_fd.as_raw_fd(), raw_nbufs, raw_min_bytes, stop)?;
        let min_raw_buf_len = raw_buf_lens.iter().copied().min().unwrap_or(0);

        let out_geom = negotiate_vdic_formats(
            vdic_fd.as_raw_fd(),
            &vdic_dev,
            csi_pix,
            min_raw_buf_len,
            stop,
        )?;
        let src_granted = reqbufs_dmabuf(
            vdic_fd.as_raw_fd(),
            V4L2_BUF_TYPE_VIDEO_OUTPUT,
            raw_nbufs as u32,
            Some(stop),
        )
        .map_err(|e| {
            cam_log!("V4L2_CAM_ERR: VDIC OUTPUT VIDIOC_REQBUFS({raw_nbufs}) failed: {e}");
            "vdic_out_reqbufs_failed"
        })?;
        if (src_granted as usize) < raw_nbufs {
            cam_log!(
                "V4L2_CAM_ERR: VDIC OUTPUT VIDIOC_REQBUFS returned {src_granted} (need {raw_nbufs})"
            );
            return Err("vdic_out_reqbufs_failed");
        }

        let dst_granted = reqbufs_mmap(
            vdic_fd.as_raw_fd(),
            V4L2_BUF_TYPE_VIDEO_CAPTURE,
            VDIC_OUT_BUFS,
            Some(stop),
        )
        .map_err(|e| {
            cam_log!("V4L2_CAM_ERR: VDIC CAPTURE VIDIOC_REQBUFS({VDIC_OUT_BUFS}) failed: {e}");
            "vdic_cap_reqbufs_failed"
        })?;
        if dst_granted <= CAM_DMABUF_MIN_V4L2_QUEUED {
            cam_log!(
                "V4L2_CAM_ERR: VDIC CAPTURE VIDIOC_REQBUFS returned {dst_granted} (need > {CAM_DMABUF_MIN_V4L2_QUEUED})"
            );
            return Err("vdic_cap_reqbufs_failed");
        }
        let out_nbufs = (dst_granted as usize).min(CAM_DMABUF_MAX_BUFS);
        let (out_bufs, out_dmabuf_fds) = map_and_export_vdic_outputs(
            vdic_fd.as_raw_fd(),
            out_nbufs,
            &out_geom,
            no_dmabuf,
            stop,
        )?;

        Ok(Self {
            csi_dev,
            vdic_dev,
            raw_min_bytes,
            raw_field: csi_pix.field,
            raw_buf_lens,
            out_geom,
            fim_enabled,
            out_dmabuf_fds,
            out_bufs,
            vdic_fd,
            raw_dmabuf_fds,
            csi_fd,
            streaming: false,
            vdic_queued_src: 0,
        })
    }

    pub fn csi_raw_fd(&self) -> RawFd {
        self.csi_fd.as_raw_fd()
    }

    pub fn vdic_raw_fd(&self) -> RawFd {
        self.vdic_fd.as_raw_fd()
    }

    pub fn raw_nbufs(&self) -> usize {
        self.raw_dmabuf_fds.len()
    }

    pub fn out_nbufs(&self) -> u32 {
        self.out_bufs.len() as u32
    }

    pub fn dmabuf_ready(&self) -> bool {
        !self.out_dmabuf_fds.is_empty() && self.out_dmabuf_fds.len() == self.out_bufs.len()
    }

    pub const fn is_streaming(&self) -> bool {
        self.streaming
    }

    pub const fn vdic_queued_src(&self) -> usize {
        self.vdic_queued_src
    }

    /// Cap raw frames held in VDIC so CSI SMFC always retains at least 2 queued buffers,
    /// while permitting at least 2 in VDIC (1 held as previous field + 1 active frame).
    pub fn max_vdic_queued_src(&self) -> usize {
        self.raw_dmabuf_fds.len().saturating_sub(2).max(2)
    }

    pub fn qbuf_csi(&self, idx: u32, stop: &AtomicBool) -> io::Result<()> {
        let mut b = mmap_buffer(V4L2_BUF_TYPE_VIDEO_CAPTURE, idx);
        unsafe { xioctl_ptr(self.csi_fd.as_raw_fd(), VIDIOC_QBUF, &mut b, stop) }
    }

    pub fn dqbuf_csi(&self, stop: &AtomicBool) -> io::Result<V4l2Buffer> {
        let mut b = mmap_buffer(V4L2_BUF_TYPE_VIDEO_CAPTURE, 0);
        unsafe { xioctl_ptr(self.csi_fd.as_raw_fd(), VIDIOC_DQBUF, &mut b, stop) }?;
        Ok(b)
    }

    pub fn qbuf_vdic_src(
        &mut self,
        idx: u32,
        bytesused: u32,
        timestamp: libc::timeval,
        stop: &AtomicBool,
    ) -> io::Result<()> {
        let i = idx as usize;
        let mut b = dmabuf_buffer(
            V4L2_BUF_TYPE_VIDEO_OUTPUT,
            idx,
            self.raw_dmabuf_fds[i].as_raw_fd(),
            bytesused,
            self.raw_buf_lens[i],
            self.raw_field,
        );
        b.timestamp = timestamp;
        unsafe { xioctl_ptr(self.vdic_fd.as_raw_fd(), VIDIOC_QBUF, &mut b, stop) }?;
        self.vdic_queued_src += 1;
        Ok(())
    }

    pub fn dqbuf_vdic_src(&mut self, stop: &AtomicBool) -> io::Result<V4l2Buffer> {
        let mut b = V4l2Buffer {
            type_: V4L2_BUF_TYPE_VIDEO_OUTPUT,
            memory: V4L2_MEMORY_DMABUF,
            ..V4l2Buffer::default()
        };
        unsafe { xioctl_ptr(self.vdic_fd.as_raw_fd(), VIDIOC_DQBUF, &mut b, stop) }?;
        self.vdic_queued_src = self.vdic_queued_src.saturating_sub(1);
        Ok(b)
    }

    pub fn qbuf_vdic_dst(&self, idx: u32, stop: &AtomicBool) -> io::Result<()> {
        let mut b = mmap_buffer(V4L2_BUF_TYPE_VIDEO_CAPTURE, idx);
        unsafe { xioctl_ptr(self.vdic_fd.as_raw_fd(), VIDIOC_QBUF, &mut b, stop) }
    }

    pub fn dqbuf_vdic_dst(&self, stop: &AtomicBool) -> io::Result<V4l2Buffer> {
        let mut b = mmap_buffer(V4L2_BUF_TYPE_VIDEO_CAPTURE, 0);
        unsafe { xioctl_ptr(self.vdic_fd.as_raw_fd(), VIDIOC_DQBUF, &mut b, stop) }?;
        Ok(b)
    }

    pub fn start_streaming(&mut self, stop: &AtomicBool) -> io::Result<()> {
        self.vdic_queued_src = 0;
        for i in 0..self.raw_nbufs() {
            self.qbuf_csi(i as u32, stop)?;
        }
        for i in 0..self.out_nbufs() {
            self.qbuf_vdic_dst(i, stop)?;
        }
        stream_on_stop(self.vdic_fd.as_raw_fd(), V4L2_BUF_TYPE_VIDEO_CAPTURE, stop)?;
        if let Err(e) = stream_on_stop(self.vdic_fd.as_raw_fd(), V4L2_BUF_TYPE_VIDEO_OUTPUT, stop) {
            let _ = stream_off(self.vdic_fd.as_raw_fd(), V4L2_BUF_TYPE_VIDEO_CAPTURE);
            return Err(e);
        }
        if let Err(e) = stream_on_stop(self.csi_fd.as_raw_fd(), V4L2_BUF_TYPE_VIDEO_CAPTURE, stop) {
            let _ = stream_off(self.vdic_fd.as_raw_fd(), V4L2_BUF_TYPE_VIDEO_OUTPUT);
            let _ = stream_off(self.vdic_fd.as_raw_fd(), V4L2_BUF_TYPE_VIDEO_CAPTURE);
            return Err(e);
        }
        self.streaming = true;
        Ok(())
    }

    pub fn stop_streaming(&mut self, stop: &AtomicBool) -> io::Result<()> {
        let r1 = stream_off_stop(self.csi_fd.as_raw_fd(), V4L2_BUF_TYPE_VIDEO_CAPTURE, stop);
        let r2 = stream_off_stop(self.vdic_fd.as_raw_fd(), V4L2_BUF_TYPE_VIDEO_OUTPUT, stop);
        let r3 = stream_off_stop(self.vdic_fd.as_raw_fd(), V4L2_BUF_TYPE_VIDEO_CAPTURE, stop);
        self.streaming = false;
        self.vdic_queued_src = 0;
        r1.and(r2).and(r3)
    }

    pub fn restart_stream(&mut self, reason: &str, stop: &AtomicBool) -> io::Result<()> {
        cam_log!(
            "V4L2_CAM_RESYNC: reason={reason} (VIDIOC_STREAMOFF -> re-QBUF -> VIDIOC_STREAMON)"
        );
        self.stop_streaming(stop).inspect_err(|e| {
            cam_log!("V4L2_CAM_ERR: resync VIDIOC_STREAMOFF failed: {e}");
        })?;
        self.start_streaming(stop)?;
        let _ = self.drain_fim_events(stop);
        Ok(())
    }

    pub fn drain_fim_events(&self, stop: &AtomicBool) -> bool {
        let raw_fd = self.csi_fd.as_raw_fd();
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

impl Drop for V4l2Pipeline {
    fn drop(&mut self) {
        if self.streaming {
            let _ = stream_off(self.csi_fd.as_raw_fd(), V4L2_BUF_TYPE_VIDEO_CAPTURE);
            let _ = stream_off(self.vdic_fd.as_raw_fd(), V4L2_BUF_TYPE_VIDEO_OUTPUT);
            let _ = stream_off(self.vdic_fd.as_raw_fd(), V4L2_BUF_TYPE_VIDEO_CAPTURE);
            self.streaming = false;
        }
    }
}

fn negotiate_csi_format(
    fd: RawFd,
    dev: &str,
    stop: &AtomicBool,
) -> Result<V4l2PixFormat, &'static str> {
    let mut std_id = V4L2_STD_NTSC;
    if let Err(e) = unsafe { xioctl_ptr(fd, VIDIOC_S_STD, &mut std_id, stop) }
        && !matches!(e.raw_os_error(), Some(libc::ENOTTY | libc::EINVAL))
    {
        cam_log!("V4L2_CAM_WARN: VIDIOC_S_STD(NTSC) failed: {e}");
    }

    let mut fmt = V4l2Format {
        type_: V4L2_BUF_TYPE_VIDEO_CAPTURE,
        ..Default::default()
    };
    fmt.fmt.pix.width = REQ_CSI_W;
    fmt.fmt.pix.height = REQ_CSI_H;
    fmt.fmt.pix.pixelformat = V4L2_PIX_FMT_UYVY;
    fmt.fmt.pix.field = V4L2_FIELD_INTERLACED_TB;
    unsafe { xioctl_ptr(fd, VIDIOC_S_FMT, &mut fmt, stop) }.map_err(|e| {
        cam_log!("V4L2_CAM_ERR: CSI VIDIOC_S_FMT({dev}) failed: {e}");
        "csi_s_fmt_failed"
    })?;

    let pix = unsafe { fmt.fmt.pix };
    let fcc = pix.pixelformat.to_le_bytes();
    cam_log!(
        "V4L2_CAM_CSI_FMT: dev={dev} {}x{} bpl={} sizeimage={} field={} fmt={}{}{}{}",
        pix.width,
        pix.height,
        pix.bytesperline,
        pix.sizeimage,
        pix.field,
        fcc[0] as char,
        fcc[1] as char,
        fcc[2] as char,
        fcc[3] as char,
    );
    if pix.pixelformat != V4L2_PIX_FMT_UYVY
        || pix.width == 0
        || pix.height == 0
        || pix.bytesperline < pix.width.saturating_mul(2)
        || !matches!(
            pix.field,
            V4L2_FIELD_SEQ_BT
                | V4L2_FIELD_SEQ_TB
                | V4L2_FIELD_INTERLACED_BT
                | V4L2_FIELD_INTERLACED_TB
        )
    {
        cam_log!(
            "V4L2_CAM_ERR: incompatible CSI format ({}x{} bpl={} fmt=0x{:08x} field={})",
            pix.width,
            pix.height,
            pix.bytesperline,
            pix.pixelformat,
            pix.field,
        );
        return Err("csi_invalid_fmt");
    }
    Ok(pix)
}

fn export_csi_dmabufs(
    fd: RawFd,
    nbufs: usize,
    min_bytes: usize,
    stop: &AtomicBool,
) -> Result<(Vec<u32>, Vec<OwnedFd>), &'static str> {
    let mut lens = Vec::with_capacity(nbufs);
    let mut fds = Vec::with_capacity(nbufs);
    for i in 0..nbufs {
        let mut qbuf = mmap_buffer(V4L2_BUF_TYPE_VIDEO_CAPTURE, i as u32);
        unsafe { xioctl_ptr(fd, VIDIOC_QUERYBUF, &mut qbuf, stop) }.map_err(|e| {
            cam_log!("V4L2_CAM_ERR: CSI VIDIOC_QUERYBUF[{i}] failed: {e}");
            "csi_querybuf_failed"
        })?;
        if (qbuf.length as usize) < min_bytes {
            cam_log!(
                "V4L2_CAM_ERR: CSI buffer[{i}] length {} < required {min_bytes}",
                qbuf.length
            );
            return Err("csi_querybuf_failed");
        }
        let dmabuf =
            export_dmabuf(fd, V4L2_BUF_TYPE_VIDEO_CAPTURE, i as u32, Some(stop)).map_err(|e| {
                cam_log!("V4L2_CAM_ERR: CSI VIDIOC_EXPBUF[{i}] failed: {e}");
                "csi_expbuf_failed"
            })?;
        lens.push(qbuf.length);
        fds.push(dmabuf);
    }
    Ok((lens, fds))
}

fn negotiate_vdic_formats(
    fd: RawFd,
    dev: &str,
    csi_pix: V4l2PixFormat,
    min_raw_buf_len: u32,
    stop: &AtomicBool,
) -> Result<OutputGeometry, &'static str> {
    let mut src_fmt = V4l2Format {
        type_: V4L2_BUF_TYPE_VIDEO_OUTPUT,
        ..Default::default()
    };
    src_fmt.fmt.pix.width = csi_pix.width;
    src_fmt.fmt.pix.height = csi_pix.height;
    src_fmt.fmt.pix.pixelformat = csi_pix.pixelformat;
    src_fmt.fmt.pix.field = csi_pix.field;
    src_fmt.fmt.pix.colorspace = if csi_pix.colorspace != 0 {
        csi_pix.colorspace
    } else {
        V4L2_COLORSPACE_SMPTE170M
    };
    src_fmt.fmt.pix.ycbcr_enc = csi_pix.ycbcr_enc;
    src_fmt.fmt.pix.quantization = csi_pix.quantization;
    src_fmt.fmt.pix.xfer_func = csi_pix.xfer_func;
    unsafe { xioctl_ptr(fd, VIDIOC_S_FMT, &mut src_fmt, stop) }.map_err(|e| {
        cam_log!("V4L2_CAM_ERR: VDIC OUTPUT VIDIOC_S_FMT({dev}) failed: {e}");
        "vdic_out_s_fmt_failed"
    })?;
    let spix = unsafe { src_fmt.fmt.pix };
    if spix.width != csi_pix.width
        || spix.height != csi_pix.height
        || spix.pixelformat != csi_pix.pixelformat
        || spix.field != csi_pix.field
        || spix.bytesperline != csi_pix.bytesperline
        || spix.sizeimage == 0
        || spix.sizeimage > min_raw_buf_len
    {
        cam_log!(
            "V4L2_CAM_ERR: VDIC OUTPUT format mismatch ({}x{} bpl={} sizeimage={} fmt=0x{:08x} field={} vs csi bpl={} buf_len={})",
            spix.width,
            spix.height,
            spix.bytesperline,
            spix.sizeimage,
            spix.pixelformat,
            spix.field,
            csi_pix.bytesperline,
            min_raw_buf_len,
        );
        return Err("vdic_out_s_fmt_mismatch");
    }

    let mut dst_fmt = V4l2Format {
        type_: V4L2_BUF_TYPE_VIDEO_CAPTURE,
        ..Default::default()
    };
    dst_fmt.fmt.pix.width = CAM_RG16_WIDTH as u32;
    dst_fmt.fmt.pix.height = CAM_RG16_HEIGHT as u32;
    dst_fmt.fmt.pix.pixelformat = V4L2_PIX_FMT_RGB565;
    dst_fmt.fmt.pix.field = V4L2_FIELD_NONE;
    unsafe { xioctl_ptr(fd, VIDIOC_S_FMT, &mut dst_fmt, stop) }.map_err(|e| {
        cam_log!("V4L2_CAM_ERR: VDIC CAPTURE VIDIOC_S_FMT({dev}) failed: {e}");
        "vdic_cap_s_fmt_failed"
    })?;
    let dpix = unsafe { dst_fmt.fmt.pix };
    let fcc = dpix.pixelformat.to_le_bytes();
    cam_log!(
        "V4L2_CAM_FMT: dev={dev} {}x{} bpl={} sizeimage={} field={} fmt={}{}{}{} deint=m2m_vdic_med",
        dpix.width,
        dpix.height,
        dpix.bytesperline,
        dpix.sizeimage,
        dpix.field,
        fcc[0] as char,
        fcc[1] as char,
        fcc[2] as char,
        fcc[3] as char,
    );
    let (w, h, bpl) = (
        dpix.width as usize,
        dpix.height as usize,
        dpix.bytesperline as usize,
    );
    let shm_frame_bytes = CAM_SHM_FALLBACK_W.saturating_mul(2).saturating_mul(h);
    if dpix.pixelformat != V4L2_PIX_FMT_RGB565
        || dpix.field != V4L2_FIELD_NONE
        || w != CAM_RG16_WIDTH
        || h != CAM_RG16_HEIGHT
        || bpl < w.saturating_mul(2)
        || shm_frame_bytes > CAM_SHM_SLOT_STRIDE_BYTES
    {
        cam_log!(
            "V4L2_CAM_ERR: invalid VDIC output format ({w}x{h} bpl={bpl} fmt=0x{:08x} field={})",
            dpix.pixelformat,
            dpix.field,
        );
        return Err("vdic_invalid_output_fmt");
    }
    Ok(OutputGeometry {
        width: w,
        height: h,
        bpl,
        sizeimage: dpix.sizeimage,
        shm_out_w: CAM_SHM_FALLBACK_W,
        min_frame_bytes: bpl.saturating_mul(h),
    })
}

fn map_and_export_vdic_outputs(
    fd: RawFd,
    nbufs: usize,
    geom: &OutputGeometry,
    no_dmabuf: bool,
    stop: &AtomicBool,
) -> Result<(Vec<MmapRegion>, Vec<OwnedFd>), &'static str> {
    let mut bufs = Vec::with_capacity(nbufs);
    let mut dmabuf_fds = Vec::with_capacity(nbufs);
    let mut all_expbuf_ok = !no_dmabuf && (nbufs as u32) > CAM_DMABUF_MIN_V4L2_QUEUED;
    for i in 0..nbufs {
        let (_, region) = query_and_mmap_buf(
            fd,
            V4L2_BUF_TYPE_VIDEO_CAPTURE,
            i as u32,
            geom.min_frame_bytes,
            Some(stop),
        )
        .map_err(|e| {
            cam_log!("V4L2_CAM_ERR: VDIC output buffer[{i}] query/mmap failed: {e}");
            "vdic_buf_setup_failed"
        })?;
        bufs.push(region);

        if all_expbuf_ok {
            match export_dmabuf(fd, V4L2_BUF_TYPE_VIDEO_CAPTURE, i as u32, Some(stop)) {
                Ok(dmabuf) => dmabuf_fds.push(dmabuf),
                Err(e) => {
                    cam_log!(
                        "V4L2_CAM_WARN: VDIC VIDIOC_EXPBUF[{i}] failed ({e}); falling back to SHM"
                    );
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
