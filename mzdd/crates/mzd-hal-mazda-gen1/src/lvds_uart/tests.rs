// SPDX-License-Identifier: GPL-3.0-or-later
use super::*;

#[test]
fn cold_link_settle_delay_bounds_early_uptime_and_is_zero_once_settled() {
    assert_eq!(cold_link_settle_delay_ms("0.04 0.00"), 110);
    assert_eq!(cold_link_settle_delay_ms("0.15 0.00"), 0);
    assert_eq!(cold_link_settle_delay_ms("12.34 5.67"), 0);
    assert_eq!(cold_link_settle_delay_ms("invalid"), 0);
}

#[test]
fn brightness_cmd_checksum_and_clamp() {
    let cmd = encode_brightness_cmd(5_000);
    let sum = cmd[..10].iter().fold(0u8, |a, &b| a.wrapping_add(b));
    assert_eq!(cmd[10], sum);
    assert_eq!(u16::from_le_bytes([cmd[8], cmd[9]]), 5_000);
    let max_cmd = encode_brightness_cmd(50_000);
    assert_eq!(u16::from_le_bytes([max_cmd[8], max_cmd[9]]), 10_000);
}

#[test]
fn touch_frame_decodes_zero_alloc_batch() {
    // Single-finger Down at x=400, y_inv=239 -> y=240, slot 0 (raw_id=2)
    let x: u16 = 400;
    let y_inv: u16 = 239;
    let mut pkt = [0u8; 13];
    pkt[0..5].copy_from_slice(&[0x79, 0x02, 0x00, 0x08, 0x03]);
    pkt[5] = 2; // slot 0
    pkt[6] = 0x01; // Down
    pkt[7] = (x >> 2) as u8;
    pkt[8] = (y_inv >> 2) as u8;
    pkt[9] = (((x & 0x03) << 6) | ((y_inv & 0x03) << 2)) as u8;
    pkt[12] = pkt[..12].iter().fold(0u8, |a, &b| a.wrapping_add(b));

    let mut seq = 0u32;
    let batch = decode_touch_frame(&pkt, 1234, &mut seq).expect("valid frame");
    assert_eq!(batch.len, 1);
    assert_eq!(batch.events[0].code, 0);
    assert_eq!(batch.events[0].phase, InputPhase::Down as u8);
    assert_eq!(batch.events[0].x, 400);
    assert_eq!(batch.events[0].y, 240);
    assert_eq!(seq, 1);
}

fn build_wire_contacts(contacts: &[(u8, u8, u16, u16)]) -> Vec<u8> {
    let count = contacts.len().max(1);
    let body_len = 1 + count * 7;
    let mut pkt = vec![0u8; 4 + body_len + 1];
    pkt[0..5].copy_from_slice(&[0x79, 0x02, 0x00, body_len as u8, 0x03]);
    if contacts.is_empty() {
        // Mazda3 idle/finger-lift frame: valid checksummed 13 B frame with raw_id=0 (< 2).
        pkt[5] = 0;
    } else {
        for (i, &(raw_id, state, x, y_inv)) in contacts.iter().enumerate() {
            let rec = &mut pkt[5 + i * 7..5 + (i + 1) * 7];
            rec[0] = raw_id;
            rec[1] = state;
            rec[2] = (x >> 2) as u8;
            rec[3] = (y_inv >> 2) as u8;
            rec[4] = (((x & 0x03) << 6) | ((y_inv & 0x03) << 2)) as u8;
        }
    }
    let csum_idx = 4 + body_len;
    pkt[csum_idx] = pkt[..csum_idx]
        .iter()
        .fold(0u8, |acc, &b| acc.wrapping_add(b));
    pkt
}

#[test]
fn touch_tracker_single_tap_and_drag_emit_up_on_empty_mazda_frame() {
    let mut tracker = LvdsTouchTracker::new();
    let mut raw_seq = 0u32;
    let mut seq = 0u32;

    // 1. Single tap: Down -> empty checksummed frame (len==0) synthesizes Up at exact coords.
    let down_pkt = build_wire_contacts(&[(2, 0x01, 400, 239)]);
    let down_batch = decode_touch_frame(&down_pkt, 100, &mut raw_seq).expect("down frame");
    let t1 = tracker.process_frame(&down_batch, 100, &mut seq);
    assert_eq!(t1.len, 1);
    assert_eq!(t1.events[0].phase, InputPhase::Down as u8);
    assert_eq!(
        (t1.events[0].code, t1.events[0].x, t1.events[0].y),
        (0, 400, 240)
    );
    assert!(tracker.any_active());

    let empty_pkt = build_wire_contacts(&[]);
    let empty_batch = decode_touch_frame(&empty_pkt, 120, &mut raw_seq).expect("empty lift");
    assert_eq!(empty_batch.len, 0);
    let t2 = tracker.process_frame(&empty_batch, 120, &mut seq);
    assert_eq!(t2.len, 1);
    assert_eq!(t2.events[0].phase, InputPhase::Up as u8);
    assert_eq!(
        (t2.events[0].code, t2.events[0].x, t2.events[0].y),
        (0, 400, 240)
    );
    assert!(!tracker.any_active());

    // Subsequent empty frames emit zero duplicate Up events.
    let t3 = tracker.process_frame(&empty_batch, 130, &mut seq);
    assert_eq!(t3.len, 0);

    // 2. Drag: Down -> Move -> Move (even if MCU repeats state=0x01) -> Up at last drag point.
    let f1 = decode_touch_frame(
        &build_wire_contacts(&[(2, 0x01, 100, 200)]),
        200,
        &mut raw_seq,
    )
    .unwrap();
    let f2 = decode_touch_frame(
        &build_wire_contacts(&[(2, 0x01, 150, 200)]),
        210,
        &mut raw_seq,
    )
    .unwrap();
    let f3 = decode_touch_frame(
        &build_wire_contacts(&[(2, 0x02, 220, 180)]),
        220,
        &mut raw_seq,
    )
    .unwrap();
    let f4 = decode_touch_frame(&empty_pkt, 230, &mut raw_seq).unwrap();

    let d1 = tracker.process_frame(&f1, 200, &mut seq);
    let d2 = tracker.process_frame(&f2, 210, &mut seq);
    let d3 = tracker.process_frame(&f3, 220, &mut seq);
    let d4 = tracker.process_frame(&f4, 230, &mut seq);
    assert_eq!(d1.events[0].phase, InputPhase::Down as u8);
    assert_eq!(d2.events[0].phase, InputPhase::Move as u8);
    assert_eq!(d3.events[0].phase, InputPhase::Move as u8);
    assert_eq!(d4.len, 1);
    assert_eq!(d4.events[0].phase, InputPhase::Up as u8);
    assert_eq!((d4.events[0].x, d4.events[0].y), (220, 299));
}

#[test]
fn touch_tracker_explicit_up_no_duplicate_two_finger_pinch_and_failsafe_timeout() {
    let mut tracker = LvdsTouchTracker::new();
    let mut raw_seq = 0u32;
    let mut seq = 0u32;
    let empty_batch =
        decode_touch_frame(&build_wire_contacts(&[]), 10, &mut raw_seq).expect("empty");

    // 1. Explicit state==0x20 lift emits exactly one Up; next empty frame emits zero events.
    let down = decode_touch_frame(
        &build_wire_contacts(&[(2, 0x01, 300, 100)]),
        50,
        &mut raw_seq,
    )
    .unwrap();
    let up_explicit = decode_touch_frame(
        &build_wire_contacts(&[(2, 0x20, 305, 100)]),
        60,
        &mut raw_seq,
    )
    .unwrap();
    assert_eq!(
        tracker.process_frame(&down, 50, &mut seq).events[0].phase,
        InputPhase::Down as u8
    );
    let u1 = tracker.process_frame(&up_explicit, 60, &mut seq);
    assert_eq!(u1.len, 1);
    assert_eq!(u1.events[0].phase, InputPhase::Up as u8);
    assert_eq!(u1.events[0].x, 305);
    assert_eq!(tracker.process_frame(&empty_batch, 70, &mut seq).len, 0);

    // 2. 2-finger pinch: lift slot 1 while slot 0 held -> only slot 1 gets Up, then lift slot 0.
    let both_down = decode_touch_frame(
        &build_wire_contacts(&[(2, 0x01, 200, 200), (3, 0x01, 500, 200)]),
        100,
        &mut raw_seq,
    )
    .unwrap();
    let p1 = tracker.process_frame(&both_down, 100, &mut seq);
    assert_eq!(p1.len, 2);
    assert_eq!(p1.events[0].phase, InputPhase::Down as u8);
    assert_eq!(p1.events[1].phase, InputPhase::Down as u8);

    let only_slot0 = decode_touch_frame(
        &build_wire_contacts(&[(2, 0x02, 210, 200)]),
        110,
        &mut raw_seq,
    )
    .unwrap();
    let p2 = tracker.process_frame(&only_slot0, 110, &mut seq);
    assert_eq!(p2.len, 2);
    assert_eq!(
        (p2.events[0].code, p2.events[0].phase, p2.events[0].x),
        (0, InputPhase::Move as u8, 210)
    );
    assert_eq!(
        (p2.events[1].code, p2.events[1].phase, p2.events[1].x),
        (1, InputPhase::Up as u8, 500)
    );

    let p3 = tracker.process_frame(&empty_batch, 120, &mut seq);
    assert_eq!(p3.len, 1);
    assert_eq!(
        (p3.events[0].code, p3.events[0].phase, p3.events[0].x),
        (0, InputPhase::Up as u8, 210)
    );
    assert!(!tracker.any_active());

    // 3. 250 ms failsafe release on dropped UART polls (including u32 millisecond wraparound).
    let near_wrap = u32::MAX - 100;
    let held = decode_touch_frame(
        &build_wire_contacts(&[(2, 0x01, 610, 120), (3, 0x01, 650, 120)]),
        near_wrap,
        &mut raw_seq,
    )
    .unwrap();
    assert_eq!(tracker.process_frame(&held, near_wrap, &mut seq).len, 2);
    // +249 ms: still inside failsafe window -> no premature release.
    assert_eq!(
        tracker
            .poll_timeout_release(
                near_wrap.wrapping_add(LVDS_TOUCH_FAILSAFE_RELEASE_MS - 1),
                &mut seq
            )
            .len,
        0
    );
    // +250 ms (wrapped past u32::MAX): synthesizes Up for both held slots and clears them.
    let rel = tracker.poll_timeout_release(
        near_wrap.wrapping_add(LVDS_TOUCH_FAILSAFE_RELEASE_MS),
        &mut seq,
    );
    assert_eq!(rel.len, 2);
    assert_eq!(
        (rel.events[0].code, rel.events[0].phase, rel.events[0].x),
        (0, InputPhase::Up as u8, 610)
    );
    assert_eq!(
        (rel.events[1].code, rel.events[1].phase, rel.events[1].x),
        (1, InputPhase::Up as u8, 650)
    );
    assert!(!tracker.any_active());
    // No duplicate release on subsequent polls.
    assert_eq!(
        tracker
            .poll_timeout_release(near_wrap.wrapping_add(300), &mut seq)
            .len,
        0
    );
}

#[test]
fn lvds_sleep_and_normal_mode_frames_match_stock_wire_checksum() {
    let sleep_sum = LVDS_SLEEP_MODE_CMD[..10]
        .iter()
        .fold(0u8, |acc, &b| acc.wrapping_add(b));
    assert_eq!(sleep_sum, 0x87);
    assert_eq!(LVDS_SLEEP_MODE_CMD[10], sleep_sum);
    assert_eq!(
        LVDS_SLEEP_MODE_CMD,
        [0x79, 0x04, 0x00, 0x06, 0x01, 0x01, 0x01, 0x01, 0x00, 0x00, 0x87]
    );

    let normal_sum = LVDS_NORMAL_MODE_CMD[..10]
        .iter()
        .fold(0u8, |acc, &b| acc.wrapping_add(b));
    assert_eq!(normal_sum, 0x88);
    assert_eq!(LVDS_NORMAL_MODE_CMD[10], normal_sum);
    // Mode byte 7 flips 0x01 (sleep) <-> 0x02 (normal); all header/tail bytes match 1:1.
    assert_eq!(&LVDS_SLEEP_MODE_CMD[..7], &LVDS_NORMAL_MODE_CMD[..7]);
    assert_eq!(LVDS_SLEEP_MODE_CMD[7], 0x01);
    assert_eq!(LVDS_NORMAL_MODE_CMD[7], 0x02);
    assert_eq!(&LVDS_SLEEP_MODE_CMD[8..10], &LVDS_NORMAL_MODE_CMD[8..10]);
}

#[cfg(target_os = "linux")]
fn build_touch_pkt(x: u16, y_inv: u16, state: u8) -> [u8; 13] {
    let mut pkt = [0u8; 13];
    pkt[0..5].copy_from_slice(&[0x79, 0x02, 0x00, 0x08, 0x03]);
    pkt[5] = 2; // slot 0
    pkt[6] = state;
    pkt[7] = (x >> 2) as u8;
    pkt[8] = (y_inv >> 2) as u8;
    pkt[9] = (((x & 0x03) << 6) | ((y_inv & 0x03) << 2)) as u8;
    pkt[12] = pkt[..12].iter().fold(0u8, |a, &b| a.wrapping_add(b));
    pkt
}

#[cfg(target_os = "linux")]
fn open_linux_pty_pair() -> (libc::c_int, String) {
    use std::ffi::CStr;
    unsafe {
        let master = libc::posix_openpt(libc::O_RDWR | libc::O_NOCTTY);
        assert!(master >= 0, "posix_openpt failed");
        assert_eq!(libc::grantpt(master), 0, "grantpt failed");
        assert_eq!(libc::unlockpt(master), 0, "unlockpt failed");
        let name_ptr = libc::ptsname(master);
        assert!(!name_ptr.is_null(), "ptsname failed");
        let slave_path = CStr::from_ptr(name_ptr).to_string_lossy().into_owned();
        (master, slave_path)
    }
}

#[cfg(target_os = "linux")]
#[test]
fn poll_reader_uses_single_poll_on_idle_and_reassembles_split_touch_frame() {
    use super::linux::read_touch_frame_polled;
    let mut fds = [-1 as libc::c_int; 2];
    assert_eq!(unsafe { libc::pipe(fds.as_mut_ptr()) }, 0);
    let rfd = fds[0];
    let wfd = fds[1];
    unsafe {
        let flags = libc::fcntl(rfd, libc::F_GETFL);
        assert!(flags >= 0);
        assert_eq!(libc::fcntl(rfd, libc::F_SETFL, flags | libc::O_NONBLOCK), 0);
    }

    // 1. Idle timeout: must block cleanly in libc::poll() with <= 2 syscalls (zero 250 us spin!)
    let mut seq = 0u32;
    let (none, polls) = read_touch_frame_polled(rfd, 100, &mut seq, Duration::from_millis(5));
    assert!(none.is_none());
    assert!(
        polls <= 2,
        "idle LVDS wait spun {polls} poll calls (expected <= 2, zero busy spin)"
    );

    // 2. Split-write touch frame wakes immediately via poll() and decodes cleanly
    let pkt = build_touch_pkt(600, 100, 0x01);
    let writer = std::thread::spawn(move || {
        unsafe {
            libc::write(wfd, pkt[..6].as_ptr() as *const libc::c_void, 6);
        }
        std::thread::sleep(Duration::from_millis(2));
        unsafe {
            libc::write(wfd, pkt[6..].as_ptr() as *const libc::c_void, 7);
        }
        wfd
    });

    let (batch, rx_polls) = read_touch_frame_polled(rfd, 250, &mut seq, Duration::from_millis(50));
    let wfd = writer.join().unwrap();
    let batch = batch.expect("decoded split touch frame");
    assert_eq!(batch.len, 1);
    assert_eq!(batch.events[0].x, 600);
    assert_eq!(batch.events[0].y, 379);
    assert!(rx_polls <= 4, "unexpectedly high poll calls: {rx_polls}");

    // 3. Peer EOF (POLLHUP) exits immediately with 1 poll call (no 100% CPU spin!)
    unsafe {
        libc::close(wfd);
    }
    let (eof_res, eof_polls) =
        read_touch_frame_polled(rfd, 300, &mut seq, Duration::from_millis(20));
    assert!(eof_res.is_none());
    assert_eq!(eof_polls, 1);
    unsafe {
        libc::close(rfd);
    }
}

#[cfg(target_os = "linux")]
fn read_pty_termios(fd: libc::c_int) -> libc::termios {
    unsafe {
        let mut t: libc::termios = std::mem::zeroed();
        assert_eq!(libc::tcgetattr(fd, &mut t), 0);
        t
    }
}

#[cfg(target_os = "linux")]
fn read_pty_wire_exact(master: libc::c_int, want_len: usize) -> Vec<u8> {
    use std::time::Instant;
    let mut out = Vec::new();
    let deadline = Instant::now() + Duration::from_millis(50);
    while out.len() < want_len && Instant::now() < deadline {
        let mut chunk = [0u8; 64];
        let n = unsafe { libc::read(master, chunk.as_mut_ptr() as *mut libc::c_void, chunk.len()) };
        if n > 0 {
            out.extend_from_slice(&chunk[..n as usize]);
        } else {
            std::thread::sleep(Duration::from_millis(1));
        }
    }
    out
}

#[cfg(target_os = "linux")]
fn verify_lvds_pty_termios_and_split_touch(
    lvds: &mut super::linux::LvdsUart,
    master: libc::c_int,
    sfd: libc::c_int,
    seq: &mut u32,
) -> libc::c_int {
    let (tio_off, tio_on, rx_en_init) = lvds.debug_termios_and_state();
    assert!(
        !rx_en_init,
        "LvdsUart::open must leave RX disabled initially"
    );
    assert_eq!(
        tio_off.c_cflag & libc::CREAD,
        0,
        "tio_rx_off must clear CREAD to prevent UART1 0xFF-flood soft resets"
    );
    assert_ne!(
        tio_on.c_cflag & libc::CREAD,
        0,
        "tio_rx_on must enable CREAD strictly during the reply window"
    );
    assert_ne!(
        tio_off.c_cflag & libc::PARENB,
        0,
        "even parity must be enabled"
    );
    assert_eq!(
        tio_off.c_cflag & libc::PARODD,
        0,
        "odd parity must be cleared"
    );
    assert_eq!(tio_off.c_cc[libc::VMIN], 1);
    assert_eq!(tio_on.c_cc[libc::VMIN], 1);
    assert_eq!(tio_on.c_cc[libc::VTIME], 0);

    let t0 = read_pty_termios(sfd);
    assert_eq!(
        t0.c_cc[libc::VMIN],
        1,
        "kernel PTY VMIN must be 1 for Linux n_tty_poll"
    );
    assert_eq!(t0.c_cc[libc::VTIME], 0);

    let pkt = build_touch_pkt(512, 120, 0x01);
    let responder = std::thread::spawn(move || {
        let mut cmd_buf = [0u8; 11];
        let mut read_total = 0usize;
        while read_total < cmd_buf.len() {
            let n = unsafe {
                libc::read(
                    master,
                    cmd_buf[read_total..].as_mut_ptr() as *mut libc::c_void,
                    cmd_buf.len() - read_total,
                )
            };
            assert!(n > 0, "expected 11-byte LVDS touch poll cmd on PTY master");
            read_total += n as usize;
        }
        assert_eq!(cmd_buf, LVDS_TOUCH_POLL_CMD);
        std::thread::sleep(Duration::from_micros(500));
        unsafe {
            assert_eq!(
                libc::write(master, pkt[..5].as_ptr() as *const libc::c_void, 5),
                5
            );
        }
        std::thread::sleep(Duration::from_micros(300));
        unsafe {
            assert_eq!(
                libc::write(master, pkt[5..].as_ptr() as *const libc::c_void, 8),
                8
            );
        }
        master
    });

    let batch = lvds
        .poll_touch_frame(500, seq)
        .expect("poll_touch_frame must decode split reply over real Linux PTY");
    let master = responder.join().unwrap();
    assert_eq!(batch.len, 1);
    assert_eq!(batch.events[0].x, 512);
    assert_eq!(batch.events[0].y, 359);
    assert!(
        !lvds.debug_termios_and_state().2,
        "CREAD must be cleared immediately after poll_touch_frame returns"
    );
    master
}

#[cfg(target_os = "linux")]
fn verify_lvds_pty_sleep_disarm_and_wake(lvds: &mut super::linux::LvdsUart, master: libc::c_int) {
    lvds.set_brightness(5_000).expect("set brightness on PTY");
    assert!(
        !lvds.debug_termios_and_state().2,
        "CREAD must remain cleared after set_brightness"
    );
    let mut drain = [0u8; 64];
    let _ = unsafe { libc::read(master, drain.as_mut_ptr() as *mut libc::c_void, drain.len()) };

    lvds.send_sleep_mode().expect("send sleep mode on PTY");
    assert!(
        !lvds.debug_termios_and_state().2,
        "CREAD must remain cleared after send_sleep_mode"
    );
    let mut expected_sleep_wire = Vec::with_capacity(22);
    expected_sleep_wire.extend_from_slice(&encode_brightness_cmd(0));
    expected_sleep_wire.extend_from_slice(&LVDS_SLEEP_MODE_CMD);
    assert_eq!(
        read_pty_wire_exact(master, 22),
        expected_sleep_wire,
        "send_sleep_mode must transmit brightness(0) followed by Stock LVDS_SLEEP_MODE_CMD"
    );

    lvds.disarm_hdcp_dark();
    assert!(
        !lvds.debug_termios_and_state().2,
        "CREAD must remain cleared after disarm_hdcp_dark"
    );
    let mut expected_disarm_wire = Vec::with_capacity(32);
    expected_disarm_wire.extend_from_slice(&LVDS_SER_HDCP_OFF_CMD);
    expected_disarm_wire.extend_from_slice(&LVDS_DESER_HDCP_OFF_CMD);
    expected_disarm_wire.extend_from_slice(&encode_brightness_cmd(0));
    expected_disarm_wire.extend_from_slice(&LVDS_SLEEP_MODE_CMD);
    assert_eq!(
        read_pty_wire_exact(master, 32),
        expected_disarm_wire,
        "disarm_hdcp_dark must transmit SER/DESER HDCP-off + PWM=0 + LVDS_SLEEP_MODE_CMD"
    );

    lvds.send_cold_wake();
    assert!(
        !lvds.debug_termios_and_state().2,
        "CREAD must remain cleared after send_cold_wake"
    );
    let mut expected_wake_wire = Vec::with_capacity(37);
    expected_wake_wire.extend_from_slice(&LVDS_SER_HDCP_OFF_CMD);
    expected_wake_wire.extend_from_slice(&LVDS_DESER_HDCP_OFF_CMD);
    expected_wake_wire.extend_from_slice(&LVDS_DESER_AUTO_RESET_CMD);
    expected_wake_wire.extend_from_slice(&encode_brightness_cmd(0));
    expected_wake_wire.extend_from_slice(&LVDS_NORMAL_MODE_CMD);
    assert_eq!(
        read_pty_wire_exact(master, 37),
        expected_wake_wire,
        "send_cold_wake must transmit HDCP-off + AUTO_RESET + PWM=0 BEFORE LVDS_NORMAL_MODE_CMD"
    );
}

#[cfg(target_os = "linux")]
#[test]
fn pty_lvds_uart_enforces_cread_gating_vmin1_and_decodes_split_touch_frames() {
    use super::linux::{read_touch_frame_polled, LvdsUart};
    use std::os::unix::fs::OpenOptionsExt;
    use std::os::unix::io::AsRawFd;
    use std::time::Instant;

    let (master, slave_path) = open_linux_pty_pair();
    unsafe {
        let mut mtio: libc::termios = std::mem::zeroed();
        assert_eq!(libc::tcgetattr(master, &mut mtio), 0);
        libc::cfmakeraw(&mut mtio);
        assert_eq!(libc::tcsetattr(master, libc::TCSANOW, &mtio), 0);
    }

    let mut lvds = LvdsUart::open(&slave_path).expect("open LvdsUart on PTY");
    let check_slave = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .custom_flags(libc::O_NONBLOCK | libc::O_NOCTTY)
        .open(&slave_path)
        .expect("open PTY slave for termios inspection");
    let sfd = check_slave.as_raw_fd();
    let mut seq = 0u32;

    let master = verify_lvds_pty_termios_and_split_touch(&mut lvds, master, sfd, &mut seq);
    verify_lvds_pty_sleep_disarm_and_wake(&mut lvds, master);

    // 4. Empty PTY with VMIN=1 waits the full deadline cleanly (<= 2 poll calls).
    let t_start = Instant::now();
    let (none, idle_polls) = read_touch_frame_polled(sfd, 600, &mut seq, Duration::from_millis(8));
    assert!(none.is_none());
    assert!(
        t_start.elapsed() >= Duration::from_millis(6),
        "empty PTY aborted prematurely in {:?} (expected full ~8 ms wait)",
        t_start.elapsed()
    );
    assert!(
        idle_polls <= 2,
        "empty VMIN=1 PTY spun {idle_polls} poll calls (expected <= 2)"
    );

    // 5. Even on a misconfigured VMIN=0 TTY, read_touch_frame_polled() must NOT abort on
    //    transient n==0 and must still decode a frame arriving 3 ms later!
    unsafe {
        let mut t_vmin0 = read_pty_termios(sfd);
        t_vmin0.c_cc[libc::VMIN] = 0;
        t_vmin0.c_cc[libc::VTIME] = 0;
        assert_eq!(libc::tcsetattr(sfd, libc::TCSANOW, &t_vmin0), 0);
    }
    let pkt2 = build_touch_pkt(200, 300, 0x20);
    let delayed_writer = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(3));
        unsafe {
            assert_eq!(
                libc::write(master, pkt2.as_ptr() as *const libc::c_void, pkt2.len()),
                pkt2.len() as isize
            );
        }
        master
    });
    let (delayed_batch, _) = read_touch_frame_polled(sfd, 700, &mut seq, Duration::from_millis(40));
    let master = delayed_writer.join().unwrap();
    let delayed_batch = delayed_batch.expect("VMIN=0 TTY must not break prematurely on n==0");
    assert_eq!(delayed_batch.len, 1);
    assert_eq!(delayed_batch.events[0].x, 200);
    assert_eq!(delayed_batch.events[0].y, 179);
    assert_eq!(delayed_batch.events[0].phase, InputPhase::Up as u8);

    drop(check_slave);
    drop(lvds);
    unsafe {
        libc::close(master);
    }
}

/// Real Linux PTY end-to-end test proving `LvdsUart` + `LvdsTouchTracker` synthesize clean
/// `InputPhase::Up` lifts both on Mazda's 0-contact lift frame (`raw_id = 0`) AND on
/// stale-contact timeout (`LVDS_TOUCH_FAILSAFE_RELEASE_MS`) when Display MCU frames drop!
#[cfg(target_os = "linux")]
#[test]
fn pty_lvds_uart_end_to_end_zero_contact_lift_and_stale_timeout_release() {
    use super::linux::LvdsUart;
    use std::os::unix::io::RawFd;
    use std::time::Instant;

    let (master, slave_path) = open_linux_pty_pair();
    // Keep master raw & non-blocking so we can drain poll queries and inject touch frames cleanly.
    unsafe {
        let mut mtio: libc::termios = std::mem::zeroed();
        assert_eq!(libc::tcgetattr(master, &mut mtio), 0);
        libc::cfmakeraw(&mut mtio);
        assert_eq!(libc::tcsetattr(master, libc::TCSANOW, &mtio), 0);
        let mflags = libc::fcntl(master, libc::F_GETFL);
        assert!(mflags >= 0);
        assert_eq!(
            libc::fcntl(master, libc::F_SETFL, mflags | libc::O_NONBLOCK),
            0
        );
    }

    let mut lvds = LvdsUart::open(&slave_path).expect("LvdsUart::open on real PTY");
    let mut tracker = LvdsTouchTracker::new();
    let mut raw_seq = 0u32;
    let mut seq = 0u32;

    // Helper: reply with `reply` on PTY master as soon as `lvds.poll_touch_frame()` sends its
    // 11-byte touch-poll query (after CREAD transitions 0 -> 1 inside `poll_touch_frame`).
    let inject_after_poll_tx = |mfd: RawFd, reply: Vec<u8>| {
        std::thread::spawn(move || {
            let deadline = Instant::now() + Duration::from_millis(80);
            let mut rx_seen = 0usize;
            let mut tmp = [0u8; 64];
            while rx_seen < 11 && Instant::now() < deadline {
                let n =
                    unsafe { libc::read(mfd, tmp.as_mut_ptr() as *mut libc::c_void, tmp.len()) };
                if n > 0 {
                    rx_seen += n as usize;
                } else {
                    std::thread::sleep(Duration::from_millis(1));
                }
            }
            assert!(
                rx_seen >= 11,
                "expected 11-byte LVDS touch poll query on PTY master, got {rx_seen}"
            );
            // Allow LvdsUart to enable CREAD=1 right after TX completes before replying.
            std::thread::sleep(Duration::from_millis(2));
            if !reply.is_empty() {
                let written =
                    unsafe { libc::write(mfd, reply.as_ptr() as *const libc::c_void, reply.len()) };
                assert_eq!(written, reply.len() as isize, "PTY master write failed");
            }
        })
    };

    // Step 1: 1-contact touch down on slot 0 (raw_id=2) at (400, y_inv=239 -> y=240).
    let pkt_down = build_wire_contacts(&[(2, 0x01, 400, 239)]);
    let responder = inject_after_poll_tx(master, pkt_down);
    let batch1 = lvds
        .poll_touch_frame(100, &mut raw_seq)
        .expect("expected decoded 1-contact frame from real PTY");
    responder.join().unwrap();
    let evs1 = tracker.process_frame(&batch1, 100, &mut seq);
    assert_eq!(evs1.len, 1);
    assert_eq!(evs1.events[0].code, 0);
    assert_eq!(evs1.events[0].phase, InputPhase::Down as u8);
    assert_eq!(evs1.events[0].x, 400);
    assert_eq!(evs1.events[0].y, 240);

    // Step 2: Mazda 0-contact lift frame (`raw_id = 0`) over real PTY -> tracker synthesizes Up!
    let pkt_lift = build_wire_contacts(&[]);
    let responder = inject_after_poll_tx(master, pkt_lift);
    let batch2 = lvds
        .poll_touch_frame(110, &mut raw_seq)
        .expect("expected decoded 0-contact lift frame from real PTY");
    responder.join().unwrap();
    assert_eq!(batch2.len, 0, "0-contact lift batch must carry len=0");
    let evs2 = tracker.process_frame(&batch2, 110, &mut seq);
    assert_eq!(
        evs2.len, 1,
        "0-contact lift frame must synthesize release for slot 0"
    );
    assert_eq!(evs2.events[0].code, 0);
    assert_eq!(evs2.events[0].phase, InputPhase::Up as u8);

    // Step 3: Touch down on slot 1 (raw_id=3), then silent PTY (dropped Display MCU packets) ->
    // `poll_touch_frame()` returns `None` and `poll_timeout_release()` fires failsafe Up!
    let pkt_down2 = build_wire_contacts(&[(3, 0x01, 150, 179)]);
    let responder = inject_after_poll_tx(master, pkt_down2);
    let batch3 = lvds
        .poll_touch_frame(200, &mut raw_seq)
        .expect("expected second touch down frame from real PTY");
    responder.join().unwrap();
    let evs3 = tracker.process_frame(&batch3, 200, &mut seq);
    assert_eq!(evs3.len, 1);
    assert_eq!(evs3.events[0].code, 1);
    assert_eq!(evs3.events[0].phase, InputPhase::Down as u8);
    assert_eq!(evs3.events[0].x, 150);
    assert_eq!(evs3.events[0].y, 300);

    // Silent poll (no reply written to PTY master) -> poll_touch_frame returns None.
    let responder = inject_after_poll_tx(master, Vec::new());
    let batch_none = lvds.poll_touch_frame(250, &mut raw_seq);
    responder.join().unwrap();
    assert!(batch_none.is_none(), "silent PTY must yield None");

    // Before LVDS_TOUCH_FAILSAFE_RELEASE_MS: still held.
    let before = tracker.poll_timeout_release(200 + LVDS_TOUCH_FAILSAFE_RELEASE_MS - 1, &mut seq);
    assert_eq!(before.len, 0);
    // At LVDS_TOUCH_FAILSAFE_RELEASE_MS: failsafe synthesizes Up for slot 1!
    let stale = tracker.poll_timeout_release(200 + LVDS_TOUCH_FAILSAFE_RELEASE_MS, &mut seq);
    assert_eq!(stale.len, 1, "stale timeout must synthesize release");
    assert_eq!(stale.events[0].code, 1);
    assert_eq!(stale.events[0].phase, InputPhase::Up as u8);

    drop(lvds);
    unsafe {
        libc::close(master);
    }
}

#[test]
fn lvds_int_gpio_matches_imx6_gpio6_io05() {
    assert_eq!(LVDS_INT_GPIO, (6 - 1) * 32 + 5);
}
