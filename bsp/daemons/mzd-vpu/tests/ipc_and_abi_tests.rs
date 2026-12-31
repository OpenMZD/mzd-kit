// SPDX-License-Identifier: GPL-3.0-or-later
//! Integration & ABI tests for `mzd-vpu`:
//! - `StreamFrameReader` framing, cap enforcement, and zero-alloc buffer pool reuse
//! - `VideoIpcServer` `SCM_RIGHTS` FD passing, fail-closed single consumer, and dead-peer eviction
//! - `ShmSurface` and `H264RingWriter` RAII & wire-header tests
//! - Linux ARMv7 & 64-bit `videodev2.h` ABI struct-size / offset / ioctl assertions
//! - CLI `--help` / invalid-arg exit-code smoke tests

use mzd_protocol::dmabuf::{
    DMABUF_CMD_PRESENT, DMABUF_CMD_REGISTER_V1, DMABUF_CMD_STOP, DmabufPresent, DmabufRegV1,
    DmabufRelease, PRESENT_FLAG_RIGHT_EDGE_LUMA,
};
use mzd_vpu::ipc::{StreamFrameReader, VideoIpcServer, safe_unlink_socket};
use mzd_vpu::mmap::{H264RingWriter, ShmSurface};
use mzd_vpu::prewarm::PREWARM_800X480_H264;
use mzd_vpu::v4l2::{
    V4L2_BUF_FLAG_ERROR, V4L2_EVENT_SOURCE_CHANGE, V4L2_PIX_FMT_H264, V4L2_PIX_FMT_NV12,
    V4L2_PIX_FMT_YUV420, V4l2Capability, V4l2EventSubscription, V4l2Exportbuffer, V4l2Fmtdesc,
    V4l2Requestbuffers, VIDIOC_ENUM_FMT, VIDIOC_EXPBUF, VIDIOC_QUERYCAP, VIDIOC_REQBUFS,
    VIDIOC_STREAMOFF, VIDIOC_STREAMON, VIDIOC_SUBSCRIBE_EVENT,
};
#[cfg(target_os = "linux")]
use mzd_vpu::v4l2::{
    V4l2Buffer, V4l2Event, V4l2Format, VIDIOC_DQBUF, VIDIOC_DQEVENT, VIDIOC_G_FMT, VIDIOC_QBUF,
    VIDIOC_QUERYBUF, VIDIOC_S_FMT,
};
use mzd_vpu::{DST_H, DST_W, SHM_MAGIC};
use std::fs;
use std::io::Write;
#[cfg(target_os = "linux")]
use std::mem::offset_of;
use std::mem::{align_of, size_of, zeroed};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::path::PathBuf;
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};

static TEST_SEQ: AtomicU64 = AtomicU64::new(1);

struct TempDir(PathBuf);
impl TempDir {
    fn new(tag: &str) -> Self {
        let id = TEST_SEQ.fetch_add(1, Ordering::Relaxed);
        let p = std::env::temp_dir().join(format!("mzd-vpu-{tag}-{}-{id}", std::process::id()));
        let _ = fs::remove_dir_all(&p);
        fs::create_dir_all(&p).unwrap();
        Self(p)
    }
}
impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn connect_video_client(sock_path: &str) -> OwnedFd {
    #[cfg(target_os = "linux")]
    let raw = unsafe { libc::socket(libc::AF_UNIX, libc::SOCK_SEQPACKET | libc::SOCK_CLOEXEC, 0) };
    #[cfg(not(target_os = "linux"))]
    let raw = unsafe { libc::socket(libc::AF_UNIX, libc::SOCK_STREAM, 0) };
    assert!(raw >= 0);
    let fd = unsafe { OwnedFd::from_raw_fd(raw) };
    let mut addr: libc::sockaddr_un = unsafe { zeroed() };
    addr.sun_family = libc::AF_UNIX as libc::sa_family_t;
    let bytes = sock_path.as_bytes();
    unsafe {
        std::ptr::copy_nonoverlapping(
            bytes.as_ptr(),
            addr.sun_path.as_mut_ptr().cast::<u8>(),
            bytes.len(),
        );
        let rc = libc::connect(
            fd.as_raw_fd(),
            (&raw const addr).cast::<libc::sockaddr>(),
            size_of::<libc::sockaddr_un>() as libc::socklen_t,
        );
        assert_eq!(
            rc,
            0,
            "connect {sock_path} failed: {}",
            std::io::Error::last_os_error()
        );
    }
    fd
}

fn recv_reg_with_fds(sock_fd: RawFd, expected_fds: usize) -> (DmabufRegV1, Vec<OwnedFd>) {
    let mut info = DmabufRegV1::default();
    let mut iov = libc::iovec {
        iov_base: (&raw mut info).cast(),
        iov_len: size_of::<DmabufRegV1>(),
    };
    let mut cbuf = [0usize; 32];
    assert!(align_of::<usize>() >= align_of::<libc::cmsghdr>());
    let mut msg: libc::msghdr = unsafe { zeroed() };
    msg.msg_iov = &raw mut iov;
    msg.msg_iovlen = 1;
    msg.msg_control = cbuf.as_mut_ptr().cast();
    msg.msg_controllen = std::mem::size_of_val(&cbuf) as _;

    let r = unsafe { libc::recvmsg(sock_fd, &raw mut msg, 0) };
    assert_eq!(r, size_of::<DmabufRegV1>() as isize);

    let mut out_fds = Vec::new();
    unsafe {
        let mut cmsg = libc::CMSG_FIRSTHDR(&raw const msg);
        while !cmsg.is_null() {
            if (*cmsg).cmsg_level == libc::SOL_SOCKET && (*cmsg).cmsg_type == libc::SCM_RIGHTS {
                let hdr_len = libc::CMSG_LEN(0) as usize;
                let data_len = ((*cmsg).cmsg_len as usize).saturating_sub(hdr_len);
                let count = data_len / size_of::<RawFd>();
                let ptr = libc::CMSG_DATA(cmsg).cast::<RawFd>();
                for i in 0..count {
                    let raw = std::ptr::read_unaligned(ptr.add(i));
                    out_fds.push(OwnedFd::from_raw_fd(raw));
                }
            }
            cmsg = libc::CMSG_NXTHDR(&raw const msg, cmsg);
        }
    }
    assert_eq!(out_fds.len(), expected_fds);
    (info, out_fds)
}

#[test]
fn stream_frame_reader_handles_framing_pool_reuse_and_oversized_eof() {
    let mut fds = [0 as RawFd; 2];
    assert_eq!(unsafe { libc::pipe(fds.as_mut_ptr()) }, 0);
    let rd = unsafe { OwnedFd::from_raw_fd(fds[0]) };
    let mut wr = unsafe { fs::File::from_raw_fd(fds[1]) };
    unsafe {
        let fl = libc::fcntl(rd.as_raw_fd(), libc::F_GETFL);
        libc::fcntl(rd.as_raw_fd(), libc::F_SETFL, fl | libc::O_NONBLOCK);
    }

    let mut reader = StreamFrameReader::new();
    wr.write_all(&0u32.to_le_bytes()).unwrap();
    wr.write_all(&6u32.to_le_bytes()[..2]).unwrap();
    reader.poll_read(rd.as_raw_fd());
    assert!(reader.is_empty());

    wr.write_all(&6u32.to_le_bytes()[2..]).unwrap();
    wr.write_all(&[1, 2, 3, 4, 5, 6]).unwrap();
    reader.poll_read(rd.as_raw_fd());
    assert_eq!(reader.front(), Some(&[1, 2, 3, 4, 5, 6][..]));
    let ptr1 = reader.front().unwrap().as_ptr();
    reader.pop_and_recycle();
    assert_eq!(reader.pooled_buf_count(), 1);

    // Second packet <= capacity reuses the exact same backing allocation (zero hot-path malloc).
    wr.write_all(&4u32.to_le_bytes()).unwrap();
    wr.write_all(&[9, 8, 7, 6]).unwrap();
    reader.poll_read(rd.as_raw_fd());
    assert_eq!(reader.front(), Some(&[9, 8, 7, 6][..]));
    assert_eq!(reader.front().unwrap().as_ptr(), ptr1);
    reader.pop_and_recycle();

    // Oversized > 4 MiB frame fails closed with EOF.
    let huge = (StreamFrameReader::MAX_FRAME_BYTES as u32) + 1;
    wr.write_all(&huge.to_le_bytes()).unwrap();
    reader.poll_read(rd.as_raw_fd());
    assert!(reader.is_eof());
}

#[test]
fn video_ipc_server_scm_rights_single_consumer_and_dead_peer_eviction() {
    let dir = TempDir::new("ipc");
    let sock_path = dir.0.join("video.sock").to_string_lossy().into_owned();

    let reg_path = dir.0.join("not-a-sock").to_string_lossy().into_owned();
    fs::write(&reg_path, b"keep").unwrap();
    assert!(!safe_unlink_socket(&reg_path));
    assert!(fs::metadata(&reg_path).is_ok());

    let mut srv = VideoIpcServer::new(sock_path.clone());
    assert!(srv.bind_listener());

    let c1 = connect_video_client(&sock_path);
    assert!(srv.accept_pending(|_| {}));
    assert!(srv.has_client());

    let f1 = fs::File::create(dir.0.join("buf0")).unwrap();
    let f2 = fs::File::create(dir.0.join("buf1")).unwrap();
    let reg = DmabufRegV1 {
        cmd: DMABUF_CMD_REGISTER_V1,
        count: 2,
        width: 800,
        height: 480,
        y_stride: 800,
        u_offset: 384_000,
        v_offset: 0,
        uv_stride: 800,
        buf_size: 576_000,
    };
    assert!(srv.send_register_buffers(&reg, &[f1.as_raw_fd(), f2.as_raw_fd()]));
    let (got_reg, got_fds) = recv_reg_with_fds(c1.as_raw_fd(), 2);
    assert_eq!(got_reg, reg);
    drop(got_fds);

    assert!(srv.send_present(1, 42, 600, PRESENT_FLAG_RIGHT_EDGE_LUMA | 180));
    let mut pres = DmabufPresent::default();
    let r = unsafe {
        libc::recv(
            c1.as_raw_fd(),
            (&raw mut pres).cast(),
            size_of::<DmabufPresent>(),
            0,
        )
    };
    assert_eq!(r, size_of::<DmabufPresent>() as isize);
    assert_eq!(pres.cmd, DMABUF_CMD_PRESENT);
    assert_eq!(pres.buf_idx, 1);
    assert_eq!(pres.seq, 42);
    assert_eq!(pres.right_edge_luma(), Some(180));

    let rel = DmabufRelease::new(1);
    let sr = unsafe {
        libc::send(
            c1.as_raw_fd(),
            (&raw const rel).cast(),
            size_of::<DmabufRelease>(),
            0,
        )
    };
    assert_eq!(sr, size_of::<DmabufRelease>() as isize);
    let mut released = Vec::new();
    srv.drain_releases(|idx| released.push(idx));
    assert_eq!(released, vec![1]);

    // Fail-closed single consumer: concurrent newcomer rejected while c1 is alive.
    let c2 = connect_video_client(&sock_path);
    assert!(!srv.accept_pending(|_| {}));
    let mut b = 0u8;
    let r2 = unsafe { libc::recv(c2.as_raw_fd(), (&raw mut b).cast(), 1, 0) };
    assert_eq!(r2, 0, "rejected newcomer must immediately see EOF");
    drop(c2);

    // Dead-peer eviction: closing c1 allows c3 to take over immediately.
    drop(c1);
    let c3 = connect_video_client(&sock_path);
    assert!(srv.accept_pending(|_| {}));
    assert!(srv.send_stop());
    let mut stop_word = 0u32;
    let rs = unsafe { libc::recv(c3.as_raw_fd(), (&raw mut stop_word).cast(), 4, 0) };
    assert_eq!(rs, 4);
    assert_eq!(stop_word, DMABUF_CMD_STOP);
    drop(c3);

    drop(srv);
    assert!(fs::symlink_metadata(&sock_path).is_err());
}

#[test]
fn shm_surface_and_h264_ring_raii_headers() {
    let dir = TempDir::new("shm");
    let shm_path = dir.0.join("video.shm").to_string_lossy().into_owned();
    {
        let mut shm = ShmSurface::open(&shm_path).unwrap();
        assert_eq!(shm.read_hdr(0), SHM_MAGIC);
        assert_eq!(shm.read_hdr(1), 0);
        assert_eq!(shm.read_hdr(3), DST_W as u32);
        assert_eq!(shm.read_hdr(4), DST_H as u32);
        assert_eq!(shm.read_hdr(5), 600);
        assert_eq!(shm.read_hdr(6), 1);
        shm.pixels_mut()[0] = 0xAB;
        shm.publish_frame(7);
        assert_eq!(shm.read_hdr(1), 1);
        assert_eq!(shm.read_hdr(2), 7);
    }
    let raw = fs::read(&shm_path).unwrap();
    assert_eq!(u32::from_ne_bytes(raw[4..8].try_into().unwrap()), 0);

    let ring_path = dir.0.join("h264.ring").to_string_lossy().into_owned();
    let mut ring = H264RingWriter::new();
    ring.open_at(&ring_path).unwrap();
    ring.update_sps(&PREWARM_800X480_H264[4..24]);
    ring.push_frame(
        1,
        3,
        &PREWARM_800X480_H264[..32],
        &PREWARM_800X480_H264[32..],
    );
    let first_write_pos = {
        let bytes = fs::read(&ring_path).unwrap();
        u32::from_ne_bytes(bytes[12..16].try_into().unwrap())
    };
    assert!(first_write_pos > 0);
    // Re-opening on the same instance must reset internal write cursors to match the zeroed header.
    ring.open_at(&ring_path).unwrap();
    ring.update_sps(&PREWARM_800X480_H264[4..24]);
    ring.push_frame(
        2,
        3,
        &PREWARM_800X480_H264[..32],
        &PREWARM_800X480_H264[32..],
    );
    drop(ring);
    let ring_bytes = fs::read(&ring_path).unwrap();
    assert_eq!(
        u32::from_ne_bytes(ring_bytes[0..4].try_into().unwrap()),
        H264RingWriter::RING_MAGIC
    );
    assert_eq!(
        u32::from_ne_bytes(ring_bytes[12..16].try_into().unwrap()),
        first_write_pos
    );
    assert_eq!(
        u32::from_ne_bytes(ring_bytes[40..44].try_into().unwrap()),
        20
    );
    assert_eq!(
        u64::from_ne_bytes(ring_bytes[24..32].try_into().unwrap()),
        1
    );
}

#[test]
fn video_ipc_server_drains_large_release_burst_without_truncation() {
    let dir = TempDir::new("ipc-burst");
    let sock_path = dir.0.join("video.sock").to_string_lossy().into_owned();

    let mut srv = VideoIpcServer::new(sock_path.clone());
    assert!(srv.bind_listener());
    let client = connect_video_client(&sock_path);
    assert!(srv.accept_pending(|_| {}));

    // Queue 24 release packets (> 16, exceeding 2 * N_CAP) in one burst before draining.
    let expected: Vec<u32> = (0u32..24)
        .map(|i| if i % 5 == 0 { 99 } else { i % 8 })
        .collect();
    for &idx in &expected {
        let rel = DmabufRelease::new(idx);
        let sr = unsafe {
            libc::send(
                client.as_raw_fd(),
                (&raw const rel).cast(),
                size_of::<DmabufRelease>(),
                0,
            )
        };
        assert_eq!(sr, size_of::<DmabufRelease>() as isize);
    }

    let mut got = Vec::new();
    srv.drain_releases(|idx| got.push(idx));
    assert_eq!(got, expected);
    assert!(srv.has_client());
}

#[test]
fn v4l2_common_abi_matches_linux_headers() {
    assert_eq!(size_of::<V4l2Capability>(), 104);
    assert_eq!(size_of::<V4l2Fmtdesc>(), 64);
    assert_eq!(size_of::<V4l2Requestbuffers>(), 20);
    assert_eq!(size_of::<V4l2Exportbuffer>(), 64);
    assert_eq!(size_of::<V4l2EventSubscription>(), 32);
    assert_eq!(V4L2_PIX_FMT_H264, 0x3436_3248);
    assert_eq!(V4L2_PIX_FMT_NV12, 0x3231_564e);
    assert_eq!(V4L2_PIX_FMT_YUV420, 0x3231_5559);
    assert_eq!(V4L2_EVENT_SOURCE_CHANGE, 5);
    assert_eq!(V4L2_BUF_FLAG_ERROR, 0x40);
    assert_eq!(VIDIOC_QUERYCAP, 0x8068_5600);
    assert_eq!(VIDIOC_ENUM_FMT, 0xc040_5602);
    assert_eq!(VIDIOC_REQBUFS, 0xc014_5608);
    assert_eq!(VIDIOC_EXPBUF, 0xc040_5610);
    assert_eq!(VIDIOC_STREAMON, 0x4004_5612);
    assert_eq!(VIDIOC_STREAMOFF, 0x4004_5613);
    assert_eq!(VIDIOC_SUBSCRIBE_EVENT, 0x4020_565a);
}

#[cfg(target_os = "linux")]
#[test]
fn v4l2_target_abi_matches_linux_headers() {
    #[cfg(target_arch = "arm")]
    {
        assert_eq!(size_of::<V4l2Format>(), 204);
        assert_eq!(offset_of!(V4l2Format, fmt), 4);
        assert_eq!(size_of::<V4l2Buffer>(), 68);
        assert_eq!(offset_of!(V4l2Buffer, timestamp), 20);
        assert_eq!(offset_of!(V4l2Buffer, m), 52);
        assert_eq!(offset_of!(V4l2Buffer, request_fd), 64);
        assert_eq!(size_of::<V4l2Event>(), 128);
        assert_eq!(offset_of!(V4l2Event, id), 88);
        assert_eq!(VIDIOC_G_FMT, 0xc0cc_5604);
        assert_eq!(VIDIOC_S_FMT, 0xc0cc_5605);
        assert_eq!(VIDIOC_QUERYBUF, 0xc044_5609);
        assert_eq!(VIDIOC_QBUF, 0xc044_560f);
        assert_eq!(VIDIOC_DQBUF, 0xc044_5611);
        assert_eq!(VIDIOC_DQEVENT, 0x8080_5659);
    }

    #[cfg(target_pointer_width = "64")]
    {
        assert_eq!(size_of::<V4l2Format>(), 208);
        assert_eq!(offset_of!(V4l2Format, fmt), 8);
        assert_eq!(size_of::<V4l2Buffer>(), 88);
        assert_eq!(offset_of!(V4l2Buffer, timestamp), 24);
        assert_eq!(offset_of!(V4l2Buffer, m), 64);
        assert_eq!(offset_of!(V4l2Buffer, request_fd), 80);
        assert_eq!(size_of::<V4l2Event>(), 136);
        assert_eq!(offset_of!(V4l2Event, id), 96);
        assert_eq!(VIDIOC_G_FMT, 0xc0d0_5604);
        assert_eq!(VIDIOC_S_FMT, 0xc0d0_5605);
        assert_eq!(VIDIOC_QUERYBUF, 0xc058_5609);
        assert_eq!(VIDIOC_QBUF, 0xc058_560f);
        assert_eq!(VIDIOC_DQBUF, 0xc058_5611);
        assert_eq!(VIDIOC_DQEVENT, 0x8088_5659);
    }
}

#[test]
fn cli_help_and_invalid_option_exit_codes() {
    let bin = env!("CARGO_BIN_EXE_mzd-vpu");
    let help = Command::new(bin).arg("--help").output().unwrap();
    assert!(help.status.success());
    let stderr = String::from_utf8_lossy(&help.stderr);
    assert!(stderr.contains("--eager-drm-register"));
    assert!(stderr.contains("--no-prewarm"));
    assert!(stderr.contains("--stream-sock"));
    assert!(stderr.contains("--video-sock"));

    let bad = Command::new(bin).arg("--bogus-flag").output().unwrap();
    assert_eq!(bad.status.code(), Some(64));

    let missing_val = Command::new(bin).arg("--stream-sock").output().unwrap();
    assert_eq!(missing_val.status.code(), Some(64));
}
