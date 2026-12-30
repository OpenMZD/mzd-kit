// SPDX-License-Identifier: GPL-3.0-or-later
//! Round-trip wire tests for all core HAL events, acknowledgements, commands, and `SimInject`.

use super::super::*;
use super::roundtrip;
use crate::dmabuf::CameraSignalState;
use crate::input::MzdInputEvent;
use crate::layer1_ext::DisplayPowerMode;
use std::collections::BTreeMap;

#[test]
fn roundtrip_core_events_and_acks_part1() {
    let mut eq = BTreeMap::new();
    eq.insert(AudioEqParam::Bass, -2);
    eq.insert(AudioEqParam::Treble, 3);
    eq.insert(AudioEqParam::SpeedVolume, 4);

    let frames = vec![
        HalFrame::Event(HalEvent::Reverse {
            engaged: true,
            source: ReverseSource::Gpio,
        }),
        HalFrame::Event(HalEvent::Camera {
            signal: CameraSignalState::Locked,
            standard: VideoStandard::Ntsc,
            power_good: true,
        }),
        HalFrame::Event(HalEvent::CameraMode(CameraModeStatus {
            boot: CameraMode::Auto,
            actual: Some(CameraMode::Standard),
            next: CameraMode::Progressive,
            access: CameraModeAccess::Persistent,
        })),
        HalFrame::Event(HalEvent::Audio {
            active_stream: AudioStream::Nav,
            latched_stream: AudioStream::Media,
            volume: 24,
            media_volume: 24,
            nav_volume: 18,
            call_volume: 20,
            max_volume: 63,
            muted: false,
            ducked: true,
            mic_enabled: true,
            bose_amp: true,
            audio_output_ready: true,
            eq: eq.clone(),
        }),
        HalFrame::Event(HalEvent::Audio {
            active_stream: AudioStream::Media,
            latched_stream: AudioStream::Media,
            volume: 15,
            media_volume: 15,
            nav_volume: 18,
            call_volume: 20,
            max_volume: 63,
            muted: false,
            ducked: false,
            mic_enabled: false,
            bose_amp: false,
            audio_output_ready: false,
            eq,
        }),
        HalFrame::Event(HalEvent::Display {
            backlight_pct: 70,
            scrim_alpha: 12,
            night_mode: true,
            screen_off: false,
            drm_failover: false,
            reverse_override: false,
            last_wake: Some("touch".into()),
        }),
        HalFrame::Event(HalEvent::Power {
            acc_on: true,
            ignition: IgnitionState::Run,
            battery_mv: Some(13_850),
            prewake_active: false,
            stealth_dark: false,
            quiescing: false,
            power_hold_active: true,
            battery_fresh: true,
            power_phase: PowerPhase::Running,
            display_power_mode: DisplayPowerMode::Awake,
        }),
        HalFrame::Event(HalEvent::Power {
            acc_on: false,
            ignition: IgnitionState::Off,
            battery_mv: None,
            prewake_active: true,
            stealth_dark: true,
            quiescing: true,
            power_hold_active: false,
            battery_fresh: false,
            power_phase: PowerPhase::Quiescing,
            display_power_mode: DisplayPowerMode::Quiescing,
        }),
        HalFrame::Event(HalEvent::DoorUnlockWake),
        HalFrame::Event(HalEvent::ShutdownRequested {
            reason: ShutdownReason::AccOff,
            deadline_ms: 250,
        }),
        HalFrame::Event(HalEvent::WatchdogHeartbeat {
            seq: 99,
            uptime_ms: 123_456_789,
        }),
        HalFrame::Event(HalEvent::Vehicle {
            speed_kph_x10: 625,
            gear: VehicleGear::Drive,
            parking_brake: false,
            steering_deg_x10: -142,
            night_mode: true,
            dimmer_level: 5,
        }),
        HalFrame::Event(HalEvent::Tuner {
            band: RadioBand::Fm,
            freq_khz: 89_900,
            station: Some("WORT".into()),
            radio_text: Some("Back Porch Radio".into()),
            pty: Some("Public".into()),
            stereo: true,
            signal: 84,
            hd_subchannel: Some(1),
        }),
    ];

    for frame in frames {
        roundtrip(frame);
    }
}

#[test]
fn roundtrip_core_events_and_acks_part2() {
    let frames = vec![
        HalFrame::Event(HalEvent::TunerState {
            state: TunerState::Tuned,
            freq_khz: 97_500,
        }),
        HalFrame::Event(HalEvent::TunerState {
            state: TunerState::Released,
            freq_khz: 0,
        }),
        HalFrame::Event(HalEvent::Bluetooth {
            adapter_name: "Mazda CMU".into(),
            discoverable: true,
            remaining_s: 118,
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
            name: "Driver Phone".into(),
            passkey: 482_910,
        }),
        HalFrame::Event(HalEvent::BtSspCleared),
        HalFrame::Event(HalEvent::VehicleSetting {
            key_id: VehicleSettingKey::AutoRelockTimeSec,
            key: "auto_relock_time_sec".into(),
            value: VehicleSettingValue::Int(30),
        }),
        HalFrame::Event(HalEvent::Lifecycle {
            storage: GuestStorageBacking::Boot1,
            can_reboot_stock: true,
            can_uninstall: false,
            usb_update_ready: false,
            first_boot_notice: true,
            interlock_block: InterlockBlock::NotParked,
        }),
        HalFrame::Event(HalEvent::VolumeUi(VolumeUiEvent {
            display_stream: AudioStream::Media,
            latched_stream: AudioStream::Nav,
            level: 22,
            max_level: 63,
            music_muted: true,
            user_initiated: true,
            event_origin: VolumeEventOrigin::UserMute,
        })),
        HalFrame::Event(HalEvent::YieldDrmMaster {
            reason: DrmYieldReason::Reverse,
            deadline_ms: 150,
        }),
        HalFrame::Event(HalEvent::YieldDrmMaster {
            reason: DrmYieldReason::BootPrompt,
            deadline_ms: crate::BOOT_PROMPT_YIELD_TIMEOUT_MS as u16,
        }),
        HalFrame::Event(HalEvent::FlightRecorder {
            chunk_index: 0,
            total_chunks: 1,
            total_entries: 42,
            dropped_entries: 0,
            text: "[     100ms] [boot] hal_ready\n".into(),
        }),
        HalFrame::Event(HalEvent::TimeObservation(TimeObservation {
            source: TimeSource::Gnss,
            valid: true,
            observed_mono_ms: 12_340,
            utc_ms: Some(1_765_315_200_000),
            utc_offset_min: Some(-360),
            dst_offset_min: Some(0),
            uncertainty_ms: Some(250),
        })),
        HalFrame::Event(HalEvent::TimeObservation(TimeObservation::invalid(
            TimeSource::Rtc,
            42_000,
        ))),
        HalFrame::Ack {
            id: 7,
            ack: HalAck {
                status: AckStatus::InhibitedByReverse,
                detail: "blocked while reverse engaged".into(),
                persisted: false,
            },
        },
        HalFrame::Ack {
            id: 8,
            ack: HalAck {
                status: AckStatus::Ok,
                detail: String::new(),
                persisted: true,
            },
        },
    ];

    for frame in frames {
        roundtrip(frame);
    }
}

#[test]
fn roundtrip_usb_powertrain_and_gnss_events() {
    let frames = vec![
        HalFrame::Event(HalEvent::UsbBundleReady(UsbBundleInfo {
            present: true,
            can_install: true,
            has_initramfs: true,
            schema: 1,
            kernel_bytes: 4_123_456,
            initramfs_bytes: 5_123_456,
            total_bytes: 9_292_590,
            name: "Greenlight".into(),
            version: "0.5.0".into(),
            board: "mazda-gen1-imx6q".into(),
            sha256: "a".repeat(64),
            bundle_dir: "/run/mzd/usb-bundle/sda1".into(),
        })),
        HalFrame::Event(HalEvent::UsbBundleReady(UsbBundleInfo {
            present: true,
            can_install: false,
            has_initramfs: false,
            schema: 1,
            kernel_bytes: 3_000_000,
            initramfs_bytes: 0,
            total_bytes: 3_050_000,
            name: String::new(),
            version: String::new(),
            board: "mazda-gen1-imx6q".into(),
            sha256: "c".repeat(64),
            bundle_dir: "/run/mzd/usb-bundle/sdb1".into(),
        })),
        HalFrame::Event(HalEvent::UsbBundleReady(UsbBundleInfo::absent())),
        HalFrame::Event(HalEvent::Powertrain(PowertrainTelemetry {
            engine_rpm: Some(1_478),
            pcm_speed_kph_x100: Some(2_506),
            accel_pedal_raw: Some(145),
            coolant_temp_c: Some(85),
            baro_kpa: Some(98),
            odometer_km: Some(123_456),
            ambient_temp_c: Some(-3),
            can_battery_mv: Some(14_500),
            fuel_level_raw: Some(60),
            steering_torque: Some(-30),
            epas_assist_power: Some(15),
        })),
        HalFrame::Event(HalEvent::Powertrain(PowertrainTelemetry::default())),
        HalFrame::Event(HalEvent::GnssFix(GnssFixObservation {
            observed_mono_ms: 42_500,
            utc_ms: Some(1_775_845_797_000),
            fix_quality: GnssFixQuality::Gps,
            satellites: 9,
            lat_e7: Some(342_402_940),
            lon_e7: Some(-778_816_837),
            alt_mm: Some(12_340),
            geoid_sep_mm: Some(-33_800),
            speed_cm_s: Some(643),
            heading_mdeg: Some(180_250),
            hdop_e2: Some(125),
            nmea_sentences: vec![
                "$GPGGA,182957.000,3414.41764,N,07752.90102,W,1,09,1.25,12.34,M,-33.80,M,,*6F"
                    .to_owned(),
                "$GPRMC,182957.000,A,3414.41764,N,07752.90102,W,12.50,180.25,100426,,,A*4A"
                    .to_owned(),
                "$GPVTG,180.25,T,,M,12.50,N,23.15,K,A*30".to_owned(),
            ],
        })),
        HalFrame::Event(HalEvent::GnssFix(GnssFixObservation::default())),
    ];

    for frame in frames {
        roundtrip(frame);
    }
}

fn cmd_frame(id: u32, want_ack: bool, cmd: HalCommand) -> HalFrame {
    HalFrame::Command { id, want_ack, cmd }
}

#[test]
fn roundtrip_hal_commands_audio_display_and_oem() {
    let frames = vec![
        cmd_frame(
            1,
            true,
            HalCommand::SetVolume {
                level: 24,
                stream: None,
            },
        ),
        cmd_frame(
            101,
            true,
            HalCommand::SetVolume {
                level: 18,
                stream: Some(AudioStream::Nav),
            },
        ),
        cmd_frame(2, false, HalCommand::AdjustVolume { delta: -2 }),
        cmd_frame(3, true, HalCommand::SetMute { muted: true }),
        cmd_frame(
            4,
            true,
            HalCommand::SetAudioFocus {
                stream: AudioStream::Voice,
                active: true,
            },
        ),
        cmd_frame(5, false, HalCommand::SetVolumeHudHold { active: true }),
        cmd_frame(
            6,
            true,
            HalCommand::SetEq {
                param: AudioEqParam::Bass,
                value: -4,
            },
        ),
        cmd_frame(7, true, HalCommand::SetBrightness { percent: 80 }),
        cmd_frame(8, true, HalCommand::SetBrightnessStep { step: -3 }),
        cmd_frame(
            9,
            true,
            HalCommand::SetNightMode {
                mode: NightModePolicy::Night,
            },
        ),
        cmd_frame(10, true, HalCommand::SetScreenOff { off: true }),
        cmd_frame(
            11,
            true,
            HalCommand::SetScreenOffTimeout {
                seconds: 30,
                wake_for_nav: Some(true),
            },
        ),
        cmd_frame(12, true, HalCommand::ClaimDrmMaster),
        cmd_frame(112, true, HalCommand::SetNightTrimStep { step: -4 }),
        cmd_frame(113, true, HalCommand::DrmYielded),
        cmd_frame(
            114,
            true,
            HalCommand::SetBacklightScale {
                scale_pct: 28,
                ramp_ms: 380,
            },
        ),
        cmd_frame(
            13,
            true,
            HalCommand::TuneRadio {
                band: RadioBand::Am,
                freq_khz: 1010,
            },
        ),
        cmd_frame(14, false, HalCommand::SeekRadio { up: true }),
        cmd_frame(214, true, HalCommand::ReleaseTuner),
        cmd_frame(
            15,
            true,
            HalCommand::SetHudNav {
                source: HudGuidanceSource::Carplay,
                maneuver: "turn_left".into(),
                distance_m: 350,
                road: Some("Main St".into()),
                speed_limit_kph: Some(50),
            },
        ),
        cmd_frame(16, true, HalCommand::SetHudBrightness { percent: 60 }),
        cmd_frame(
            17,
            true,
            HalCommand::ClearHud {
                source: HudGuidanceSource::Carplay,
            },
        ),
        cmd_frame(
            18,
            true,
            HalCommand::SetVehicleSetting {
                key_id: VehicleSettingKey::WalkAwayLock,
                key: "walk_away_lock".into(),
                value: VehicleSettingValue::Bool(true),
            },
        ),
    ];

    for frame in frames {
        roundtrip(frame);
    }
}

#[test]
fn roundtrip_hal_commands_bluetooth_power_and_lifecycle() {
    let addr = "11:22:33:44:55:66";
    let frames = vec![
        cmd_frame(19, true, HalCommand::BtStartPairing),
        cmd_frame(20, true, HalCommand::BtCancelPairing),
        cmd_frame(
            21,
            true,
            HalCommand::BtRespondSsp {
                address: addr.into(),
                accepted: true,
            },
        ),
        cmd_frame(
            22,
            true,
            HalCommand::BtConnect {
                address: addr.into(),
            },
        ),
        cmd_frame(
            23,
            true,
            HalCommand::BtDisconnect {
                address: addr.into(),
            },
        ),
        cmd_frame(
            24,
            true,
            HalCommand::BtForget {
                address: addr.into(),
            },
        ),
        cmd_frame(25, true, HalCommand::BtClearAll),
        cmd_frame(
            125,
            true,
            HalCommand::SetRadioCoex {
                wifi_priority: true,
            },
        ),
        cmd_frame(
            134,
            true,
            HalCommand::EvictWifiSta {
                ipv4: [192, 168, 100, 103],
            },
        ),
        cmd_frame(135, true, HalCommand::EvictWifiSta { ipv4: [0, 0, 0, 0] }),
        cmd_frame(26, true, HalCommand::PowerHold { hold: true }),
        cmd_frame(
            27,
            true,
            HalCommand::GuestReady {
                caps: GUEST_CAP_REVERSE_RENDER,
            },
        ),
        cmd_frame(127, true, HalCommand::GuestReady { caps: 0 }),
        cmd_frame(28, true, HalCommand::PowerdownReady),
        cmd_frame(29, false, HalCommand::GuestHeartbeat { seq: 42 }),
        cmd_frame(30, true, HalCommand::SyncGuestStorage),
        cmd_frame(31, true, HalCommand::RebootStock),
        cmd_frame(133, true, HalCommand::EnterBootMenu),
        cmd_frame(32, true, HalCommand::Uninstall),
        cmd_frame(
            33,
            true,
            HalCommand::UsbUpdate {
                mode: UsbUpdateMode::Install,
            },
        ),
        cmd_frame(
            132,
            true,
            HalCommand::UsbUpdate {
                mode: UsbUpdateMode::Try,
            },
        ),
        cmd_frame(133, true, HalCommand::DumpFlightRecorder),
        cmd_frame(134, true, HalCommand::Ping),
        cmd_frame(34, true, HalCommand::CameraTestPattern { enabled: true }),
        cmd_frame(
            35,
            true,
            HalCommand::SetCameraMode {
                mode: CameraMode::Auto,
            },
        ),
    ];

    for frame in frames {
        roundtrip(frame);
    }
}

#[test]
fn roundtrip_sim_inject_commands_part1() {
    let frames = vec![
        cmd_frame(
            35,
            true,
            HalCommand::SimInject(SimInject::Reverse {
                engaged: true,
                source: ReverseSource::Sim,
            }),
        ),
        cmd_frame(
            36,
            true,
            HalCommand::SimInject(SimInject::Acc {
                on: true,
                ignition: IgnitionState::Run,
            }),
        ),
        cmd_frame(37, true, HalCommand::SimInject(SimInject::DoorUnlockWake)),
        cmd_frame(
            38,
            true,
            HalCommand::SimInject(SimInject::BatteryMv { mv: 13_400 }),
        ),
        cmd_frame(
            39,
            true,
            HalCommand::SimInject(SimInject::Vehicle {
                speed_kph_x10: 420,
                steering_deg_x10: 95,
                gear: VehicleGear::Drive,
                parking_brake: false,
            }),
        ),
        cmd_frame(
            40,
            true,
            HalCommand::SimInject(SimInject::Illumination {
                night_mode: true,
                dimmer_level: 3,
            }),
        ),
        cmd_frame(
            41,
            false,
            HalCommand::SimInject(SimInject::Input(MzdInputEvent::button(
                2500,
                crate::input::CarKey::Home,
                true,
                7,
            ))),
        ),
        cmd_frame(
            42,
            true,
            HalCommand::SimInject(SimInject::Tuner {
                band: RadioBand::Fm,
                freq_khz: 89_900,
                signal: 90,
                stereo: true,
                station: Some("WORT".into()),
                radio_text: Some("Sim Broadcast".into()),
            }),
        ),
        cmd_frame(
            43,
            true,
            HalCommand::SimInject(SimInject::AmpProfile { bose_amp: false }),
        ),
        cmd_frame(
            44,
            true,
            HalCommand::SimInject(SimInject::CameraSignal {
                signal: CameraSignalState::Locked,
                standard: VideoStandard::Ntsc,
                power_good: true,
            }),
        ),
    ];

    for frame in frames {
        roundtrip(frame);
    }
}

#[test]
fn roundtrip_sim_inject_commands_part2() {
    let frames = vec![
        cmd_frame(
            45,
            true,
            HalCommand::SimInject(SimInject::TimeObservation(TimeObservation {
                source: TimeSource::Rtc,
                valid: true,
                observed_mono_ms: 9_876,
                utc_ms: Some(172_065_600_000),
                utc_offset_min: None,
                dst_offset_min: None,
                uncertainty_ms: Some(1_000),
            })),
        ),
        cmd_frame(
            46,
            true,
            HalCommand::SimInject(SimInject::UsbBundle(UsbBundleInfo {
                present: true,
                can_install: true,
                has_initramfs: true,
                schema: 1,
                kernel_bytes: 4_123_456,
                initramfs_bytes: 5_123_456,
                total_bytes: 9_292_590,
                name: "Sim OS".into(),
                version: "1.0".into(),
                board: "mazda-gen1-imx6q".into(),
                sha256: "b".repeat(64),
                bundle_dir: "/run/mzd/usb-bundle/sim".into(),
            })),
        ),
        cmd_frame(
            47,
            true,
            HalCommand::SimInject(SimInject::UsbBundle(UsbBundleInfo::absent())),
        ),
        cmd_frame(
            48,
            true,
            HalCommand::SimInject(SimInject::Powertrain(PowertrainTelemetry {
                engine_rpm: Some(1_020),
                coolant_temp_c: Some(33),
                baro_kpa: Some(96),
                ..PowertrainTelemetry::default()
            })),
        ),
        cmd_frame(
            49,
            true,
            HalCommand::SimInject(SimInject::GnssFix(GnssFixObservation {
                observed_mono_ms: 43_500,
                utc_ms: Some(1_775_845_798_000),
                fix_quality: GnssFixQuality::Dgps,
                satellites: 11,
                lat_e7: Some(342_402_940),
                lon_e7: Some(-778_816_837),
                alt_mm: Some(12_340),
                geoid_sep_mm: None,
                speed_cm_s: Some(0),
                heading_mdeg: None,
                hdop_e2: Some(90),
                nmea_sentences: vec!["$GPHDT,180.2,T*3E".to_owned()],
            })),
        ),
        cmd_frame(
            50,
            true,
            HalCommand::SimInject(SimInject::AudioOutputReady { ready: true }),
        ),
        cmd_frame(
            51,
            true,
            HalCommand::SimInject(SimInject::AudioOutputReady { ready: false }),
        ),
    ];

    for frame in frames {
        roundtrip(frame);
    }

    // Truncated CmdEvictWifiSta payloads (0..=3 B) must fail closed with ProtocolError::Truncated.
    for short_len in [0usize, 1, 3] {
        let payload = vec![0u8; short_len];
        let wire = super::super::codec_frame::finish_frame(
            HalOpcode::CmdEvictWifiSta,
            HalFlags::CMD | HalFlags::WANT_ACK,
            0,
            77,
            &payload,
        )
        .expect("header framing succeeds");
        let err = HalFrame::decode(&wire).expect_err("truncated CmdEvictWifiSta must fail");
        assert!(
            matches!(err, ProtocolError::Truncated),
            "expected Truncated for len={short_len}, got {err:?}"
        );
    }
}
