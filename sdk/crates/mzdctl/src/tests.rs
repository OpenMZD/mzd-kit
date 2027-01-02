// SPDX-License-Identifier: GPL-3.0-or-later
//! Unit and end-to-end socket tests for `mzdctl`.

use super::*;
use crate::bt_info::{
    decode_mgmt_read_info_frame, format_bt_info_json, format_bt_info_text,
    parse_mgmt_read_info_reply, run_bt_info_with_controller, BtControllerMgmtInfo, BtInfoSnapshot,
    MGMT_SETTING_CONNECTABLE, MGMT_SETTING_FAST_CONNECTABLE, MGMT_SETTING_POWERED,
};
use mzd_protocol::{
    AudioEqParam, AudioStream, BluetoothDevice, BtPairingEndReason, CapabilitySupport, CarKey,
    DisplayPowerMode, GuestStorageBacking, GuestStorageInfo, HalConn, HalEvent, HalFlags, HalHello,
    HalServer, IgnitionState, InputServer, MzdFlags, MzdHalHdr, MzdInputEvent, MzdStateShm,
    NightModePolicy, PowerPhase, RadioBand, ReverseSource, RotaryId, StateShmWriter, StateSnapshot,
    VehicleGear, VehicleRegion, MZD_HAL_HDR_SIZE,
};
use std::sync::atomic::AtomicUsize;
use std::thread;

static TEST_COUNTER: AtomicUsize = AtomicUsize::new(0);

struct TempRunDir(PathBuf);

impl TempRunDir {
    fn new(tag: &str) -> Self {
        let n = TEST_COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("mzdctl-{tag}-{}-{n}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }

    fn path(&self) -> &Path {
        &self.0
    }

    fn as_str(&self) -> &str {
        self.0.to_str().unwrap()
    }
}

impl Drop for TempRunDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn svec(items: &[&str]) -> Vec<String> {
    items.iter().map(|s| (*s).to_string()).collect()
}

fn assert_cmd(args: &[&str], expected: HalCommand) {
    assert_eq!(
        parse_args(&svec(args)).unwrap().action,
        Action::Command(expected)
    );
}

fn accept_hal(srv: &HalServer) -> HalConn {
    let deadline = Instant::now() + Duration::from_secs(3);
    loop {
        if let Some(c) = srv.accept_nonblocking().unwrap() {
            return c;
        }
        assert!(Instant::now() < deadline, "timed out waiting for mzdctl");
        thread::sleep(Duration::from_millis(2));
    }
}

fn recv_hal_frame(conn: &mut HalConn) -> HalFrame {
    let deadline = Instant::now() + Duration::from_secs(3);
    loop {
        if let Some(f) = conn.try_recv().unwrap() {
            return f;
        }
        assert!(Instant::now() < deadline, "timed out waiting for HAL frame");
        thread::sleep(Duration::from_millis(2));
    }
}

fn sample_hello() -> HalHello {
    HalHello {
        board_id: "sim-bench".into(),
        display: [800, 480],
        has_backup_camera: true,
        has_carplay: true,
        has_tuner: true,
        has_hud: false,
        hud_support: CapabilitySupport::Unsupported,
        hud_live_tx_enabled: false,
        bose_amp: true,
        max_volume: 63,
        region: VehicleRegion::NorthAmerica,
        boot1_bytes: 0,
        verified_eq_mask: AudioEqParam::verified_mask(true),
        verified_bcm_mask: 0,
        audio_eq: vec![],
        vehicle_settings: vec![],
        guest_storage: GuestStorageInfo {
            path: "/var/lib/mzd/guest/test".into(),
            backing: GuestStorageBacking::Memory,
            quota_bytes: 4_194_304,
        },
    }
}

#[test]
fn cli_parses_standard_commands_and_negative_values() {
    assert_cmd(
        &["vol", "42", "--stream", "nav"],
        HalCommand::SetVolume {
            level: 42,
            stream: Some(AudioStream::Nav),
        },
    );
    assert_cmd(&["mute", "on"], HalCommand::SetMute { muted: true });
    assert_cmd(
        &["brightness", "75"],
        HalCommand::SetBrightness { percent: 75 },
    );
    assert_cmd(
        &["night-trim", "-4"],
        HalCommand::SetNightTrimStep { step: -4 },
    );
    assert_cmd(
        &["backlight-scale", "28", "380"],
        HalCommand::SetBacklightScale {
            scale_pct: 28,
            ramp_ms: 380,
        },
    );
    assert_cmd(
        &["backlight-scale", "100"],
        HalCommand::SetBacklightScale {
            scale_pct: 100,
            ramp_ms: 0,
        },
    );
    assert_cmd(
        &["coex", "wifi"],
        HalCommand::SetRadioCoex {
            wifi_priority: true,
        },
    );
    assert_cmd(
        &["evict-wifi-sta", "192.168.100.103"],
        HalCommand::EvictWifiSta {
            ipv4: [192, 168, 100, 103],
        },
    );
    assert_cmd(
        &["evict-wifi-sta", "all"],
        HalCommand::EvictWifiSta { ipv4: [0, 0, 0, 0] },
    );
    assert!(parse_args(&svec(&["evict-wifi-sta"])).is_err());
    assert!(parse_args(&svec(&["evict-wifi-sta", "not-an-ip"])).is_err());
    assert_eq!(parse_args(&svec(&["diag"])).unwrap().action, Action::Diag);
    assert_cmd(
        &["theme", "night"],
        HalCommand::SetNightMode {
            mode: NightModePolicy::Night,
        },
    );
    // Negative EQ value must not be misparsed as a flag.
    assert_cmd(
        &["eq", "bass", "-4"],
        HalCommand::SetEq {
            param: AudioEqParam::Bass,
            value: -4,
        },
    );
    assert_cmd(
        &["tune", "fm", "89900"],
        HalCommand::TuneRadio {
            band: RadioBand::Fm,
            freq_khz: 89_900,
        },
    );
    assert_cmd(&["seek", "down"], HalCommand::SeekRadio { up: false });
}

#[test]
fn cli_parses_bt_lifecycle_and_validation_rejections() {
    assert_cmd(&["bt", "pair"], HalCommand::BtStartPairing);
    assert_cmd(&["bt", "cancel"], HalCommand::BtCancelPairing);
    assert_cmd(&["bt", "clear"], HalCommand::BtClearAll);
    assert_cmd(&["reboot-stock"], HalCommand::RebootStock);
    assert_cmd(&["enter-boot-menu"], HalCommand::EnterBootMenu);
    assert!(parse_args(&svec(&["enter-boot-menu", "extra"])).is_err());
    assert_cmd(&["uninstall"], HalCommand::Uninstall);
    assert_cmd(
        &["usb-update"],
        HalCommand::UsbUpdate {
            mode: mzd_protocol::UsbUpdateMode::Install,
        },
    );
    assert_cmd(
        &["usb-update", "try"],
        HalCommand::UsbUpdate {
            mode: mzd_protocol::UsbUpdateMode::Try,
        },
    );
    assert_cmd(
        &["usb-update", "staged"],
        HalCommand::UsbUpdate {
            mode: mzd_protocol::UsbUpdateMode::ApplyStaged,
        },
    );
    assert_cmd(
        &["apply-staged-update"],
        HalCommand::UsbUpdate {
            mode: mzd_protocol::UsbUpdateMode::ApplyStaged,
        },
    );
    assert!(parse_args(&svec(&["apply-staged-update", "extra"])).is_err());
    let staged_default = parse_args(&svec(&["apply-staged-update"])).unwrap();
    assert_eq!(
        staged_default.timeout_ms,
        crate::cli::APPLY_STAGED_DEFAULT_TIMEOUT_MS
    );
    let staged_custom = parse_args(&svec(&["-t", "5000", "apply-staged-update"])).unwrap();
    assert_eq!(staged_custom.timeout_ms, 5_000);

    // Validation rejections
    assert!(parse_args(&svec(&["vol", "101"])).is_err());
    assert!(parse_args(&svec(&["brightness", "200"])).is_err());
    assert!(parse_args(&svec(&["eq", "bass", "9"])).is_err());
    assert!(parse_args(&svec(&["bt", "connect", "not-a-mac"])).is_err());
    // Simulator injection belongs strictly in `mzd-vm inject`.
    assert!(parse_args(&svec(&["inject", "reverse", "on"])).is_err());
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
fn e2e_status_reads_state_shm_text_and_json() {
    let dir = TempRunDir::new("status");
    let shm_path = endpoint_path(dir.path(), STATE_SHM_FILE);
    let initial = StateSnapshot {
        flags: MzdFlags::ACC_ON
            | MzdFlags::REVERSE_ACTIVE
            | MzdFlags::NIGHT_MODE
            | MzdFlags::BOSE_AMP
            | MzdFlags::HAL_READY,
        mono_ms: 98_765,
        battery_mv: 13_820,
        speed_kph_x10: 540,
        steering_deg_x10: -145,
        backlight_pct: 65,
        scrim_alpha: 0,
        volume: 24,
        max_volume: 63,
        active_stream: AudioStream::Nav as u8,
        gear: VehicleGear::Reverse as u8,
        ignition: IgnitionState::Run as u8,
        camera_sig_state: 2,
        boot_phase: 2,
        ..StateSnapshot::default()
    };
    let _writer = StateShmWriter::create(&shm_path, &initial).unwrap();

    let mut out = Vec::new();
    let mut err = Vec::new();
    let code = run_from_args(
        &svec(&["--run-dir", dir.as_str(), "status"]),
        &mut out,
        &mut err,
    );
    assert_eq!(code, 0, "stderr: {}", String::from_utf8_lossy(&err));
    let text = String::from_utf8(out).unwrap();
    assert!(text.contains("MZDS v1"));
    assert!(text.contains("speed=54.0 km/h"));
    assert!(text.contains("steer=-14.5 deg"));
    assert!(text.contains("volume=24/63"));
    assert!(text.contains("reverse_active"));

    let mut jout = Vec::new();
    let mut jerr = Vec::new();
    let code = run_from_args(
        &svec(&["--run-dir", dir.as_str(), "status", "--json"]),
        &mut jout,
        &mut jerr,
    );
    assert_eq!(code, 0);
    let jtext = String::from_utf8(jout).unwrap();
    assert!(jtext.contains("\"reverse\":true"));
    assert!(jtext.contains("\"battery_mv\":13820"));
    assert!(jtext.contains("\"volume\":24"));
    assert!(jtext.contains("\"max_volume\":63"));
    assert!(jtext.contains("\"active_stream\":\"nav\""));
}

#[test]
fn e2e_commands_skip_connect_burst_and_propagate_ack_status() {
    let dir = TempRunDir::new("cmd");
    let srv = HalServer::bind(&endpoint_path(dir.path(), HAL_SOCK_FILE)).unwrap();

    let server_thread = thread::spawn(move || {
        let mut received = Vec::new();
        for idx in 0..2 {
            let mut conn = accept_hal(&srv);
            conn.send_hello(sample_hello()).unwrap();
            conn.send_event(HalEvent::Reverse {
                engaged: idx == 1,
                source: ReverseSource::Sim,
            })
            .unwrap();
            if idx == 0 {
                send_incompatible_connect_burst(conn.raw_fd());
            }

            let HalFrame::Command { id, want_ack, cmd } = recv_hal_frame(&mut conn) else {
                panic!("expected Command frame");
            };
            assert!(want_ack);
            received.push(cmd);
            let ack = if idx == 1 {
                HalAck {
                    status: AckStatus::InhibitedByReverse,
                    detail: "reverse active".into(),
                    persisted: false,
                }
            } else {
                HalAck {
                    status: AckStatus::Ok,
                    detail: String::new(),
                    persisted: true,
                }
            };
            conn.send_ack(id, ack).unwrap();
        }
        received
    });

    let mut out = Vec::new();
    let mut err = Vec::new();
    let c1 = run_from_args(
        &svec(&["--run-dir", dir.as_str(), "vol", "28", "--stream", "media"]),
        &mut out,
        &mut err,
    );
    assert_eq!(c1, 0, "stderr: {}", String::from_utf8_lossy(&err));
    assert!(String::from_utf8_lossy(&out).contains("status=ok persisted"));

    out.clear();
    err.clear();
    let c2 = run_from_args(
        &svec(&["--run-dir", dir.as_str(), "eq", "bass", "3"]),
        &mut out,
        &mut err,
    );
    assert_eq!(c2, 1);
    assert!(String::from_utf8_lossy(&err).contains("inhibited_by_reverse"));

    let received = server_thread.join().unwrap();
    assert_eq!(
        received,
        vec![
            HalCommand::SetVolume {
                level: 28,
                stream: Some(AudioStream::Media),
            },
            HalCommand::SetEq {
                param: AudioEqParam::Bass,
                value: 3,
            },
        ]
    );
}

#[test]
fn e2e_watch_streams_both_hal_and_input_events() {
    let dir = TempRunDir::new("watch");
    let hal_srv = HalServer::bind(&endpoint_path(dir.path(), HAL_SOCK_FILE)).unwrap();
    let mut inp_srv = InputServer::bind(&endpoint_path(dir.path(), INPUT_SOCK_FILE)).unwrap();

    let server_thread = thread::spawn(move || {
        let hal_conn = accept_hal(&hal_srv);
        while inp_srv.accept_ready() == 0 {
            thread::sleep(Duration::from_millis(2));
        }
        hal_conn
            .send_event(HalEvent::Reverse {
                engaged: true,
                source: ReverseSource::Gpio,
            })
            .unwrap();
        hal_conn
            .send_event(HalEvent::Display {
                backlight_pct: 70,
                scrim_alpha: 0,
                night_mode: true,
                screen_off: false,
                drm_failover: false,
                reverse_override: false,
                last_wake: Some("touch".into()),
            })
            .unwrap();
        inp_srv.broadcast(&MzdInputEvent::rotary(100, RotaryId::Commander, 2, 1));
        inp_srv.broadcast(&MzdInputEvent::button(110, CarKey::Home, true, 2));
        thread::sleep(Duration::from_millis(50));
    });

    let mut out = Vec::new();
    let mut err = Vec::new();
    let code = run_from_args(
        &svec(&["--run-dir", dir.as_str(), "watch", "--json", "--count", "4"]),
        &mut out,
        &mut err,
    );
    server_thread.join().unwrap();
    assert_eq!(code, 0, "stderr: {}", String::from_utf8_lossy(&err));

    let text = String::from_utf8(out).unwrap();
    assert_eq!(text.lines().count(), 4, "output:\n{text}");
    assert!(text.contains("\"type\":\"reverse\""));
    assert!(text.contains("\"type\":\"display\""));
    assert!(text.contains("\"kind\":\"rotary\""));
    assert!(text.contains("\"key\":\"home\""));
}

fn assert_all_frames_format(frames: &[HalFrame]) {
    for frame in frames {
        let txt = format_hal_frame_text(frame);
        assert!(txt.starts_with("[hal]   "), "bad text prefix: {txt}");
        let js = format_hal_frame_json(frame);
        assert!(
            js.starts_with("{\"source\":\"hal\",") && js.ends_with('}'),
            "bad json: {js}"
        );
    }
}

#[test]
fn formatters_cover_core_lifecycle_and_bt_edge_events() {
    assert_eq!(
        fmt::json_escape("a\"b\\c\n\t\x07"),
        "\"a\\\"b\\\\c\\n\\t\\u0007\""
    );

    let mut eq = std::collections::BTreeMap::new();
    eq.insert(AudioEqParam::Bass, -2);
    eq.insert(AudioEqParam::Audiopilot, 1);

    let frames = vec![
        HalFrame::Event(HalEvent::Reverse {
            engaged: false,
            source: ReverseSource::Vip,
        }),
        HalFrame::Event(HalEvent::Camera {
            signal: mzd_protocol::CameraSignalState::Locked,
            standard: mzd_protocol::VideoStandard::Ntsc,
            power_good: true,
        }),
        HalFrame::Event(HalEvent::Audio {
            active_stream: AudioStream::Media,
            latched_stream: AudioStream::Media,
            volume: 20,
            media_volume: 20,
            nav_volume: 15,
            call_volume: 18,
            max_volume: 63,
            muted: false,
            ducked: false,
            mic_enabled: false,
            bose_amp: true,
            audio_output_ready: false,
            eq,
        }),
        HalFrame::Event(HalEvent::Power {
            acc_on: true,
            ignition: IgnitionState::Run,
            battery_mv: Some(13_900),
            prewake_active: false,
            stealth_dark: false,
            quiescing: false,
            power_hold_active: true,
            battery_fresh: true,
            power_phase: PowerPhase::Running,
            display_power_mode: DisplayPowerMode::Awake,
        }),
        HalFrame::Event(HalEvent::DoorUnlockWake),
        HalFrame::Event(HalEvent::ShutdownRequested {
            reason: mzd_protocol::ShutdownReason::AccOff,
            deadline_ms: 250,
        }),
        HalFrame::Event(HalEvent::WatchdogHeartbeat {
            seq: 1,
            uptime_ms: 5000,
        }),
        HalFrame::Event(HalEvent::Vehicle {
            speed_kph_x10: 0,
            gear: VehicleGear::Park,
            parking_brake: true,
            steering_deg_x10: 0,
            night_mode: false,
            dimmer_level: 10,
        }),
        HalFrame::Event(HalEvent::Tuner {
            band: RadioBand::Fm,
            freq_khz: 89_900,
            station: Some("W\"ORT".into()),
            radio_text: Some("Line1\nLine2".into()),
            pty: Some("Public".into()),
            stereo: true,
            signal: 88,
            hd_subchannel: Some(1),
        }),
        HalFrame::Event(HalEvent::TunerState {
            state: mzd_protocol::TunerState::Tuned,
            freq_khz: 89_900,
        }),
        HalFrame::Event(HalEvent::Bluetooth {
            adapter_name: "Mazda CMU".into(),
            discoverable: true,
            remaining_s: 120,
            pairable: true,
            bt_ready: true,
            devices: vec![BluetoothDevice {
                address: "AA:BB:CC:DD:EE:FF".into(),
                name: "Phone".into(),
                connected: true,
                connecting: false,
            }],
            fault: None,
        }),
        HalFrame::Event(HalEvent::BtSspRequest {
            address: "11:22:33:44:55:66".into(),
            name: "Driver".into(),
            passkey: 123_456,
        }),
        HalFrame::Event(HalEvent::BtSspCleared),
    ];
    assert_all_frames_format(&frames);
    assert!(format_hal_frame_text(&frames[2]).contains("output_ready=false"));
    assert!(format_hal_frame_json(&frames[2]).contains("\"audio_output_ready\":false"));
    assert!(format_hal_frame_json(&frames[8]).contains("\\\"ORT"));
    assert!(format_hal_frame_json(&frames[8]).contains("Line1\\nLine2"));
}

#[test]
fn formatters_cover_lifecycle_bt_edge_and_status() {
    let frames = vec![
        HalFrame::Event(HalEvent::BtDeviceBonded {
            mac: "02:00:00:00:00:11".into(),
            name: "Driver \"Phone\"".into(),
            connected: true,
            repaired: true,
        }),
        HalFrame::Event(HalEvent::BtPairingEnded {
            reason: BtPairingEndReason::TimedOut,
        }),
        HalFrame::Event(HalEvent::VehicleSetting {
            key_id: mzd_protocol::VehicleSettingKey::WalkAwayLock,
            key: "walk_away_lock".into(),
            value: mzd_protocol::VehicleSettingValue::Bool(true),
        }),
        HalFrame::Event(HalEvent::VolumeUi(mzd_protocol::VolumeUiEvent {
            display_stream: AudioStream::Media,
            latched_stream: AudioStream::Nav,
            level: 28,
            max_level: 63,
            music_muted: true,
            user_initiated: true,
            event_origin: mzd_protocol::VolumeEventOrigin::UserMute,
        })),
        HalFrame::Event(HalEvent::YieldDrmMaster {
            reason: mzd_protocol::DrmYieldReason::BootPrompt,
            deadline_ms: 500,
        }),
        HalFrame::Event(HalEvent::FlightRecorder {
            chunk_index: 0,
            total_chunks: 1,
            total_entries: 1,
            dropped_entries: 0,
            text: "0000000001ms boot\n".into(),
        }),
        HalFrame::Event(HalEvent::TimeObservation(mzd_protocol::TimeObservation {
            source: mzd_protocol::TimeSource::Gnss,
            valid: true,
            observed_mono_ms: 4_200,
            utc_ms: Some(1_765_315_200_000),
            utc_offset_min: Some(-360),
            dst_offset_min: Some(0),
            uncertainty_ms: Some(100),
        })),
        HalFrame::Event(HalEvent::UsbBundleReady(mzd_protocol::UsbBundleInfo {
            present: true,
            can_install: true,
            has_initramfs: true,
            schema: 1,
            kernel_bytes: 4_123_456,
            initramfs_bytes: 5_123_456,
            total_bytes: 9_292_590,
            name: "Test OS".into(),
            version: "0.5.0".into(),
            board: "mazda-gen1-imx6q".into(),
            sha256: "a".repeat(64),
            bundle_dir: "/run/mzd/usb-bundle/sda1".into(),
        })),
        HalFrame::Event(HalEvent::UsbBundleReady(
            mzd_protocol::UsbBundleInfo::absent(),
        )),
        HalFrame::Event(HalEvent::Lifecycle {
            storage: GuestStorageBacking::Boot1,
            can_reboot_stock: true,
            can_uninstall: true,
            usb_update_ready: false,
            first_boot_notice: false,
            interlock_block: mzd_protocol::InterlockBlock::None,
        }),
        HalFrame::Event(HalEvent::VehicleClock(mzd_protocol::VehicleClockEvent {
            observed_mono_ms: 12_345,
            ..mzd_protocol::VehicleClockEvent::default()
        })),
    ];

    assert_all_frames_format(&frames);
    assert!(format_hal_frame_json(&frames[0]).contains("Driver \\\"Phone\\\""));
    assert!(format_hal_frame_json(&frames[1]).contains("\"reason\":\"timed_out\""));

    let shm = MzdStateShm {
        flags: MzdFlags::HAS_DISPLAY_POWER_MODE
            | MzdFlags::STEALTH_DARK
            | MzdFlags::HAS_AUDIO_OUTPUT_READY
            | MzdFlags::AUDIO_OUTPUT_READY,
        power_phase: PowerPhase::PreWake as u8,
        display_power_mode: DisplayPowerMode::StealthDark as u8,
        ..MzdStateShm::default()
    };
    assert!(format_status_text(&shm).contains("display_mode=stealth_dark"));
    assert!(format_status_text(&shm).contains("output_ready=true"));
    assert!(format_status_json(&shm).contains("\"display_power_mode\":\"stealth_dark\""));
    assert!(format_status_json(&shm).contains("\"audio_output_ready\":true"));
}

#[test]
fn e2e_remaining_commands() {
    let dir = TempRunDir::new("cmds");
    let srv = HalServer::bind(&endpoint_path(dir.path(), HAL_SOCK_FILE)).unwrap();

    let server_thread = thread::spawn(move || {
        let mut got = Vec::new();
        for _ in 0..4 {
            let mut cx = accept_hal(&srv);
            if let HalFrame::Command { id, cmd, .. } = recv_hal_frame(&mut cx) {
                got.push(cmd);
                cx.send_ack(
                    id,
                    HalAck {
                        status: AckStatus::Ok,
                        detail: String::new(),
                        persisted: false,
                    },
                )
                .unwrap();
            }
        }
        got
    });

    let invocations: &[&[&str]] = &[
        &["--run-dir", dir.as_str(), "tune", "fm", "89900"],
        &["--run-dir", dir.as_str(), "seek", "up"],
        &["--run-dir", dir.as_str(), "bt", "pair"],
        &["--run-dir", dir.as_str(), "reboot-stock"],
    ];
    for args in invocations {
        let mut out = Vec::new();
        let mut err = Vec::new();
        let code = run_from_args(&svec(args), &mut out, &mut err);
        assert_eq!(
            code,
            0,
            "args={args:?} stderr={}",
            String::from_utf8_lossy(&err)
        );
    }

    let got = server_thread.join().unwrap();
    assert_eq!(
        got,
        vec![
            HalCommand::TuneRadio {
                band: RadioBand::Fm,
                freq_khz: 89_900,
            },
            HalCommand::SeekRadio { up: true },
            HalCommand::BtStartPairing,
            HalCommand::RebootStock,
        ]
    );
}

struct BrokenPipeAfter {
    remaining_writes: usize,
    buf: Vec<u8>,
}

impl Write for BrokenPipeAfter {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        if self.remaining_writes == 0 {
            return Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "downstream pipe closed",
            ));
        }
        self.remaining_writes -= 1;
        self.buf.extend_from_slice(data);
        Ok(data.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[test]
fn e2e_watch_exits_cleanly_on_stdout_broken_pipe() {
    let dir = TempRunDir::new("broken-pipe");
    let hal_srv = HalServer::bind(&endpoint_path(dir.path(), HAL_SOCK_FILE)).unwrap();
    let mut inp_srv = InputServer::bind(&endpoint_path(dir.path(), INPUT_SOCK_FILE)).unwrap();

    let server_thread = thread::spawn(move || {
        let hal_conn = accept_hal(&hal_srv);
        while inp_srv.accept_ready() == 0 {
            thread::sleep(Duration::from_millis(2));
        }
        hal_conn
            .send_event(HalEvent::Reverse {
                engaged: true,
                source: ReverseSource::Sim,
            })
            .unwrap();
        inp_srv.broadcast(&MzdInputEvent::rotary(100, RotaryId::Commander, 1, 1));
        inp_srv.broadcast(&MzdInputEvent::rotary(110, RotaryId::Commander, 2, 2));
        thread::sleep(Duration::from_millis(400));
        drop(hal_conn);
    });

    let mut writer = BrokenPipeAfter {
        remaining_writes: 1,
        buf: Vec::new(),
    };
    let mut err = Vec::new();
    let start = Instant::now();
    let code = run_from_args(
        &svec(&["--run-dir", dir.as_str(), "watch"]),
        &mut writer,
        &mut err,
    );
    let elapsed = start.elapsed();
    assert_eq!(code, 0, "stderr: {}", String::from_utf8_lossy(&err));
    assert!(
        elapsed < Duration::from_millis(300),
        "watch waited for server EOF instead of exiting promptly on BrokenPipe ({elapsed:?})"
    );
    assert!(!writer.buf.is_empty());

    server_thread.join().unwrap();
}

#[test]
fn e2e_diag_collects_chunked_flight_recorder_text_and_json() {
    let dir = TempRunDir::new("diag");
    let hal_srv = HalServer::bind(&endpoint_path(dir.path(), HAL_SOCK_FILE)).unwrap();

    let server_thread = thread::spawn(move || {
        for _ in 0..2 {
            let mut conn = accept_hal(&hal_srv);
            conn.set_nonblocking(true).unwrap();
            let HalFrame::Command {
                id: req_id,
                cmd: HalCommand::DumpFlightRecorder,
                ..
            } = recv_hal_frame(&mut conn)
            else {
                panic!("expected DumpFlightRecorder");
            };
            // Out-of-order chunks to verify chunk_index reassembly.
            conn.send_event(HalEvent::FlightRecorder {
                chunk_index: 1,
                total_chunks: 2,
                total_entries: 42,
                dropped_entries: 3,
                text: "0000010200ms coex wifi_priority=0\n".to_string(),
            })
            .unwrap();
            conn.send_event(HalEvent::FlightRecorder {
                chunk_index: 0,
                total_chunks: 2,
                total_entries: 42,
                dropped_entries: 3,
                text: "0000010000ms boot ready\n".to_string(),
            })
            .unwrap();
            conn.send_ack(
                req_id,
                HalAck {
                    status: AckStatus::Ok,
                    detail: "chunks=2".into(),
                    persisted: false,
                },
            )
            .unwrap();
        }
    });

    let mut out_text = Vec::new();
    let mut err_text = Vec::new();
    let code_text = run_from_args(
        &svec(&["--run-dir", dir.as_str(), "diag"]),
        &mut out_text,
        &mut err_text,
    );
    assert_eq!(
        code_text,
        0,
        "stderr: {}",
        String::from_utf8_lossy(&err_text)
    );
    let text = String::from_utf8(out_text).unwrap();
    assert!(
        text.contains("total_entries=42 dropped_entries=3"),
        "{text}"
    );
    let idx0 = text.find("0000010000ms boot ready\n").unwrap();
    let idx1 = text.find("0000010200ms coex wifi_priority=0\n").unwrap();
    assert!(idx0 < idx1, "chunks must be sorted by chunk_index: {text}");

    let mut out_json = Vec::new();
    let mut err_json = Vec::new();
    let code_json = run_from_args(
        &svec(&["--run-dir", dir.as_str(), "--json", "diag"]),
        &mut out_json,
        &mut err_json,
    );
    assert_eq!(
        code_json,
        0,
        "stderr: {}",
        String::from_utf8_lossy(&err_json)
    );
    let json = String::from_utf8(out_json).unwrap();
    assert!(json.contains("\"total_entries\":42"), "{json}");
    assert!(json.contains("\"dropped_entries\":3"), "{json}");
    assert!(
        json.contains("0000010000ms boot ready\\n0000010200ms coex wifi_priority=0\\n"),
        "{json}"
    );

    server_thread.join().unwrap();
}

fn send_raw_frame(fd: RawFd, bytes: &[u8]) {
    let mut off = 0usize;
    while off < bytes.len() {
        let n = unsafe {
            libc::send(
                fd,
                bytes[off..].as_ptr() as *const libc::c_void,
                bytes.len() - off,
                0,
            )
        };
        assert!(n > 0, "raw send failed: {}", io::Error::last_os_error());
        off += n as usize;
    }
}

fn send_incompatible_connect_burst(fd: RawFd) {
    let mut unknown_op = Vec::with_capacity(MZD_HAL_HDR_SIZE + 8);
    unknown_op.extend_from_slice(&MzdHalHdr::new(0x00FE, HalFlags::EVENT, 0, 0, 8).to_le_bytes());
    unknown_op.extend_from_slice(&[0xAA; 8]);
    send_raw_frame(fd, &unknown_op);

    let mut bad_field = Vec::with_capacity(MZD_HAL_HDR_SIZE + 8);
    bad_field.extend_from_slice(&MzdHalHdr::new(0x000F, HalFlags::EVENT, 0, 0, 8).to_le_bytes());
    bad_field.extend_from_slice(&[1, 0, 0xFE, 0x00, 1, 0, 0, 0]);
    send_raw_frame(fd, &bad_field);

    let mut bad_tlv = Vec::with_capacity(MZD_HAL_HDR_SIZE + 43);
    bad_tlv.extend_from_slice(&MzdHalHdr::new(0x0001, HalFlags::EVENT, 0, 0, 43).to_le_bytes());
    let mut hello_body = vec![0u8; 43];
    hello_body[0..2].copy_from_slice(&800u16.to_le_bytes());
    hello_body[2..4].copy_from_slice(&480u16.to_le_bytes());
    hello_body[40] = 0x01;
    hello_body[41..43].copy_from_slice(&99u16.to_le_bytes());
    bad_tlv.extend_from_slice(&hello_body);
    send_raw_frame(fd, &bad_tlv);
}

#[test]
fn diag_skips_unknown_or_incompatible_connect_burst_frames_and_aborts_on_bad_magic() {
    let dir = TempRunDir::new("diag-fwd-compat");
    let hal_srv = HalServer::bind(&endpoint_path(dir.path(), HAL_SOCK_FILE)).unwrap();

    let server_thread = thread::spawn(move || {
        let mut conn1 = accept_hal(&hal_srv);
        conn1.set_nonblocking(true).unwrap();
        send_incompatible_connect_burst(conn1.raw_fd());

        let HalFrame::Command {
            id: req_id,
            cmd: HalCommand::DumpFlightRecorder,
            ..
        } = recv_hal_frame(&mut conn1)
        else {
            panic!("expected DumpFlightRecorder");
        };
        conn1
            .send_event(HalEvent::FlightRecorder {
                chunk_index: 0,
                total_chunks: 1,
                total_entries: 7,
                dropped_entries: 0,
                text: "0000001000ms power acc_changed=true\n".into(),
            })
            .unwrap();
        conn1
            .send_ack(
                req_id,
                HalAck {
                    status: AckStatus::Ok,
                    detail: "chunks=1".into(),
                    persisted: false,
                },
            )
            .unwrap();

        let conn2 = accept_hal(&hal_srv);
        conn2.set_nonblocking(true).unwrap();
        let corrupt = [0xDE, 0xAD, 0x00, 0x00, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0];
        send_raw_frame(conn2.raw_fd(), &corrupt);
        thread::sleep(Duration::from_millis(50));
    });

    let mut out_ok = Vec::new();
    let mut err_ok = Vec::new();
    let rc_ok = run_from_args(
        &svec(&["--run-dir", dir.as_str(), "diag"]),
        &mut out_ok,
        &mut err_ok,
    );
    assert_eq!(rc_ok, 0, "stderr={}", String::from_utf8_lossy(&err_ok));
    let text = String::from_utf8(out_ok).unwrap();
    assert!(text.contains("total_entries=7 dropped_entries=0"), "{text}");

    let mut out_bad = Vec::new();
    let mut err_bad = Vec::new();
    let rc_bad = run_from_args(
        &svec(&["--run-dir", dir.as_str(), "--timeout-ms", "500", "diag"]),
        &mut out_bad,
        &mut err_bad,
    );
    assert_eq!(rc_bad, 1, "fatal BadMagic must abort immediately");
    assert!(String::from_utf8(err_bad).unwrap().contains("magic"));

    server_thread.join().unwrap();
}

#[test]
fn mgmt_read_info_parser_and_frame_decoder_validate_fields() {
    let mut payload = vec![0u8; 20];
    payload[0..6].copy_from_slice(&[0x37, 0x53, 0x00, 0x5E, 0x00, 0x02]);
    payload[6] = 0x07;
    payload[7..9].copy_from_slice(&0x000Du16.to_le_bytes());
    payload[9..13].copy_from_slice(&0x0000_00FFu32.to_le_bytes());
    let cur = MGMT_SETTING_POWERED | MGMT_SETTING_CONNECTABLE | MGMT_SETTING_FAST_CONNECTABLE;
    payload[13..17].copy_from_slice(&cur.to_le_bytes());
    payload[17..20].copy_from_slice(&[0x08, 0x04, 0x20]);

    let parsed = parse_mgmt_read_info_reply(&payload).unwrap();
    assert_eq!(parsed.address, "02:00:5E:00:53:37");
    assert_eq!(parsed.class_of_device, 0x0020_0408);
    assert!(parsed.powered() && parsed.connectable() && parsed.fast_connectable());
    assert!(!parsed.discoverable());

    assert_eq!(parse_mgmt_read_info_reply(&payload[..19]), None);
    let mut zero_bd = payload.clone();
    zero_bd[0..6].fill(0);
    assert_eq!(parse_mgmt_read_info_reply(&zero_bd), None);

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

    let status_frame = [0x02, 0x00, 0x00, 0x00, 0x03, 0x00, 0x04, 0x00, 0x11];
    assert_eq!(
        decode_mgmt_read_info_frame(&status_frame, 0),
        Some(Err(0x11))
    );
    let other_op = [0x01, 0x00, 0x00, 0x00, 0x03, 0x00, 0x05, 0x00, 0x00];
    assert_eq!(decode_mgmt_read_info_frame(&other_op, 0), None);
}

#[test]
fn format_bt_info_text_json_and_ipc_roundtrip() {
    let snap = BtInfoSnapshot {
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
    };
    let text = format_bt_info_text(&snap);
    for needle in [
        "Controller 02:00:5E:00:53:37\n",
        "  Class: 0x00200408\n",
        "  FastConnectable: yes\n",
        "  Discoverable: yes (90s)\n",
        "Device 02:00:5E:00:53:15 Test \"iPhone\"\n",
    ] {
        assert!(text.contains(needle), "missing {needle:?} in:\n{text}");
    }
    let js = format_bt_info_json(&snap);
    assert!(js.contains("\"adapter_address\":\"02:00:5E:00:53:37\""));
    assert!(js.contains("\"name\":\"Test \\\"iPhone\\\"\""));

    let no_ctrl = BtInfoSnapshot {
        controller: None,
        ..snap
    };
    assert!(format_bt_info_text(&no_ctrl).contains("Controller unknown\n"));
    assert!(format_bt_info_json(&no_ctrl).contains("\"adapter_address\":null"));

    let dir = TempRunDir::new("bt-info-ipc");
    let hal_srv = HalServer::bind(&endpoint_path(dir.path(), HAL_SOCK_FILE)).unwrap();
    let server = thread::spawn(move || {
        for legacy_unknown_opcode in [false, true] {
            let mut conn = accept_hal(&hal_srv);
            conn.send_hello(sample_hello()).unwrap();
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
            let HalFrame::Command {
                id,
                want_ack: true,
                cmd: HalCommand::Ping,
            } = recv_hal_frame(&mut conn)
            else {
                panic!("expected Ping utility handshake");
            };
            let (ack_id, status) = if legacy_unknown_opcode {
                (0, AckStatus::UnknownOpcode)
            } else {
                (id, AckStatus::Ok)
            };
            conn.send_ack(
                ack_id,
                HalAck {
                    status,
                    detail: String::new(),
                    persisted: false,
                },
            )
            .unwrap();
        }
    });

    let mut text_out = Vec::new();
    run_bt_info_with_controller(
        dir.path(),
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
    assert!(
        text.contains("Device 02:00:5E:00:53:15 Road Phone"),
        "{text}"
    );

    let mut json_out = Vec::new();
    let mut json_err = Vec::new();
    let rc = run_from_args(
        &svec(&["--run-dir", dir.as_str(), "--json", "bt", "info"]),
        &mut json_out,
        &mut json_err,
    );
    assert_eq!(rc, 0, "stderr: {}", String::from_utf8_lossy(&json_err));
    let js = String::from_utf8(json_out).unwrap();
    assert!(js.contains("\"adapter_name\":\"Mazda Greenlight\""), "{js}");
    assert!(js.contains("\"address\":\"02:00:5E:00:53:15\""), "{js}");
    server.join().unwrap();
}
