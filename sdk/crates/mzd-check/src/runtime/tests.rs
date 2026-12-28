// SPDX-License-Identifier: GPL-3.0-or-later
//! Unit tests for `mzd-check` runtime probes and architecture-calibrated latency ceilings.

use super::*;

#[test]
fn default_max_shm_ns_matches_target_architecture() {
    let opts = LiveCheckOptions::default();
    assert_eq!(opts.max_shm_ns, DEFAULT_MAX_SHM_NS);
    #[cfg(target_arch = "arm")]
    assert_eq!(DEFAULT_MAX_SHM_NS, 1500.0);
    #[cfg(not(target_arch = "arm"))]
    assert_eq!(DEFAULT_MAX_SHM_NS, 250.0);
}

#[cfg(target_os = "linux")]
#[test]
fn dmabuf_seqpacket_probe_verifies_unheld_register_v2_and_busy_single_consumer() {
    use super::probes::{DMABUF_CMD_REGISTER_V2, probe_dmabuf_seqpacket_server};
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;
    use std::thread;

    let dir = std::env::temp_dir().join(format!("mzd-check-dmabuf-test-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let sock_path = dir.join("camera.sock");

    let path_c = CString::new(sock_path.as_os_str().as_bytes()).unwrap();
    let mut addr: libc::sockaddr_un = unsafe { std::mem::zeroed() };
    addr.sun_family = libc::AF_UNIX as libc::sa_family_t;
    let bytes = path_c.as_bytes_with_nul();
    unsafe {
        std::ptr::copy_nonoverlapping(
            bytes.as_ptr(),
            addr.sun_path.as_mut_ptr().cast(),
            bytes.len(),
        );
    }

    let lfd = unsafe { libc::socket(libc::AF_UNIX, libc::SOCK_SEQPACKET | libc::SOCK_CLOEXEC, 0) };
    assert!(lfd >= 0);
    assert_eq!(
        unsafe {
            libc::bind(
                lfd,
                (&addr as *const libc::sockaddr_un).cast(),
                std::mem::size_of::<libc::sockaddr_un>() as libc::socklen_t,
            )
        },
        0
    );
    assert_eq!(unsafe { libc::listen(lfd, 4) }, 0);

    let srv = thread::spawn(move || {
        // Connection 1 (unheld): send 40 B REGISTER_BUFFERS_V2 + 1 SCM_RIGHTS fd
        let c1 = unsafe { libc::accept(lfd, std::ptr::null_mut(), std::ptr::null_mut()) };
        assert!(c1 >= 0);
        let mut pipe_fds = [-1 as libc::c_int; 2];
        assert_eq!(unsafe { libc::pipe(pipe_fds.as_mut_ptr()) }, 0);

        let mut payload = [0u8; 40];
        payload[0..4].copy_from_slice(&DMABUF_CMD_REGISTER_V2.to_le_bytes());
        payload[4..8].copy_from_slice(&1u32.to_le_bytes());
        payload[8..12].copy_from_slice(&800u32.to_le_bytes());
        payload[12..16].copy_from_slice(&480u32.to_le_bytes());

        let mut iov = libc::iovec {
            iov_base: payload.as_mut_ptr().cast(),
            iov_len: payload.len(),
        };
        #[repr(C)]
        struct Cbuf([u64; 8]);
        let mut cbuf = Cbuf([0u64; 8]);
        let mut msg: libc::msghdr = unsafe { std::mem::zeroed() };
        msg.msg_iov = &mut iov;
        msg.msg_iovlen = 1 as _;
        msg.msg_control = cbuf.0.as_mut_ptr().cast();
        msg.msg_controllen =
            unsafe { libc::CMSG_SPACE(std::mem::size_of::<libc::c_int>() as u32) } as _;
        unsafe {
            let cmsg = libc::CMSG_FIRSTHDR(&msg);
            (*cmsg).cmsg_level = libc::SOL_SOCKET;
            (*cmsg).cmsg_type = libc::SCM_RIGHTS;
            (*cmsg).cmsg_len = libc::CMSG_LEN(std::mem::size_of::<libc::c_int>() as u32) as _;
            std::ptr::write_unaligned(libc::CMSG_DATA(cmsg) as *mut libc::c_int, pipe_fds[0]);
            assert_eq!(libc::sendmsg(c1, &msg, libc::MSG_NOSIGNAL), 40);
            libc::close(pipe_fds[0]);
            libc::close(pipe_fds[1]);
            libc::close(c1);
        }

        // Connection 2 (busy): immediately close newcomer (fail-closed single consumer)
        let c2 = unsafe { libc::accept(lfd, std::ptr::null_mut(), std::ptr::null_mut()) };
        assert!(c2 >= 0);
        unsafe {
            libc::close(c2);
            libc::close(lfd);
        }
    });

    let msg1 = probe_dmabuf_seqpacket_server("camera.sock", &sock_path, Duration::from_millis(500))
        .expect("unheld REGISTER_BUFFERS_V2 probe should pass");
    assert!(
        msg1.contains("REGISTER_BUFFERS_V2 bufs=1 800x480"),
        "got: {msg1}"
    );

    let msg2 = probe_dmabuf_seqpacket_server("camera.sock", &sock_path, Duration::from_millis(500))
        .expect("busy single-consumer probe should pass");
    assert!(msg2.contains("held by live Guest"), "got: {msg2}");

    srv.join().unwrap();
    let _ = std::fs::remove_dir_all(&dir);
}
