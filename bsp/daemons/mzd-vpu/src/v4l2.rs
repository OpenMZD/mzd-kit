// SPDX-License-Identifier: GPL-3.0-or-later
//! Exact Linux `videodev2.h` `#[repr(C)]` ABI definitions and ioctl wrappers for CODA960 M2M.
//!
//! Layout sizes, field offsets, and ioctl numbers are verified at compile time against both
//! 32-bit ARMv7 glibc (`arm-linux-gnueabihf`, `_TIME_BITS=32`) and 64-bit Linux headers.

use std::io;
use std::mem::{offset_of, size_of, zeroed};
use std::os::fd::RawFd;

pub const V4L2_BUF_TYPE_VIDEO_CAPTURE: u32 = 1;
pub const V4L2_BUF_TYPE_VIDEO_OUTPUT: u32 = 2;
pub const V4L2_MEMORY_MMAP: u32 = 1;
pub const V4L2_FIELD_NONE: u32 = 1;
pub const V4L2_EVENT_SOURCE_CHANGE: u32 = 5;
pub const V4L2_BUF_FLAG_ERROR: u32 = 0x0040;

pub const V4L2_PIX_FMT_H264: u32 = fourcc(b"H264");
pub const V4L2_PIX_FMT_NV12: u32 = fourcc(b"NV12");
pub const V4L2_PIX_FMT_YUV420: u32 = fourcc(b"YU12");

pub const fn fourcc(bytes: &[u8; 4]) -> u32 {
    u32::from_le_bytes(*bytes)
}

const IOC_NRBITS: u32 = 8;
const IOC_TYPEBITS: u32 = 8;
const IOC_SIZEBITS: u32 = 14;
const IOC_NRSHIFT: u32 = 0;
const IOC_TYPESHIFT: u32 = IOC_NRSHIFT + IOC_NRBITS;
const IOC_SIZESHIFT: u32 = IOC_TYPESHIFT + IOC_TYPEBITS;
const IOC_DIRSHIFT: u32 = IOC_SIZESHIFT + IOC_SIZEBITS;
const IOC_WRITE: u32 = 1;
const IOC_READ: u32 = 2;

const fn ioc(dir: u32, ty: u8, nr: u8, size: usize) -> u32 {
    (dir << IOC_DIRSHIFT)
        | ((ty as u32) << IOC_TYPESHIFT)
        | ((nr as u32) << IOC_NRSHIFT)
        | ((size as u32) << IOC_SIZESHIFT)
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
#[derive(Clone, Copy, Default)]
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
    pub _ptr_align: *const libc::c_void,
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
#[derive(Clone, Copy, Default)]
pub struct V4l2Requestbuffers {
    pub count: u32,
    pub type_: u32,
    pub memory: u32,
    pub capabilities: u32,
    pub flags: u8,
    pub reserved: [u8; 3],
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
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

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct V4l2Exportbuffer {
    pub type_: u32,
    pub index: u32,
    pub plane: u32,
    pub flags: u32,
    pub fd: i32,
    pub reserved: [u32; 11],
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct V4l2EventSubscription {
    pub type_: u32,
    pub id: u32,
    pub flags: u32,
    pub reserved: [u32; 5],
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct V4l2EventSrcChange {
    pub changes: u32,
}

/// Union matching `struct v4l2_event::u` (64 bytes, 8-byte aligned on both ARMv7 EABI5 and 64-bit).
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

pub const VIDIOC_QUERYCAP: u32 = ior::<V4l2Capability>(b'V', 0);
pub const VIDIOC_ENUM_FMT: u32 = iowr::<V4l2Fmtdesc>(b'V', 2);
pub const VIDIOC_G_FMT: u32 = iowr::<V4l2Format>(b'V', 4);
pub const VIDIOC_S_FMT: u32 = iowr::<V4l2Format>(b'V', 5);
pub const VIDIOC_REQBUFS: u32 = iowr::<V4l2Requestbuffers>(b'V', 8);
pub const VIDIOC_QUERYBUF: u32 = iowr::<V4l2Buffer>(b'V', 9);
pub const VIDIOC_EXPBUF: u32 = iowr::<V4l2Exportbuffer>(b'V', 16);
pub const VIDIOC_QBUF: u32 = iowr::<V4l2Buffer>(b'V', 15);
pub const VIDIOC_DQBUF: u32 = iowr::<V4l2Buffer>(b'V', 17);
pub const VIDIOC_STREAMON: u32 = iow::<u32>(b'V', 18);
pub const VIDIOC_STREAMOFF: u32 = iow::<u32>(b'V', 19);
pub const VIDIOC_DQEVENT: u32 = ior::<V4l2Event>(b'V', 89);
pub const VIDIOC_SUBSCRIBE_EVENT: u32 = iow::<V4l2EventSubscription>(b'V', 90);

// Target-independent structural invariants verified at compile time on every host & cross target.
const _: () = {
    assert!(size_of::<V4l2Capability>() == 104);
    assert!(offset_of!(V4l2Capability, driver) == 0);
    assert!(offset_of!(V4l2Capability, card) == 16);
    assert!(size_of::<V4l2Fmtdesc>() == 64);
    assert!(offset_of!(V4l2Fmtdesc, pixelformat) == 44);
    assert!(size_of::<V4l2PixFormat>() == 48);
    assert!(offset_of!(V4l2PixFormat, bytesperline) == 16);
    assert!(offset_of!(V4l2PixFormat, sizeimage) == 20);
    assert!(size_of::<V4l2Requestbuffers>() == 20);
    assert!(size_of::<V4l2Timecode>() == 16);
    assert!(size_of::<V4l2Exportbuffer>() == 64);
    assert!(offset_of!(V4l2Exportbuffer, fd) == 16);
    assert!(size_of::<V4l2EventSubscription>() == 32);
    assert!(offset_of!(V4l2Event, u) == 8);
    assert!(offset_of!(V4l2Event, pending) == 72);
    assert!(offset_of!(V4l2Event, sequence) == 76);
    assert!(offset_of!(V4l2Event, timestamp) == 80);
    assert!(VIDIOC_QUERYCAP == 0x8068_5600);
    assert!(VIDIOC_ENUM_FMT == 0xc040_5602);
    assert!(VIDIOC_REQBUFS == 0xc014_5608);
    assert!(VIDIOC_EXPBUF == 0xc040_5610);
    assert!(VIDIOC_STREAMON == 0x4004_5612);
    assert!(VIDIOC_STREAMOFF == 0x4004_5613);
    assert!(VIDIOC_SUBSCRIBE_EVENT == 0x4020_565a);
};

// Exact ARMv7 32-bit glibc (`arm-linux-gnueabihf`, `_TIME_BITS=32`) ABI lock.
#[cfg(all(target_os = "linux", target_arch = "arm"))]
const _: () = {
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
    assert!(VIDIOC_G_FMT == 0xc0d0_5604);
    assert!(VIDIOC_S_FMT == 0xc0d0_5605);
    assert!(VIDIOC_QUERYBUF == 0xc058_5609);
    assert!(VIDIOC_QBUF == 0xc058_560f);
    assert!(VIDIOC_DQBUF == 0xc058_5611);
    assert!(VIDIOC_DQEVENT == 0x8088_5659);
};

/// Perform an `EINTR`-retrying `ioctl(fd, req, arg)`.
///
/// # Safety
/// `arg` must point to a valid, properly aligned struct matching the Linux `req` ioctl contract.
pub unsafe fn xioctl<T>(fd: RawFd, req: u32, arg: *mut T) -> io::Result<()> {
    loop {
        #[cfg(target_os = "linux")]
        let rc = unsafe { libc::ioctl(fd, req as libc::Ioctl, arg) };
        #[cfg(not(target_os = "linux"))]
        let rc = unsafe { libc::ioctl(fd, libc::c_ulong::from(req), arg) };

        if rc == 0 {
            return Ok(());
        }
        let err = io::Error::last_os_error();
        if err.raw_os_error() == Some(libc::EINTR) {
            continue;
        }
        return Err(err);
    }
}

pub fn stream_on(fd: RawFd, buf_type: u32) -> io::Result<()> {
    let mut t = buf_type;
    // SAFETY: `VIDIOC_STREAMON` takes a pointer to `u32` (`enum v4l2_buf_type`).
    unsafe { xioctl(fd, VIDIOC_STREAMON, &raw mut t) }
}

pub fn stream_off(fd: RawFd, buf_type: u32) -> io::Result<()> {
    let mut t = buf_type;
    // SAFETY: `VIDIOC_STREAMOFF` takes a pointer to `u32` (`enum v4l2_buf_type`).
    unsafe { xioctl(fd, VIDIOC_STREAMOFF, &raw mut t) }
}
