// SPDX-License-Identifier: GPL-3.0-or-later
//! Unit and integration tests for `mzd-media-sys` (`MmapRegion`, `SingleConsumerServer`,
//! `SCM_RIGHTS` FD-passing, and V4L2 helper contracts; full struct/offset/ioctl ABI locks are
//! verified at compile time in `src/v4l2.rs`).

use mzd_media_sys::mmap::{MmapRegion, ensure_parent_dir_no_symlink, open_rw_shm_file};
use mzd_media_sys::unix_ipc::{
    SingleConsumerServer, bind_unix_listener, connect_seqpacket_client, peer_is_dead,
    recv_packet_nonblock, recv_with_scm_rights, safe_unlink_socket, send_exact_nonblock,
    send_with_scm_rights,
};
use mzd_media_sys::v4l2::{
    V4L2_BUF_TYPE_VIDEO_CAPTURE, V4L2_MEMORY_MMAP, V4L2_PIX_FMT_H264, V4L2_PIX_FMT_RGB565,
    mmap_buffer,
};
use std::fs;
use std::os::fd::AsRawFd;
use std::os::unix::fs::symlink;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

static TEST_SEQ: AtomicU64 = AtomicU64::new(1);

struct TempDir(PathBuf);
impl TempDir {
    fn new(tag: &str) -> Self {
        let id = TEST_SEQ.fetch_add(1, Ordering::Relaxed);
        let p =
            std::env::temp_dir().join(format!("mzd-media-sys-{tag}-{}-{id}", std::process::id()));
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

#[test]
fn mmap_region_subslice_bounds_and_shm_helpers() {
    let dir = TempDir::new("mmap");
    let shm_path = dir.0.join("sub/test.shm");
    let fd = open_rw_shm_file(&shm_path, 0o640, 4096, true).unwrap();
    let mut region = MmapRegion::map_rw_shared(fd.as_raw_fd(), 4096, 0).unwrap();
    assert_eq!(region.len(), 4096);
    assert!(!region.is_empty());
    assert!(region.subslice(4090, 16).is_none());
    assert!(region.subslice_mut(usize::MAX, 1).is_none());
    region.subslice_mut(64, 4).unwrap().copy_from_slice(b"MZD!");
    assert_eq!(region.subslice(64, 4), Some(&b"MZD!"[..]));
    drop(region);
    drop(fd);

    // preserve_larger=true keeps existing larger file intact.
    let fd2 = open_rw_shm_file(&shm_path, 0o640, 128, true).unwrap();
    drop(fd2);
    assert_eq!(fs::metadata(&shm_path).unwrap().len(), 4096);

    // Symlinked parent directory fails closed.
    let link_parent = dir.0.join("link-parent");
    symlink(dir.0.join("sub"), &link_parent).unwrap();
    assert!(ensure_parent_dir_no_symlink(&link_parent.join("x.shm"), 0o750).is_err());
}

#[test]
fn single_consumer_server_scm_rights_and_raii_cleanup() {
    let dir = TempDir::new("ipc");
    let non_sock = dir.0.join("regular");
    fs::write(&non_sock, b"keep").unwrap();
    assert!(safe_unlink_socket(&non_sock).is_err());
    assert!(bind_unix_listener(&non_sock, true).is_err());
    assert!(non_sock.exists());

    let sock_path = dir.0.join("media.sock");
    let mut srv = SingleConsumerServer::new(&sock_path, 0xDEAD_BEEF);
    srv.bind().unwrap();
    assert!(srv.is_listening());

    // Duplicate active listener fails closed (probe connects and immediately closes).
    assert!(bind_unix_listener(&sock_path, true).is_err());
    if let Some(probe_conn) = srv.accept_next() {
        assert!(peer_is_dead(probe_conn.as_raw_fd()));
    }

    let client = connect_seqpacket_client(&sock_path).unwrap();
    let conn = srv.accept_next().unwrap();
    srv.set_client(conn);
    assert!(!srv.client_is_dead());

    let f1 = fs::File::create(dir.0.join("fd0")).unwrap();
    let f2 = fs::File::create(dir.0.join("fd1")).unwrap();
    send_with_scm_rights(
        srv.client_raw_fd().unwrap(),
        b"REG1",
        &[f1.as_raw_fd(), f2.as_raw_fd()],
    )
    .unwrap();

    let mut payload = [0u8; 4];
    let (n, got_fds) = recv_with_scm_rights(client.as_raw_fd(), &mut payload).unwrap();
    assert_eq!((n, &payload, got_fds.len()), (4, b"REG1", 2));

    send_exact_nonblock(client.as_raw_fd(), b"REL0").unwrap();
    let mut rx = [0u8; 4];
    assert_eq!(
        recv_packet_nonblock(srv.client_raw_fd().unwrap(), &mut rx).unwrap(),
        4
    );
    assert_eq!(&rx, b"REL0");

    // Drop sends stop word and unlinks socket cleanly.
    drop(srv);
    let mut stop_word = 0u32;
    assert_eq!(
        unsafe { libc::recv(client.as_raw_fd(), (&raw mut stop_word).cast(), 4, 0) },
        4
    );
    assert_eq!(stop_word, 0xDEAD_BEEF);
    assert!(!sock_path.exists());
}

#[test]
fn v4l2_helpers_and_fourccs() {
    assert_eq!(V4L2_PIX_FMT_H264, 0x3436_3248);
    assert_eq!(V4L2_PIX_FMT_RGB565, 0x5042_4752);
    let buf = mmap_buffer(V4L2_BUF_TYPE_VIDEO_CAPTURE, 3);
    assert_eq!(
        (buf.type_, buf.memory, buf.index),
        (V4L2_BUF_TYPE_VIDEO_CAPTURE, V4L2_MEMORY_MMAP, 3)
    );
}
