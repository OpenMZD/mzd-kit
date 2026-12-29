// SPDX-License-Identifier: GPL-3.0-or-later
//! Core HAL conformance scenarios: connect burst, volume/SWC/mute, audio EQ, tuner, BT/coex, time.

use super::client_helpers::{
    connect_hal, drain_input_until, is_healthy_present, recv_event_matching, send_cmd_expect,
    send_raw_unknown_opcode, wait_shm_predicate,
};
use super::{CarStimulus, ConformanceBackend};
use mzd_protocol::{
    endpoint_path, AckStatus, AudioEqParam, AudioStream, CarKey, HalClient, HalCommand, HalEvent,
    HalFrame, InputClient, InputKind, InputPhase, MzdFlags, RadioBand, RotaryId, StateShmReader,
    TimeObservation, TimeSource, VehicleRegion, VolumeEventOrigin, VolumeUiEvent,
    AMP_MAX_VOLUME_BOSE, AMP_MAX_VOLUME_STANDARD, HAL_SOCK_FILE, INPUT_SOCK_FILE, STATE_SHM_FILE,
};
use std::thread;
use std::time::{Duration, Instant};

pub fn scenario_connect_burst_hello_capabilities_and_unknown_opcode(
    b: &mut dyn ConformanceBackend,
) {
    let ctx = b.name();
    let shm = StateShmReader::open(&endpoint_path(b.run_dir(), STATE_SHM_FILE)).unwrap();
    let snap = shm.try_read().expect("valid initial state.shm");
    assert!(snap.is_valid_header(), "[{ctx}]");
    assert!(snap.is_acc_on(), "[{ctx}]");
    assert!(snap.is_hal_ready(), "[{ctx}]");
    assert!(snap.has_flag(MzdFlags::BOSE_AMP), "[{ctx}]");
    assert!(!snap.is_guest_ready(), "[{ctx}]");
    assert!(!is_healthy_present(b.run_dir()), "[{ctx}]");

    let (_hal, hello, initial) = connect_hal(b.run_dir());
    assert_eq!(hello.display, [800, 480], "[{ctx}]");
    assert!(!hello.board_id.is_empty(), "[{ctx}]");
    assert_eq!(hello.max_volume, AMP_MAX_VOLUME_BOSE, "[{ctx}]");
    assert_eq!(hello.region, VehicleRegion::NorthAmerica, "[{ctx}]");
    assert_eq!(
        hello.verified_eq_mask,
        AudioEqParam::verified_mask(true),
        "[{ctx}]"
    );
    assert_eq!(
        hello.audio_eq,
        AudioEqParam::canonical_descriptors(true, true),
        "[{ctx}]"
    );

    // Connect burst MUST contain all 9 initial snapshot events per PROTOCOL_V1 §6.1.
    assert_eq!(initial.len(), 9, "[{ctx}] expected 9 initial events");
    assert!(initial.iter().any(|e| matches!(e, HalEvent::Power { .. })));
    assert!(initial
        .iter()
        .any(|e| matches!(e, HalEvent::Display { .. })));
    assert!(initial.iter().any(|e| matches!(e, HalEvent::Audio { .. })));
    assert!(initial
        .iter()
        .any(|e| matches!(e, HalEvent::Reverse { .. })));
    assert!(initial.iter().any(|e| matches!(e, HalEvent::Camera { .. })));
    assert!(initial
        .iter()
        .any(|e| matches!(e, HalEvent::Vehicle { .. })));
    assert!(initial.iter().any(|e| matches!(e, HalEvent::Tuner { .. })));
    // Hardware-mode `mzdd` (`real_mzdd_trace_driven`, no live `bluetoothd`) MUST boot with
    // `bt_ready = false` until BlueZ bootstraps; simulator `mzd-vm` is immediately `bt_ready = true`.
    let expected_bt_ready = ctx != "real_mzdd_trace_driven";
    assert!(initial.iter().any(|e| matches!(
        e,
        HalEvent::Bluetooth {
            bt_ready,
            fault: None,
            ..
        } if *bt_ready == expected_bt_ready
    )));
    assert!(initial
        .iter()
        .any(|e| matches!(e, HalEvent::Lifecycle { .. })));

    // Unknown opcode 0x01FE fails closed with UnknownOpcode.
    let status = send_raw_unknown_opcode(&endpoint_path(b.run_dir(), HAL_SOCK_FILE));
    assert_eq!(status, AckStatus::UnknownOpcode, "[{ctx}]");
}

pub fn scenario_volume_up_3_via_knob_updates_shm_and_volume_ui_without_raw_input(
    b: &mut dyn ConformanceBackend,
) {
    let ctx = b.name();
    let shm = StateShmReader::open(&endpoint_path(b.run_dir(), STATE_SHM_FILE)).unwrap();
    let mut inp = InputClient::connect(&endpoint_path(b.run_dir(), INPUT_SOCK_FILE)).unwrap();
    let (mut hal, _, _) = connect_hal(b.run_dir());

    let v0 = shm.read().volume;
    b.stimulate(CarStimulus::VolumeKnob(3));

    let expected = (v0 + 3).min(AMP_MAX_VOLUME_BOSE);
    let snap = wait_shm_predicate(&shm, Duration::from_secs(1), |s| s.volume == expected);
    assert_eq!(snap.volume, expected, "[{ctx}]");

    let ui: VolumeUiEvent = recv_event_matching(&mut hal, Duration::from_secs(1), |ev| match ev {
        HalEvent::VolumeUi(u) => Some(*u),
        _ => None,
    });
    assert!(
        ui.user_initiated,
        "[{ctx}] knob turn must be user_initiated"
    );
    assert_eq!(ui.event_origin, VolumeEventOrigin::UserKnob, "[{ctx}]");
    assert_eq!(ui.display_stream, AudioStream::Media, "[{ctx}]");
    assert_eq!(ui.level, expected, "[{ctx}]");
    assert_eq!(ui.max_level, AMP_MAX_VOLUME_BOSE, "[{ctx}]");

    // Emit a Commander rotary sentinel and verify ZERO RotaryId::Volume ever arrived on input.sock!
    b.stimulate(CarStimulus::CommanderRotary(2));
    let rx_inputs = drain_input_until(&mut inp, Duration::from_secs(1), |ev| {
        ev.kind == InputKind::Rotary as u8 && ev.code == RotaryId::Commander as u8 && ev.x == 2
    });
    assert!(
        rx_inputs.iter().all(|ev| !ev.is_l1_volume_control()),
        "[{ctx}] L1-consumed volume knob MUST NEVER appear on input.sock: {rx_inputs:?}"
    );
    assert_eq!(
        rx_inputs.len(),
        1,
        "[{ctx}] expected only Commander sentinel"
    );
}

pub fn scenario_swc_volume_and_music_only_mute_preserve_nav_latch_without_raw_input(
    b: &mut dyn ConformanceBackend,
) {
    let ctx = b.name();
    let shm = StateShmReader::open(&endpoint_path(b.run_dir(), STATE_SHM_FILE)).unwrap();
    let mut inp = InputClient::connect(&endpoint_path(b.run_dir(), INPUT_SOCK_FILE)).unwrap();
    let (mut hal, _, _) = connect_hal(b.run_dir());

    let media_before = shm.read().volume;

    // 1. Activate then end Nav focus -> Nav stays sticky-latched for 2,500 ms.
    send_cmd_expect(
        &mut hal,
        1,
        HalCommand::SetAudioFocus {
            stream: AudioStream::Nav,
            active: true,
        },
        AckStatus::Ok,
        ctx,
    );
    let nav_before = wait_shm_predicate(&shm, Duration::from_secs(1), |s| {
        s.has_flag(MzdFlags::DUCKED)
    })
    .volume;

    send_cmd_expect(
        &mut hal,
        2,
        HalCommand::SetAudioFocus {
            stream: AudioStream::Nav,
            active: false,
        },
        AckStatus::Ok,
        ctx,
    );

    // 2. SWC Vol+ adjusts latched Nav stream (not Media) and sets user_initiated=true.
    b.stimulate(CarStimulus::SwcVolUpTap);
    let up_ui = recv_event_matching(&mut hal, Duration::from_secs(1), |ev| match ev {
        HalEvent::VolumeUi(u) if u.event_origin == VolumeEventOrigin::UserSwc => Some(*u),
        _ => None,
    });
    assert!(up_ui.user_initiated, "[{ctx}]");
    assert_eq!(up_ui.display_stream, AudioStream::Nav, "[{ctx}]");
    assert_eq!(up_ui.latched_stream, AudioStream::Nav, "[{ctx}]");
    assert_eq!(up_ui.level, nav_before + 1, "[{ctx}]");

    // 3. SWC Mute toggles music_muted ONLY (display=Media) while preserving Nav latch!
    b.stimulate(CarStimulus::SwcMuteTap);
    let mute_ui = recv_event_matching(&mut hal, Duration::from_secs(1), |ev| match ev {
        HalEvent::VolumeUi(u) if u.event_origin == VolumeEventOrigin::UserMute => Some(*u),
        _ => None,
    });
    assert!(mute_ui.user_initiated, "[{ctx}]");
    assert!(mute_ui.music_muted, "[{ctx}]");
    assert_eq!(mute_ui.display_stream, AudioStream::Media, "[{ctx}]");
    assert_eq!(mute_ui.latched_stream, AudioStream::Nav, "[{ctx}]");
    assert_eq!(mute_ui.level, media_before, "[{ctx}]");

    // 4. Subsequent SWC Vol- still adjusts latched Nav stream (Mute never broke latch!).
    b.stimulate(CarStimulus::SwcVolDownTap);
    let down_ui = recv_event_matching(&mut hal, Duration::from_secs(1), |ev| match ev {
        HalEvent::VolumeUi(u) if u.event_origin == VolumeEventOrigin::UserSwc => Some(*u),
        _ => None,
    });
    assert_eq!(down_ui.display_stream, AudioStream::Nav, "[{ctx}]");
    assert_eq!(down_ui.latched_stream, AudioStream::Nav, "[{ctx}]");
    assert_eq!(down_ui.level, nav_before, "[{ctx}]");

    // 5. Sentinel Home button confirms ZERO SWC Vol/Mute raw events leaked onto input.sock.
    b.stimulate(CarStimulus::ButtonTap(CarKey::Home));
    let rx_inputs = drain_input_until(&mut inp, Duration::from_secs(1), |ev| {
        ev.kind == InputKind::Button as u8
            && ev.code == CarKey::Home as u8
            && ev.phase == InputPhase::Up as u8
    });
    assert!(
        rx_inputs.iter().all(|ev| !ev.is_l1_volume_control()),
        "[{ctx}] L1-consumed SWC volume/mute MUST NEVER appear on input.sock: {rx_inputs:?}"
    );
}

fn verify_bose_eq_canonical_ranges(hal: &mut HalClient, id: &mut u32, ctx: &str) {
    for param in AudioEqParam::ALL {
        let (min, max) = param.bounds();
        if !param.is_supported_on(true) {
            // Bose uses AudioPilot (`0x84`) instead of non-Bose ALC (`SpeedVolume` `0x34`).
            send_cmd_expect(
                hal,
                *id,
                HalCommand::SetEq { param, value: max },
                AckStatus::Unsupported,
                ctx,
            );
            *id += 1;
            continue;
        }
        for (value, status) in [
            (min, AckStatus::Ok),
            (max, AckStatus::Ok),
            (min - 1, AckStatus::InvalidValue),
            (max + 1, AckStatus::InvalidValue),
        ] {
            send_cmd_expect(hal, *id, HalCommand::SetEq { param, value }, status, ctx);
            *id += 1;
        }
    }
}

pub fn scenario_audio_eq_canonical_ranges_bose_gating_and_reverse_inhibit(
    b: &mut dyn ConformanceBackend,
) {
    let ctx = b.name();
    let shm = StateShmReader::open(&endpoint_path(b.run_dir(), STATE_SHM_FILE)).unwrap();
    let (mut hal, _, _) = connect_hal(b.run_dir());

    let mut id = 10u32;
    verify_bose_eq_canonical_ranges(&mut hal, &mut id, ctx);

    // Switch to non-Bose standard amp -> max_volume=63 (`AMP_MAX_VOLUME_STANDARD`), Bose-only EQ
    // returns Unsupported, and Standard-only `SpeedVolume` (ALC `0..=7`) becomes Verified.
    b.stimulate(CarStimulus::AmpProfile { bose_amp: false });
    let snap = wait_shm_predicate(&shm, Duration::from_secs(1), |s| {
        s.max_volume == AMP_MAX_VOLUME_STANDARD && !s.has_flag(MzdFlags::BOSE_AMP)
    });
    assert_eq!(snap.max_volume, AMP_MAX_VOLUME_STANDARD, "[{ctx}]");
    assert_eq!(snap.max_volume, 63, "[{ctx}]");

    let (alc_min, alc_max) = AudioEqParam::SpeedVolume.bounds();
    for (param, value, status) in [
        (AudioEqParam::SpeedVolume, alc_min, AckStatus::Ok),
        (AudioEqParam::SpeedVolume, alc_max, AckStatus::Ok),
        (
            AudioEqParam::SpeedVolume,
            alc_max + 1,
            AckStatus::InvalidValue,
        ),
        (AudioEqParam::Centerpoint, 1, AckStatus::Unsupported),
        (AudioEqParam::Audiopilot, 1, AckStatus::Unsupported),
    ] {
        send_cmd_expect(
            &mut hal,
            id,
            HalCommand::SetEq { param, value },
            status,
            ctx,
        );
        id += 1;
    }

    // Reverse inhibits SetEq cleanly.
    b.stimulate(CarStimulus::Reverse(true));
    wait_shm_predicate(&shm, Duration::from_secs(1), |s| s.is_reverse());
    send_cmd_expect(
        &mut hal,
        id,
        HalCommand::SetEq {
            param: AudioEqParam::Bass,
            value: 0,
        },
        AckStatus::InhibitedByReverse,
        ctx,
    );
}

fn expect_tuner_state(hal: &mut HalClient, expected: mzd_protocol::TunerState, freq_khz: u32) {
    recv_event_matching(hal, Duration::from_secs(1), |ev| match ev {
        HalEvent::TunerState { state, freq_khz: k } if *state == expected && *k == freq_khz => {
            Some(())
        }
        _ => None,
    });
}

pub fn scenario_tuner_na_bounds_and_seek(b: &mut dyn ConformanceBackend) {
    let ctx = b.name();
    let (mut hal, hello, _) = connect_hal(b.run_dir());
    // The real trace backend has no active tuner. Only the simulator can
    // acknowledge and report a channel without actual TAU readback.
    let supported = b.simulates_tuner();
    assert_eq!(
        hello.has_tuner, supported,
        "[{ctx}] unexpected tuner policy"
    );
    let (_, replay) = send_cmd_expect(
        &mut hal,
        10,
        HalCommand::GuestReady {
            caps: mzd_protocol::GUEST_CAP_TUNER_STATE,
        },
        AckStatus::Ok,
        ctx,
    );
    let expected_state = if supported {
        mzd_protocol::TunerState::Released
    } else {
        mzd_protocol::TunerState::Unavailable
    };
    assert!(
        replay.contains(&HalEvent::TunerState {
            state: expected_state,
            freq_khz: 0
        }),
        "[{ctx}] missing tuner replay"
    );
    let valid_status = if supported {
        AckStatus::Ok
    } else {
        AckStatus::DisabledByPolicy
    };

    send_cmd_expect(
        &mut hal,
        1,
        HalCommand::TuneRadio {
            band: RadioBand::Fm,
            freq_khz: 97_500,
        },
        valid_status,
        ctx,
    );
    if supported {
        let freq = recv_event_matching(&mut hal, Duration::from_secs(1), |ev| match ev {
            HalEvent::Tuner {
                band: RadioBand::Fm,
                freq_khz,
                station,
                ..
            } => {
                assert!(
                    station.is_none(),
                    "[{ctx}] direct tune must clear stale RDS"
                );
                Some(*freq_khz)
            }
            _ => None,
        });
        assert_eq!(freq, 97_500, "[{ctx}]");
        expect_tuner_state(&mut hal, mzd_protocol::TunerState::Tuned, 97_500);
    }

    // Off-grid NA FM (even 100 kHz) rejected.
    send_cmd_expect(
        &mut hal,
        2,
        HalCommand::TuneRadio {
            band: RadioBand::Fm,
            freq_khz: 97_600,
        },
        AckStatus::InvalidValue,
        ctx,
    );

    // AM valid + invalid + seek up (+10 kHz).
    send_cmd_expect(
        &mut hal,
        3,
        HalCommand::TuneRadio {
            band: RadioBand::Am,
            freq_khz: 1_000,
        },
        valid_status,
        ctx,
    );
    send_cmd_expect(
        &mut hal,
        4,
        HalCommand::TuneRadio {
            band: RadioBand::Am,
            freq_khz: 1_005,
        },
        AckStatus::InvalidValue,
        ctx,
    );
    send_cmd_expect(
        &mut hal,
        5,
        HalCommand::SeekRadio { up: true },
        valid_status,
        ctx,
    );
    if supported {
        let sought = recv_event_matching(&mut hal, Duration::from_secs(1), |ev| match ev {
            HalEvent::Tuner {
                band: RadioBand::Am,
                freq_khz: 1_010,
                ..
            } => Some(1_010u32),
            _ => None,
        });
        assert_eq!(sought, 1_010, "[{ctx}]");
    }
    send_cmd_expect(&mut hal, 6, HalCommand::ReleaseTuner, valid_status, ctx);
    if supported {
        expect_tuner_state(&mut hal, mzd_protocol::TunerState::Released, 0);
    }
}

pub fn scenario_bluetooth_pairing_coex_override_and_unicast_flight_recorder(
    b: &mut dyn ConformanceBackend,
) {
    let ctx = b.name();
    let shm = StateShmReader::open(&endpoint_path(b.run_dir(), STATE_SHM_FILE)).unwrap();

    // Primary Guest becomes ready first.
    let (mut guest, _, _) = connect_hal(b.run_dir());
    send_cmd_expect(
        &mut guest,
        1,
        HalCommand::GuestReady { caps: 0 },
        AckStatus::Ok,
        ctx,
    );
    assert!(is_healthy_present(b.run_dir()), "[{ctx}]");

    // 1. BT pairing sets BT_PAIRING_ACTIVE and defers Wi-Fi coex priority cleanly.
    send_cmd_expect(
        &mut guest,
        2,
        HalCommand::SetRadioCoex {
            wifi_priority: true,
        },
        AckStatus::Ok,
        ctx,
    );
    send_cmd_expect(
        &mut guest,
        3,
        HalCommand::BtStartPairing,
        AckStatus::Ok,
        ctx,
    );
    assert!(shm.read().is_bt_pairing_active(), "[{ctx}]");
    send_cmd_expect(
        &mut guest,
        4,
        HalCommand::SetRadioCoex {
            wifi_priority: true,
        },
        AckStatus::Ok,
        ctx,
    );
    send_cmd_expect(
        &mut guest,
        5,
        HalCommand::BtCancelPairing,
        AckStatus::Ok,
        ctx,
    );
    assert!(!shm.read().is_bt_pairing_active(), "[{ctx}]");

    // 1b. CmdEvictWifiSta accepts AP client IPv4 (192.168.100.100..=200) and 0.0.0.0 clear-all,
    //     and rejects gateway/non-AP IPv4 fail-closed with BadRequest.
    send_cmd_expect(
        &mut guest,
        6,
        HalCommand::EvictWifiSta {
            ipv4: [192, 168, 100, 103],
        },
        AckStatus::Ok,
        ctx,
    );
    send_cmd_expect(
        &mut guest,
        7,
        HalCommand::EvictWifiSta { ipv4: [0, 0, 0, 0] },
        AckStatus::Ok,
        ctx,
    );
    send_cmd_expect(
        &mut guest,
        8,
        HalCommand::EvictWifiSta {
            ipv4: [192, 168, 100, 1],
        },
        AckStatus::BadRequest,
        ctx,
    );
    while matches!(guest.try_recv(), Ok(Some(_))) {}

    // 2. Secondary diagnostic utility client pulls unicast flight recorder BEFORE Ack::Ok,
    //    Primary Guest receives ZERO flight-recorder frames, and utility disconnect keeps
    //    GUEST_READY + `healthy` intact!
    let (mut diag, _, _) = connect_hal(b.run_dir());
    let (_ack, pre_ack_events) = send_cmd_expect(
        &mut diag,
        9,
        HalCommand::DumpFlightRecorder,
        AckStatus::Ok,
        ctx,
    );
    let log_text: String = pre_ack_events
        .into_iter()
        .filter_map(|ev| match ev {
            HalEvent::FlightRecorder { text, .. } => Some(text),
            _ => None,
        })
        .collect();
    assert!(
        log_text.contains("CmdGuestReady"),
        "[{ctx}] unicast EvtFlightRecorder must arrive BEFORE Ack::Ok (got: {log_text:?})"
    );
    assert_eq!(
        guest.try_recv().unwrap(),
        None,
        "[{ctx}] primary Guest must NOT receive another client's unicast EvtFlightRecorder"
    );

    drop(diag);
    b.advance_ms(20);
    assert!(
        shm.read().is_guest_ready() && is_healthy_present(b.run_dir()),
        "[{ctx}] transient utility client disconnect must NOT clear GUEST_READY or healthy"
    );
}

pub fn scenario_time_observations_multi_source_replay_invalidation_and_1975_bounds(
    b: &mut dyn ConformanceBackend,
) {
    let ctx = b.name();
    let (mut hal, _, _) = connect_hal(b.run_dir());

    // 1. Report GNSS (2026) and RTC (1975-06-15 — proves ZERO opinionated year bounds!)
    //    independently without picking a winner in Layer 1.
    let gnss_in = TimeObservation {
        source: TimeSource::Gnss,
        valid: true,
        observed_mono_ms: 1_234,
        utc_ms: Some(1_765_315_200_000),
        utc_offset_min: None,
        dst_offset_min: None,
        uncertainty_ms: Some(100),
    };
    let rtc_1975 = TimeObservation {
        source: TimeSource::Rtc,
        valid: true,
        observed_mono_ms: 1_250,
        utc_ms: Some(172_065_600_000), // 1975-06-15T12:00:00Z
        utc_offset_min: Some(-360),
        dst_offset_min: Some(60),
        uncertainty_ms: Some(1_000),
    };

    b.stimulate(CarStimulus::TimeObservation(gnss_in));
    let got_gnss = recv_event_matching(&mut hal, Duration::from_secs(1), |ev| match ev {
        HalEvent::TimeObservation(o) if o.source == TimeSource::Gnss => Some(*o),
        _ => None,
    });
    assert_eq!(got_gnss, gnss_in, "[{ctx}]");

    b.stimulate(CarStimulus::TimeObservation(rtc_1975));
    let got_rtc = recv_event_matching(&mut hal, Duration::from_secs(1), |ev| match ev {
        HalEvent::TimeObservation(o) if o.source == TimeSource::Rtc => Some(*o),
        _ => None,
    });
    assert_eq!(got_rtc, rtc_1975, "[{ctx}]");

    // 2. Newly connecting Guest immediately receives replay of BOTH independent sources
    //    preserving original observed_mono_ms!
    let (mut late_cli, _, _) = connect_hal(b.run_dir());
    let mut replayed = Vec::new();
    let deadline = Instant::now() + Duration::from_secs(1);
    while Instant::now() < deadline && replayed.len() < 2 {
        match late_cli.try_recv() {
            Ok(Some(HalFrame::Event(HalEvent::TimeObservation(o)))) => replayed.push(o),
            Ok(Some(_)) => {}
            Ok(None) => thread::sleep(Duration::from_millis(2)),
            Err(e) => panic!("[{ctx}] late client replay failed: {e}"),
        }
    }
    assert!(
        replayed.contains(&gnss_in) && replayed.contains(&rtc_1975),
        "[{ctx}] late client must replay both GNSS and RTC observations (got: {replayed:?})"
    );

    // 3. Explicit invalidation on GNSS emits valid=false while leaving RTC intact!
    let gnss_lost = TimeObservation::invalid(TimeSource::Gnss, 2_500);
    b.stimulate(CarStimulus::TimeObservation(gnss_lost));
    let got_inv = recv_event_matching(&mut hal, Duration::from_secs(1), |ev| match ev {
        HalEvent::TimeObservation(o) if o.source == TimeSource::Gnss && !o.valid => Some(*o),
        _ => None,
    });
    assert_eq!(got_inv, gnss_lost, "[{ctx}]");
}
