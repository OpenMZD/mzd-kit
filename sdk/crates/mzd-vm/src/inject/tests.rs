// SPDX-License-Identifier: GPL-3.0-or-later
//! Unit tests for `mzd-vm` inject command DSL parsing and `SCRIPT_COMMANDS` parity.
#![forbid(unsafe_code)]

use super::*;
use mzd_protocol::{
    BSM_RCTA_LEFT, BSM_RCTA_OFF, BSM_RCTA_RIGHT, BluetoothDevice, BodyLightingWipersEvent,
    EEM_VALID_CLUSTER_AVG, EEM_VALID_IELOOP_BARS, EEM_VALID_IELOOP_TOTALS, EEM_VALID_UNITS,
    HUD_TYPE_COLOR_COMBINER, HudGuidanceSource, HudStatusEvent, KEYLESS_VALID_START_KEY,
    KeylessDriverEvent, ParkingSensorsEvent, SafetyAdasEvent, UsbBundleInfo,
    VehicleCapabilitiesEvent, VehicleClockEvent, VehicleDynamicsEvent, VehicleWarningsEvent,
    WARN_BMS, WARN_EPB_MALFUNCTION, WARN_MIL, WARN_OVER_REV, WARN_TPMS,
};

#[test]
fn parse_usb_bundle_insert_and_remove_commands() {
    let act = parse_command(&[
        "usb-bundle",
        "insert",
        "GreenlightOS",
        "--version",
        "0.5.0",
        "--dir",
        "/run/mzd/usb-bundle/sda1",
        "--sha256",
        "deadbeef",
        "--no-install",
    ])
    .expect("parse usb-bundle insert");
    match act {
        SimAction::Inject(SimInject::UsbBundle(info)) => {
            assert!(info.present);
            assert!(!info.can_install);
            assert_eq!(info.name, "GreenlightOS");
            assert_eq!(info.version, "0.5.0");
            assert_eq!(info.bundle_dir, "/run/mzd/usb-bundle/sda1");
            assert_eq!(info.sha256, "deadbeef");
        }
        other => panic!("unexpected action: {other:?}"),
    }

    let rem = parse_command(&["usb_bundle", "remove"]).expect("parse usb_bundle remove");
    assert_eq!(
        rem,
        SimAction::Inject(SimInject::UsbBundle(UsbBundleInfo::absent()))
    );
}

#[test]
fn parse_aux_plug_command() {
    for (word, connected) in [("in", true), ("out", false)] {
        let action = parse_command(&["aux", word]).unwrap();
        assert_eq!(action, SimAction::Inject(SimInject::Aux { connected }));
    }
    for bad in [&["aux"][..], &["aux", "maybe"], &["aux", "in", "out"]] {
        assert!(parse_command(bad).is_err(), "{bad:?}");
    }
}

#[test]
fn parse_energy_economy_command() {
    let act = parse_command(&[
        "energy-economy",
        "--ctl-start",
        "1",
        "--dir-rly",
        "1",
        "--out-u",
        "170",
        "--over-u",
        "17",
        "--regen-ctl",
        "2",
        "--soc",
        "84",
        "--regen-type",
        "2",
        "--fuel-type",
        "1",
        "--regen-w",
        "950",
    ])
    .expect("parse energy-economy");
    let SimAction::Inject(SimInject::EnergyEconomy(eem)) = act else {
        panic!("unexpected action: {act:?}");
    };
    assert_eq!(eem.dcdc_ctl_start(), Some(true));
    assert_eq!(eem.dcdc_direct_connect_relay(), Some(true));
    assert_eq!(eem.dcdc_out_u_rq, 170);
    assert!(eem.dcdc_charging_12v_recovery());
    assert_eq!((eem.regen_ctl_stat, eem.cap_soc_pct_warn), (2, 84));
    assert_eq!(eem.ieloop_equipped(), Some(true));
    assert_eq!(eem.istop_equipped(), Some(false));
    assert_eq!(eem.regen_power_iel_raw, 950);
}

#[test]
fn parse_sparse_eco_and_bounds() {
    let eco = parse_command(&[
        "eco",
        "--bars",
        "5",
        "--avg-fuel",
        "812",
        "--dist-unit",
        "km",
        "--fuel-unit",
        "kml",
        "--load-w",
        "380",
    ])
    .expect("parse sparse eco");
    let SimAction::Inject(SimInject::EnergyEconomy(e)) = eco else {
        panic!("unexpected eco action: {eco:?}");
    };
    assert_eq!(
        e.valid_mask,
        EEM_VALID_IELOOP_BARS | EEM_VALID_CLUSTER_AVG | EEM_VALID_UNITS | EEM_VALID_IELOOP_TOTALS
    );
    assert_eq!(
        (
            e.cap_charge_bar_lvl,
            e.cluster_avg_fuel_raw,
            e.dist_unit_cfg,
            e.fuel_unit_cfg
        ),
        (5, 812, 1, 2)
    );
    assert_eq!(
        (
            e.elec_load_iel_raw,
            e.regen_power_iel_raw,
            e.cap_soc_pct_warn
        ),
        (380, 0xFFFF, 0xFF)
    );

    let SimAction::Inject(SimInject::EnergyEconomy(over)) =
        parse_command(&["eco", "--over-u", "17"]).expect("parse eco --over-u")
    else {
        panic!("expected eco");
    };
    assert_eq!((over.dcdc_flags, over.dcdc_soc_chrg_over_u_rq), (0xFF, 17));
    let SimAction::Inject(SimInject::EnergyEconomy(ctl_off)) =
        parse_command(&["eco", "--ctl-start", "off"]).expect("parse eco --ctl-start off")
    else {
        panic!("expected eco");
    };
    assert_eq!(ctl_off.dcdc_flags, 0);
    for bad in [
        ["eco", "--regen-ctl", "3"],
        ["eco", "--regen-ctl", "255"],
        ["eco", "--soc", "101"],
        ["eco", "--soc", "255"],
    ] {
        assert!(parse_command(&bad).is_err());
    }
}

#[test]
fn parse_powertrain_and_maintenance_commands() {
    let pt = parse_command(&[
        "powertrain",
        "--rpm",
        "2450",
        "--speed",
        "88.5",
        "--coolant",
        "89",
        "--odo",
        "123456",
        "--ambient",
        "21",
    ])
    .expect("parse powertrain");
    match pt {
        SimAction::Inject(SimInject::Powertrain(p)) => {
            assert_eq!(p.engine_rpm, Some(2450));
            assert_eq!(p.pcm_speed_kph_x100, Some(8850));
            assert_eq!(p.coolant_temp_c, Some(89));
            assert_eq!(p.odometer_km, Some(123_456));
            assert_eq!(p.ambient_temp_c, Some(21));
            assert_eq!(p.fuel_level_raw, None);
        }
        other => panic!("unexpected powertrain action: {other:?}"),
    }

    let maint = parse_command(&[
        "maintenance",
        "--oil-life",
        "30",
        "--oil-warn",
        "on",
        "--wrench",
        "on",
    ])
    .expect("parse maintenance");
    match maint {
        SimAction::Inject(SimInject::Maintenance(m)) => {
            assert_eq!(m.oil_life_pct(), Some(30));
            assert!(m.is_oil_warning_active());
            assert!(m.is_wrench_active());
        }
        other => panic!("unexpected maintenance action: {other:?}"),
    }
}

#[test]
fn parse_bluetooth_and_quoted_script_lines() {
    let ssp = parse_command(&["bt-ssp", "AA:BB:CC:DD:EE:FF", "654321", "Demo", "Phone"])
        .expect("parse bt-ssp");
    assert_eq!(
        ssp,
        SimAction::Inject(SimInject::BtSsp {
            address: "AA:BB:CC:DD:EE:FF".to_string(),
            name: "Demo Phone".to_string(),
            passkey: 654_321,
            clear: false,
        })
    );
    assert_eq!(
        parse_command(&["bt-ssp", "clear"]).expect("parse bt-ssp clear"),
        SimAction::Inject(SimInject::BtSsp {
            address: String::new(),
            name: String::new(),
            passkey: 0,
            clear: true,
        })
    );

    assert_eq!(
        parse_command(&["bt-device", "AA:BB:CC:DD:EE:FF", "Pixel", "connected"])
            .expect("parse bt-device"),
        SimAction::Inject(SimInject::BtDevices(vec![BluetoothDevice {
            address: "AA:BB:CC:DD:EE:FF".to_string(),
            name: "Pixel".to_string(),
            connected: true,
            connecting: false,
        }]))
    );
    assert_eq!(
        parse_command(&[
            "bt-device",
            "AA:BB:CC:DD:EE:FF",
            "Demo",
            "Phone",
            "17",
            "connected",
        ])
        .expect("parse multi-word bt-device"),
        SimAction::Inject(SimInject::BtDevices(vec![BluetoothDevice {
            address: "AA:BB:CC:DD:EE:FF".to_string(),
            name: "Demo Phone 17".to_string(),
            connected: true,
            connecting: false,
        }]))
    );
    assert_eq!(
        parse_command(&["bt-device", "AA:BB:CC:DD:EE:FF", "Demo", "Phone", "17"])
            .expect("parse multi-word bt-device default paired"),
        SimAction::Inject(SimInject::BtDevices(vec![BluetoothDevice {
            address: "AA:BB:CC:DD:EE:FF".to_string(),
            name: "Demo Phone 17".to_string(),
            connected: false,
            connecting: false,
        }]))
    );
    assert_eq!(
        parse_command(&[
            "bt-device",
            "AA:BB:CC:DD:EE:FF",
            "Demo",
            "Phone",
            "--state",
            "connecting",
        ])
        .expect("parse bt-device --state"),
        SimAction::Inject(SimInject::BtDevices(vec![BluetoothDevice {
            address: "AA:BB:CC:DD:EE:FF".to_string(),
            name: "Demo Phone".to_string(),
            connected: false,
            connecting: true,
        }]))
    );
    assert!(
        parse_command(&[
            "bt-device",
            "AA:BB:CC:DD:EE:FF",
            "Phone",
            "--state",
            "bogus"
        ])
        .is_err()
    );

    let scripted = parse_script(
        "bt-device AA:BB:CC:DD:EE:FF \"Demo Phone 17\" connecting # trailing comment\n",
    )
    .expect("parse quoted bt-device script");
    assert_eq!(
        scripted,
        vec![SimAction::Inject(SimInject::BtDevices(vec![
            BluetoothDevice {
                address: "AA:BB:CC:DD:EE:FF".to_string(),
                name: "Demo Phone 17".to_string(),
                connected: false,
                connecting: true,
            }
        ]))]
    );
    assert!(parse_script("bt-device AA:BB:CC:DD:EE:FF \"unclosed\n").is_err());
    assert_eq!(
        parse_command(&["bt-device", "clear"]).expect("parse bt-device clear"),
        SimAction::Inject(SimInject::BtDevices(Vec::new()))
    );
}

#[test]
fn parse_keyless_command() {
    let SimAction::Inject(SimInject::KeylessAndDriver(k)) = parse_command(&[
        "keyless",
        "--driver",
        "2",
        "--tx-no",
        "1",
        "--door-lock",
        "3",
        "--key-green",
        "on",
        "--key-batt-low",
        "on",
        "--key-not-found",
        "off",
    ])
    .expect("parse keyless") else {
        panic!("expected keyless");
    };
    assert_eq!(
        (k.driver_id(), k.transmitter_no, k.door_lock_state),
        (Some(2), 1, 3)
    );
    assert!(k.is_key_green() && k.is_key_battery_low() && !k.is_key_not_found());
    assert!(parse_command(&["keyless", "--driver", "6"]).is_err());

    let SimAction::Inject(SimInject::KeylessAndDriver(unk)) =
        parse_command(&["keyless", "--driver", "unknown"]).expect("parse keyless unknown")
    else {
        panic!("expected keyless");
    };
    assert_eq!(
        (unk.valid_mask, unk.engine_start_key, unk.driver_id()),
        (KEYLESS_VALID_START_KEY, 0, None)
    );
    assert_eq!(
        parse_command(&["keyless", "--reset"]).unwrap(),
        SimAction::Inject(SimInject::KeylessAndDriver(KeylessDriverEvent::default()))
    );
}

#[test]
fn parse_body_command() {
    let SimAction::Inject(SimInject::BodyLightingWipers(b)) = parse_command(&[
        "body",
        "--door-drv",
        "on",
        "--door-rr",
        "on",
        "--turn-left",
        "on",
        "--hazard",
        "on",
        "--high-beam",
        "on",
        "--front-fog",
        "on",
        "--rear-fog",
        "on",
        "--park-lamps",
        "on",
        "--brake-lamp",
        "on",
        "--rear-wiper",
        "on",
        "--headlight-mode",
        "3",
        "--front-wiper",
        "2",
        "--washer-fluid",
        "1",
        "--brake-fluid",
        "2",
        "--oil-press-warn",
        "1",
    ])
    .expect("parse body") else {
        panic!("expected body");
    };
    assert!(b.driver_door_ajar() && !b.passenger_door_ajar() && b.rear_right_door_ajar());
    assert!(
        b.is_high_beam()
            && b.is_hazard_active()
            && b.is_brake_lamp_on()
            && b.is_front_wiper_active()
    );
    assert_eq!(
        (
            b.headlight_mode,
            b.front_wiper_state,
            b.washer_fluid_level,
            b.brake_fluid_level,
            b.rear_wiper_active,
            b.oil_pressure_warn
        ),
        (3, 2, 1, 2, 1, 1)
    );
    assert_eq!(
        parse_command(&["body", "--reset"]).unwrap(),
        SimAction::Inject(SimInject::BodyLightingWipers(
            BodyLightingWipersEvent::default()
        ))
    );
}

#[test]
fn parse_safety_command() {
    let SimAction::Inject(SimInject::SafetyAndAdas(s)) = parse_command(&[
        "safety",
        "--belt-drv",
        "on",
        "--belt-psngr",
        "off",
        "--airbag-warn",
        "on",
        "--bsm-left",
        "1",
        "--bsm-right",
        "0",
        "--bsm-status",
        "2",
        "--rcta-status",
        "1",
        "--bsm-off",
        "off",
        "--rcta-off",
        "on",
        "--tpms-lamp",
        "2",
        "--tpms-disp",
        "1",
        "--tpms-buzz",
        "on",
    ])
    .expect("parse safety") else {
        panic!("expected safety");
    };
    assert_eq!(
        (s.driver_seatbelt_buckled(), s.passenger_seatbelt_buckled()),
        (Some(true), Some(false))
    );
    assert!(s.is_airbag_warning() && s.is_bsm_left_alert() && !s.is_bsm_right_alert());
    assert_eq!((s.bsm_status, s.rcta_status), (2, 1));
    assert_ne!(s.bsm_rcta_flags & BSM_RCTA_OFF, 0);
    assert!(s.is_tpms_warning());
    assert_eq!((s.tpms_lamp, s.tpms_display, s.tpms_buzzer), (2, 1, 1));
    assert_eq!(
        parse_command(&["safety", "--reset"]).unwrap(),
        SimAction::Inject(SimInject::SafetyAndAdas(SafetyAdasEvent::default()))
    );

    let SimAction::Inject(SimInject::SafetyAndAdas(sb)) =
        parse_command(&["safety", "--belt-drv", "on"]).expect("parse sparse safety belt")
    else {
        panic!("expected safety");
    };
    assert_eq!(
        (sb.driver_seatbelt_buckled(), sb.ocs_status, sb.pad_ind),
        (Some(true), 1, 2)
    );

    let SimAction::Inject(SimInject::SafetyAndAdas(bsm)) =
        parse_command(&["safety", "--bsm-left", "1"]).expect("parse sparse safety bsm")
    else {
        panic!("expected safety");
    };
    assert!(bsm.is_bsm_left_alert());
    assert_eq!((bsm.bsm_status, bsm.rcta_status), (1, 1));

    let SimAction::Inject(SimInject::SafetyAndAdas(rcta)) = parse_command(&[
        "safety",
        "--rcta-left",
        "on",
        "--rcta-right",
        "on",
        "--rcta-off",
        "off",
    ])
    .expect("parse rcta alerts") else {
        panic!("expected safety");
    };
    assert_ne!(rcta.bsm_rcta_flags & BSM_RCTA_LEFT, 0);
    assert_ne!(rcta.bsm_rcta_flags & BSM_RCTA_RIGHT, 0);
    assert_eq!(rcta.bsm_rcta_flags & BSM_RCTA_OFF, 0);

    let SimAction::Inject(SimInject::SafetyAndAdas(rcta_clr)) =
        parse_command(&["safety", "--rcta-left", "off", "--rcta-right", "off"])
            .expect("parse rcta clear")
    else {
        panic!("expected safety");
    };
    assert_eq!(
        rcta_clr.bsm_rcta_flags & (BSM_RCTA_LEFT | BSM_RCTA_RIGHT),
        0
    );
}

#[test]
fn parse_vehicle_clock_and_capabilities_commands() {
    let SimAction::Inject(SimInject::VehicleClock(vc)) = parse_command(&[
        "vehicle-clock",
        "--grt-ds",
        "3227565115",
        "--ig-timer",
        "120",
        "--power-mode",
        "7",
        "--mono-ms",
        "5000",
    ])
    .expect("parse vehicle-clock") else {
        panic!("expected vehicle-clock");
    };
    assert_eq!(
        (
            vc.global_real_time_ds(),
            vc.ig_on_timer_s(),
            vc.power_mode_raw(),
            vc.observed_mono_ms
        ),
        (Some(3_227_565_115), Some(120), Some(7), 5_000)
    );
    assert_eq!(
        parse_command(&["vehicle-clock", "--reset"]).unwrap(),
        SimAction::Inject(SimInject::VehicleClock(VehicleClockEvent::default()))
    );
    for bad in [
        ["vehicle-clock", "--grt-ds", "4294967295"],
        ["vehicle-clock", "--ig-timer", "65535"],
        ["vehicle-clock", "--power-mode", "255"],
        ["vehicle-clock", "--mono-ms", "1000"],
    ] {
        assert!(parse_command(&bad).is_err());
    }

    let SimAction::Inject(SimInject::VehicleCapabilities(c)) = parse_command(&[
        "capabilities",
        "--bose",
        "on",
        "--bsm",
        "on",
        "--ieloop",
        "on",
        "--hud-active",
        "on",
        "--hud-type",
        "1",
        "--lhd",
        "on",
        "--tire-mm",
        "1981",
        "--dest",
        "2",
        "--drive",
        "1",
    ])
    .expect("parse capabilities") else {
        panic!("expected capabilities");
    };
    assert_eq!(
        (
            c.has_bose_amp(),
            c.has_bsm(),
            c.has_ieloop(),
            c.has_hud_active(),
            c.is_lhd(),
            c.tire_circumference_mm()
        ),
        (
            Some(true),
            Some(true),
            Some(true),
            Some(true),
            Some(true),
            Some(1981)
        )
    );
    assert_eq!((c.hud_type, c.destination_region, c.drive_type), (1, 2, 1));
    assert!(parse_command(&["capabilities", "--tire-mm", "0"]).is_err());
    assert!(parse_command(&["capabilities", "--tire-mm", "65535"]).is_err());
    assert_eq!(
        parse_command(&["capabilities", "--reset"]).unwrap(),
        SimAction::Inject(SimInject::VehicleCapabilities(
            VehicleCapabilitiesEvent::default()
        ))
    );
}

#[test]
fn parse_parking_and_dynamics_commands() {
    let SimAction::Inject(SimInject::ParkingSensors(p)) = parse_command(&[
        "parking",
        "--active",
        "on",
        "--disp-req",
        "on",
        "--sys-var",
        "2",
        "--zones",
        "1,2,3,4,5,6",
        "--cam-view",
        "5",
        "--view-sys",
        "4",
    ])
    .expect("parse parking") else {
        panic!("expected parking");
    };
    assert!(p.is_active() && p.is_display_requested());
    assert_eq!(
        (
            p.sys_variation,
            p.zones,
            p.camera_view_status,
            p.view_system_status
        ),
        (2, [1, 2, 3, 4, 5, 6], 5, 4)
    );
    assert!(parse_command(&["parking", "--zones", "1,2,3"]).is_err());
    assert!(parse_command(&["parking", "--zones", "1,2,3,4,5,8"]).is_err());
    assert_eq!(
        parse_command(&["parking", "--reset"]).unwrap(),
        SimAction::Inject(SimInject::ParkingSensors(ParkingSensorsEvent::default()))
    );

    let SimAction::Inject(SimInject::VehicleDynamics(d)) = parse_command(&[
        "dynamics",
        "--yaw",
        "-0.6",
        "--long-accel",
        "-0.45",
        "--lat-accel",
        "1.25",
        "--brake-kpa",
        "1500",
    ])
    .expect("parse dynamics") else {
        panic!("expected dynamics");
    };
    assert_eq!(
        (
            d.yaw_rate_deg_s_x10(),
            d.long_accel_cm_s2(),
            d.lat_accel_cm_s2(),
            d.brake_pressure_kpa()
        ),
        (Some(-6), Some(-45), Some(125), Some(1500))
    );
    assert_eq!(
        (d.long_accel_qf, d.lat_accel_qf, d.brake_pressure_qf),
        (3, 3, 3)
    );
    assert!(parse_command(&["dynamics", "--yaw", "99.0"]).is_err());
    assert!(parse_command(&["dynamics", "--long-accel", "50.0"]).is_err());
    assert!(parse_command(&["dynamics", "--brake-kpa", "25000"]).is_err());
    assert_eq!(
        parse_command(&["dynamics", "--reset"]).unwrap(),
        SimAction::Inject(SimInject::VehicleDynamics(VehicleDynamicsEvent::default()))
    );
}

#[test]
fn parse_hud_status_command() {
    let SimAction::Inject(SimInject::HudStatus(h)) = parse_command(&[
        "hud-status",
        "--equipped",
        "on",
        "--active",
        "on",
        "--type",
        "color",
        "--owner",
        "carplay",
        "--tsr-mode",
        "2",
        "--tsr-status",
        "1",
    ])
    .expect("parse hud-status") else {
        panic!("expected hud-status");
    };
    assert_eq!(
        (
            h.is_equipped(),
            h.is_active(),
            h.hud_type(),
            h.guidance_owner(),
            h.tsr()
        ),
        (
            Some(true),
            Some(true),
            Some(HUD_TYPE_COLOR_COMBINER),
            Some(HudGuidanceSource::Carplay),
            Some((2, 1))
        )
    );
    assert!(parse_command(&["hud-status", "--type", "invalid"]).is_err());
    assert!(parse_command(&["hud-status", "--owner", "invalid"]).is_err());
    assert!(parse_command(&["hud-status", "--tsr-mode", "255"]).is_err());
    assert_eq!(
        parse_command(&["hud-status", "--reset"]).unwrap(),
        SimAction::Inject(SimInject::HudStatus(HudStatusEvent::default()))
    );
}

#[test]
fn parse_warnings_command() {
    let SimAction::Inject(SimInject::VehicleWarnings(w)) = parse_command(&[
        "warnings",
        "--mil",
        "on",
        "--bms",
        "on",
        "--coolant-raw",
        "3",
        "--epb-fault",
        "on",
        "--over-rev",
        "on",
    ])
    .expect("parse warnings") else {
        panic!("expected warnings");
    };
    assert!(w.has_warning(WARN_MIL | WARN_BMS | WARN_EPB_MALFUNCTION | WARN_OVER_REV));
    assert!(w.is_coolant_cold() && !w.is_coolant_overheat());
    assert_eq!(w.epb_disp_raw, 1);

    let SimAction::Inject(SimInject::VehicleWarnings(clr)) =
        parse_command(&["warnings", "--clear"]).expect("parse warnings --clear")
    else {
        panic!("expected warnings");
    };
    assert!(!clr.is_empty() && !clr.any_warning_active());
    assert!(parse_command(&["warnings", "--coolant-raw", "255"]).is_err());

    let SimAction::Inject(SimInject::VehicleWarnings(ov)) = parse_command(&[
        "warnings",
        "--coolant-raw",
        "3",
        "--coolant-high",
        "on",
        "--tpms-raw",
        "9",
        "--tpms",
        "on",
        "--epb-raw",
        "2",
        "--epb-fault",
        "on",
    ])
    .expect("parse warnings flag-order override") else {
        panic!("expected warnings");
    };
    assert_eq!(
        (ov.coolant_warn_raw, ov.tpms_state_raw, ov.epb_disp_raw),
        (1, 1, 1)
    );
    assert!(ov.is_coolant_overheat() && !ov.is_coolant_cold());
    assert!(ov.has_warning(WARN_TPMS | WARN_EPB_MALFUNCTION));

    let SimAction::Inject(SimInject::VehicleWarnings(fl)) =
        parse_command(&["warnings", "--coolant-raw", "2", "--coolant-high", "on"])
            .expect("parse warnings valid flash")
    else {
        panic!("expected warnings");
    };
    assert_eq!(fl.coolant_warn_raw, 2);
    assert!(fl.is_coolant_overheat() && !fl.is_coolant_cold());
    assert_eq!(
        parse_command(&["warnings", "--reset"]).unwrap(),
        SimAction::Inject(SimInject::VehicleWarnings(VehicleWarningsEvent::default()))
    );
}

#[test]
fn parse_audio_output_ready_command() {
    assert_eq!(
        parse_command(&["audio-output-ready", "on"]).unwrap(),
        SimAction::Inject(SimInject::AudioOutputReady { ready: true })
    );
    assert_eq!(
        parse_command(&["audio-output-ready", "off"]).unwrap(),
        SimAction::Inject(SimInject::AudioOutputReady { ready: false })
    );
    assert!(parse_command(&["audio-output-ready"]).is_err());
    assert!(parse_command(&["audio-output-ready", "maybe"]).is_err());
}

#[test]
fn script_commands_inventory_and_button_keys_parse_cleanly() {
    let btn_doc = SCRIPT_COMMANDS
        .iter()
        .find(|d| d.command == "button")
        .expect("button entry in SCRIPT_COMMANDS");
    let keys_blob = btn_doc
        .summary
        .split('(')
        .nth(1)
        .and_then(|s| s.strip_suffix(')'))
        .expect("parenthesized key list in button summary");
    assert!(
        !keys_blob.contains('*'),
        "button summary must list explicit keys, not wildcards: {keys_blob}"
    );
    for key_name in keys_blob.split('|') {
        parse_car_key(key_name)
            .unwrap_or_else(|e| panic!("documented button key `{key_name}` failed: {e}"));
    }

    for doc in SCRIPT_COMMANDS {
        let err_or_ok = parse_command(&[doc.command]);
        if let Err(msg) = err_or_ok {
            assert!(
                !msg.starts_with("unknown inject command"),
                "SCRIPT_COMMANDS entry `{}` not handled by parse_command: {msg}",
                doc.command
            );
        }
    }
}
