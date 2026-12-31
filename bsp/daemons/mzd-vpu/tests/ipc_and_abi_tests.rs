// SPDX-License-Identifier: GPL-3.0-or-later
//! Integration tests for `mzd-vpu`:
//! - `StreamFrameReader` framing, cap enforcement, and zero-alloc buffer pool reuse
//! - `VideoIpcServer` `SCM_RIGHTS` FD passing, fail-closed single consumer, dead-peer eviction,
//!   and >16 release-burst draining
//! - `ShmSurface` and `H264RingWriter` RAII & wire-header tests
//! - CLI `--help` / invalid-arg exit-code smoke tests

use mzd_media_sys::unix_ipc::{connect_seqpacket_client, pod_as_bytes_mut, recv_with_scm_rights};
use mzd_protocol::dmabuf::{
    DMABUF_CMD_PRESENT, DMABUF_CMD_REGISTER_V1, DMABUF_CMD_STOP, DmabufPresent, DmabufRegV1,
    DmabufRelease, PRESENT_FLAG_RIGHT_EDGE_LUMA,
};
use mzd_vpu::ipc::{StreamFrameReader, VideoIpcServer, safe_unlink_socket};
use mzd_vpu::mmap::{H264RingWriter, ShmSurface};
use mzd_vpu::prewarm::PREWARM_800X480_H264;
use mzd_vpu::{DST_H, DST_W, SHM_MAGIC};
use std::fs;
use std::io::Write;
use std::mem::size_of;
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

fn recv_reg_with_fds(sock_fd: RawFd, expected_fds: usize) -> (DmabufRegV1, Vec<OwnedFd>) {
    let mut info = DmabufRegV1::default();
    let (n, fds) = recv_with_scm_rights(sock_fd, unsafe { pod_as_bytes_mut(&mut info) }).unwrap();
    assert_eq!((n, fds.len()), (size_of::<DmabufRegV1>(), expected_fds));
    (info, fds)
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
    let sock_path = dir.0.join("video.sock");

    let reg_path = dir.0.join("not-a-sock");
    fs::write(&reg_path, b"keep").unwrap();
    assert!(safe_unlink_socket(&reg_path).is_err());
    assert!(fs::metadata(&reg_path).is_ok());

    let mut srv = VideoIpcServer::new(&sock_path);
    assert!(srv.bind_listener());

    let c1 = connect_seqpacket_client(&sock_path).unwrap();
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
    let c2 = connect_seqpacket_client(&sock_path).unwrap();
    assert!(!srv.accept_pending(|_| {}));
    let mut b = 0u8;
    let r2 = unsafe { libc::recv(c2.as_raw_fd(), (&raw mut b).cast(), 1, 0) };
    assert_eq!(r2, 0, "rejected newcomer must immediately see EOF");
    drop(c2);

    // Dead-peer eviction: closing c1 allows c3 to take over immediately.
    // Call shutdown(SHUT_RDWR) before close so a concurrent test thread's fork()
    // cannot keep the kernel socket open briefly before execve closes O_CLOEXEC fds.
    unsafe {
        let _ = libc::shutdown(c1.as_raw_fd(), libc::SHUT_RDWR);
    }
    drop(c1);
    let c3 = connect_seqpacket_client(&sock_path).unwrap();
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
    let sock_path = dir.0.join("video.sock");

    let mut srv = VideoIpcServer::new(&sock_path);
    assert!(srv.bind_listener());
    let client = connect_seqpacket_client(&sock_path).unwrap();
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
