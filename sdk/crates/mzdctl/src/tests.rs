// SPDX-License-Identifier: GPL-3.0-or-later
//! Unit and end-to-end socket tests for `mzdctl`.

use super::*;
use mzd_protocol::{
    AudioEqParam, AudioStream, CarKey, GuestStorageBacking, GuestStorageInfo, HalEvent, HalFlags,
    HalHello, HalServer, IgnitionState, InputPhase, InputServer, MzdFlags, MzdHalHdr,
    MzdInputEvent, NightModePolicy, RadioBand, ReverseSource, RotaryId, SimInject, StateShmWriter,
    StateSnapshot, VehicleGear, MZD_HAL_HDR_SIZE,
};
use mzd_protocol::{DiscCommand, DiscFault, DiscShuffle, MediaSource, SimDisc};
use mzd_protocol::{HdRadioCommand, HdRadioState, HdRadioStatus, RadioSearchCommand};
use std::sync::atomic::AtomicUsize;
use std::thread;

static TEST_COUNTER: AtomicUsize = AtomicUsize::new(0);

fn temp_run_dir(tag: &str) -> PathBuf {
    let n = TEST_COUNTER.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("mzdctl-{tag}-{}-{n}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn svec(items: &[&str]) -> Vec<String> {
    items.iter().map(|s| (*s).to_string()).collect()
}

fn assert_cmd(args: &[&str], expected: HalCommand) {
    assert_eq!(
        parse_args(&svec(args)).unwrap().action,
        Action::Commands(vec![expected])
    );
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
    // Negative EQ value must not be misparsed as a flag!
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
    assert!(parse_args(&svec(&["inject", "battery", "25000"])).is_err());
    assert!(parse_args(&svec(&["inject", "touch", "down", "900", "100"])).is_err());
    assert!(parse_args(&svec(&["bt", "connect", "not-a-mac"])).is_err());
}

#[test]
fn cli_parses_inject_time_usb_bundle_and_input_variants() {
    // `inject time` parses valid (including 1975 + negative offset) and `invalid`.
    assert_cmd(
        &[
            "inject",
            "time",
            "gnss",
            "172065600000",
            "--offset-min",
            "-360",
            "--dst-min",
            "60",
            "--uncertainty-ms",
            "250",
        ],
        HalCommand::SimInject(SimInject::TimeObservation(mzd_protocol::TimeObservation {
            source: mzd_protocol::TimeSource::Gnss,
            valid: true,
            observed_mono_ms: 0,
            utc_ms: Some(172_065_600_000),
            utc_offset_min: Some(-360),
            dst_offset_min: Some(60),
            uncertainty_ms: Some(250),
        })),
    );
    assert_cmd(
        &["inject", "time", "rtc", "invalid"],
        HalCommand::SimInject(SimInject::TimeObservation(
            mzd_protocol::TimeObservation::invalid(mzd_protocol::TimeSource::Rtc, 0),
        )),
    );
    assert_cmd(
        &["inject", "usb-bundle", "remove"],
        HalCommand::SimInject(SimInject::UsbBundle(mzd_protocol::UsbBundleInfo::absent())),
    );

    let p = parse_args(&svec(&[
        "inject",
        "usb-bundle",
        "insert",
        "Greenlight OS",
        "--no-install",
    ]))
    .unwrap();
    let Action::Commands(cmds) = p.action else {
        panic!("expected Commands");
    };
    let HalCommand::SimInject(SimInject::UsbBundle(b)) = &cmds[0] else {
        panic!("unexpected cmd: {:?}", cmds[0]);
    };
    assert!(b.present && !b.can_install && b.name == "Greenlight OS");

    // Inject variants including negative dial delta and negative steering angle
    let p = parse_args(&svec(&["inject", "dial", "commander", "-3"])).unwrap();
    let Action::Commands(cmds) = p.action else {
        panic!("expected Commands");
    };
    assert_eq!(cmds.len(), 1);
    let HalCommand::SimInject(SimInject::Input(ev)) = &cmds[0] else {
        panic!("unexpected cmd: {:?}", cmds[0]);
    };
    assert_eq!(ev.kind, mzd_protocol::InputKind::Rotary as u8);
    assert_eq!(ev.code, RotaryId::Commander as u8);
    assert_eq!(ev.x, -3);
    assert_ne!(ev.flags & mzd_protocol::INPUT_FLAG_SIM, 0);

    assert_cmd(
        &[
            "inject", "speed", "54.5", "--steer", "-12.5", "--gear", "drive",
        ],
        HalCommand::SimInject(SimInject::Vehicle {
            speed_kph_x10: 545,
            steering_deg_x10: -125,
            gear: VehicleGear::Drive,
            parking_brake: false,
        }),
    );

    let p = parse_args(&svec(&["inject", "key", "home", "tap"])).unwrap();
    assert!(matches!(p.action, Action::Commands(ref cmds) if cmds.len() == 2));

    let p = parse_args(&svec(&[
        "inject", "touch", "move", "400", "240", "--slot", "1",
    ]))
    .unwrap();
    let Action::Commands(cmds) = p.action else {
        panic!("expected touch command");
    };
    let HalCommand::SimInject(SimInject::Input(ev)) = &cmds[0] else {
        panic!("unexpected cmd: {:?}", cmds[0]);
    };
    assert_eq!(
        (ev.kind, ev.code, ev.phase, ev.x, ev.y),
        (
            mzd_protocol::InputKind::Touch as u8,
            1,
            InputPhase::Move as u8,
            400,
            240
        )
    );

    let p = parse_args(&svec(&["inject", "audio-output-ready", "off"])).unwrap();
    let Action::Commands(cmds) = p.action else {
        panic!("expected audio-output-ready command");
    };
    assert_eq!(
        cmds,
        vec![HalCommand::SimInject(SimInject::AudioOutputReady {
            ready: false
        })]
    );
    let p = parse_args(&svec(&["inject", "audio-output-ready", "on"])).unwrap();
    let Action::Commands(cmds) = p.action else {
        panic!("expected audio-output-ready command");
    };
    assert_eq!(
        cmds,
        vec![HalCommand::SimInject(SimInject::AudioOutputReady {
            ready: true
        })]
    );
    assert!(parse_args(&svec(&["inject", "audio-output-ready", "maybe"])).is_err());
}

#[test]
fn e2e_status_reads_state_shm_text_and_json() {
    let dir = temp_run_dir("status");
    let shm_path = endpoint_path(&dir, STATE_SHM_FILE);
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
        &svec(&["--run-dir", dir.to_str().unwrap(), "status"]),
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
        &svec(&["--run-dir", dir.to_str().unwrap(), "status", "--json"]),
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

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn e2e_commands_skip_connect_burst_and_propagate_ack_status() {
    let dir = temp_run_dir("cmd");
    let hal_path = endpoint_path(&dir, HAL_SOCK_FILE);
    let srv = HalServer::bind(&hal_path).unwrap();

    let server_thread = thread::spawn(move || {
        let mut received = Vec::new();
        // Handle 3 sequential mzdctl invocations: vol (ok), inject reverse (ok), eq (inhibited)
        for idx in 0..3 {
            let mut conn = loop {
                if let Some(c) = srv.accept_nonblocking().unwrap() {
                    break c;
                }
                thread::sleep(Duration::from_millis(2));
            };
            // Emit a connect-burst Hello + Event before reading command!
            conn.send_hello(HalHello {
                board_id: "sim-bench".into(),
                display: [800, 480],
                has_backup_camera: true,
                has_carplay: true,
                has_tuner: true,
                has_aux: true,
                has_hud: false,
                hud_support: mzd_protocol::CapabilitySupport::Unsupported,
                hud_live_tx_enabled: false,
                bose_amp: true,
                max_volume: 63,
                region: mzd_protocol::VehicleRegion::NorthAmerica,
                boot1_bytes: 0,
                verified_eq_mask: mzd_protocol::AudioEqParam::verified_mask(true),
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
                engaged: idx == 2,
                source: ReverseSource::Sim,
            })
            .unwrap();

            let frame = loop {
                if let Some(f) = conn.try_recv().unwrap() {
                    break f;
                }
                thread::sleep(Duration::from_millis(2));
            };
            if let HalFrame::Command { id, want_ack, cmd } = frame {
                assert!(want_ack);
                received.push(cmd);
                let ack = if idx == 2 {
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
            } else {
                panic!("expected Command frame, got {frame:?}");
            }
        }
        received
    });

    let rdir = dir.to_str().unwrap();
    let mut out = Vec::new();
    let mut err = Vec::new();
    let c1 = run_from_args(
        &svec(&["--run-dir", rdir, "vol", "28", "--stream", "media"]),
        &mut out,
        &mut err,
    );
    assert_eq!(c1, 0, "stderr: {}", String::from_utf8_lossy(&err));
    assert!(String::from_utf8_lossy(&out).contains("status=ok persisted"));

    out.clear();
    err.clear();
    let c2 = run_from_args(
        &svec(&["--run-dir", rdir, "inject", "reverse", "on"]),
        &mut out,
        &mut err,
    );
    assert_eq!(c2, 0, "stderr: {}", String::from_utf8_lossy(&err));

    out.clear();
    err.clear();
    let c3 = run_from_args(
        &svec(&["--run-dir", rdir, "eq", "bass", "3"]),
        &mut out,
        &mut err,
    );
    assert_eq!(c3, 1);
    assert!(String::from_utf8_lossy(&err).contains("inhibited_by_reverse"));

    let received = server_thread.join().unwrap();
    assert_eq!(
        received,
        vec![
            HalCommand::SetVolume {
                level: 28,
                stream: Some(AudioStream::Media),
            },
            HalCommand::SimInject(SimInject::Reverse {
                engaged: true,
                source: ReverseSource::Sim,
            }),
            HalCommand::SetEq {
                param: AudioEqParam::Bass,
                value: 3,
            },
        ]
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn e2e_watch_streams_both_hal_and_input_events() {
    let dir = temp_run_dir("watch");
    let hal_path = endpoint_path(&dir, HAL_SOCK_FILE);
    let inp_path = endpoint_path(&dir, INPUT_SOCK_FILE);
    let hal_srv = HalServer::bind(&hal_path).unwrap();
    let mut inp_srv = InputServer::bind(&inp_path).unwrap();

    let server_thread = thread::spawn(move || {
        let hal_conn = loop {
            if let Some(c) = hal_srv.accept_nonblocking().unwrap() {
                break c;
            }
            thread::sleep(Duration::from_millis(2));
        };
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
        // Give client time to drain before sockets drop.
        thread::sleep(Duration::from_millis(50));
    });

    let mut out = Vec::new();
    let mut err = Vec::new();
    let code = run_from_args(
        &svec(&[
            "--run-dir",
            dir.to_str().unwrap(),
            "watch",
            "--json",
            "--count",
            "4",
        ]),
        &mut out,
        &mut err,
    );
    server_thread.join().unwrap();
    assert_eq!(code, 0, "stderr: {}", String::from_utf8_lossy(&err));

    let text = String::from_utf8(out).unwrap();
    let lines: Vec<&str> = text.lines().collect();
    assert_eq!(lines.len(), 4, "output:\n{text}");
    assert!(text.contains("\"type\":\"reverse\""));
    assert!(text.contains("\"type\":\"display\""));
    assert!(text.contains("\"kind\":\"rotary\""));
    assert!(text.contains("\"key\":\"home\""));

    let _ = std::fs::remove_dir_all(&dir);
}

fn assert_all_frames_format(frames: &[HalFrame]) {
    for frame in frames {
        let txt = format_hal_frame_text(frame);
        assert!(txt.starts_with("[hal]"));
        let js = format_hal_frame_json(frame);
        assert!(js.starts_with('{') && js.ends_with('}'), "bad json: {js}");
    }
}

#[test]
fn json_formatter_escapes_special_chars_and_covers_core_events() {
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
            audio_output_ready: true,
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
            power_phase: mzd_protocol::PowerPhase::Running,
            display_power_mode: mzd_protocol::DisplayPowerMode::Awake,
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
        HalFrame::Event(HalEvent::Bluetooth {
            adapter_name: "Mazda CMU".into(),
            discoverable: true,
            remaining_s: 120,
            pairable: true,
            bt_ready: true,
            devices: vec![mzd_protocol::BluetoothDevice {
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
    assert!(format_hal_frame_json(&frames[8]).contains("\\\"ORT"));
    assert!(format_hal_frame_json(&frames[8]).contains("Line1\\nLine2"));
}

#[test]
fn json_formatter_covers_lifecycle_and_extended_vehicle_events() {
    let frames = vec![
        HalFrame::Event(HalEvent::VehicleSetting {
            key_id: mzd_protocol::VehicleSettingKey::WalkAwayLock,
            key: "walk_away_lock".into(),
            value: mzd_protocol::VehicleSettingValue::Bool(true),
        }),
        HalFrame::Event(HalEvent::VolumeUi(mzd_protocol::VolumeUiEvent {
            display_stream: mzd_protocol::AudioStream::Media,
            latched_stream: mzd_protocol::AudioStream::Nav,
            level: 28,
            max_level: 63,
            music_muted: true,
            user_initiated: true,
            event_origin: mzd_protocol::VolumeEventOrigin::UserMute,
        })),
        HalFrame::Event(HalEvent::YieldDrmMaster {
            reason: mzd_protocol::DrmYieldReason::Reverse,
            deadline_ms: 150,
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
        HalFrame::Event(HalEvent::YieldDrmMaster {
            reason: mzd_protocol::DrmYieldReason::BootPrompt,
            deadline_ms: 500,
        }),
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
        HalFrame::Event(HalEvent::KeylessAndDriver(
            mzd_protocol::KeylessDriverEvent {
                valid_mask: mzd_protocol::KEYLESS_VALID_STATUS
                    | mzd_protocol::KEYLESS_VALID_START_KEY,
                engine_start_key: 2,
                key_flags: mzd_protocol::KEY_FLAG_GREEN,
                ..mzd_protocol::KeylessDriverEvent::default()
            },
        )),
        HalFrame::Event(HalEvent::BodyLightingWipers(
            mzd_protocol::BodyLightingWipersEvent {
                valid_mask: mzd_protocol::BODY_VALID_DOORS | mzd_protocol::BODY_VALID_LIGHTS_WIPERS,
                doors_ajar_mask: mzd_protocol::DOOR_AJAR_DRIVER,
                exterior_lamp_mask: mzd_protocol::EXT_LAMP_HIGH_BEAM,
                headlight_mode: 3,
                ..mzd_protocol::BodyLightingWipersEvent::default()
            },
        )),
        HalFrame::Event(HalEvent::SafetyAndAdas(mzd_protocol::SafetyAdasEvent {
            valid_mask: mzd_protocol::SAFETY_VALID_RCM | mzd_protocol::SAFETY_VALID_BSM,
            occupant_flags: mzd_protocol::OCCUPANT_BUCKLE_DRIVER,
            bsm_warn_left: 1,
            bsm_status: 2,
            ..mzd_protocol::SafetyAdasEvent::default()
        })),
        HalFrame::Event(HalEvent::VehicleClock(mzd_protocol::VehicleClockEvent {
            observed_mono_ms: 12_345,
            global_real_time_ds: 0xc060_bc3b,
            ig_on_timer_s: 42,
            flags: mzd_protocol::VEHICLE_CLOCK_FLAG_HAS_GRT
                | mzd_protocol::VEHICLE_CLOCK_FLAG_HAS_IG_TIMER
                | mzd_protocol::VEHICLE_CLOCK_FLAG_HAS_POWER_MODE,
            power_mode_raw: 7,
        })),
    ];

    assert_all_frames_format(&frames);
}

#[test]
fn e2e_inject_key_tap_and_remaining_commands() {
    let dir = temp_run_dir("tap");
    let hal_path = endpoint_path(&dir, HAL_SOCK_FILE);
    let srv = HalServer::bind(&hal_path).unwrap();

    let server_thread = thread::spawn(move || {
        let mut got = Vec::new();
        // First connection receives 2 frames (inject key home tap = down + up)
        let mut c1 = loop {
            if let Some(c) = srv.accept_nonblocking().unwrap() {
                break c;
            }
            thread::sleep(Duration::from_millis(2));
        };
        while got.len() < 2 {
            if let Some(HalFrame::Command { id, cmd, .. }) = c1.try_recv().unwrap() {
                got.push(cmd);
                c1.send_ack(
                    id,
                    HalAck {
                        status: AckStatus::Ok,
                        detail: String::new(),
                        persisted: false,
                    },
                )
                .unwrap();
            } else {
                thread::sleep(Duration::from_millis(2));
            }
        }
        // Next 4 connections: tune, seek, bt pair, reboot-stock
        for _ in 0..4 {
            let mut cx = loop {
                if let Some(c) = srv.accept_nonblocking().unwrap() {
                    break c;
                }
                thread::sleep(Duration::from_millis(2));
            };
            let frame = loop {
                if let Some(f) = cx.try_recv().unwrap() {
                    break f;
                }
                thread::sleep(Duration::from_millis(2));
            };
            if let HalFrame::Command { id, cmd, .. } = frame {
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

    let rdir = dir.to_str().unwrap();
    let invocations: &[&[&str]] = &[
        &["--run-dir", rdir, "inject", "key", "home", "tap"],
        &["--run-dir", rdir, "tune", "fm", "89900"],
        &["--run-dir", rdir, "seek", "up"],
        &["--run-dir", rdir, "bt", "pair"],
        &["--run-dir", rdir, "reboot-stock"],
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
    assert_eq!(got.len(), 6);
    assert!(
        matches!(got[0], HalCommand::SimInject(SimInject::Input(ev)) if ev.phase == InputPhase::Down as u8 && ev.code == CarKey::Home as u8)
    );
    assert!(
        matches!(got[1], HalCommand::SimInject(SimInject::Input(ev)) if ev.phase == InputPhase::Up as u8 && ev.code == CarKey::Home as u8)
    );
    assert_eq!(
        got[2],
        HalCommand::TuneRadio {
            band: RadioBand::Fm,
            freq_khz: 89_900,
        }
    );
    assert_eq!(got[3], HalCommand::SeekRadio { up: true });
    assert_eq!(got[4], HalCommand::BtStartPairing);
    assert_eq!(got[5], HalCommand::RebootStock);

    let _ = std::fs::remove_dir_all(&dir);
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
    let dir = temp_run_dir("broken-pipe");
    let hal_path = endpoint_path(&dir, HAL_SOCK_FILE);
    let inp_path = endpoint_path(&dir, INPUT_SOCK_FILE);
    let hal_srv = HalServer::bind(&hal_path).unwrap();
    let mut inp_srv = InputServer::bind(&inp_path).unwrap();

    let server_thread = thread::spawn(move || {
        let hal_conn = loop {
            if let Some(c) = hal_srv.accept_nonblocking().unwrap() {
                break c;
            }
            thread::sleep(Duration::from_millis(2));
        };
        while inp_srv.accept_ready() == 0 {
            thread::sleep(Duration::from_millis(2));
        }
        // Keep both sockets open while sending multiple events (simulating `mzdctl watch | head -n 1`).
        hal_conn
            .send_event(HalEvent::Reverse {
                engaged: true,
                source: ReverseSource::Sim,
            })
            .unwrap();
        inp_srv.broadcast(&MzdInputEvent::rotary(100, RotaryId::Commander, 1, 1));
        inp_srv.broadcast(&MzdInputEvent::rotary(110, RotaryId::Commander, 2, 2));
        // Keep server alive briefly so exit must come from BrokenPipe, not EOF.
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
        &svec(&["--run-dir", dir.to_str().unwrap(), "watch"]),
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
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn e2e_diag_collects_chunked_flight_recorder_text_and_json() {
    let dir = temp_run_dir("diag");
    let hal_path = endpoint_path(&dir, HAL_SOCK_FILE);
    let hal_srv = HalServer::bind(&hal_path).unwrap();

    let server_thread = thread::spawn(move || {
        for _ in 0..2 {
            let mut conn = loop {
                if let Some(c) = hal_srv.accept_nonblocking().unwrap() {
                    break c;
                }
                thread::sleep(Duration::from_millis(2));
            };
            conn.set_nonblocking(true).unwrap();
            let deadline = Instant::now() + Duration::from_secs(2);
            let req_id = loop {
                if let Some(HalFrame::Command {
                    id,
                    cmd: HalCommand::DumpFlightRecorder,
                    ..
                }) = conn.try_recv().unwrap()
                {
                    break id;
                }
                assert!(
                    Instant::now() < deadline,
                    "timed out waiting for DumpFlightRecorder"
                );
                thread::sleep(Duration::from_millis(2));
            };
            // Emit chunks out of order to verify chunk_index reassembly.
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
        &svec(&["--run-dir", dir.to_str().unwrap(), "diag"]),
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
    let idx0 = text
        .find("0000010000ms boot ready\n")
        .expect("chunk 0 missing");
    let idx1 = text
        .find("0000010200ms coex wifi_priority=0\n")
        .expect("chunk 1 missing");
    assert!(idx0 < idx1, "chunks must be sorted by chunk_index: {text}");

    let mut out_json = Vec::new();
    let mut err_json = Vec::new();
    let code_json = run_from_args(
        &svec(&["--run-dir", dir.to_str().unwrap(), "--json", "diag"]),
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
    let _ = std::fs::remove_dir_all(&dir);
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
    // (a) Unknown future event opcode (0x00FE)
    let mut unknown_op = Vec::with_capacity(MZD_HAL_HDR_SIZE + 8);
    unknown_op.extend_from_slice(&MzdHalHdr::new(0x00FE, HalFlags::EVENT, 0, 0, 8).to_le_bytes());
    unknown_op.extend_from_slice(&[0xAA; 8]);
    send_raw_frame(fd, &unknown_op);

    // (b) EvtVehicleSetting with unknown raw_id AND empty key (InvalidField)
    let mut bad_field = Vec::with_capacity(MZD_HAL_HDR_SIZE + 8);
    bad_field.extend_from_slice(&MzdHalHdr::new(0x000F, HalFlags::EVENT, 0, 0, 8).to_le_bytes());
    bad_field.extend_from_slice(&[1, 0, 0xFE, 0x00, 1, 0, 0, 0]);
    send_raw_frame(fd, &bad_field);

    // (c) EvtHello with invalid truncated TLV trailer (TlvError)
    let mut bad_tlv = Vec::with_capacity(MZD_HAL_HDR_SIZE + 43);
    bad_tlv.extend_from_slice(&MzdHalHdr::new(0x0001, HalFlags::EVENT, 0, 0, 43).to_le_bytes());
    let mut hello_body = vec![0u8; 43];
    hello_body[0..2].copy_from_slice(&800u16.to_le_bytes());
    hello_body[2..4].copy_from_slice(&480u16.to_le_bytes());
    hello_body[40] = 0x01; // TLV header claims length 99, only 0 bytes follow -> TlvError
    hello_body[41..43].copy_from_slice(&99u16.to_le_bytes());
    bad_tlv.extend_from_slice(&hello_body);
    send_raw_frame(fd, &bad_tlv);
}

#[test]
fn diag_skips_unknown_or_incompatible_connect_burst_frames_and_aborts_on_bad_magic() {
    let dir = temp_run_dir("diag-fwd-compat");
    let hal_path = endpoint_path(&dir, HAL_SOCK_FILE);
    let hal_srv = HalServer::bind(&hal_path).unwrap();

    let server_thread = thread::spawn(move || {
        // Connection 1: send 3 non-fatal incompatible frames ahead of FlightRecorder + Ack!
        let mut conn1 = loop {
            if let Some(c) = hal_srv.accept_nonblocking().unwrap() {
                break c;
            }
            thread::sleep(Duration::from_millis(2));
        };
        conn1.set_nonblocking(true).unwrap();
        send_incompatible_connect_burst(conn1.raw_fd());

        let deadline = Instant::now() + Duration::from_secs(2);
        let req_id = loop {
            if let Some(HalFrame::Command {
                id,
                cmd: HalCommand::DumpFlightRecorder,
                ..
            }) = conn1.try_recv().unwrap()
            {
                break id;
            }
            assert!(Instant::now() < deadline);
            thread::sleep(Duration::from_millis(2));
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

        // Connection 2: fatal BadMagic framing error MUST abort immediately!
        let conn2 = loop {
            if let Some(c) = hal_srv.accept_nonblocking().unwrap() {
                break c;
            }
            thread::sleep(Duration::from_millis(2));
        };
        conn2.set_nonblocking(true).unwrap();
        let corrupt = [0xDE, 0xAD, 0x00, 0x00, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0];
        send_raw_frame(conn2.raw_fd(), &corrupt);
        thread::sleep(Duration::from_millis(50));
    });

    let mut out_ok = Vec::new();
    let mut err_ok = Vec::new();
    let rc_ok = run_from_args(
        &svec(&["--run-dir", dir.to_str().unwrap(), "diag"]),
        &mut out_ok,
        &mut err_ok,
    );
    assert_eq!(
        rc_ok,
        0,
        "mzdctl diag must skip non-fatal protocol errors; stderr={}",
        String::from_utf8_lossy(&err_ok)
    );
    let text = String::from_utf8(out_ok).unwrap();
    assert!(text.contains("total_entries=7 dropped_entries=0"), "{text}");
    assert!(text.contains("power acc_changed=true"), "{text}");

    let mut out_bad = Vec::new();
    let mut err_bad = Vec::new();
    let rc_bad = run_from_args(
        &svec(&[
            "--run-dir",
            dir.to_str().unwrap(),
            "--timeout-ms",
            "500",
            "diag",
        ]),
        &mut out_bad,
        &mut err_bad,
    );
    assert_eq!(rc_bad, 1, "fatal BadMagic must abort immediately");
    let bad_err = String::from_utf8(err_bad).unwrap();
    assert!(bad_err.contains("magic"), "stderr={bad_err}");

    server_thread.join().unwrap();
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn media_commands() {
    for (name, source) in [("tuner", MediaSource::Tuner), ("aux", MediaSource::Aux)] {
        let p = parse_args(&svec(&["media-source", name])).unwrap();
        assert_eq!(
            p.action,
            Action::Commands(vec![HalCommand::SetMediaSource { source }])
        );
    }
    assert!(parse_args(&svec(&["media-source", "cassette"])).is_err());
    for (word, connected) in [("in", true), ("out", false)] {
        let p = parse_args(&svec(&["inject", "aux", word])).unwrap();
        let plug = HalCommand::SimInject(SimInject::Aux { connected });
        assert_eq!(p.action, Action::Commands(vec![plug]));
    }
    assert!(parse_args(&svec(&["inject", "aux"])).is_err());

    for (args, cmd) in [
        (&["disc", "forward"][..], DiscCommand::FastForward),
        (
            &["disc", "shuffle", "disc"],
            DiscCommand::SetShuffle(DiscShuffle::Disc),
        ),
        (
            &["disc", "track", "7"],
            DiscCommand::PlayTrack { list: 0, track: 7 },
        ),
        (
            &["disc", "track", "7", "3"],
            DiscCommand::PlayTrack { list: 3, track: 7 },
        ),
        (
            &["disc", "list", "folder", "3", "2"],
            DiscCommand::ListFolder { list: 3, folder: 2 },
        ),
    ] {
        assert_eq!(
            parse_args(&svec(args)).unwrap().action,
            Action::Commands(vec![HalCommand::Disc(cmd)])
        );
    }
    for bad in [
        &["disc"][..],
        &["disc", "track", "x"],
        &["disc", "repeat"],
        &["inject", "disc", "insert"],
    ] {
        assert!(parse_args(&svec(bad)).is_err(), "{bad:?}");
    }
    assert_eq!(
        parse_args(&svec(&["inject", "disc", "error", "too-hot"]))
            .unwrap()
            .action,
        Action::Commands(vec![HalCommand::SimInject(SimInject::Disc(
            SimDisc::Fault(DiscFault::TooHot)
        ))])
    );

    for (args, cmd) in [
        (&["hd-radio", "off"][..], HdRadioCommand::SetOn(false)),
        (
            &["hd-radio", "tune", "89900", "2"],
            HdRadioCommand::Tune {
                freq_khz: 89_900,
                channel: 2,
            },
        ),
    ] {
        assert_eq!(
            parse_args(&svec(args)).unwrap().action,
            Action::Commands(vec![HalCommand::HdRadio(cmd)])
        );
    }
    assert_eq!(
        parse_args(&svec(&["radio-search", "list"])).unwrap().action,
        Action::Commands(vec![HalCommand::RadioSearch(RadioSearchCommand::List)])
    );
    for bad in [
        &["radio-search"][..],
        &["radio-search", "up"],
        &["hd-radio"],
        &["hd-radio", "tune", "89900"],
        &["hd-radio", "tune", "89900", "two"],
        &["inject", "hd-radio"],
        &["inject", "hd-radio", "digital", "9"],
        &["inject", "hd-radio", "digital", "1", "2", "3"],
        &["inject", "hd-radio", "digital", "--title"],
    ] {
        assert!(parse_args(&svec(bad)).is_err(), "{bad:?}");
    }
    assert_eq!(
        parse_args(&svec(&[
            "inject", "hd-radio", "digital", "2", "3", "--title", "On-Ramp"
        ]))
        .unwrap()
        .action,
        Action::Commands(vec![HalCommand::SimInject(SimInject::HdRadio(
            HdRadioState {
                status: HdRadioStatus::Digital,
                on: true,
                channel: 2,
                channels: 0b111,
                title: Some("On-Ramp".into()),
                ..HdRadioState::default()
            }
        ))])
    );
}
