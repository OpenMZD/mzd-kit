// SPDX-License-Identifier: GPL-3.0-or-later
//! Linux V4L2, V4L2 subdev, and I2C UAPI `#[repr(C)]` layouts and ioctl numbers.
//!
//! All struct sizes, field offsets, and ioctl request codes are empirically verified against
//! `arm-linux-gnueabihf-gcc` (32-bit ARMv7 glibc 2.36) and 64-bit Linux `gcc`, and locked at
//! compile time with `const _: () = { assert!(...); };` checks.

use std::io;
use std::mem::{offset_of, size_of};
use std::sync::atomic::{AtomicBool, Ordering};

const IOC_WRITE: u32 = 1;
const IOC_READ: u32 = 2;

const fn ioc(dir: u32, ty: u8, nr: u8, size: usize) -> u32 {
    (dir << 30) | ((size as u32) << 16) | ((ty as u32) << 8) | (nr as u32)
}

const fn ior(ty: u8, nr: u8, size: usize) -> u32 {
    ioc(IOC_READ, ty, nr, size)
}

const fn iow(ty: u8, nr: u8, size: usize) -> u32 {
    ioc(IOC_WRITE, ty, nr, size)
}

const fn iowr(ty: u8, nr: u8, size: usize) -> u32 {
    ioc(IOC_READ | IOC_WRITE, ty, nr, size)
}

const fn fourcc(a: u8, b: u8, c: u8, d: u8) -> u32 {
    (a as u32) | ((b as u32) << 8) | ((c as u32) << 16) | ((d as u32) << 24)
}

pub const V4L2_BUF_TYPE_VIDEO_CAPTURE: u32 = 1;
pub const V4L2_MEMORY_MMAP: u32 = 1;
pub const V4L2_BUF_FLAG_ERROR: u32 = 0x0040;
pub const V4L2_SUBDEV_FORMAT_ACTIVE: u32 = 1;

pub const V4L2_PIX_FMT_RGB565: u32 = fourcc(b'R', b'G', b'B', b'P');
pub const V4L2_PIX_FMT_UYVY: u32 = fourcc(b'U', b'Y', b'V', b'Y');
pub const V4L2_PIX_FMT_YUYV: u32 = fourcc(b'Y', b'U', b'Y', b'V');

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
#[derive(Clone, Copy, Debug, Default)]
pub struct V4l2PixFormat {
    pub width: u32,
    pub height: u32,
    pub pixelformat: u32,
    pub field: u32,
    pub bytesperline: u32,
    pub sizeimage: u32,
    pub colorspace: u32,
    pub priv_field: u32,
    pub flags: u32,
    pub ycbcr_enc: u32,
    pub quantization: u32,
    pub xfer_func: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub union V4l2FormatUnion {
    pub pix: V4l2PixFormat,
    pub _align_ptr: *mut libc::c_void,
    pub raw_data: [u8; 200],
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct V4l2Format {
    pub type_: u32,
    pub fmt: V4l2FormatUnion,
}

impl Default for V4l2Format {
    fn default() -> Self {
        Self {
            type_: 0,
            fmt: V4l2FormatUnion { raw_data: [0; 200] },
        }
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
    pub userptr: usize,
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
        unsafe { std::mem::zeroed() }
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
#[derive(Clone, Copy)]
pub struct V4l2Event {
    pub type_: u32,
    pub u: [u64; 8],
    pub pending: u32,
    pub sequence: u32,
    pub timestamp: libc::timespec,
    pub id: u32,
    pub reserved: [u32; 8],
}

impl Default for V4l2Event {
    fn default() -> Self {
        unsafe { std::mem::zeroed() }
    }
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

pub const VIDIOC_G_FMT: u32 = iowr(b'V', 4, size_of::<V4l2Format>());
pub const VIDIOC_S_FMT: u32 = iowr(b'V', 5, size_of::<V4l2Format>());
pub const VIDIOC_REQBUFS: u32 = iowr(b'V', 8, size_of::<V4l2RequestBuffers>());
pub const VIDIOC_QUERYBUF: u32 = iowr(b'V', 9, size_of::<V4l2Buffer>());
pub const VIDIOC_QBUF: u32 = iowr(b'V', 15, size_of::<V4l2Buffer>());
pub const VIDIOC_EXPBUF: u32 = iowr(b'V', 16, size_of::<V4l2ExportBuffer>());
pub const VIDIOC_DQBUF: u32 = iowr(b'V', 17, size_of::<V4l2Buffer>());
pub const VIDIOC_STREAMON: u32 = iow(b'V', 18, size_of::<i32>());
pub const VIDIOC_STREAMOFF: u32 = iow(b'V', 19, size_of::<i32>());
pub const VIDIOC_S_STD: u32 = iow(b'V', 24, size_of::<u64>());
pub const VIDIOC_S_CTRL: u32 = iowr(b'V', 28, size_of::<V4l2Control>());
pub const VIDIOC_DQEVENT: u32 = ior(b'V', 89, size_of::<V4l2Event>());
pub const VIDIOC_SUBSCRIBE_EVENT: u32 = iow(b'V', 90, size_of::<V4l2EventSubscription>());
pub const VIDIOC_SUBDEV_G_FMT: u32 = iowr(b'V', 4, size_of::<V4l2SubdevFormat>());
pub const VIDIOC_SUBDEV_S_FMT: u32 = iowr(b'V', 5, size_of::<V4l2SubdevFormat>());

// Compile-time ABI locks verified empirically against `arm-linux-gnueabihf-gcc` and 64-bit `gcc`.
const _: () = {
    assert!(size_of::<V4l2PixFormat>() == 48);
    assert!(offset_of!(V4l2PixFormat, field) == 12);
    assert!(offset_of!(V4l2PixFormat, bytesperline) == 16);
    assert!(offset_of!(V4l2PixFormat, sizeimage) == 20);
    assert!(offset_of!(V4l2PixFormat, xfer_func) == 44);
    assert!(size_of::<V4l2RequestBuffers>() == 20);
    assert!(size_of::<V4l2ExportBuffer>() == 64);
    assert!(offset_of!(V4l2ExportBuffer, fd) == 16);
    assert!(size_of::<V4l2Control>() == 8);
    assert!(size_of::<V4l2EventSubscription>() == 32);
    assert!(size_of::<V4l2MbusFrameFmt>() == 48);
    assert!(offset_of!(V4l2MbusFrameFmt, code) == 8);
    assert!(offset_of!(V4l2MbusFrameFmt, field) == 12);
    assert!(size_of::<V4l2SubdevFormat>() == 88);
    assert!(offset_of!(V4l2SubdevFormat, format) == 8);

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

#[cfg(target_arch = "arm")]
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
    assert!(offset_of!(V4l2Buffer, request_fd) == 64);
    assert!(size_of::<V4l2Event>() == 128);
    assert!(offset_of!(V4l2Event, u) == 8);
    assert!(offset_of!(V4l2Event, pending) == 72);
    assert!(offset_of!(V4l2Event, timestamp) == 80);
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

#[cfg(target_pointer_width = "64")]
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

/// Perform a Linux ioctl retrying strictly on `EINTR` while `!stop`.
///
/// # Safety
/// `fd` must be a valid open file descriptor and `arg` must point to a valid, properly aligned
/// struct matching the kernel ABI of ioctl request `req`.
pub unsafe fn xioctl_ptr<T>(fd: i32, req: u32, arg: *mut T, stop: &AtomicBool) -> io::Result<()> {
    loop {
        let rc = unsafe { libc::ioctl(fd, req as libc::Ioctl, arg) };
        if rc == 0 {
            return Ok(());
        }
        let err = io::Error::last_os_error();
        if err.raw_os_error() == Some(libc::EINTR) && !stop.load(Ordering::Relaxed) {
            continue;
        }
        return Err(err);
    }
}
