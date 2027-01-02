// SPDX-License-Identifier: GPL-3.0-or-later
use super::*;
use crate::reverse::DualSourceReverse;
use mzd_protocol::*;
use std::sync::Arc;

fn assert_bt_radio_coex_roundtrip(eng: &mut MzdCoreEngine) {
    // Radio coex regression: after idle bootstrap AdapterState(false, false), SetRadioCoex
    // wifi_priority=true takes effect cleanly; BtStartPairing overrides it to false; and
    // BlueZ DiscoverableTimeout expiry clearing (false, false) immediately restores wifi_priority=true!
    let _ = eng.on_bt_backend_update(
        BtBackendUpdate::AdapterState {
            discoverable: false,
            pairable: false,
        },
        124_000,
    );
    let (ack_coex, out_coex) = eng.handle_command(
        HalCommand::SetRadioCoex {
            wifi_priority: true,
        },
        125_000,
    );
    assert_eq!(ack_coex.status, AckStatus::Ok);
    assert_eq!(out_coex.radio_coex_wifi_priority, Some(true));
    assert!(eng.effective_wifi_priority());
    assert!(!eng.snapshot(125_000).is_bt_pairing_active());

    let (_, out_pair2) = eng.handle_command(HalCommand::BtStartPairing, 126_000);
    assert_eq!(out_pair2.radio_coex_wifi_priority, Some(false));
    assert!(!eng.effective_wifi_priority());
    assert!(eng.snapshot(126_000).is_bt_pairing_active());

    let _ = eng.on_bt_backend_update(
        BtBackendUpdate::AdapterState {
            discoverable: true,
            pairable: true,
        },
        126_050,
    );
    let out_bluez_exp = eng.on_bt_backend_update(
        BtBackendUpdate::AdapterState {
            discoverable: false,
            pairable: false,
        },
        130_000,
    );
    assert_eq!(out_bluez_exp.radio_coex_wifi_priority, Some(true));
    assert!(eng.effective_wifi_priority());
    assert!(!eng.snapshot(130_000).is_bt_pairing_active());
}

#[test]
fn bluetooth_commands_emit_hw_ops_and_backend_updates_drive_authoritative_state() {
    // Default adapter name is "Mazda Connect" (never "Mazda mzd-kit").
    let rev = Arc::new(DualSourceReverse::new());
    let eng_default = MzdCoreEngine::new(EngineConfig::default(), Arc::clone(&rev));
    assert_eq!(eng_default.bt_adapter_name(), "Mazda Connect");

    let mut eng = MzdCoreEngine::new(
        EngineConfig {
            bt_adapter_name: "Mazda Greenlight".to_string(),
            ..EngineConfig::default()
        },
        rev,
    );
    assert_eq!(eng.bt_adapter_name(), "Mazda Greenlight");

    // StartPairing emits BtHwCommand::StartPairing, forces bt_coex_state=1, sets BT_PAIRING_ACTIVE,
    // and waits for BlueZ AdapterState(true, true) before starting the 120 s countdown.
    let (ack, out) = eng.handle_command(HalCommand::BtStartPairing, 1_000);
    assert_eq!(ack.status, AckStatus::Ok);
    assert_eq!(
        out.bt_commands,
        vec![BtHwCommand::StartPairing { timeout_s: 120 }]
    );
    assert_eq!(out.radio_coex_wifi_priority, Some(false));
    assert!(eng.snapshot(1_000).is_bt_pairing_active());
    let out_confirm = eng.on_bt_backend_update(
        BtBackendUpdate::AdapterState {
            discoverable: true,
            pairable: true,
        },
        1_050,
    );
    assert!(out_confirm.hal_events.iter().any(|e| matches!(
        e,
        HalEvent::Bluetooth {
            discoverable: true,
            pairable: true,
            remaining_s: 120,
            fault: None,
            ..
        }
    )));

    // Backend pushes real paired device from BlueZ ObjectManager.
    let dev = BluetoothDevice {
        address: "02:00:00:00:00:11".to_string(),
        name: "Test Phone".to_string(),
        connected: false,
        connecting: false,
    };
    let out_dev = eng.on_bt_backend_update(BtBackendUpdate::Devices(vec![dev]), 2_000);
    assert!(out_dev.hal_events.iter().any(|e| matches!(
        e,
        HalEvent::Bluetooth { adapter_name, devices, .. }
            if adapter_name == "Mazda Greenlight" && devices.len() == 1 && !devices[0].connected
    )));

    // Connect marks connecting=true optimistically and emits BtHwCommand::Connect;
    // backend DeviceConnected clears connecting and flips connected=true.
    let (_, out_conn) = eng.handle_command(
        HalCommand::BtConnect {
            address: "02:00:00:00:00:11".to_string(),
        },
        3_000,
    );
    assert_eq!(
        out_conn.bt_commands,
        vec![BtHwCommand::Connect {
            address: "02:00:00:00:00:11".to_string()
        }]
    );
    assert!(out_conn.hal_events.iter().any(|e| matches!(
        e,
        HalEvent::Bluetooth { devices, .. } if devices[0].connecting && !devices[0].connected
    )));
    let out_live = eng.on_bt_backend_update(
        BtBackendUpdate::DeviceConnected {
            address: "02:00:00:00:00:11".to_string(),
            connected: true,
        },
        3_500,
    );
    assert!(out_live.hal_events.iter().any(|e| matches!(
        e,
        HalEvent::Bluetooth { devices, .. } if devices[0].connected && !devices[0].connecting
    )));

    // Pairing timeout expiry (120 s after 1_050 confirm) emits BtHwCommand::CancelPairing.
    let out_exp = eng.tick(121_050);
    assert_eq!(out_exp.bt_commands, vec![BtHwCommand::CancelPairing]);
    assert!(!eng.snapshot(121_050).is_bt_pairing_active());

    // Forget & ClearAll emit exact BtHwCommand variants.
    let (_, out_forget) = eng.handle_command(
        HalCommand::BtForget {
            address: "02:00:00:00:00:11".to_string(),
        },
        122_000,
    );
    assert_eq!(
        out_forget.bt_commands,
        vec![BtHwCommand::Forget {
            address: "02:00:00:00:00:11".to_string()
        }]
    );
    let (_, out_clear) = eng.handle_command(HalCommand::BtClearAll, 123_000);
    assert_eq!(out_clear.bt_commands, vec![BtHwCommand::ClearAll]);

    assert_bt_radio_coex_roundtrip(&mut eng);
}

#[test]
fn post_pair_adapter_autoclose_clears_deadline_and_flushes_pending_wifi_coex() {
    let mut eng = MzdCoreEngine::new(
        EngineConfig {
            bt_adapter_name: "Mazda Greenlight".to_string(),
            ..Default::default()
        },
        Arc::new(DualSourceReverse::new()),
    );

    // 1. Open 120 s pairing window and wait for BlueZ AdapterState(true, true) confirmation.
    let (ack_pair, out_pair) = eng.handle_command(HalCommand::BtStartPairing, 5_000);
    assert_eq!(ack_pair.status, AckStatus::Ok);
    assert_eq!(
        out_pair.bt_commands,
        vec![BtHwCommand::StartPairing { timeout_s: 120 }]
    );
    assert!(eng.snapshot(5_000).is_bt_pairing_active());
    let _ = eng.on_bt_backend_update(
        BtBackendUpdate::AdapterState {
            discoverable: true,
            pairable: true,
        },
        5_050,
    );

    // 2. CarPlay requests Wi-Fi priority while pairing is still open -> deferred by override.
    let (ack_coex, out_coex) = eng.handle_command(
        HalCommand::SetRadioCoex {
            wifi_priority: true,
        },
        13_500,
    );
    assert_eq!(ack_coex.status, AckStatus::Ok);
    assert_eq!(out_coex.radio_coex_wifi_priority, None);
    assert!(!eng.effective_wifi_priority());

    // 3. BlueZ worker delivers newly paired phone + auto-closed AdapterState(false, false).
    let phone = BluetoothDevice {
        address: "02:00:00:00:00:17".to_string(),
        name: "Test Phone".to_string(),
        connected: true,
        connecting: false,
    };
    let out_devs = eng.on_bt_backend_update(BtBackendUpdate::Devices(vec![phone.clone()]), 13_600);
    assert!(out_devs.hal_events.iter().any(|e| matches!(
        e,
        HalEvent::Bluetooth { devices, .. } if devices == &vec![phone.clone()]
    )));

    let out_closed = eng.on_bt_backend_update(
        BtBackendUpdate::AdapterState {
            discoverable: false,
            pairable: false,
        },
        13_610,
    );
    assert!(!eng.snapshot(13_610).is_bt_pairing_active());
    assert_eq!(out_closed.radio_coex_wifi_priority, Some(true));
    assert!(eng.effective_wifi_priority());
    assert!(out_closed.hal_events.iter().any(|e| matches!(
        e,
        HalEvent::Bluetooth {
            discoverable: false,
            remaining_s: 0,
            devices,
            ..
        } if devices == &vec![phone.clone()]
    )));

    // 4. Pairing deadline must already be cleared: ticking past 125 s emits zero CancelPairing.
    let out_late = eng.tick(130_000);
    assert!(out_late.bt_commands.is_empty());
    assert!(!eng.snapshot(130_000).is_bt_pairing_active());
}

#[test]
fn bt_start_pairing_never_fakes_120s_timer_and_fails_loud_on_timeout_or_fault() {
    let mut eng = MzdCoreEngine::new(
        EngineConfig {
            bt_adapter_name: "Mazda Greenlight".to_string(),
            ..Default::default()
        },
        Arc::new(DualSourceReverse::new()),
    );

    // Even when cached effective_wifi_priority is ALREADY false (e.g. startup wl12xx node
    // wasn't probed yet), BtStartPairing MUST unconditionally emit radio_coex_wifi_priority=Some(false).
    assert!(!eng.effective_wifi_priority());
    let (ack, out) = eng.handle_command(HalCommand::BtStartPairing, 1_000);
    assert_eq!(ack.status, AckStatus::Ok);
    assert_eq!(out.radio_coex_wifi_priority, Some(false));
    assert!(
        out.hal_events.is_empty(),
        "must NOT optimistically emit discoverable=true/120s before BlueZ confirms"
    );
    assert!(eng.snapshot(1_000).is_bt_pairing_active());
    assert!(
        eng.next_poll_timeout_ms(1_000 + BT_PAIRING_CONFIRM_TIMEOUT_MS - 10) <= 20,
        "reactor must wake promptly for 8 s pairing confirm deadline"
    );

    // Stale pre-command AdapterState(false, false) while pending must NOT cancel wait.
    let stale = eng.on_bt_backend_update(
        BtBackendUpdate::AdapterState {
            discoverable: false,
            pairable: false,
        },
        1_200,
    );
    assert!(stale.hal_events.is_empty());
    assert!(eng.snapshot(1_200).is_bt_pairing_active());

    // Still no fake 120 s countdown ticks before 8 s deadline (including past 5.12 s BR/EDR page).
    let mid = eng.tick(1_000 + BT_PAIRING_CONFIRM_TIMEOUT_MS - 1);
    assert!(mid.hal_events.is_empty());
    assert!(mid.bt_commands.is_empty());

    // Request Wi-Fi priority while pending -> deferred until pairing fails or cancels.
    let _ = eng.handle_command(
        HalCommand::SetRadioCoex {
            wifi_priority: true,
        },
        3_500,
    );
    assert!(!eng.effective_wifi_priority());

    // At 8.0 s with no BlueZ confirmation -> fail loud with Fault, clear BT_PAIRING_ACTIVE,
    // emit CancelPairing, and restore deferred Wi-Fi coex priority!
    let timeout_at = 1_000 + BT_PAIRING_CONFIRM_TIMEOUT_MS;
    let timeout_out = eng.tick(timeout_at);
    assert_eq!(timeout_out.bt_commands, vec![BtHwCommand::CancelPairing]);
    assert_eq!(timeout_out.radio_coex_wifi_priority, Some(true));
    assert!(eng.effective_wifi_priority());
    assert!(!eng.snapshot(timeout_at).is_bt_pairing_active());
    assert!(timeout_out.hal_events.iter().any(|e| matches!(
        e,
        HalEvent::Bluetooth {
            discoverable: false,
            pairable: false,
            remaining_s: 0,
            fault: Some(msg),
            ..
        } if msg.contains("unavailable")
    )));

    // Starting pairing again clears the stale prior fault immediately, and an immediate worker
    // Fault clears pending pairing atomically and restores Wi-Fi priority.
    let (_, out_retry) = eng.handle_command(HalCommand::BtStartPairing, 5_000);
    assert_eq!(out_retry.radio_coex_wifi_priority, Some(false));
    assert!(out_retry.hal_events.iter().any(|e| matches!(
        e,
        HalEvent::Bluetooth {
            discoverable: false,
            remaining_s: 0,
            fault: None,
            ..
        }
    )));
    let fault_out = eng.on_bt_backend_update(
        BtBackendUpdate::Fault(Some("Bluetooth adapter (hci0) unavailable".into())),
        5_200,
    );
    assert!(!eng.snapshot(5_200).is_bt_pairing_active());
    assert_eq!(fault_out.radio_coex_wifi_priority, Some(true));
    assert!(fault_out.hal_events.iter().any(|e| matches!(
        e,
        HalEvent::Bluetooth {
            discoverable: false,
            pairable: false,
            remaining_s: 0,
            fault: Some(msg),
            ..
        } if msg == "Bluetooth adapter (hci0) unavailable"
    )));
}

#[test]
fn bt_same_phone_repairing_emits_fresh_event_without_closing_discoverable() {
    let mut eng = MzdCoreEngine::new(
        EngineConfig {
            bt_adapter_name: "Mazda Greenlight".to_string(),
            ..Default::default()
        },
        Arc::new(DualSourceReverse::new()),
    );
    let phone = BluetoothDevice {
        address: "02:00:00:00:00:AA".to_string(),
        name: "Test Phone".to_string(),
        connected: false,
        connecting: false,
    };
    let _ = eng.on_bt_backend_update(BtBackendUpdate::Devices(vec![phone]), 500);
    let _ = eng.handle_command(HalCommand::BtStartPairing, 1_000);
    let _ = eng.on_bt_backend_update(
        BtBackendUpdate::AdapterState {
            discoverable: true,
            pairable: true,
        },
        1_050,
    );

    // Unpaired/unknown MAC firing DeviceAuthorized mid-SSP (before user accepts on phone)
    // MUST NOT insert a phantom unpaired device or emit HalEvent::Bluetooth!
    let unbonded_out = eng.on_bt_backend_update(
        BtBackendUpdate::DeviceAuthorized {
            address: "02:00:00:00:00:BB".to_string(),
            name: "Unbonded Phone".to_string(),
        },
        1_500,
    );
    assert!(
        unbonded_out.hal_events.is_empty(),
        "DeviceAuthorized for unknown/unpaired MAC must not emit HalEvent::Bluetooth"
    );
    assert!(matches!(
        eng.bluetooth_event(),
        HalEvent::Bluetooth { devices, .. } if devices.len() == 1 && devices[0].address == "02:00:00:00:00:AA"
    ));

    // Same-phone re-pair via JustWorksRepairing triggers Agent1 authorization for an already
    // listed MAC -> MUST emit a fresh HalEvent::Bluetooth with connected=true while keeping
    // Discoverable/Pairable open until Guest explicitly cancels!
    let auth_out = eng.on_bt_backend_update(
        BtBackendUpdate::DeviceAuthorized {
            address: "02:00:00:00:00:aa".to_string(),
            name: "Test Phone".to_string(),
        },
        2_000,
    );
    assert!(auth_out.hal_events.iter().any(|e| matches!(
        e,
        HalEvent::Bluetooth {
            discoverable: true,
            pairable: true,
            devices,
            ..
        } if devices.len() == 1
            && devices[0].address == "02:00:00:00:00:AA"
            && devices[0].connected
            && !devices[0].connecting
    )));

    // Repeated authorization on the same already-connected MAC still emits a fresh event.
    let auth_out2 = eng.on_bt_backend_update(
        BtBackendUpdate::DeviceAuthorized {
            address: "02:00:00:00:00:AA".to_string(),
            name: "Test Phone".to_string(),
        },
        2_100,
    );
    assert_eq!(auth_out2.hal_events.len(), 1);
}

#[cfg(feature = "sim")]
#[test]
fn bt_ready_tracks_bluez_bootstrap_fault_and_disconnect_deterministically() {
    // Hardware mode (`allow_sim_inject = false`) MUST boot with `bt_ready = false` until
    // BlueZ finishes initial `GetManagedObjects` bootstrap + `Ready(true)` with zero fault.
    let mut eng = MzdCoreEngine::new(
        EngineConfig {
            bt_adapter_name: "Mazda Greenlight".to_string(),
            ..Default::default()
        },
        Arc::new(DualSourceReverse::new()),
    );
    assert!(!eng.bt_ready());
    assert!(eng.initial_events(100).iter().any(|e| matches!(
        e,
        HalEvent::Bluetooth {
            bt_ready: false,
            devices,
            fault: None,
            ..
        } if devices.is_empty()
    )));

    // Pre-bootstrap paired device delivery keeps `bt_ready = false` until `Ready(true)`.
    let phone = BluetoothDevice {
        address: "02:00:00:00:00:42".to_string(),
        name: "Driver iPhone".to_string(),
        connected: false,
        connecting: false,
    };
    let out_devs = eng.on_bt_backend_update(BtBackendUpdate::Devices(vec![phone.clone()]), 500);
    assert!(out_devs.hal_events.iter().any(|e| matches!(
        e,
        HalEvent::Bluetooth {
            bt_ready: false,
            devices,
            ..
        } if devices == &vec![phone.clone()]
    )));

    // Clearing a pre-bootstrap fault MUST NOT flip `bt_ready` to true before `Ready(true)`.
    let _ = eng.on_bt_backend_update(
        BtBackendUpdate::Fault(Some("Bluetooth D-Bus service unavailable".into())),
        600,
    );
    let out_clr_early = eng.on_bt_backend_update(BtBackendUpdate::Fault(None), 700);
    assert!(!eng.bt_ready());
    assert!(out_clr_early.hal_events.iter().any(|e| matches!(
        e,
        HalEvent::Bluetooth {
            bt_ready: false,
            fault: None,
            ..
        }
    )));

    // Bootstrap completion emits `bt_ready = true` alongside the authoritative device list!
    let out_ready = eng.on_bt_backend_update(BtBackendUpdate::Ready(true), 1_000);
    assert!(eng.bt_ready());
    assert!(out_ready.hal_events.iter().any(|e| matches!(
        e,
        HalEvent::Bluetooth {
            bt_ready: true,
            devices,
            fault: None,
            ..
        } if devices == &vec![phone.clone()]
    )));

    // Duplicate `Ready(true)` is a clean no-op (no event churn).
    assert!(eng
        .on_bt_backend_update(BtBackendUpdate::Ready(true), 1_050)
        .hal_events
        .is_empty());

    // Any active fault forces `bt_ready = false` immediately; clearing restores `bt_ready = true`.
    let out_fault = eng.on_bt_backend_update(
        BtBackendUpdate::Fault(Some("Bluetooth adapter not ready".into())),
        1_200,
    );
    assert!(!eng.bt_ready());
    assert!(out_fault.hal_events.iter().any(|e| matches!(
        e,
        HalEvent::Bluetooth {
            bt_ready: false,
            fault: Some(_),
            ..
        }
    )));
    let out_unfault = eng.on_bt_backend_update(BtBackendUpdate::Fault(None), 1_300);
    assert!(eng.bt_ready());
    assert!(out_unfault.hal_events.iter().any(|e| matches!(
        e,
        HalEvent::Bluetooth {
            bt_ready: true,
            fault: None,
            ..
        }
    )));

    // BlueZ restart / D-Bus drop (`Ready(false)`) immediately drops `bt_ready = false` even
    // while `fault` stays `None`, and subsequent `Ready(true)` restores it cleanly.
    let out_drop = eng.on_bt_backend_update(BtBackendUpdate::Ready(false), 1_500);
    assert!(!eng.bt_ready());
    assert!(out_drop.hal_events.iter().any(|e| matches!(
        e,
        HalEvent::Bluetooth {
            bt_ready: false,
            fault: None,
            ..
        }
    )));
    let out_recover = eng.on_bt_backend_update(BtBackendUpdate::Ready(true), 1_800);
    assert!(eng.bt_ready());
    assert!(out_recover.hal_events.iter().any(|e| matches!(
        e,
        HalEvent::Bluetooth {
            bt_ready: true,
            fault: None,
            ..
        }
    )));

    // Simulator mode (`allow_sim_inject = true`) starts immediately `bt_ready = true`.
    let sim_eng = MzdCoreEngine::new(
        EngineConfig {
            allow_sim_inject: true,
            ..Default::default()
        },
        Arc::new(DualSourceReverse::new()),
    );
    assert!(sim_eng.bt_ready());
    assert!(sim_eng.initial_events(100).iter().any(|e| matches!(
        e,
        HalEvent::Bluetooth {
            bt_ready: true,
            fault: None,
            ..
        }
    )));
}

#[test]
fn fail_loudly_lifecycle_and_bt_commands_never_return_ok_when_unexecutable() {
    // 1. Uninstall & UsbUpdate(Install) fail closed with Unsupported when Two-Stage p4 is
    //    not installed (even if stock_backup_verified=true and battery>=11V!).
    let mut no_p4 = MzdCoreEngine::new(
        EngineConfig {
            allow_sim_inject: true,
            stock_backup_verified: true,
            boot: BootLifecycleConfig {
                two_stage_installed: Some(false),
                ..Default::default()
            },
            ..Default::default()
        },
        Arc::new(DualSourceReverse::new()),
    );
    let _ = no_p4.handle_command(
        HalCommand::SimInject(SimInject::BatteryMv { mv: 13_200 }),
        100,
    );
    assert!(matches!(
        no_p4.lifecycle_event(100),
        HalEvent::Lifecycle {
            can_uninstall: false,
            ..
        }
    ));
    let (uninst_ack, uninst_out) = no_p4.handle_command(HalCommand::Uninstall, 110);
    assert_eq!(uninst_ack.status, AckStatus::Unsupported);
    assert!(!matches!(
        uninst_out.lifecycle_request,
        Some(LifecycleRequest::Uninstall)
    ));

    let _ = no_p4.on_usb_bundle_changed(Some(sample_usb_bundle()), 120);
    assert!(!no_p4.can_install_active_bundle());
    let (inst_ack, inst_out) = no_p4.handle_command(
        HalCommand::UsbUpdate {
            mode: UsbUpdateMode::Install,
        },
        130,
    );
    assert_eq!(inst_ack.status, AckStatus::Unsupported);
    assert!(!matches!(
        inst_out.lifecycle_request,
        Some(LifecycleRequest::UsbUpdate(_))
    ));

    // 2. Live-USB Try mode rejects Uninstall with Unsupported even if stock_backup_verified=true.
    let mut live_usb = MzdCoreEngine::new(
        EngineConfig {
            allow_sim_inject: true,
            stock_backup_verified: true,
            boot: BootLifecycleConfig {
                live_usb: true,
                two_stage_installed: Some(true),
                ..Default::default()
            },
            ..Default::default()
        },
        Arc::new(DualSourceReverse::new()),
    );
    let (live_uninst, live_out) = live_usb.handle_command(HalCommand::Uninstall, 100);
    assert_eq!(live_uninst.status, AckStatus::Unsupported);
    assert!(live_uninst.detail.contains("Live-USB"));
    assert!(!matches!(
        live_out.lifecycle_request,
        Some(LifecycleRequest::Uninstall)
    ));

    // 3. Try-only USB bundle (`can_install=false`) rejects Install with Unsupported, and
    //    empty `bundle_dir` rejects both Try & Install with BadRequest (never silent Ok).
    assert_try_only_empty_bundle_and_bt_unavailable_fail_closed();
}

fn assert_try_only_empty_bundle_and_bt_unavailable_fail_closed() {
    let mut p4 = MzdCoreEngine::new(
        EngineConfig {
            allow_sim_inject: true,
            stock_backup_verified: true,
            boot: BootLifecycleConfig {
                two_stage_installed: Some(true),
                ..Default::default()
            },
            ..Default::default()
        },
        Arc::new(DualSourceReverse::new()),
    );
    let _ = p4.handle_command(
        HalCommand::SimInject(SimInject::BatteryMv { mv: 13_400 }),
        100,
    );
    let mut try_only = sample_usb_bundle();
    try_only.can_install = false;
    let _ = p4.on_usb_bundle_changed(Some(try_only), 110);
    let (try_only_ack, try_only_out) = p4.handle_command(
        HalCommand::UsbUpdate {
            mode: UsbUpdateMode::Install,
        },
        120,
    );
    assert_eq!(try_only_ack.status, AckStatus::Unsupported);
    assert!(!matches!(
        try_only_out.lifecycle_request,
        Some(LifecycleRequest::UsbUpdate(_))
    ));

    let mut empty_dir = sample_usb_bundle();
    empty_dir.bundle_dir.clear();
    let _ = p4.on_usb_bundle_changed(Some(empty_dir), 130);
    let (empty_ack, empty_out) = p4.handle_command(
        HalCommand::UsbUpdate {
            mode: UsbUpdateMode::Try,
        },
        140,
    );
    assert_eq!(empty_ack.status, AckStatus::BadRequest);
    assert!(!matches!(
        empty_out.lifecycle_request,
        Some(LifecycleRequest::UsbUpdate(_))
    ));

    // 4. Empty BT addresses fail closed with BadRequest; unavailable BT worker fails closed
    //    with Unsupported across all CmdBt* commands.
    let (empty_bt_ack, _) = p4.handle_command(
        HalCommand::BtConnect {
            address: "   ".to_string(),
        },
        150,
    );
    assert_eq!(empty_bt_ack.status, AckStatus::BadRequest);
    let (empty_ssp_ack, _) = p4.handle_command(
        HalCommand::BtRespondSsp {
            address: String::new(),
            accepted: true,
        },
        155,
    );
    assert_eq!(empty_ssp_ack.status, AckStatus::BadRequest);

    p4.mark_bt_worker_unavailable("spawn failed");
    for cmd in [
        HalCommand::BtStartPairing,
        HalCommand::BtCancelPairing,
        HalCommand::BtRespondSsp {
            address: "AA:BB:CC:DD:EE:FF".to_string(),
            accepted: true,
        },
        HalCommand::BtConnect {
            address: "AA:BB:CC:DD:EE:FF".to_string(),
        },
        HalCommand::BtDisconnect {
            address: "AA:BB:CC:DD:EE:FF".to_string(),
        },
        HalCommand::BtForget {
            address: "AA:BB:CC:DD:EE:FF".to_string(),
        },
        HalCommand::BtClearAll,
    ] {
        let (ack, out) = p4.handle_command(cmd, 160);
        assert_eq!(ack.status, AckStatus::Unsupported);
        assert!(out.bt_commands.is_empty());
    }
}

#[test]
fn bt_pairing_edge_events_suppress_cold_boot_and_emit_bond_repair_and_end_reasons() {
    let mut eng = MzdCoreEngine::new(EngineConfig::default(), Arc::new(DualSourceReverse::new()));
    let existing = BluetoothDevice {
        address: "02:00:00:00:00:01".to_string(),
        name: "Existing Phone".to_string(),
        connected: false,
        connecting: false,
    };

    // 1. Cold-boot hydration while Bootstrapping + Idle MUST NOT emit BtDeviceBonded!
    let boot_devs = eng.on_bt_backend_update(BtBackendUpdate::Devices(vec![existing.clone()]), 100);
    assert!(
        !boot_devs
            .hal_events
            .iter()
            .any(|e| matches!(e, HalEvent::BtDeviceBonded { .. })),
        "initial cold-boot hydration must not fabricate EvtBtDeviceBonded"
    );
    let _ = eng.on_bt_backend_update(BtBackendUpdate::Ready(true), 200);

    // 2. New bond during active pairing session emits BtDeviceBonded(repaired=false), and
    //    BlueZ auto-closing discoverable emits BtPairingEnded(Bonded) strictly once.
    let _ = eng.handle_command(HalCommand::BtStartPairing, 1_000);
    let _ = eng.on_bt_backend_update(
        BtBackendUpdate::AdapterState {
            discoverable: true,
            pairable: true,
        },
        1_050,
    );
    let new_phone = BluetoothDevice {
        address: "02:00:00:00:00:aa".to_string(),
        name: "New Phone".to_string(),
        connected: true,
        connecting: false,
    };
    let bond_out = eng.on_bt_backend_update(
        BtBackendUpdate::Devices(vec![existing.clone(), new_phone.clone()]),
        2_000,
    );
    assert!(bond_out.hal_events.iter().any(|e| matches!(
        e,
        HalEvent::BtDeviceBonded {
            mac,
            name,
            connected: true,
            repaired: false,
        } if mac == "02:00:00:00:00:AA" && name == "New Phone"
    )));
    let close_out = eng.on_bt_backend_update(
        BtBackendUpdate::AdapterState {
            discoverable: false,
            pairable: false,
        },
        2_050,
    );
    assert!(close_out.hal_events.iter().any(|e| matches!(
        e,
        HalEvent::BtPairingEnded {
            reason: BtPairingEndReason::Bonded
        }
    )));

    // 3. Same-phone re-pair emits BtDeviceBonded(repaired=true) ONCE per MAC per session, and
    //    subsequent CmdBtCancelPairing closes with BtPairingEnded(Bonded); idle cancel emits none.
    let _ = eng.handle_command(HalCommand::BtStartPairing, 3_000);
    let _ = eng.on_bt_backend_update(
        BtBackendUpdate::AdapterState {
            discoverable: true,
            pairable: true,
        },
        3_050,
    );
    let repair1 = eng.on_bt_backend_update(
        BtBackendUpdate::DeviceAuthorized {
            address: "02:00:00:00:00:01".to_string(),
            name: "Existing Phone".to_string(),
        },
        3_200,
    );
    assert!(repair1.hal_events.iter().any(|e| matches!(
        e,
        HalEvent::BtDeviceBonded {
            mac,
            repaired: true,
            connected: true,
            ..
        } if mac == "02:00:00:00:00:01"
    )));
    let repair2 = eng.on_bt_backend_update(
        BtBackendUpdate::DeviceAuthorized {
            address: "02:00:00:00:00:01".to_string(),
            name: "Existing Phone".to_string(),
        },
        3_250,
    );
    assert!(!repair2
        .hal_events
        .iter()
        .any(|e| matches!(e, HalEvent::BtDeviceBonded { .. })));
    let (_, cancel_bonded) = eng.handle_command(HalCommand::BtCancelPairing, 3_300);
    assert!(cancel_bonded.hal_events.iter().any(|e| matches!(
        e,
        HalEvent::BtPairingEnded {
            reason: BtPairingEndReason::Bonded
        }
    )));
    let (_, cancel_idle) = eng.handle_command(HalCommand::BtCancelPairing, 3_400);
    assert!(!cancel_idle
        .hal_events
        .iter()
        .any(|e| matches!(e, HalEvent::BtPairingEnded { .. })));
}

#[cfg(feature = "sim")]
#[test]
fn bt_pairing_ended_distinguishes_cancelled_timed_out_fault_and_sim_ssp_bond() {
    let mut eng = MzdCoreEngine::new(EngineConfig::default(), Arc::new(DualSourceReverse::new()));
    let _ = eng.on_bt_backend_update(BtBackendUpdate::Ready(true), 100);

    // Cancelled without bond.
    let _ = eng.handle_command(HalCommand::BtStartPairing, 1_000);
    let _ = eng.on_bt_backend_update(
        BtBackendUpdate::AdapterState {
            discoverable: true,
            pairable: true,
        },
        1_050,
    );
    let (_, cancel_out) = eng.handle_command(HalCommand::BtCancelPairing, 2_000);
    assert!(cancel_out.hal_events.iter().any(|e| matches!(
        e,
        HalEvent::BtPairingEnded {
            reason: BtPairingEndReason::Cancelled
        }
    )));

    // TimedOut on 120 s deadline without bond.
    let _ = eng.handle_command(HalCommand::BtStartPairing, 3_000);
    let _ = eng.on_bt_backend_update(
        BtBackendUpdate::AdapterState {
            discoverable: true,
            pairable: true,
        },
        3_050,
    );
    let exp_out = eng.tick(123_050);
    assert!(exp_out.hal_events.iter().any(|e| matches!(
        e,
        HalEvent::BtPairingEnded {
            reason: BtPairingEndReason::TimedOut
        }
    )));

    // Fault on 8 s BlueZ confirm timeout.
    let _ = eng.handle_command(HalCommand::BtStartPairing, 130_000);
    let fault_out = eng.tick(130_000 + BT_PAIRING_CONFIRM_TIMEOUT_MS);
    assert!(fault_out.hal_events.iter().any(|e| matches!(
        e,
        HalEvent::BtPairingEnded {
            reason: BtPairingEndReason::Fault
        }
    )));

    // Simulator mode SSP accept emits BtDeviceBonded(repaired=false) and subsequent cancel -> Bonded.
    let mut sim = MzdCoreEngine::new(
        EngineConfig {
            allow_sim_inject: true,
            ..Default::default()
        },
        Arc::new(DualSourceReverse::new()),
    );
    let _ = sim.handle_command(HalCommand::BtStartPairing, 1_000);
    let _ = sim.on_bt_backend_update(
        BtBackendUpdate::SspRequested {
            address: "02:00:00:00:00:cc".to_string(),
            name: "Sim Phone".to_string(),
            passkey: 123_456,
        },
        1_100,
    );
    let (_, ssp_out) = sim.handle_command(
        HalCommand::BtRespondSsp {
            address: "02:00:00:00:00:cc".to_string(),
            accepted: true,
        },
        1_200,
    );
    assert!(ssp_out.hal_events.iter().any(|e| matches!(
        e,
        HalEvent::BtDeviceBonded {
            mac,
            name,
            connected: true,
            repaired: false,
        } if mac == "02:00:00:00:00:CC" && name == "Sim Phone"
    )));
    let (_, sim_end) = sim.handle_command(HalCommand::BtCancelPairing, 1_300);
    assert!(sim_end.hal_events.iter().any(|e| matches!(
        e,
        HalEvent::BtPairingEnded {
            reason: BtPairingEndReason::Bonded
        }
    )));
}

#[test]
fn bt_confirm_survives_5_5s_hci_page_and_transient_fault_clears_on_cancel_or_healthy_activity() {
    assert_eq!(BT_PAIRING_CONFIRM_TIMEOUT_MS, 8_000);
    let mut eng = MzdCoreEngine::new(EngineConfig::default(), Arc::new(DualSourceReverse::new()));
    let phone = BluetoothDevice {
        address: "02:00:00:00:00:77".to_string(),
        name: "Driver iPhone".to_string(),
        connected: false,
        connecting: false,
    };

    // Pre-bootstrap fault while Bootstrapping must NOT be cleared prematurely by CancelPairing.
    let _ = eng.on_bt_backend_update(
        BtBackendUpdate::Fault(Some("Bluetooth adapter (hci0) unavailable".into())),
        100,
    );
    let _ = eng.handle_command(HalCommand::BtCancelPairing, 150);
    assert!(!eng.bt_ready());
    assert!(matches!(
        eng.bluetooth_event(),
        HalEvent::Bluetooth {
            fault: Some(_),
            bt_ready: false,
            ..
        }
    ));

    // Bootstrap completes cleanly.
    let _ = eng.on_bt_backend_update(BtBackendUpdate::Devices(vec![phone]), 200);
    let _ = eng.on_bt_backend_update(BtBackendUpdate::Fault(None), 210);
    let _ = eng.on_bt_backend_update(BtBackendUpdate::Ready(true), 220);
    assert!(eng.bt_ready());

    // 1. Slow BlueZ confirmation arriving at +5.5 s (after 5.12 s BR/EDR HCI page) succeeds!
    let _ = eng.handle_command(HalCommand::BtStartPairing, 1_000);
    assert!(eng.tick(6_400).hal_events.is_empty());
    let slow_ok = eng.on_bt_backend_update(
        BtBackendUpdate::AdapterState {
            discoverable: true,
            pairable: true,
        },
        6_500,
    );
    assert!(slow_ok.hal_events.iter().any(|e| matches!(
        e,
        HalEvent::Bluetooth {
            discoverable: true,
            pairable: true,
            remaining_s: 120,
            bt_ready: true,
            fault: None,
            ..
        }
    )));

    // 2. In hardware mode, CmdBtCancelPairing does NOT optimistically wipe an active fault
    //    before BlueZ confirms PairingCleared -> Fault(None) on a powered adapter.
    let _ = eng.on_bt_backend_update(
        BtBackendUpdate::Fault(Some("dbus error org.bluez.Error.Busy: ".into())),
        7_000,
    );
    assert!(!eng.bt_ready());
    let (_, cancel_pending) = eng.handle_command(HalCommand::BtCancelPairing, 7_100);
    assert!(!eng.bt_ready());
    assert!(cancel_pending.hal_events.iter().any(|e| matches!(
        e,
        HalEvent::Bluetooth {
            bt_ready: false,
            fault: Some(_),
            ..
        }
    )));
    let cancel_confirmed = eng.on_bt_backend_update(BtBackendUpdate::Fault(None), 7_150);
    assert!(eng.bt_ready());
    assert!(cancel_confirmed.hal_events.iter().any(|e| matches!(
        e,
        HalEvent::Bluetooth {
            bt_ready: true,
            fault: None,
            ..
        }
    )));

    // 3. Transient pairing fault clears cleanly on healthy DeviceConnected(true) when Ready.
    let _ = eng.on_bt_backend_update(
        BtBackendUpdate::Fault(Some("dbus error org.bluez.Error.Busy: ".into())),
        8_000,
    );
    assert!(!eng.bt_ready());
    let conn_clr = eng.on_bt_backend_update(
        BtBackendUpdate::DeviceConnected {
            address: "02:00:00:00:00:77".to_string(),
            connected: true,
        },
        8_100,
    );
    assert!(eng.bt_ready());
    assert!(conn_clr.hal_events.iter().any(|e| matches!(
        e,
        HalEvent::Bluetooth {
            bt_ready: true,
            fault: None,
            ..
        }
    )));

    // 4. Transient pairing fault clears cleanly on healthy DeviceAuthorized when Ready.
    let _ = eng.on_bt_backend_update(
        BtBackendUpdate::Fault(Some("Bluetooth adapter unavailable".into())),
        9_000,
    );
    assert!(!eng.bt_ready());
    let auth_clr = eng.on_bt_backend_update(
        BtBackendUpdate::DeviceAuthorized {
            address: "02:00:00:00:00:77".to_string(),
            name: "Driver iPhone".to_string(),
        },
        9_100,
    );
    assert!(eng.bt_ready());
    assert!(auth_clr.hal_events.iter().any(|e| matches!(
        e,
        HalEvent::Bluetooth {
            bt_ready: true,
            fault: None,
            ..
        }
    )));
}

#[test]
fn bt_new_bond_then_service_authorize_never_emits_contradictory_repaired_event() {
    let mut eng = MzdCoreEngine::new(EngineConfig::default(), Arc::new(DualSourceReverse::new()));
    let _ = eng.on_bt_backend_update(BtBackendUpdate::Ready(true), 100);
    let _ = eng.handle_command(HalCommand::BtStartPairing, 1_000);
    let _ = eng.on_bt_backend_update(
        BtBackendUpdate::AdapterState {
            discoverable: true,
            pairable: true,
        },
        1_050,
    );

    let new_phone = BluetoothDevice {
        address: "02:00:00:00:00:dd".to_string(),
        name: "Driver Phone".to_string(),
        connected: true,
        connecting: false,
    };
    let bond_out = eng.on_bt_backend_update(BtBackendUpdate::Devices(vec![new_phone]), 1_500);
    let bonded_events: Vec<_> = bond_out
        .hal_events
        .iter()
        .filter(|e| matches!(e, HalEvent::BtDeviceBonded { .. }))
        .collect();
    assert_eq!(bonded_events.len(), 1);
    assert!(matches!(
        bonded_events[0],
        HalEvent::BtDeviceBonded {
            mac,
            repaired: false,
            ..
        } if mac == "02:00:00:00:00:DD"
    ));

    // Subsequent Agent1::AuthorizeService for HFP/iAP2/CarPlay during the same open session
    // MUST NOT emit a second contradictory `repaired: true` event for the newly bonded MAC.
    let auth_out = eng.on_bt_backend_update(
        BtBackendUpdate::DeviceAuthorized {
            address: "02:00:00:00:00:dd".to_string(),
            name: "Driver Phone".to_string(),
        },
        1_800,
    );
    assert!(
        !auth_out
            .hal_events
            .iter()
            .any(|e| matches!(e, HalEvent::BtDeviceBonded { .. })),
        "newly bonded MAC must never emit duplicate repaired=true in same session: {:?}",
        auth_out.hal_events
    );
}

#[test]
fn bt_bootstrapping_hydration_stays_suppressed_even_after_early_start_pairing() {
    let mut eng = MzdCoreEngine::new(EngineConfig::default(), Arc::new(DualSourceReverse::new()));
    let persisted = BluetoothDevice {
        address: "02:00:00:00:00:ee".to_string(),
        name: "Persisted Phone".to_string(),
        connected: false,
        connecting: false,
    };

    // Guest requests pairing before BlueZ finishes initial GetManagedObjects hydration.
    let (start_ack, _) = eng.handle_command(HalCommand::BtStartPairing, 500);
    assert_eq!(start_ack.status, AckStatus::Ok);

    // Initial persisted device list arrives while still Bootstrapping -> MUST NOT emit BtDeviceBonded
    // and MUST NOT mark the active session as having bonded.
    let hyd_out = eng.on_bt_backend_update(BtBackendUpdate::Devices(vec![persisted]), 600);
    assert!(
        !hyd_out
            .hal_events
            .iter()
            .any(|e| matches!(e, HalEvent::BtDeviceBonded { .. })),
        "Bootstrapping hydration must stay suppressed even while AwaitingConfirm: {:?}",
        hyd_out.hal_events
    );
    let _ = eng.on_bt_backend_update(BtBackendUpdate::Ready(true), 650);
    let _ = eng.on_bt_backend_update(
        BtBackendUpdate::AdapterState {
            discoverable: true,
            pairable: true,
        },
        700,
    );

    // Cancelling without any post-bootstrap bond MUST report Cancelled (not Bonded).
    let (_, cancel_out) = eng.handle_command(HalCommand::BtCancelPairing, 800);
    assert!(cancel_out.hal_events.iter().any(|e| matches!(
        e,
        HalEvent::BtPairingEnded {
            reason: BtPairingEndReason::Cancelled
        }
    )));
}

#[test]
fn bt_forget_and_clear_all_stale_idle_devices_never_fabricate_bonded_event() {
    let mut eng = MzdCoreEngine::new(EngineConfig::default(), Arc::new(DualSourceReverse::new()));
    let phone = BluetoothDevice {
        address: "02:00:00:00:00:f1".to_string(),
        name: "Driver Phone".to_string(),
        connected: true,
        connecting: false,
    };
    let _ = eng.on_bt_backend_update(BtBackendUpdate::Devices(vec![phone.clone()]), 100);
    let _ = eng.on_bt_backend_update(BtBackendUpdate::Ready(true), 200);

    // Driver clicks Forget while Idle -> engine optimistically removes device before async BlueZ
    // RemoveDevice finishes; an in-flight stale BlueZ Devices snapshot MUST NOT fabricate Bonded.
    let (forget_ack, _) = eng.handle_command(
        HalCommand::BtForget {
            address: phone.address.clone(),
        },
        1_000,
    );
    assert_eq!(forget_ack.status, AckStatus::Ok);
    let stale_after_forget =
        eng.on_bt_backend_update(BtBackendUpdate::Devices(vec![phone.clone()]), 1_050);
    assert!(
        !stale_after_forget
            .hal_events
            .iter()
            .any(|e| matches!(e, HalEvent::BtDeviceBonded { .. })),
        "stale idle Devices after CmdBtForget must NEVER emit EvtBtDeviceBonded: {:?}",
        stale_after_forget.hal_events
    );

    // Same guarantee for CmdBtClearAll + in-flight stale Devices while Idle.
    let (clear_ack, _) = eng.handle_command(HalCommand::BtClearAll, 2_000);
    assert_eq!(clear_ack.status, AckStatus::Ok);
    let stale_after_clear = eng.on_bt_backend_update(BtBackendUpdate::Devices(vec![phone]), 2_050);
    assert!(
        !stale_after_clear
            .hal_events
            .iter()
            .any(|e| matches!(e, HalEvent::BtDeviceBonded { .. })),
        "stale idle Devices after CmdBtClearAll must NEVER emit EvtBtDeviceBonded: {:?}",
        stale_after_clear.hal_events
    );
}

#[cfg(feature = "sim")]
#[test]
fn sim_inject_bt_ssp_tracks_ssp_active_and_bonds_on_respond_ssp() {
    let mut sim = MzdCoreEngine::new(
        EngineConfig {
            allow_sim_inject: true,
            ..Default::default()
        },
        Arc::new(DualSourceReverse::new()),
    );
    let (pair_ack, _) = sim.handle_command(HalCommand::BtStartPairing, 1_000);
    assert_eq!(pair_ack.status, AckStatus::Ok);

    let (inj_ack, inj_out) = sim.handle_command(
        HalCommand::SimInject(SimInject::BtSsp {
            address: "02:00:00:00:00:ab".to_string(),
            name: "Injected Phone".to_string(),
            passkey: 654_321,
            clear: false,
        }),
        1_100,
    );
    assert_eq!(inj_ack.status, AckStatus::Ok);
    assert!(inj_out.hal_events.iter().any(|e| matches!(
        e,
        HalEvent::BtSspRequest {
            passkey: 654_321,
            ..
        }
    )));

    let (resp_ack, resp_out) = sim.handle_command(
        HalCommand::BtRespondSsp {
            address: "02:00:00:00:00:ab".to_string(),
            accepted: true,
        },
        1_200,
    );
    assert_eq!(resp_ack.status, AckStatus::Ok);
    assert!(resp_out
        .hal_events
        .iter()
        .any(|e| matches!(e, HalEvent::BtSspCleared)));
    assert!(resp_out.hal_events.iter().any(|e| matches!(
        e,
        HalEvent::Bluetooth { devices, .. }
            if devices.iter().any(|d| d.address.eq_ignore_ascii_case("02:00:00:00:00:AB") && d.connected)
    )));
    assert!(resp_out.hal_events.iter().any(|e| matches!(
        e,
        HalEvent::BtDeviceBonded {
            mac,
            name,
            connected: true,
            repaired: false,
        } if mac == "02:00:00:00:00:AB" && name == "Injected Phone"
    )));
}

#[test]
fn cmd_evict_wifi_sta_validates_ap_client_range_and_queues_async_evictions() {
    let mut eng = MzdCoreEngine::new(EngineConfig::default(), Arc::new(DualSourceReverse::new()));

    // Boundary AP client IPs (192.168.100.100..=200) and clear-all sentinel (0.0.0.0) succeed.
    for (idx, ip) in [
        [192, 168, 100, 100],
        [192, 168, 100, 103],
        [192, 168, 100, 200],
        [0, 0, 0, 0],
    ]
    .into_iter()
    .enumerate()
    {
        let (ack, out) = eng.handle_command(
            HalCommand::EvictWifiSta { ipv4: ip },
            1_000 + (idx as u64) * 50,
        );
        assert_eq!(ack.status, AckStatus::Ok, "expected Ok for {ip:?}");
        assert_eq!(out.wifi_sta_evicts, vec![ip]);
    }

    // Gateway (.1), out-of-pool (.99, .201, .255), loopback, and non-AP subnets fail closed.
    for bad in [
        [192, 168, 100, 1],
        [192, 168, 100, 99],
        [192, 168, 100, 201],
        [192, 168, 100, 255],
        [127, 0, 0, 1],
        [10, 94, 70, 12],
        [255, 255, 255, 255],
    ] {
        let (ack, out) = eng.handle_command(HalCommand::EvictWifiSta { ipv4: bad }, 2_000);
        assert_eq!(
            ack.status,
            AckStatus::BadRequest,
            "expected BadRequest for {bad:?}"
        );
        assert!(out.wifi_sta_evicts.is_empty());
    }

    let dump = eng.flight.dump_text();
    assert!(dump.contains("evict wlan0 STA requested (ip=192.168.100.103)"));
    assert!(dump.contains("evict wlan0 STA requested (all non-service)"));
}
