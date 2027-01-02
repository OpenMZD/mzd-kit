// SPDX-License-Identifier: GPL-3.0-or-later
//! Unit and local Unix-socket integration tests for `mzdctl bt info` / `mzdctl bt-info`.

use mzd_protocol::{
    endpoint_path, AckStatus, BluetoothDevice, CapabilitySupport, GuestStorageBacking,
    GuestStorageInfo, HalAck, HalCommand, HalEvent, HalFrame, HalHello, HalServer, ReverseSource,
    VehicleRegion, HAL_SOCK_FILE,
};
use mzdctl::cli::{parse_args, Action};
use mzdctl::{
    decode_mgmt_read_info_frame, format_bt_info_json, format_bt_info_text,
    parse_mgmt_read_info_reply, run_bt_info_with_controller, run_from_args, BtControllerMgmtInfo,
    BtInfoSnapshot, MGMT_SETTING_CONNECTABLE, MGMT_SETTING_FAST_CONNECTABLE, MGMT_SETTING_POWERED,
};
use std::path::PathBuf;
use std::thread;
use std::time::{Duration, Instant};

fn svec(items: &[&str]) -> Vec<String> {
    items.iter().map(|s| (*s).to_string()).collect()
}

fn temp_test_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "mzdctl-bt-info-{tag}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn sample_read_info_payload() -> Vec<u8> {
    let mut payload = vec![0u8; 20];
    // LE BD_ADDR for 02:00:5E:00:53:37
    payload[0..6].copy_from_slice(&[0x37, 0x53, 0x00, 0x5E, 0x00, 0x02]);
    // version + manufacturer
    payload[6] = 0x07;
    payload[7..9].copy_from_slice(&0x000Du16.to_le_bytes());
    // supported_settings
    payload[9..13].copy_from_slice(&0x0000_00FFu32.to_le_bytes());
    // current_settings: powered + connectable + fast_connectable
    let cur = MGMT_SETTING_POWERED | MGMT_SETTING_CONNECTABLE | MGMT_SETTING_FAST_CONNECTABLE;
    payload[13..17].copy_from_slice(&cur.to_le_bytes());
    // dev_class: 0x00200408 (minor=0x08, major=0x04, service=0x20 Audio)
    payload[17..20].copy_from_slice(&[0x08, 0x04, 0x20]);
    payload
}

#[test]
fn cli_parses_bt_info_aliases_and_rejects_extra_args() {
    let p1 = parse_args(&svec(&["bt", "info"])).unwrap();
    assert_eq!(p1.action, Action::BtInfo);
    assert!(!p1.json);

    let p2 = parse_args(&svec(&["bt", "status", "--json"])).unwrap();
    assert_eq!(p2.action, Action::BtInfo);
    assert!(p2.json);

    let p3 = parse_args(&svec(&["bt-info", "--json", "-t", "1500"])).unwrap();
    assert_eq!(p3.action, Action::BtInfo);
    assert!(p3.json);
    assert_eq!(p3.timeout_ms, 1500);

    assert!(parse_args(&svec(&["bt", "info", "extra"])).is_err());
    assert!(parse_args(&svec(&["bt-info", "extra"])).is_err());
}

#[test]
fn mgmt_read_info_parser_and_frame_decoder_validate_fields() {
    let payload = sample_read_info_payload();
    let parsed = parse_mgmt_read_info_reply(&payload).unwrap();
    assert_eq!(parsed.address, "02:00:5E:00:53:37");
    assert_eq!(parsed.class_of_device, 0x0020_0408);
    assert!(parsed.powered());
    assert!(parsed.connectable());
    assert!(parsed.fast_connectable());
    assert!(!parsed.discoverable());

    // Short payload and all-zero BDADDR_ANY must fail closed.
    assert_eq!(parse_mgmt_read_info_reply(&payload[..19]), None);
    let mut zero_bd = payload.clone();
    zero_bd[0..6].fill(0);
    assert_eq!(parse_mgmt_read_info_reply(&zero_bd), None);

    // Wrap into MGMT_EV_CMD_COMPLETE(0x0001) for hci0, opcode MGMT_OP_READ_INFO(0x0004), status=0.
    let param_len = (3 + payload.len()) as u16;
    let mut frame = Vec::new();
    frame.extend_from_slice(&0x0001u16.to_le_bytes());
    frame.extend_from_slice(&0x0000u16.to_le_bytes());
    frame.extend_from_slice(&param_len.to_le_bytes());
    frame.extend_from_slice(&0x0004u16.to_le_bytes());
    frame.push(0x00);
    frame.extend_from_slice(&payload);
    assert_eq!(decode_mgmt_read_info_frame(&frame, 0), Some(Ok(parsed)));
    assert_eq!(decode_mgmt_read_info_frame(&frame, 1), None);

    // MGMT_EV_CMD_STATUS(0x0002) with Invalid Index(0x11) surfaces Err(0x11).
    let status_frame = [0x02, 0x00, 0x00, 0x00, 0x03, 0x00, 0x04, 0x00, 0x11];
    assert_eq!(
        decode_mgmt_read_info_frame(&status_frame, 0),
        Some(Err(0x11))
    );

    // Unrelated opcode is ignored (None).
    let other_op = [0x01, 0x00, 0x00, 0x00, 0x03, 0x00, 0x05, 0x00, 0x00];
    assert_eq!(decode_mgmt_read_info_frame(&other_op, 0), None);
}

fn sample_snapshot() -> BtInfoSnapshot {
    BtInfoSnapshot {
        controller: Some(BtControllerMgmtInfo {
            address: "02:00:5E:00:53:37".into(),
            class_of_device: 0x0020_0408,
            current_settings: MGMT_SETTING_POWERED
                | MGMT_SETTING_CONNECTABLE
                | MGMT_SETTING_FAST_CONNECTABLE,
        }),
        adapter_name: "Mazda Greenlight".into(),
        bt_ready: true,
        discoverable: true,
        remaining_s: 90,
        pairable: true,
        fault: None,
        devices: vec![BluetoothDevice {
            address: "02:00:5E:00:53:15".into(),
            name: "Test \"iPhone\"".into(),
            connected: true,
            connecting: false,
        }],
    }
}

#[test]
fn format_bt_info_text_covers_controller_and_devices() {
    let text = format_bt_info_text(&sample_snapshot());
    for needle in [
        "Controller 02:00:5E:00:53:37\n",
        "  Adapter: Mazda Greenlight\n",
        "  Class: 0x00200408\n",
        "  Powered: yes\n",
        "  Connectable: yes\n",
        "  FastConnectable: yes\n",
        "  Ready: yes\n",
        "  Discoverable: yes (90s)\n",
        "  Pairable: yes\n",
        "  Paired devices: 1\n",
        "Device 02:00:5E:00:53:15 Test \"iPhone\"\n",
        "  Paired: yes\n",
        "  Connected: yes\n",
        "  Connecting: no\n",
    ] {
        assert!(text.contains(needle), "missing {needle:?} in:\n{text}");
    }
}

#[test]
fn format_bt_info_json_and_fallback_cover_fields() {
    let snap = sample_snapshot();
    let js = format_bt_info_json(&snap);
    for needle in [
        "\"adapter_address\":\"02:00:5E:00:53:37\"",
        "\"adapter_name\":\"Mazda Greenlight\"",
        "\"class_of_device\":\"0x00200408\"",
        "\"powered\":true",
        "\"connectable\":true",
        "\"fast_connectable\":true",
        "\"bt_ready\":true",
        "\"discoverable\":true",
        "\"remaining_s\":90",
        "\"pairable\":true",
        "\"fault\":null",
        "\"name\":\"Test \\\"iPhone\\\"\"",
    ] {
        assert!(js.contains(needle), "missing {needle:?} in: {js}");
    }

    // Fallback when kernel MGMT is unavailable (macOS/simulator/unprivileged).
    let no_ctrl = BtInfoSnapshot {
        controller: None,
        ..snap
    };
    assert!(format_bt_info_text(&no_ctrl).contains("Controller unknown\n"));
    let no_ctrl_js = format_bt_info_json(&no_ctrl);
    for needle in [
        "\"adapter_address\":null",
        "\"class_of_device\":null",
        "\"powered\":null",
    ] {
        assert!(
            no_ctrl_js.contains(needle),
            "missing {needle:?} in: {no_ctrl_js}"
        );
    }
}

fn serve_one_bt_info_client(hal_srv: &HalServer, legacy_unknown_opcode: bool) {
    let deadline = Instant::now() + Duration::from_secs(3);
    let mut conn = loop {
        if let Some(c) = hal_srv.accept_nonblocking().unwrap() {
            break c;
        }
        assert!(Instant::now() < deadline, "timed out waiting for mzdctl");
        thread::sleep(Duration::from_millis(2));
    };
    conn.send_hello(HalHello {
        board_id: "sim-bench".into(),
        display: [800, 480],
        has_backup_camera: true,
        has_carplay: true,
        has_tuner: true,
        has_aux: false,
        has_hud: false,
        hud_support: CapabilitySupport::Unsupported,
        hud_live_tx_enabled: false,
        bose_amp: true,
        max_volume: 63,
        region: VehicleRegion::NorthAmerica,
        boot1_bytes: 0,
        verified_eq_mask: 0,
        verified_bcm_mask: 0,
        audio_eq: vec![],
        vehicle_settings: vec![],
        guest_storage: GuestStorageInfo {
            path: "/var/lib/mzd/guest/test".into(),
            backing: GuestStorageBacking::Memory,
            quota_bytes: 4_194_304,
        },
    })
    .unwrap();
    conn.send_event(HalEvent::Reverse {
        engaged: false,
        source: ReverseSource::Sim,
    })
    .unwrap();
    conn.send_event(HalEvent::Bluetooth {
        adapter_name: "Mazda Greenlight".into(),
        discoverable: false,
        remaining_s: 0,
        pairable: false,
        bt_ready: true,
        devices: vec![BluetoothDevice {
            address: "02:00:5E:00:53:15".into(),
            name: "Road Phone".into(),
            connected: false,
            connecting: false,
        }],
        fault: None,
    })
    .unwrap();
    // Verify mzdctl sends a zero-side-effect Ping (want_ack=true) before closing
    // so real mzdd marks sent_utility_cmd=true and never arms CrashLoopBanner.
    let frame = loop {
        if let Some(f) = conn.try_recv().unwrap() {
            break f;
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for mzdctl utility ping command"
        );
        thread::sleep(Duration::from_millis(2));
    };
    match frame {
        HalFrame::Command {
            id,
            want_ack: true,
            cmd: HalCommand::Ping,
        } => {
            if legacy_unknown_opcode {
                conn.send_ack(
                    0,
                    HalAck {
                        status: AckStatus::UnknownOpcode,
                        detail: "unknown opcode".into(),
                        persisted: false,
                    },
                )
                .unwrap();
            } else {
                conn.send_ack(
                    id,
                    HalAck {
                        status: AckStatus::Ok,
                        detail: "pong".into(),
                        persisted: false,
                    },
                )
                .unwrap();
            }
        }
        other => panic!("expected Ping utility handshake, got {other:?}"),
    }
}

#[test]
fn run_bt_info_reads_connect_burst_bluetooth_event_over_hal_sock() {
    let dir = temp_test_dir("ipc");
    let sock_path = endpoint_path(&dir, HAL_SOCK_FILE);
    let hal_srv = HalServer::bind(&sock_path).unwrap();

    let server = thread::spawn(move || {
        serve_one_bt_info_client(&hal_srv, false);
        serve_one_bt_info_client(&hal_srv, true);
    });

    // 1. Text mode with injected MGMT controller info.
    let mut text_out = Vec::new();
    run_bt_info_with_controller(
        &dir,
        Some(BtControllerMgmtInfo {
            address: "02:00:5E:00:53:37".into(),
            class_of_device: 0x0020_0408,
            current_settings: MGMT_SETTING_POWERED | MGMT_SETTING_CONNECTABLE,
        }),
        Duration::from_secs(2),
        false,
        &mut text_out,
    )
    .unwrap();
    let text = String::from_utf8(text_out).unwrap();
    assert!(text.contains("Controller 02:00:5E:00:53:37"), "{text}");
    assert!(text.contains("Class: 0x00200408"), "{text}");
    assert!(text.contains("Adapter: Mazda Greenlight"), "{text}");
    assert!(
        text.contains("Device 02:00:5E:00:53:15 Road Phone"),
        "{text}"
    );

    // 2. End-to-end CLI dispatch (`mzdctl bt info --json`).
    let mut json_out = Vec::new();
    let mut json_err = Vec::new();
    let rc = run_from_args(
        &svec(&["--run-dir", dir.to_str().unwrap(), "--json", "bt", "info"]),
        &mut json_out,
        &mut json_err,
    );
    assert_eq!(
        rc,
        0,
        "mzdctl bt info failed: {}",
        String::from_utf8_lossy(&json_err)
    );
    let js = String::from_utf8(json_out).unwrap();
    assert!(js.contains("\"adapter_name\":\"Mazda Greenlight\""), "{js}");
    assert!(js.contains("\"address\":\"02:00:5E:00:53:15\""), "{js}");

    server.join().unwrap();
    let _ = std::fs::remove_dir_all(&dir);
}
