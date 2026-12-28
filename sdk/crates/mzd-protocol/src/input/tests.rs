// SPDX-License-Identifier: GPL-3.0-or-later
//! Unit tests for `/run/mzd/input.sock` wire types and Unix socket transport.

use super::*;
use std::io;
use std::os::unix::io::AsRawFd;
use std::path::PathBuf;

#[test]
fn binary_input_socket_roundtrip_rotary_buttons_and_touch() {
    let dir = std::env::temp_dir().join(format!("mzd-input-test-{}", std::process::id()));
    let _ = std::fs::create_dir_all(&dir);
    let sock_path = dir.join("input.sock");

    let mut srv = InputServer::bind(&sock_path).unwrap();
    let mut cli = InputClient::connect(&sock_path).unwrap();
    assert_eq!(srv.accept_ready(), 1);
    assert_eq!(srv.client_count(), 1);

    let sent = [
        MzdInputEvent::rotary(1000, RotaryId::Commander, -3, 1),
        MzdInputEvent::button(1005, CarKey::Home, true, 2),
        MzdInputEvent::button(1080, CarKey::SwcCallHangup, false, 3),
        MzdInputEvent::touch(1090, 2, InputPhase::Move, 412, 238, 4),
    ];
    for ev in &sent {
        srv.broadcast(ev);
    }
    for expected in &sent {
        let got = cli.try_recv().unwrap().expect("expected input packet");
        assert_eq!(got, *expected);
    }
    assert_eq!(cli.try_recv().unwrap(), None);

    // Verify all 18 CarKey codes roundtrip cleanly.
    for code in 0u8..=17 {
        let key = CarKey::try_from(code).unwrap();
        assert_eq!(key as u8, code);
    }
    assert!(CarKey::try_from(18).is_err());

    // Verify canonical L1-consumed volume/mute control classification.
    assert!(MzdInputEvent::rotary(0, RotaryId::Volume, 1, 0).is_l1_volume_control());
    assert!(!MzdInputEvent::rotary(0, RotaryId::Commander, 1, 0).is_l1_volume_control());
    assert!(MzdInputEvent::button(0, CarKey::SwcVolUp, true, 0).is_l1_volume_control());
    assert!(MzdInputEvent::button(0, CarKey::SwcVolDown, true, 0).is_l1_volume_control());
    assert!(MzdInputEvent::button(0, CarKey::SwcMute, false, 0).is_l1_volume_control());
    assert!(!MzdInputEvent::button(0, CarKey::Home, true, 0).is_l1_volume_control());
    assert!(!MzdInputEvent::touch(0, 0, InputPhase::Down, 100, 100, 0).is_l1_volume_control());

    assert_eq!(cli.as_raw_fd(), cli.raw_fd());
    cli.set_nonblocking(false).unwrap();
    cli.set_nonblocking(true).unwrap();

    drop(cli);
    drop(srv);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn overlong_input_socket_path_reports_limit_and_hint() {
    let long_path = PathBuf::from(format!("/tmp/{}/input.sock", "a".repeat(120)));
    let err = InputClient::connect(&long_path).err().expect("must fail");
    assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
    let msg = err.to_string();
    assert!(msg.contains("sun_path limit"), "got: {msg}");
    assert!(msg.contains("--run-dir /tmp/mzd-vm"), "got: {msg}");
    assert!(msg.contains(&long_path.display().to_string()), "got: {msg}");
}
