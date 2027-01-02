// SPDX-License-Identifier: GPL-3.0-or-later
//! Additive Layer-1 conformance scenarios: normalized `DisplayPowerMode`, opt-in BT pairing edge
//! events, dynamic `DoorLockMode` trim bounds + BCM echo guard, `CmdSetHudBrightness`, and
//! `audio_output_ready` external TAU readiness.

use super::backend_mzdd::{RealMzddBackend, TraceHwStim};
use super::backend_vm::MzdVmBackend;
use super::client_helpers::{
    connect_hal, drain_events_for, recv_event_matching, recv_hello_matching, send_cmd_expect,
};
use super::{CarStimulus, ConformanceBackend};
use mzd_protocol::{
    endpoint_path, hud_brightness_pct_to_step, AckStatus, BluetoothDevice, BtPairingEndReason,
    DisplayPowerMode, HalClient, HalCommand, HalEvent, MzdFlags, PowerPhase, SimInject,
    StateShmReader, VehicleSettingKey, VehicleSettingValue, GUEST_CAP_BOOT_UI,
    GUEST_CAP_BT_PAIRING_EVENTS, GUEST_CAP_EXTENDED_TELEMETRY, GUEST_CAP_REVERSE_RENDER,
    STATE_SHM_FILE,
};
use mzdd_core::bus::{
    HwBusEvent, TauStatusSnapshot, VehicleSettingsBusDelta, TAU_CONNECT_CONNECTED,
    TAU_CONNECT_DISCONNECTED,
};
use mzdd_core::power::ACC_OFF_DEBOUNCE_MS;
use mzdd_core::settings::SETTING_TX_SETTLE_MS;
use std::time::Duration;

pub fn scenario_display_power_mode(b: &mut dyn ConformanceBackend) {
    let ctx = b.name();
    let shm = StateShmReader::open(&endpoint_path(b.run_dir(), STATE_SHM_FILE)).unwrap();
    let (mut hal, _, initial) = connect_hal(b.run_dir());

    let snap0 = shm.read();
    assert!(
        snap0.has_flag(MzdFlags::HAS_DISPLAY_POWER_MODE),
        "[{ctx}] state.shm must set HAS_DISPLAY_POWER_MODE"
    );
    assert_eq!(
        snap0.display_power_mode(),
        DisplayPowerMode::Awake,
        "[{ctx}]"
    );
    assert!(snap0.is_display_awake(), "[{ctx}]");
    assert!(
        initial.iter().any(|ev| matches!(
            ev,
            HalEvent::Power {
                display_power_mode: DisplayPowerMode::Awake,
                ..
            }
        )),
        "[{ctx}] initial EvtPower must carry DisplayPowerMode::Awake"
    );

    b.stimulate(CarStimulus::AccOffGenuine);
    let q_mode = recv_event_matching(&mut hal, Duration::from_secs(2), |ev| match ev {
        HalEvent::Power {
            display_power_mode: DisplayPowerMode::Quiescing,
            ..
        } => Some(DisplayPowerMode::Quiescing),
        _ => None,
    });
    assert_eq!(q_mode, DisplayPowerMode::Quiescing, "[{ctx}]");
    let snap_q = shm.read();
    assert!(snap_q.has_flag(MzdFlags::HAS_DISPLAY_POWER_MODE), "[{ctx}]");
    assert_eq!(
        snap_q.display_power_mode(),
        DisplayPowerMode::Quiescing,
        "[{ctx}]"
    );
    assert!(!snap_q.is_display_awake(), "[{ctx}]");

    b.stimulate(CarStimulus::AccOn);
    let a_mode = recv_event_matching(&mut hal, Duration::from_secs(2), |ev| match ev {
        HalEvent::Power {
            display_power_mode: DisplayPowerMode::Awake,
            acc_on: true,
            ..
        } => Some(DisplayPowerMode::Awake),
        _ => None,
    });
    assert_eq!(a_mode, DisplayPowerMode::Awake, "[{ctx}]");
    assert_eq!(
        shm.read().display_power_mode(),
        DisplayPowerMode::Awake,
        "[{ctx}]"
    );
}

fn expect_bt_pairing_ended(cli: &mut HalClient, expected: BtPairingEndReason, ctx: &str) {
    let reason = recv_event_matching(cli, Duration::from_secs(2), |ev| match ev {
        HalEvent::BtPairingEnded { reason } => Some(*reason),
        _ => None,
    });
    assert_eq!(reason, expected, "[{ctx}]");
}

pub fn scenario_bt_pairing_edge_events_gating(b: &mut dyn ConformanceBackend) {
    let ctx = b.name();
    let (mut legacy_cli, _, _) = connect_hal(b.run_dir());
    let (mut optin_cli, _, _) = connect_hal(b.run_dir());

    send_cmd_expect(
        &mut legacy_cli,
        1,
        HalCommand::GuestReady {
            caps: GUEST_CAP_REVERSE_RENDER | GUEST_CAP_BOOT_UI | GUEST_CAP_EXTENDED_TELEMETRY,
        },
        AckStatus::Ok,
        ctx,
    );
    send_cmd_expect(
        &mut optin_cli,
        2,
        HalCommand::GuestReady {
            caps: GUEST_CAP_BT_PAIRING_EVENTS,
        },
        AckStatus::Ok,
        ctx,
    );

    let existing = BluetoothDevice {
        address: "11:22:33:44:55:66".to_string(),
        name: "Existing Phone".to_string(),
        connected: false,
        connecting: false,
    };
    b.stimulate(CarStimulus::BtColdBootHydrate(vec![existing.clone()]));
    let idle_optin = drain_events_for(&mut optin_cli, Duration::from_millis(60));
    assert!(
        !idle_optin.iter().any(|e| matches!(
            e,
            HalEvent::BtDeviceBonded { .. } | HalEvent::BtPairingEnded { .. }
        )),
        "[{ctx}] cold-boot existing bond must NOT emit pairing edge events: {idle_optin:?}"
    );

    send_cmd_expect(
        &mut optin_cli,
        3,
        HalCommand::BtStartPairing,
        AckStatus::Ok,
        ctx,
    );
    b.stimulate(CarStimulus::BtDevices(vec![
        existing,
        BluetoothDevice {
            address: "AA:BB:CC:DD:EE:FF".to_string(),
            name: "Driver Phone".to_string(),
            connected: true,
            connecting: false,
        },
    ]));
    let bonded = recv_event_matching(&mut optin_cli, Duration::from_secs(2), |ev| match ev {
        HalEvent::BtDeviceBonded {
            mac,
            name,
            connected,
            repaired,
        } => Some((mac.clone(), name.clone(), *connected, *repaired)),
        _ => None,
    });
    assert_eq!(
        bonded,
        (
            "AA:BB:CC:DD:EE:FF".to_string(),
            "Driver Phone".to_string(),
            true,
            false
        ),
        "[{ctx}]"
    );
    send_cmd_expect(
        &mut optin_cli,
        31,
        HalCommand::BtCancelPairing,
        AckStatus::Ok,
        ctx,
    );
    expect_bt_pairing_ended(&mut optin_cli, BtPairingEndReason::Bonded, ctx);

    send_cmd_expect(
        &mut optin_cli,
        4,
        HalCommand::BtStartPairing,
        AckStatus::Ok,
        ctx,
    );
    send_cmd_expect(
        &mut optin_cli,
        5,
        HalCommand::BtCancelPairing,
        AckStatus::Ok,
        ctx,
    );
    expect_bt_pairing_ended(&mut optin_cli, BtPairingEndReason::Cancelled, ctx);

    send_cmd_expect(
        &mut optin_cli,
        6,
        HalCommand::BtStartPairing,
        AckStatus::Ok,
        ctx,
    );
    b.advance_ms(121_000);
    expect_bt_pairing_ended(&mut optin_cli, BtPairingEndReason::TimedOut, ctx);

    let legacy_events = drain_events_for(&mut legacy_cli, Duration::from_millis(60));
    assert!(
        !legacy_events.iter().any(|e| matches!(
            e,
            HalEvent::BtDeviceBonded { .. } | HalEvent::BtPairingEnded { .. }
        )),
        "[{ctx}] legacy client must NEVER receive gated BT edge events: {legacy_events:?}"
    );
}

pub fn run_mzdd_crank_ride_through_and_prewake_stealth_dark() {
    // 1. StealthDark pre-wake boots dark until ACC rises.
    let mut prewake = RealMzddBackend::start_with_config(false, true, false);
    let shm_p = StateShmReader::open(&endpoint_path(prewake.run_dir(), STATE_SHM_FILE)).unwrap();
    assert_eq!(
        shm_p.read().display_power_mode(),
        DisplayPowerMode::StealthDark
    );
    prewake.push_stim(TraceHwStim::GpioAcc(true));
    assert_eq!(shm_p.read().display_power_mode(), DisplayPowerMode::Awake);
    drop(prewake);

    // 2. Starter-crank < 3 s ACC dropout stays Awake in both state.shm and EvtPower.
    let mut mzdd = RealMzddBackend::start();
    let shm = StateShmReader::open(&endpoint_path(mzdd.run_dir(), STATE_SHM_FILE)).unwrap();
    let (mut hal, _, _) = connect_hal(mzdd.run_dir());

    mzdd.push_stim(TraceHwStim::GpioAcc(false));
    let crank_ev = recv_event_matching(&mut hal, Duration::from_secs(2), |ev| match ev {
        HalEvent::Power {
            power_phase: PowerPhase::AccOffDebounce,
            display_power_mode,
            ..
        } => Some(*display_power_mode),
        _ => None,
    });
    assert_eq!(crank_ev, DisplayPowerMode::Awake);
    let snap_crank = shm.read();
    assert_eq!(snap_crank.power_phase, PowerPhase::AccOffDebounce as u8);
    assert_eq!(snap_crank.display_power_mode(), DisplayPowerMode::Awake);
    assert!(snap_crank.is_display_awake());

    mzdd.advance_ms(ACC_OFF_DEBOUNCE_MS);
    let q_ev = recv_event_matching(&mut hal, Duration::from_secs(2), |ev| match ev {
        HalEvent::Power {
            power_phase: PowerPhase::Quiescing,
            display_power_mode,
            ..
        } => Some(*display_power_mode),
        _ => None,
    });
    assert_eq!(q_ev, DisplayPowerMode::Quiescing);
    assert_eq!(shm.read().display_power_mode(), DisplayPowerMode::Quiescing);
}

pub fn run_vm_door_lock_bounds_and_hud_brightness() {
    let vm = MzdVmBackend::start();
    let (mut vm_hal, vm_hello, _) = connect_hal(vm.run_dir());
    assert_eq!(
        vm_hello.setting_bounds(VehicleSettingKey::DoorLockMode),
        Some((0, 5))
    );
    for pct in [0u8, 25, 50, 75, 100] {
        send_cmd_expect(
            &mut vm_hal,
            10 + u32::from(pct),
            HalCommand::SetHudBrightness { percent: pct },
            AckStatus::Ok,
            "mzd_vm",
        );
        let got_step = recv_event_matching(&mut vm_hal, Duration::from_secs(1), |ev| match ev {
            HalEvent::VehicleSetting {
                key_id: VehicleSettingKey::HudBrightness,
                value: VehicleSettingValue::Int(step),
                ..
            } => Some(*step),
            _ => None,
        });
        assert_eq!(got_step, hud_brightness_pct_to_step(pct));
    }
}

pub fn run_mzdd_dynamic_door_lock_trim_bounds_and_bcm_echo_guard() {
    let mut mzdd = RealMzddBackend::start_with_config(true, false, true);
    let (mut hal, _, _) = connect_hal(mzdd.run_dir());

    // MT trim (rbcm_mt_door_lock = 2 -> mode 1, bounds 0..=2)
    mzdd.push_stim(TraceHwStim::BusEvent(HwBusEvent::VehicleSettingsRx(
        VehicleSettingsBusDelta {
            rbcm_mt_door_lock: Some(2),
            ssu_walk_away_lock: Some(1),
            ..VehicleSettingsBusDelta::default()
        },
    )));
    let h_mt = recv_hello_matching(&mut hal, Duration::from_secs(2), |h| {
        h.setting_bounds(VehicleSettingKey::DoorLockMode) == Some((0, 2))
    });
    assert_eq!(
        h_mt.setting_max_value(VehicleSettingKey::DoorLockMode),
        Some(2)
    );
    send_cmd_expect(
        &mut hal,
        20,
        HalCommand::SetVehicleSetting {
            key_id: VehicleSettingKey::DoorLockMode,
            key: String::new(),
            value: VehicleSettingValue::Int(3),
        },
        AckStatus::InvalidValue,
        "mzdd",
    );

    // AT5 trim (rbcm_at5_door_lock = 3 -> mode 2, bounds 0..=4)
    mzdd.push_stim(TraceHwStim::BusEvent(HwBusEvent::VehicleSettingsRx(
        VehicleSettingsBusDelta {
            rbcm_at5_door_lock: Some(3),
            ..VehicleSettingsBusDelta::default()
        },
    )));
    let h_at5 = recv_hello_matching(&mut hal, Duration::from_secs(2), |h| {
        h.setting_bounds(VehicleSettingKey::DoorLockMode) == Some((0, 4))
    });
    assert_eq!(
        h_at5.setting_max_value(VehicleSettingKey::DoorLockMode),
        Some(4)
    );

    // AT6 trim (rbcm_at6_door_lock = 0x0A -> mode 5, bounds 0..=5)
    mzdd.push_stim(TraceHwStim::BusEvent(HwBusEvent::VehicleSettingsRx(
        VehicleSettingsBusDelta {
            rbcm_at6_door_lock: Some(0x0A),
            ..VehicleSettingsBusDelta::default()
        },
    )));
    let h_at6 = recv_hello_matching(&mut hal, Duration::from_secs(2), |h| {
        h.setting_bounds(VehicleSettingKey::DoorLockMode) == Some((0, 5))
    });
    assert_eq!(
        h_at6.setting_max_value(VehicleSettingKey::DoorLockMode),
        Some(5)
    );

    // 450 ms BCM TX echo guard: write WalkAwayLock=true, immediately inject stale RX false -> suppressed;
    // advance >= SETTING_TX_SETTLE_MS and inject RX false -> accepted.
    send_cmd_expect(
        &mut hal,
        30,
        HalCommand::SetVehicleSetting {
            key_id: VehicleSettingKey::WalkAwayLock,
            key: String::new(),
            value: VehicleSettingValue::Bool(true),
        },
        AckStatus::Ok,
        "mzdd",
    );
    let _ = drain_events_for(&mut hal, Duration::from_millis(40));

    mzdd.push_stim(TraceHwStim::BusEvent(HwBusEvent::VehicleSettingsRx(
        VehicleSettingsBusDelta {
            ssu_walk_away_lock: Some(1),
            ..VehicleSettingsBusDelta::default()
        },
    )));
    let during_guard = drain_events_for(&mut hal, Duration::from_millis(40));
    assert!(
        !during_guard.iter().any(|ev| matches!(
            ev,
            HalEvent::VehicleSetting {
                key_id: VehicleSettingKey::WalkAwayLock,
                value: VehicleSettingValue::Bool(false),
                ..
            }
        )),
        "stale BCM RX inside 450 ms TX echo guard must be suppressed: {during_guard:?}"
    );

    mzdd.advance_ms(SETTING_TX_SETTLE_MS + 10);
    mzdd.push_stim(TraceHwStim::BusEvent(HwBusEvent::VehicleSettingsRx(
        VehicleSettingsBusDelta {
            ssu_walk_away_lock: Some(1),
            ..VehicleSettingsBusDelta::default()
        },
    )));
    let after_guard = recv_event_matching(&mut hal, Duration::from_secs(2), |ev| match ev {
        HalEvent::VehicleSetting {
            key_id: VehicleSettingKey::WalkAwayLock,
            value: VehicleSettingValue::Bool(v),
            ..
        } => Some(*v),
        _ => None,
    });
    assert!(!after_guard);
}

fn wait_audio_output_ready(cli: &mut HalClient, expected: bool) {
    recv_event_matching(cli, Duration::from_secs(2), |ev| match ev {
        HalEvent::Audio {
            audio_output_ready, ..
        } if *audio_output_ready == expected => Some(()),
        _ => None,
    });
}

pub fn run_dual_backend_audio_output_ready() {
    // 1. Real mzdd-core TAU session readiness + starter-crank ride-through + ACC-OFF clear.
    let mut mzdd = RealMzddBackend::start();
    let shm_m = StateShmReader::open(&endpoint_path(mzdd.run_dir(), STATE_SHM_FILE)).unwrap();
    let (mut hal_m, _, init_m) = connect_hal(mzdd.run_dir());

    let s0 = shm_m.read();
    assert!(s0.has_flag(MzdFlags::HAS_AUDIO_OUTPUT_READY));
    assert!(!s0.is_audio_output_ready());
    assert!(init_m.iter().any(|ev| matches!(
        ev,
        HalEvent::Audio {
            audio_output_ready: false,
            ..
        }
    )));

    mzdd.push_stim(TraceHwStim::BusEvent(HwBusEvent::TauStatus(
        TauStatusSnapshot {
            connect_standby: Some(TAU_CONNECT_CONNECTED),
            ..TauStatusSnapshot::default()
        },
    )));
    wait_audio_output_ready(&mut hal_m, true);
    assert!(shm_m.read().is_audio_output_ready());

    mzdd.push_stim(TraceHwStim::GpioAcc(false));
    assert!(shm_m.read().is_audio_output_ready());
    mzdd.push_stim(TraceHwStim::GpioAcc(true));
    assert!(shm_m.read().is_audio_output_ready());

    mzdd.push_stim(TraceHwStim::BusEvent(HwBusEvent::TauStatus(
        TauStatusSnapshot {
            connect_standby: Some(TAU_CONNECT_DISCONNECTED),
            ..TauStatusSnapshot::default()
        },
    )));
    wait_audio_output_ready(&mut hal_m, false);
    assert!(!shm_m.read().is_audio_output_ready());

    mzdd.push_stim(TraceHwStim::BusEvent(HwBusEvent::TauStatus(
        TauStatusSnapshot {
            connect_standby: Some(TAU_CONNECT_CONNECTED),
            ..TauStatusSnapshot::default()
        },
    )));
    wait_audio_output_ready(&mut hal_m, true);
    mzdd.stimulate(CarStimulus::AccOffGenuine);
    wait_audio_output_ready(&mut hal_m, false);
    assert!(!shm_m.read().is_audio_output_ready());
    drop(mzdd);

    // 2. Virtual CMU SimInject::AudioOutputReady + ACC-OFF / ACC-ON transitions.
    let mut vm = MzdVmBackend::start();
    let shm_v = StateShmReader::open(&endpoint_path(vm.run_dir(), STATE_SHM_FILE)).unwrap();
    let (mut hal_v, _, init_v) = connect_hal(vm.run_dir());

    let sv0 = shm_v.read();
    assert!(sv0.has_flag(MzdFlags::HAS_AUDIO_OUTPUT_READY));
    assert!(sv0.is_audio_output_ready());
    assert!(init_v.iter().any(|ev| matches!(
        ev,
        HalEvent::Audio {
            audio_output_ready: true,
            ..
        }
    )));

    vm.send_inject(SimInject::AudioOutputReady { ready: false });
    wait_audio_output_ready(&mut hal_v, false);
    assert!(!shm_v.read().is_audio_output_ready());

    vm.send_inject(SimInject::AudioOutputReady { ready: true });
    wait_audio_output_ready(&mut hal_v, true);
    assert!(shm_v.read().is_audio_output_ready());

    vm.stimulate(CarStimulus::AccOffGenuine);
    wait_audio_output_ready(&mut hal_v, false);
    assert!(!shm_v.read().is_audio_output_ready());

    vm.stimulate(CarStimulus::AccOn);
    wait_audio_output_ready(&mut hal_v, true);
    assert!(shm_v.read().is_audio_output_ready());
}
