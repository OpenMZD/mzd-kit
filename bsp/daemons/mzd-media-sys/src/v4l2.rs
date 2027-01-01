// SPDX-License-Identifier: GPL-3.0-or-later
//! Canonical Linux V4L2, V4L2 subdev, and I2C UAPI `#[repr(C)]` layouts and ioctl helpers.
//!
//! All struct sizes, field offsets, and ioctl request codes are empirically verified against
//! `arm-linux-gnueabihf-gcc` (32-bit ARMv7 glibc, `_TIME_BITS=32`) and 64-bit Linux `gcc`, and
//! locked at compile time with `const _: () = { assert!(...); };` checks.

use crate::mmap::MmapRegion;
use std::io;
use std::mem::{offset_of, size_of, zeroed};
use std::os::fd::{FromRawFd, OwnedFd, RawFd};
use std::sync::atomic::{AtomicBool, Ordering};

const IOC_WRITE: u32 = 1;
const IOC_READ: u32 = 2;

const fn ioc(dir: u32, ty: u8, nr: u8, size: usize) -> u32 {
    (dir << 30) | ((size as u32) << 16) | ((ty as u32) << 8) | (nr as u32)
}

const fn ior<T>(ty: u8, nr: u8) -> u32 {
    ioc(IOC_READ, ty, nr, size_of::<T>())
}

const fn iow<T>(ty: u8, nr: u8) -> u32 {
    ioc(IOC_WRITE, ty, nr, size_of::<T>())
}

const fn iowr<T>(ty: u8, nr: u8) -> u32 {
    ioc(IOC_READ | IOC_WRITE, ty, nr, size_of::<T>())
}

/// Build a little-endian V4L2 FourCC pixel format code.
pub const fn fourcc(bytes: &[u8; 4]) -> u32 {
    u32::from_le_bytes(*bytes)
}

pub const V4L2_BUF_TYPE_VIDEO_CAPTURE: u32 = 1;
pub const V4L2_BUF_TYPE_VIDEO_OUTPUT: u32 = 2;
pub const V4L2_MEMORY_MMAP: u32 = 1;
pub const V4L2_MEMORY_DMABUF: u32 = 4;
pub const V4L2_COLORSPACE_SMPTE170M: u32 = 1;
pub const V4L2_FIELD_ANY: u32 = 0;
pub const V4L2_FIELD_NONE: u32 = 1;
pub const V4L2_FIELD_TOP: u32 = 2;
pub const V4L2_FIELD_BOTTOM: u32 = 3;
pub const V4L2_FIELD_INTERLACED: u32 = 4;
pub const V4L2_FIELD_SEQ_TB: u32 = 5;
pub const V4L2_FIELD_SEQ_BT: u32 = 6;
pub const V4L2_FIELD_ALTERNATE: u32 = 7;
pub const V4L2_FIELD_INTERLACED_TB: u32 = 8;
pub const V4L2_FIELD_INTERLACED_BT: u32 = 9;
pub const V4L2_BUF_FLAG_ERROR: u32 = 0x0040;
pub const V4L2_SUBDEV_FORMAT_ACTIVE: u32 = 1;
pub const V4L2_EVENT_SOURCE_CHANGE: u32 = 5;

pub const V4L2_PIX_FMT_H264: u32 = fourcc(b"H264");
pub const V4L2_PIX_FMT_NV12: u32 = fourcc(b"NV12");
pub const V4L2_PIX_FMT_YUV420: u32 = fourcc(b"YU12");
pub const V4L2_PIX_FMT_RGB565: u32 = fourcc(b"RGBP");
pub const V4L2_PIX_FMT_UYVY: u32 = fourcc(b"UYVY");
pub const V4L2_PIX_FMT_YUYV: u32 = fourcc(b"YUYV");

pub const MEDIA_BUS_FMT_ARGB8888_1X32: u32 = 0x100d;
pub const MEDIA_BUS_FMT_AYUV8_1X32: u32 = 0x2017;
pub const V4L2_STD_NTSC: u64 = 0x0000_b000;

/// i.MX6Q CSI Frame Interval Monitor (`FIM`) event and custom V4L2 CIDs.
pub const V4L2_EVENT_IMX_FIM_ERR: u32 = 0x0800_0001;
pub const V4L2_CID_IMX_FIM_ENABLE: u32 = 0x0098_19b0;
pub const V4L2_CID_IMX_FIM_NUM: u32 = 0x0098_19b1;
pub const V4L2_CID_IMX_FIM_TOL_MIN: u32 = 0x0098_19b2;
pub const V4L2_CID_IMX_FIM_TOL_MAX: u32 = 0x0098_19b3;
pub const V4L2_CID_IMX_FIM_SKIP: u32 = 0x0098_19b4;
/// ADV7182 Fast Switching custom V4L2 CID (`V4L2_CID_USER_ADV7180_BASE`).
pub const V4L2_CID_ADV_FAST_SWITCH: u32 = 0x0098_1970;

/// Linux `i2c-dev.h` ioctl numbers and flags.
pub const I2C_SLAVE_FORCE: u32 = 0x0706;
pub const I2C_RDWR: u32 = 0x0707;
pub const I2C_M_RD: u16 = 0x0001;

#[repr(C)]
#[derive(Clone, Copy)]
pub struct V4l2Capability {
    pub driver: [u8; 16],
    pub card: [u8; 32],
    pub bus_info: [u8; 32],
    pub version: u32,
    pub capabilities: u32,
    pub device_caps: u32,
    pub reserved: [u32; 3],
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct V4l2Fmtdesc {
    pub index: u32,
    pub type_: u32,
    pub flags: u32,
    pub description: [u8; 32],
    pub pixelformat: u32,
    pub mbus_code: u32,
    pub reserved: [u32; 3],
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct V4l2PixFormat {
    pub width: u32,
    pub height: u32,
    pub pixelformat: u32,
    pub field: u32,
    pub bytesperline: u32,
    pub sizeimage: u32,
    pub colorspace: u32,
    pub priv_: u32,
    pub flags: u32,
    pub ycbcr_enc: u32,
    pub quantization: u32,
    pub xfer_func: u32,
}

/// Union matching `struct v4l2_format::fmt` (200 bytes, pointer-aligned: 4 on ARMv7, 8 on 64-bit).
#[repr(C)]
#[derive(Clone, Copy)]
pub union V4l2FormatUnion {
    pub pix: V4l2PixFormat,
    pub raw_data: [u8; 200],
    pub _align_ptr: *const libc::c_void,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct V4l2Format {
    pub type_: u32,
    pub fmt: V4l2FormatUnion,
}

impl Default for V4l2Format {
    fn default() -> Self {
        // SAFETY: All-zero representation is valid for `V4l2Format`.
        unsafe { zeroed() }
    }
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct V4l2RequestBuffers {
    pub count: u32,
    pub type_: u32,
    pub memory: u32,
    pub capabilities: u32,
    pub flags: u8,
    pub reserved: [u8; 3],
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct V4l2Timecode {
    pub type_: u32,
    pub flags: u32,
    pub frames: u8,
    pub seconds: u8,
    pub minutes: u8,
    pub hours: u8,
    pub userbits: [u8; 4],
}

#[repr(C)]
#[derive(Clone, Copy)]
pub union V4l2BufferM {
    pub offset: u32,
    pub userptr: libc::c_ulong,
    pub fd: i32,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct V4l2Buffer {
    pub index: u32,
    pub type_: u32,
    pub bytesused: u32,
    pub flags: u32,
    pub field: u32,
    pub timestamp: libc::timeval,
    pub timecode: V4l2Timecode,
    pub sequence: u32,
    pub memory: u32,
    pub m: V4l2BufferM,
    pub length: u32,
    pub reserved2: u32,
    pub request_fd: i32,
}

impl Default for V4l2Buffer {
    fn default() -> Self {
        // SAFETY: All-zero representation is valid for `V4l2Buffer`.
        unsafe { zeroed() }
    }
}

/// Construct a zeroed `V4L2_MEMORY_MMAP` `V4l2Buffer` for `buf_type` and `index`.
#[inline]
pub fn mmap_buffer(buf_type: u32, index: u32) -> V4l2Buffer {
    V4l2Buffer {
        type_: buf_type,
        memory: V4L2_MEMORY_MMAP,
        index,
        ..V4l2Buffer::default()
    }
}

/// Construct a `V4L2_MEMORY_DMABUF` `V4l2Buffer` for zero-copy M2M buffer handoff.
#[inline]
pub fn dmabuf_buffer(
    buf_type: u32,
    index: u32,
    dmabuf_fd: RawFd,
    bytesused: u32,
    length: u32,
    field: u32,
) -> V4l2Buffer {
    V4l2Buffer {
        type_: buf_type,
        memory: V4L2_MEMORY_DMABUF,
        index,
        bytesused,
        length,
        field,
        m: V4l2BufferM { fd: dmabuf_fd },
        ..V4l2Buffer::default()
    }
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct V4l2ExportBuffer {
    pub type_: u32,
    pub index: u32,
    pub plane: u32,
    pub flags: u32,
    pub fd: i32,
    pub reserved: [u32; 11],
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct V4l2Control {
    pub id: u32,
    pub value: i32,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct V4l2EventSubscription {
    pub type_: u32,
    pub id: u32,
    pub flags: u32,
    pub reserved: [u32; 5],
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct V4l2EventSrcChange {
    pub changes: u32,
}

/// Union matching `struct v4l2_event::u` (64 bytes, 8-byte aligned on ARMv7 EABI5 and 64-bit).
#[repr(C)]
#[derive(Clone, Copy)]
pub union V4l2EventUnion {
    pub src_change: V4l2EventSrcChange,
    pub data: [u8; 64],
    pub _align_u64: [u64; 8],
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct V4l2Event {
    pub type_: u32,
    pub u: V4l2EventUnion,
    pub pending: u32,
    pub sequence: u32,
    pub timestamp: libc::timespec,
    pub id: u32,
    pub reserved: [u32; 8],
}

impl Default for V4l2Event {
    fn default() -> Self {
        // SAFETY: All-zero representation is valid for `V4l2Event`.
        unsafe { zeroed() }
    }
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct V4l2MbusFrameFmt {
    pub width: u32,
    pub height: u32,
    pub code: u32,
    pub field: u32,
    pub colorspace: u32,
    pub ycbcr_enc: u16,
    pub quantization: u16,
    pub xfer_func: u16,
    pub flags: u16,
    pub reserved: [u16; 10],
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct V4l2SubdevFormat {
    pub which: u32,
    pub pad: u32,
    pub format: V4l2MbusFrameFmt,
    pub stream: u32,
    pub reserved: [u32; 7],
}

#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct I2cMsg {
    pub addr: u16,
    pub flags: u16,
    pub len: u16,
    pub buf: *mut u8,
}

#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct I2cRdwrIoctlData {
    pub msgs: *mut I2cMsg,
    pub nmsgs: u32,
}

pub const VIDIOC_QUERYCAP: u32 = ior::<V4l2Capability>(b'V', 0);
pub const VIDIOC_ENUM_FMT: u32 = iowr::<V4l2Fmtdesc>(b'V', 2);
pub const VIDIOC_G_FMT: u32 = iowr::<V4l2Format>(b'V', 4);
pub const VIDIOC_S_FMT: u32 = iowr::<V4l2Format>(b'V', 5);
pub const VIDIOC_REQBUFS: u32 = iowr::<V4l2RequestBuffers>(b'V', 8);
pub const VIDIOC_QUERYBUF: u32 = iowr::<V4l2Buffer>(b'V', 9);
pub const VIDIOC_QBUF: u32 = iowr::<V4l2Buffer>(b'V', 15);
pub const VIDIOC_EXPBUF: u32 = iowr::<V4l2ExportBuffer>(b'V', 16);
pub const VIDIOC_DQBUF: u32 = iowr::<V4l2Buffer>(b'V', 17);
pub const VIDIOC_STREAMON: u32 = iow::<u32>(b'V', 18);
pub const VIDIOC_STREAMOFF: u32 = iow::<u32>(b'V', 19);
pub const VIDIOC_S_STD: u32 = iow::<u64>(b'V', 24);
pub const VIDIOC_S_CTRL: u32 = iowr::<V4l2Control>(b'V', 28);
pub const VIDIOC_DQEVENT: u32 = ior::<V4l2Event>(b'V', 89);
pub const VIDIOC_SUBSCRIBE_EVENT: u32 = iow::<V4l2EventSubscription>(b'V', 90);
pub const VIDIOC_SUBDEV_G_FMT: u32 = iowr::<V4l2SubdevFormat>(b'V', 4);
pub const VIDIOC_SUBDEV_S_FMT: u32 = iowr::<V4l2SubdevFormat>(b'V', 5);

// Target-independent structural and ioctl invariants verified at compile time on every host.
const _: () = {
    assert!(size_of::<V4l2Capability>() == 104);
    assert!(offset_of!(V4l2Capability, driver) == 0);
    assert!(offset_of!(V4l2Capability, card) == 16);
    assert!(size_of::<V4l2Fmtdesc>() == 64);
    assert!(offset_of!(V4l2Fmtdesc, pixelformat) == 44);
    assert!(size_of::<V4l2PixFormat>() == 48);
    assert!(offset_of!(V4l2PixFormat, field) == 12);
    assert!(offset_of!(V4l2PixFormat, bytesperline) == 16);
    assert!(offset_of!(V4l2PixFormat, sizeimage) == 20);
    assert!(offset_of!(V4l2PixFormat, xfer_func) == 44);
    assert!(size_of::<V4l2RequestBuffers>() == 20);
    assert!(size_of::<V4l2Timecode>() == 16);
    assert!(size_of::<V4l2ExportBuffer>() == 64);
    assert!(offset_of!(V4l2ExportBuffer, fd) == 16);
    assert!(size_of::<V4l2Control>() == 8);
    assert!(size_of::<V4l2EventSubscription>() == 32);
    assert!(offset_of!(V4l2Event, u) == 8);
    assert!(offset_of!(V4l2Event, pending) == 72);
    assert!(offset_of!(V4l2Event, sequence) == 76);
    assert!(offset_of!(V4l2Event, timestamp) == 80);
    assert!(size_of::<V4l2MbusFrameFmt>() == 48);
    assert!(offset_of!(V4l2MbusFrameFmt, code) == 8);
    assert!(offset_of!(V4l2MbusFrameFmt, field) == 12);
    assert!(size_of::<V4l2SubdevFormat>() == 88);
    assert!(offset_of!(V4l2SubdevFormat, format) == 8);

    assert!(VIDIOC_QUERYCAP == 0x8068_5600);
    assert!(VIDIOC_ENUM_FMT == 0xc040_5602);
    assert!(VIDIOC_REQBUFS == 0xc014_5608);
    assert!(VIDIOC_EXPBUF == 0xc040_5610);
    assert!(VIDIOC_STREAMON == 0x4004_5612);
    assert!(VIDIOC_STREAMOFF == 0x4004_5613);
    assert!(VIDIOC_S_STD == 0x4008_5618);
    assert!(VIDIOC_S_CTRL == 0xc008_561c);
    assert!(VIDIOC_SUBSCRIBE_EVENT == 0x4020_565a);
    assert!(VIDIOC_SUBDEV_G_FMT == 0xc058_5604);
    assert!(VIDIOC_SUBDEV_S_FMT == 0xc058_5605);
};

// Exact ARMv7 32-bit glibc (`arm-linux-gnueabihf`, `_TIME_BITS=32`) ABI lock.
#[cfg(all(target_os = "linux", target_arch = "arm"))]
const _: () = {
    assert!(size_of::<libc::timeval>() == 8);
    assert!(size_of::<libc::timespec>() == 8);
    assert!(size_of::<V4l2Format>() == 204);
    assert!(offset_of!(V4l2Format, fmt) == 4);
    assert!(size_of::<V4l2Buffer>() == 68);
    assert!(offset_of!(V4l2Buffer, timestamp) == 20);
    assert!(offset_of!(V4l2Buffer, timecode) == 28);
    assert!(offset_of!(V4l2Buffer, sequence) == 44);
    assert!(offset_of!(V4l2Buffer, memory) == 48);
    assert!(offset_of!(V4l2Buffer, m) == 52);
    assert!(offset_of!(V4l2Buffer, length) == 56);
    assert!(offset_of!(V4l2Buffer, reserved2) == 60);
    assert!(offset_of!(V4l2Buffer, request_fd) == 64);
    assert!(size_of::<V4l2Event>() == 128);
    assert!(offset_of!(V4l2Event, id) == 88);
    assert!(size_of::<I2cMsg>() == 12);
    assert!(offset_of!(I2cMsg, buf) == 8);
    assert!(size_of::<I2cRdwrIoctlData>() == 8);
    assert!(VIDIOC_G_FMT == 0xc0cc_5604);
    assert!(VIDIOC_S_FMT == 0xc0cc_5605);
    assert!(VIDIOC_QUERYBUF == 0xc044_5609);
    assert!(VIDIOC_QBUF == 0xc044_560f);
    assert!(VIDIOC_DQBUF == 0xc044_5611);
    assert!(VIDIOC_DQEVENT == 0x8080_5659);
};

// Exact 64-bit Linux ABI lock (`x86_64` / `aarch64`).
#[cfg(all(target_os = "linux", target_pointer_width = "64"))]
const _: () = {
    assert!(size_of::<libc::timeval>() == 16);
    assert!(size_of::<libc::timespec>() == 16);
    assert!(size_of::<V4l2Format>() == 208);
    assert!(offset_of!(V4l2Format, fmt) == 8);
    assert!(size_of::<V4l2Buffer>() == 88);
    assert!(offset_of!(V4l2Buffer, timestamp) == 24);
    assert!(offset_of!(V4l2Buffer, timecode) == 40);
    assert!(offset_of!(V4l2Buffer, sequence) == 56);
    assert!(offset_of!(V4l2Buffer, memory) == 60);
    assert!(offset_of!(V4l2Buffer, m) == 64);
    assert!(offset_of!(V4l2Buffer, length) == 72);
    assert!(offset_of!(V4l2Buffer, reserved2) == 76);
    assert!(offset_of!(V4l2Buffer, request_fd) == 80);
    assert!(size_of::<V4l2Event>() == 136);
    assert!(offset_of!(V4l2Event, id) == 96);
    assert!(size_of::<I2cMsg>() == 16);
    assert!(size_of::<I2cRdwrIoctlData>() == 16);
    assert!(VIDIOC_G_FMT == 0xc0d0_5604);
    assert!(VIDIOC_S_FMT == 0xc0d0_5605);
    assert!(VIDIOC_QUERYBUF == 0xc058_5609);
    assert!(VIDIOC_QBUF == 0xc058_560f);
    assert!(VIDIOC_DQBUF == 0xc058_5611);
    assert!(VIDIOC_DQEVENT == 0x8088_5659);
};

unsafe fn xioctl_inner<T>(
    fd: RawFd,
    req: u32,
    arg: *mut T,
    stop: Option<&AtomicBool>,
) -> io::Result<()> {
    loop {
        #[cfg(target_os = "linux")]
        let rc = unsafe { libc::ioctl(fd, req as libc::Ioctl, arg) };
        #[cfg(not(target_os = "linux"))]
        let rc = unsafe { libc::ioctl(fd, libc::c_ulong::from(req), arg) };
        if rc == 0 {
            return Ok(());
        }
        let err = io::Error::last_os_error();
        if err.raw_os_error() == Some(libc::EINTR)
            && !stop.is_some_and(|s| s.load(Ordering::Relaxed))
        {
            continue;
        }
        return Err(err);
    }
}

/// Perform an `EINTR`-retrying `ioctl(fd, req, arg)`.
///
/// # Safety
/// `fd` must be a valid open file descriptor and `arg` must point to a valid, properly aligned
/// struct matching the Linux `req` ioctl contract.
pub unsafe fn xioctl<T>(fd: RawFd, req: u32, arg: *mut T) -> io::Result<()> {
    unsafe { xioctl_inner(fd, req, arg, None) }
}

/// Perform an `ioctl(fd, req, arg)` retrying strictly on `EINTR` while `!stop`.
///
/// # Safety
/// `fd` must be a valid open file descriptor and `arg` must point to a valid, properly aligned
/// struct matching the Linux `req` ioctl contract.
pub unsafe fn xioctl_stop<T>(
    fd: RawFd,
    req: u32,
    arg: *mut T,
    stop: &AtomicBool,
) -> io::Result<()> {
    unsafe { xioctl_inner(fd, req, arg, Some(stop)) }
}

pub fn stream_on(fd: RawFd, buf_type: u32) -> io::Result<()> {
    let mut t = buf_type;
    unsafe { xioctl(fd, VIDIOC_STREAMON, &raw mut t) }
}

pub fn stream_off(fd: RawFd, buf_type: u32) -> io::Result<()> {
    let mut t = buf_type;
    unsafe { xioctl(fd, VIDIOC_STREAMOFF, &raw mut t) }
}

pub fn stream_on_stop(fd: RawFd, buf_type: u32, stop: &AtomicBool) -> io::Result<()> {
    let mut t = buf_type;
    unsafe { xioctl_stop(fd, VIDIOC_STREAMON, &raw mut t, stop) }
}

pub fn stream_off_stop(fd: RawFd, buf_type: u32, stop: &AtomicBool) -> io::Result<()> {
    let mut t = buf_type;
    unsafe { xioctl_stop(fd, VIDIOC_STREAMOFF, &raw mut t, stop) }
}

/// Request `count` `V4L2_MEMORY_MMAP` buffers for `buf_type` and return the kernel-granted count.
pub fn reqbufs_mmap(
    fd: RawFd,
    buf_type: u32,
    count: u32,
    stop: Option<&AtomicBool>,
) -> io::Result<u32> {
    reqbufs(fd, buf_type, V4L2_MEMORY_MMAP, count, stop)
}

/// Request `count` `V4L2_MEMORY_DMABUF` buffer slots for `buf_type` and return the granted count.
pub fn reqbufs_dmabuf(
    fd: RawFd,
    buf_type: u32,
    count: u32,
    stop: Option<&AtomicBool>,
) -> io::Result<u32> {
    reqbufs(fd, buf_type, V4L2_MEMORY_DMABUF, count, stop)
}

fn reqbufs(
    fd: RawFd,
    buf_type: u32,
    memory: u32,
    count: u32,
    stop: Option<&AtomicBool>,
) -> io::Result<u32> {
    let mut req = V4l2RequestBuffers {
        count,
        type_: buf_type,
        memory,
        ..Default::default()
    };
    unsafe { xioctl_inner(fd, VIDIOC_REQBUFS, &raw mut req, stop) }?;
    Ok(req.count)
}

/// Query and `MAP_SHARED` `PROT_READ|PROT_WRITE` map one V4L2 MMAP buffer, rejecting buffers
/// smaller than `min_bytes` before mapping.
pub fn query_and_mmap_buf(
    fd: RawFd,
    buf_type: u32,
    index: u32,
    min_bytes: usize,
    stop: Option<&AtomicBool>,
) -> io::Result<(V4l2Buffer, MmapRegion)> {
    let mut buf = mmap_buffer(buf_type, index);
    unsafe { xioctl_inner(fd, VIDIOC_QUERYBUF, &raw mut buf, stop) }?;
    if (buf.length as usize) < min_bytes {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "V4L2 buffer[{index}] length {} < required {min_bytes}",
                buf.length
            ),
        ));
    }
    let offset = unsafe { buf.m.offset } as libc::off_t;
    let map = MmapRegion::map_rw_shared(fd, buf.length as usize, offset)?;
    Ok((buf, map))
}

/// Export one V4L2 MMAP buffer as an `O_RDWR | O_CLOEXEC` DMA-BUF [`OwnedFd`].
pub fn export_dmabuf(
    fd: RawFd,
    buf_type: u32,
    index: u32,
    stop: Option<&AtomicBool>,
) -> io::Result<OwnedFd> {
    let mut exp = V4l2ExportBuffer {
        type_: buf_type,
        index,
        plane: 0,
        flags: (libc::O_RDWR | libc::O_CLOEXEC) as u32,
        fd: -1,
        ..Default::default()
    };
    unsafe { xioctl_inner(fd, VIDIOC_EXPBUF, &raw mut exp, stop) }?;
    if exp.fd < 0 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("VIDIOC_EXPBUF[{index}] returned invalid fd"),
        ));
    }
    Ok(unsafe { OwnedFd::from_raw_fd(exp.fd) })
}
