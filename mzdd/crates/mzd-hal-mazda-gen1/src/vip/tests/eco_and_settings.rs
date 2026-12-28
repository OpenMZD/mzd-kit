// SPDX-License-Identifier: GPL-3.0-or-later
use super::*;
use mzd_protocol::{
    AckStatus, HalCommand, HalEvent, IgnitionState, VehicleGear, VehicleSettingKey,
    VehicleSettingValue::{self, Bool, Int},
};
use mzdd_core::engine::{EngineConfig, MzdCoreEngine};
use mzdd_core::reverse::DualSourceReverse;
use mzdd_core::settings::DoorLockVariant;
use mzdd_core::tuner::OemBusTxPolicy;
use std::sync::Arc;

fn new_eco_engine() -> MzdCoreEngine {
    MzdCoreEngine::new(EngineConfig::default(), Arc::new(DualSourceReverse::new()))
}

fn find_eco(events: &[HalEvent]) -> Option<EnergyEconomyEvent> {
    events.iter().find_map(|e| match e {
        HalEvent::EnergyEconomy(v) => Some(*v),
        _ => None,
    })
}

fn assert_eco_and_maint_mask_discrimination() {
    assert_eq!(
        SissStatusFrame::decode(&[0x02, 0x00, 0x00, 0x00, 0x03, 0x00, 0x00, 0x03, 0x00]),
        None
    );
    assert_eq!(RegenControlFrame::decode(&[0x01, 0x02]), None);
    let rc_both = RegenControlFrame::decode(&[0x03, 0x00, 0x02, 0x55, 0x04, 0x00, 0x00])
        .expect("0x0112 mask=0x03");
    assert_eq!(rc_both.regen_ctl_stat, Some(2));
    assert_eq!(rc_both.cap_soc_pct_warn, Some(0x55));

    assert_eq!(EngineOilInfoFrame::decode(&[0x01, 0x1c, 0x01]), None);
    let oil_both = EngineOilInfoFrame::decode(&[
        0x03, 0x1c, 0x01, 0x2e, 0x00, 0x00, 0x00, 0x00, 0x09, 0x02, 0x2a, 0x04, 0x01,
    ])
    .expect("0x011E mask=0x03");
    assert_eq!(oil_both.oil_deteriorate_lvl, 9);
    assert_eq!(oil_both.oil_level_monitor, Some(4));
    assert_eq!(oil_both.oil_level_sens_warn, Some(1));

    assert_eq!(IdmCylStateFrame::decode(&[0x01, 0x00]), None);
    let cyl_both =
        IdmCylStateFrame::decode(&[0x03, 0x00, 0x00, 0x02, 0x03]).expect("0x0175 mask=0x03");
    assert_eq!(cyl_both.siss_engine_state, Some(2));
    assert_eq!(cyl_both.cyl_state, Some(3));
}

fn assert_0107_pulse_unwrapping_and_throttle(link: &mut VipLinkState, eng: &mut MzdCoreEngine) {
    let _ = eng.on_bus_events(
        &link.handle_rx(
            roundtrip_wire(MSG_POWERTRAIN_DATA, &[0x0f, 0x49, 0x00, 0x0e, 0x30]),
            1_000,
        ),
        1_000,
    );
    let _ = eng.on_bus_events(
        &link.handle_rx(
            roundtrip_wire(MSG_POWERTRAIN_DATA, &[0x0f, 0x49, 0xfa, 0x0f, 0x30]),
            1_050,
        ),
        1_050,
    );
    let throttled = eng.on_bus_events(
        &link.handle_rx(
            roundtrip_wire(MSG_POWERTRAIN_DATA, &[0x0f, 0x49, 0x05, 0x10, 0x30]),
            1_100,
        ),
        1_100,
    );
    assert!(
        find_eco(&throttled.hal_events).is_none(),
        "continuous 0x0107 updates within 200 ms must be throttled to <= 5 Hz"
    );
    let _ = eng.on_bus_events(
        &link.handle_rx(
            roundtrip_wire(MSG_POWERTRAIN_DATA, &[0x0f, 0x49, 0xff, 0xff, 0x30]),
            1_150,
        ),
        1_150,
    );
    let flushed = eng.tick(1_200);
    let eem_p = find_eco(&flushed.hal_events).expect("throttled 0x0107 pulses flush at +200 ms");
    assert_eq!(eem_p.odo_pulse_total, 260);
    assert_eq!(eem_p.fuel_pulse_total, 2);
    assert_ne!(eem_p.valid_mask & EEM_VALID_PULSES, 0);
}

fn feed_eco_and_maint_corpus(link: &mut VipLinkState, eng: &mut MzdCoreEngine) {
    let corpus_frames: &[(u16, &[u8], u64)] = &[
        (
            MSG_HEC_DISP_CONFIG,
            &[
                0xff, 0x3f, 0x04, 0x02, 0x00, 0x02, 0x00, 0x00, 0x0e, 0x01, 0x01, 0x19, 0x03, 0x00,
                0x01, 0x00,
            ],
            1_500,
        ),
        (
            MSG_HEC_DISP_STATUS,
            &[
                0xff, 0x1f, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00,
            ],
            1_510,
        ),
        (MSG_IELOOP_BARS, &[0x07, 0x06, 0x02, 0x00], 1_520),
        (
            MSG_IELOOP_TOTALS,
            &[0x0f, 0xf4, 0x7e, 0x00, 0x00, 0x00, 0x00, 0x42, 0x02],
            1_530,
        ),
        (MSG_IELOOP_FLOW, &[0x01, 0x00, 0x00], 1_540),
        (MSG_IELOOP_FLOW, &[0x01, 0x03, 0x05], 1_550),
        (MSG_IELOOP_FLOW, &[0x01, 0x03, 0x08], 1_560),
        (
            MSG_REGEN_CONTROL,
            &[0x02, 0x01, 0x26, 0x00, 0x00, 0x00],
            1_570,
        ),
        (
            MSG_EATC_SIS_GROUP,
            &[0x01, 0x00, 0x00, 0x00, 0x01, 0x01, 0x00, 0x00],
            1_580,
        ),
        (
            MSG_SISS_GROUP,
            &[
                0xff, 0x1f, 0x00, 0x00, 0x01, 0x00, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
                0x00,
            ],
            1_590,
        ),
        (MSG_IDM_CYL_STATE, &[0x02, 0x00, 0x03, 0x00], 1_600),
        (
            MSG_GCC_TELEMETRY,
            &[0x00, 0xc0, 0x3b, 0xbc, 0x60, 0xc0, 0x07, 0x3a],
            1_610,
        ),
        (
            MSG_GCC_TELEMETRY,
            &[0x03, 0xc1, 0x01, 0x02, 0x03, 0x02, 0x00, 0x01, 0x01],
            1_620,
        ),
        (
            MSG_GCC_TELEMETRY,
            &[
                0x10, 0xbf, 0x02, 0x00, 0x00, 0x00, 0x00, 0x02, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
            ],
            1_630,
        ),
        (MSG_ENGINE_CONF, &[0x03, 0x01, 0x02], 1_640),
        (
            MSG_HEC_CUSTOMISED_1,
            &[
                0xff, 0x7f, 0x02, 0x03, 0x01, 0x02, 0x03, 0x03, 0x02, 0x03, 0x00, 0x01, 0x00, 0x00,
                0x00, 0x00,
            ],
            1_650,
        ),
        (
            MSG_EATC_ENGINE_INFO,
            &[
                0x02, 0x2e, 0x00, 0x00, 0x00, 0x00, 0x0f, 0x02, 0x2a, 0x00, 0x00,
            ],
            1_660,
        ),
        (
            MSG_PCM_WARNING_STATUS_2,
            &[
                0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
                0x00, 0x01,
            ],
            1_670,
        ),
        (
            MSG_CLUSTER_WARNINGS,
            &[
                0xff, 0x0f, 0x00, 0x00, 0x03, 0x00, 0x00, 0x01, 0x00, 0x02, 0x00, 0x25, 0x00,
            ],
            1_680,
        ),
    ];

    for &(msg_id, payload, ts) in corpus_frames {
        let evs = link.handle_rx(roundtrip_wire(msg_id, payload), ts);
        let _ = eng.on_bus_events(&evs, ts);
    }
}

fn assert_eco_snapshot_fields(eng: &MzdCoreEngine) {
    let eco = eng.eco.eco_snapshot().expect("eco snapshot populated");
    let all_eem_bits = EEM_VALID_PULSES
        | EEM_VALID_CLUSTER_AVG
        | EEM_VALID_IELOOP_BARS
        | EEM_VALID_IELOOP_TOTALS
        | EEM_VALID_IELOOP_FLOW
        | EEM_VALID_IELOOP_WARN
        | EEM_VALID_ISTOP_STATE
        | EEM_VALID_ISTOP_READINESS
        | EEM_VALID_CYL_DEACT
        | EEM_VALID_UNITS
        | EEM_VALID_EQUIP_FLAGS
        | EEM_VALID_OIL_DETERIOR
        | EEM_VALID_REGEN_EQUIP
        | EEM_VALID_FUEL_EQUIP;
    assert_eq!(eco.valid_mask, all_eem_bits);
    assert_eq!(eco.cluster_avg_fuel_raw, 793);
    assert_eq!(eco.svd_fuel_rate_raw, 32_500);
    assert_eq!(eco.elec_load_iel_raw, 578);
    assert_eq!(eco.regen_bar_lvl, 6);
    assert_eq!(eco.cap_charge_bar_lvl, 2);
    assert_eq!(eco.energy_flow_state, 3);
    assert_eq!(eco.cap_soc_level, 5);
    assert_eq!(eco.cap_soc_pct_warn, 38);
    assert_eq!(eco.siss_status, 0);
    assert_eq!(eco.siss_engine_state, 3);
    assert_eq!(eco.cyl_state, 0);
    assert_eq!(
        eco.istop_flags,
        ISTOP_FLAG_DENY_BATT | ISTOP_FLAG_DENY_AC | ISTOP_FLAG_LAMP_AMBER
    );
    assert_eq!(eco.dist_unit_cfg, 2);
    assert_eq!(eco.fuel_unit_cfg, 0);
    assert_eq!(eco.regen_type, 2);
    assert_eq!(eco.ieloop_equipped(), Some(true));
    assert_eq!(eco.istop_equipped(), Some(false));
    assert_eq!(eco.bisg_type, 0);
    assert_eq!(eco.fuel_type, 1);
    assert_eq!(eco.oil_deteriorate_lvl, 0x0f);
    assert_eq!(eco.trip_reset_sync_mode, 1);
    assert_eq!(eng.last_global_real_time_ds(), Some((0xc060_bc3b, 1_610)));
}

fn assert_maint_oil_life_and_flight_recorder(link: &mut VipLinkState, eng: &mut MzdCoreEngine) {
    let maint_sna = eng.eco.maint_snapshot().expect("maint snapshot");
    assert_eq!(maint_sna.valid_mask & MAINT_VALID_OIL_DTR_PCT, 0);
    assert_eq!(maint_sna.oil_deterioration_pct, 0xff);
    assert_ne!(maint_sna.valid_mask & MAINT_VALID_OIL_DTR_WARN, 0);
    assert_ne!(maint_sna.valid_mask & MAINT_VALID_OIL_DTR_ACTIVE, 0);
    assert_ne!(maint_sna.valid_mask & MAINT_VALID_OIL_DTR_RESET_ECHO, 0);
    assert_ne!(maint_sna.valid_mask & MAINT_VALID_OIL_LEVEL_MONITOR, 0);
    assert_ne!(maint_sna.valid_mask & MAINT_VALID_OIL_LEVEL_SENS_WARN, 0);
    assert_ne!(maint_sna.valid_mask & MAINT_VALID_MAINT_WRENCH, 0);
    assert_ne!(maint_sna.valid_mask & MAINT_VALID_FUEL_TYPE, 0);
    assert_ne!(maint_sna.valid_mask & MAINT_VALID_OLS_VARIANT, 0);
    assert_eq!(maint_sna.fuel_type, 1);
    assert_eq!(maint_sna.ols_variant, 2);

    for (raw, expected_pct) in [(1u8, 0u8), (8, 70), (11, 100)] {
        let ts = 2_000 + u64::from(raw) * 10;
        let evs = link.handle_rx(
            roundtrip_wire(
                MSG_EATC_ENGINE_INFO,
                &[
                    0x02, 0x2e, 0x00, 0x00, 0x00, 0x00, raw, 0x02, 0x2a, 0x05, 0x00,
                ],
            ),
            ts,
        );
        let _ = eng.on_bus_events(&evs, ts);
        let m = eng.eco.maint_snapshot().unwrap();
        assert_ne!(m.valid_mask & MAINT_VALID_OIL_DTR_PCT, 0);
        assert_eq!(m.oil_deterioration_pct, expected_pct);
    }

    let (_, dump) = eng.handle_command(HalCommand::DumpFlightRecorder, 3_000);
    let log: String = dump
        .unicast_events
        .iter()
        .filter_map(|e| match e {
            HalEvent::FlightRecorder { text, .. } => Some(text.as_str()),
            _ => None,
        })
        .collect();
    assert!(log.contains("[eco] "), "flight log missing [eco]:\n{log}");
    assert!(
        log.contains("[maint] "),
        "flight log missing [maint]:\n{log}"
    );
}

#[test]
fn wave28_real_car_corpus_eco_and_maint_rx_decoders() {
    let mut link = VipLinkState::new();
    let mut eng = new_eco_engine();
    assert_eco_and_maint_mask_discrimination();
    assert_0107_pulse_unwrapping_and_throttle(&mut link, &mut eng);
    feed_eco_and_maint_corpus(&mut link, &mut eng);
    assert_eco_snapshot_fields(&eng);
    assert_maint_oil_life_and_flight_recorder(&mut link, &mut eng);
}

#[test]
fn wave28_maintenance_action_tx_wire_codecs_and_oil_reset_safety_03() {
    for caller_val in [0u8, 1, 2, 3, 0xff] {
        let wire = format_hw_command_wire_hex(HwBusCommand::MaintenanceAction(MaintenanceAction {
            action: MAINT_ACTION_RESET_OIL_DETERIORATION,
            value_u8: caller_val,
            distance_u32: 0,
        }));
        assert_eq!(
            wire, "0131:dd4a03",
            "ResetOilDeterioration must ALWAYS encode 0131:dd4a03 (never 0x01!) for caller_val={caller_val}"
        );
        assert_ne!(wire, "0131:dd4a01");
    }

    let cases: &[(MaintenanceAction, &str)] = &[
        (
            MaintenanceAction {
                action: MAINT_ACTION_POLL_ENGINE_CONF,
                value_u8: 0,
                distance_u32: 0,
            },
            "01d5:2101",
        ),
        (
            MaintenanceAction {
                action: MAINT_ACTION_RESET_OIL_DETERIORATION,
                value_u8: 0,
                distance_u32: 0,
            },
            "0131:dd4a03",
        ),
        (
            MaintenanceAction {
                action: MAINT_ACTION_SET_SCHEDULED_DIST,
                value_u8: 0,
                distance_u32: 0x0001_ffff,
            },
            "0145:d930ffff0100",
        ),
        (
            MaintenanceAction {
                action: MAINT_ACTION_SET_SCHEDULED_PERIOD,
                value_u8: 67,
                distance_u32: 0,
            },
            "0145:d93143",
        ),
        (
            MaintenanceAction {
                action: MAINT_ACTION_RESET_SCHEDULED_MAINT,
                value_u8: 1,
                distance_u32: 0,
            },
            "0131:dd5201",
        ),
        (
            MaintenanceAction {
                action: MAINT_ACTION_RESET_TIRE_ROTATION,
                value_u8: 1,
                distance_u32: 0,
            },
            "0131:dd5301",
        ),
        (
            MaintenanceAction {
                action: MAINT_ACTION_RESET_OIL_CHANGE,
                value_u8: 1,
                distance_u32: 0,
            },
            "0131:dd5401",
        ),
        (
            MaintenanceAction {
                action: MAINT_ACTION_RESET_AVG_FUEL,
                value_u8: 1,
                distance_u32: 0,
            },
            "0131:dd4f01",
        ),
        (
            MaintenanceAction {
                action: MAINT_ACTION_SET_OIL_MONITOR_MODE,
                value_u8: 1,
                distance_u32: 0,
            },
            "0131:dd4a01",
        ),
        (
            MaintenanceAction {
                action: MAINT_ACTION_SET_OIL_MONITOR_MODE,
                value_u8: 2,
                distance_u32: 0,
            },
            "0131:dd4a02",
        ),
    ];
    for &(act, expected_wire) in cases {
        assert_eq!(
            format_hw_command_wire_hex(HwBusCommand::MaintenanceAction(act)),
            expected_wire,
            "wire mismatch for {act:?}"
        );
    }
}

fn set_setting_cmd(key_id: VehicleSettingKey, value: VehicleSettingValue) -> HalCommand {
    HalCommand::SetVehicleSetting {
        key_id,
        key: String::new(),
        value,
    }
}

fn assert_real_car_settings_corpus_discovery(link: &mut VipLinkState, eng: &mut MzdCoreEngine) {
    assert_eq!(eng.build_hello().verified_bcm_mask, 0);
    assert!(eng.build_hello().vehicle_settings.is_empty());
    let (ack_bench, out_bench) = eng.handle_command(
        set_setting_cmd(VehicleSettingKey::WalkAwayLock, Bool(false)),
        100,
    );
    assert_eq!(ack_bench.status, AckStatus::Unsupported);
    assert!(out_bench.bus_tx.is_empty());

    let corpus: [(u16, &[u8]); 7] = [
        (
            MSG_RBCM_CUSTOMISED,
            &[
                0x01, 0x03, 0x01, 0x01, 0x05, 0x02, 0x02, 0x02, 0x00, 0x00, 0x08, 0x00, 0x00, 0x00,
                0x00,
            ],
        ),
        (MSG_SSU_CUSTOMISED, &[0x0f, 0x02, 0x02, 0x01, 0x03]),
        (
            MSG_HEC_CUSTOMISED_1,
            &[
                0xff, 0x7f, 0x02, 0x03, 0x01, 0x02, 0x03, 0x03, 0x02, 0x03, 0x00, 0x01, 0x00, 0x00,
                0x00, 0x00,
            ],
        ),
        (
            MSG_HEC_CUSTOMISED_2,
            &[0x02, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00],
        ),
        (MSG_FSC2_CUSTOMISED, &[0x03, 0x02, 0x01]),
        (
            MSG_HEC_DISP_CONFIG,
            &[
                0xff, 0x3f, 0x04, 0x02, 0x00, 0x02, 0x00, 0x00, 0x0e, 0x01, 0x01, 0x19, 0x03, 0x00,
                0x01, 0x00,
            ],
        ),
        (
            MSG_HEC_DISP_STATUS,
            &[
                0xff, 0x1f, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00,
            ],
        ),
    ];

    let mut saw_broadcast_hello = false;
    let mut observed = std::collections::BTreeMap::new();
    for (idx, (id, raw)) in corpus.iter().enumerate() {
        let ts = 500 + idx as u64 * 10;
        let evs = link.handle_rx(roundtrip_wire(*id, raw), ts);
        let step = eng.on_bus_events(&evs, ts);
        saw_broadcast_hello |= step.broadcast_hello;
        for ev in step.hal_events {
            if let HalEvent::VehicleSetting { key_id, value, .. } = ev {
                observed.insert(key_id, value);
            }
        }
    }
    assert!(saw_broadcast_hello);

    assert_discovered_settings_mask_and_values(eng, &observed);
}

fn assert_discovered_settings_mask_and_values(
    eng: &MzdCoreEngine,
    observed: &std::collections::BTreeMap<VehicleSettingKey, VehicleSettingValue>,
) {
    let expected_present = [
        VehicleSettingKey::WalkAwayLock,
        VehicleSettingKey::ThreeBlinkTurnSignal,
        VehicleSettingKey::AutoHeadlightSensitivity,
        VehicleSettingKey::HudHeight,
        VehicleSettingKey::InteriorLightTimeoutSec,
        VehicleSettingKey::AutoRelockTimeSec,
        VehicleSettingKey::RainSensingWipers,
        VehicleSettingKey::DoorLockMode,
        VehicleSettingKey::HudBrightness,
        VehicleSettingKey::InteriorLightDoorOpenMin,
        VehicleSettingKey::HeadlightOffTimerSec,
        VehicleSettingKey::KeylessUnlockMode,
        VehicleSettingKey::KeylessBeepVolume,
        VehicleSettingKey::TurnSignalVolume,
        VehicleSettingKey::HeadlightOnWarningVol,
        VehicleSettingKey::BsmVolume,
        VehicleSettingKey::FuelTripASync,
        VehicleSettingKey::HighBeamControl,
        VehicleSettingKey::LdwsAlertSound,
        VehicleSettingKey::LdwsVolume,
        VehicleSettingKey::HudActive,
        VehicleSettingKey::HudAutoBrightness,
        VehicleSettingKey::HudCalibration,
        VehicleSettingKey::DistanceUnitMiles,
        VehicleSettingKey::TempUnitFahrenheit,
    ];
    let expected_mask = expected_present
        .iter()
        .fold(0u32, |acc, k| acc | k.mask_bit());
    let hello = eng.build_hello();
    assert_eq!(hello.verified_bcm_mask, expected_mask);
    assert_eq!(hello.vehicle_settings.len(), 25);
    assert_eq!(
        eng.oem.settings.door_lock_variant(),
        Some(DoorLockVariant::At5)
    );
    for absent in [
        VehicleSettingKey::BsmEnabled,
        VehicleSettingKey::HudTilt,
        VehicleSettingKey::DrlEnabled,
        VehicleSettingKey::ComingHomeLightSec,
        VehicleSettingKey::LeavingHomeLight,
        VehicleSettingKey::AfsEnabled,
    ] {
        assert_eq!(hello.verified_bcm_mask & absent.mask_bit(), 0);
    }

    let expected_values: [(VehicleSettingKey, VehicleSettingValue); 22] = [
        (VehicleSettingKey::DoorLockMode, Int(2)),
        (VehicleSettingKey::InteriorLightTimeoutSec, Int(15)),
        (VehicleSettingKey::InteriorLightDoorOpenMin, Int(30)),
        (VehicleSettingKey::HeadlightOffTimerSec, Int(120)),
        (VehicleSettingKey::ThreeBlinkTurnSignal, Bool(true)),
        (VehicleSettingKey::RainSensingWipers, Bool(true)),
        (VehicleSettingKey::AutoHeadlightSensitivity, Int(2)),
        (VehicleSettingKey::WalkAwayLock, Bool(true)),
        (VehicleSettingKey::AutoRelockTimeSec, Int(60)),
        (VehicleSettingKey::KeylessUnlockMode, Int(0)),
        (VehicleSettingKey::KeylessBeepVolume, Int(2)),
        (VehicleSettingKey::HeadlightOnWarningVol, Int(2)),
        (VehicleSettingKey::LdwsAlertSound, Int(0)),
        (VehicleSettingKey::TurnSignalVolume, Int(1)),
        (VehicleSettingKey::LdwsVolume, Int(1)),
        (VehicleSettingKey::BsmVolume, Int(2)),
        (VehicleSettingKey::FuelTripASync, Bool(false)),
        (VehicleSettingKey::HighBeamControl, Bool(true)),
        (VehicleSettingKey::DistanceUnitMiles, Bool(true)),
        (VehicleSettingKey::TempUnitFahrenheit, Bool(true)),
        (VehicleSettingKey::HudHeight, Int(0)),
        (VehicleSettingKey::HudActive, Bool(true)),
    ];
    for (k, v) in expected_values {
        assert_eq!(observed.get(&k), Some(&v), "real-car RX mismatch for {k:?}");
    }
}

fn assert_hud_readbacks_and_tx_wire_parity(link: &mut VipLinkState, eng: &mut MzdCoreEngine) {
    let hud_raws: [(u16, u8, VehicleSettingKey, VehicleSettingValue); 4] = [
        (
            MSG_HUD_TILT_STATUS,
            11,
            VehicleSettingKey::HudHeight,
            Int(3),
        ),
        (
            MSG_HUD_BRIGHTNESS_STATUS,
            30,
            VehicleSettingKey::HudBrightness,
            Int(10),
        ),
        (
            MSG_HUD_CALIBRATION_STATUS,
            4,
            VehicleSettingKey::HudCalibration,
            Int(2),
        ),
        (
            MSG_HUD_AUTO_BRIGHT_STATUS,
            1,
            VehicleSettingKey::HudAutoBrightness,
            Bool(false),
        ),
    ];
    for (id, byte, key, expected_val) in hud_raws {
        let evs = link.handle_rx(VipMessage::new(id, &[byte]), 700);
        let _ = eng.on_bus_events(&evs, 700);
        assert_eq!(eng.oem.settings.cached_value(key), Some(expected_val));
    }

    assert_eq!(
        HecCustomised2Frame::decode(&[0x02, 0, 0, 0, 0, 0, 0x02]).map(|f| f.bsm_enabled),
        Some(2)
    );
    let mut combined_16e = [0u8; 17];
    combined_16e[0] = 0x03;
    combined_16e[16] = 0x01;
    assert_eq!(
        HecCustomised2Frame::decode(&combined_16e).map(|f| f.bsm_enabled),
        Some(1)
    );

    let _ = eng.on_bus_events(&[HwBusEvent::IgnitionChanged(IgnitionState::Run)], 800);
    let tx_cases: [(VehicleSettingKey, VehicleSettingValue, &str); 10] = [
        (
            VehicleSettingKey::InteriorLightTimeoutSec,
            Int(7),
            "0129:dd1101dd1302",
        ),
        (
            VehicleSettingKey::InteriorLightDoorOpenMin,
            Int(10),
            "0129:dd1101dd1403",
        ),
        (
            VehicleSettingKey::WalkAwayLock,
            Bool(false),
            "0135:dd8301dd8401",
        ),
        (
            VehicleSettingKey::TurnSignalVolume,
            Int(0),
            "012f:dd7601dd7a01",
        ),
        (
            VehicleSettingKey::HighBeamControl,
            Bool(false),
            "0127:dd0a01dd0b01",
        ),
        (VehicleSettingKey::HudHeight, Int(-4), "0133:dd5c12"),
        (
            VehicleSettingKey::HudAutoBrightness,
            Bool(false),
            "0133:dd5f01",
        ),
        (VehicleSettingKey::HudBrightness, Int(10), "0133:dd601e"),
        (
            VehicleSettingKey::DistanceUnitMiles,
            Bool(false),
            "0131:dd4c01",
        ),
        (
            VehicleSettingKey::TempUnitFahrenheit,
            Bool(false),
            "0131:dd4e01",
        ),
    ];
    for (idx, (key_id, val, want_hex)) in tx_cases.iter().enumerate() {
        let (ack, out) = eng.handle_command(set_setting_cmd(*key_id, *val), 900 + idx as u64 * 10);
        assert_eq!(ack.status, AckStatus::Ok);
        assert_eq!(out.bus_tx.len(), 1);
        assert_eq!(format_hw_command_wire_hex(out.bus_tx[0]), *want_hex);
    }

    let (ack_hb, out_hb) = eng.handle_command(HalCommand::SetHudBrightness { percent: 75 }, 1_050);
    assert_eq!(ack_hb.status, AckStatus::Ok);
    assert_eq!(format_hw_command_wire_hex(out_hb.bus_tx[0]), "0133:dd601e");
    assert!(out_hb.hal_events.iter().any(|e| matches!(
        e,
        HalEvent::VehicleSetting {
            key_id: VehicleSettingKey::HudBrightness,
            value: Int(10),
            ..
        }
    )));
}

fn assert_vehicle_settings_interlocks(link: &mut VipLinkState, eng: &mut MzdCoreEngine) {
    let (ack_at5, out_at5) = eng.handle_command(
        set_setting_cmd(VehicleSettingKey::DoorLockMode, Int(5)),
        1_100,
    );
    assert_eq!(ack_at5.status, AckStatus::InvalidValue);
    assert!(out_at5.bus_tx.is_empty());

    let (ack_tilt, _) =
        eng.handle_command(set_setting_cmd(VehicleSettingKey::HudTilt, Int(0)), 1_110);
    assert_eq!(ack_tilt.status, AckStatus::Unsupported);

    let _ = eng.on_bus_events(
        &[HwBusEvent::WheelSpeed {
            speed_kph_x10: 350,
            gear: VehicleGear::Drive,
        }],
        1_120,
    );
    let (ack_mv_rbcm, out_mv_rbcm) = eng.handle_command(
        set_setting_cmd(VehicleSettingKey::ThreeBlinkTurnSignal, Bool(false)),
        1_130,
    );
    assert_eq!(ack_mv_rbcm.status, AckStatus::BlockedByInterlock);
    assert!(out_mv_rbcm.bus_tx.is_empty());

    let (ack_mv_hud, out_mv_hud) =
        eng.handle_command(set_setting_cmd(VehicleSettingKey::HudHeight, Int(2)), 1_140);
    assert_eq!(ack_mv_hud.status, AckStatus::Ok);
    assert_eq!(
        format_hw_command_wire_hex(out_mv_hud.bus_tx[0]),
        "0133:dd5c0c"
    );

    let (ack_mv_unit, _) = eng.handle_command(
        set_setting_cmd(VehicleSettingKey::DistanceUnitMiles, Bool(true)),
        1_150,
    );
    assert_eq!(ack_mv_unit.status, AckStatus::Ok);

    let _ = eng.on_bus_events(
        &[HwBusEvent::WheelSpeed {
            speed_kph_x10: 0,
            gear: VehicleGear::Park,
        }],
        1_160,
    );
    for (idx, blocked_ign) in [IgnitionState::Off, IgnitionState::Acc, IgnitionState::Start]
        .iter()
        .enumerate()
    {
        let ts = 1_165 + idx as u64 * 4;
        let _ = eng.on_bus_events(&[HwBusEvent::IgnitionChanged(*blocked_ign)], ts);
        let (ack_vs, out_vs) = eng.handle_command(
            set_setting_cmd(VehicleSettingKey::HudHeight, Int(0)),
            ts + 1,
        );
        assert_eq!(ack_vs.status, AckStatus::BlockedByInterlock);
        assert!(out_vs.bus_tx.is_empty());
        let (ack_hb_blk, out_hb_blk) =
            eng.handle_command(HalCommand::SetHudBrightness { percent: 50 }, ts + 2);
        assert_eq!(ack_hb_blk.status, AckStatus::BlockedByInterlock);
        assert!(out_hb_blk.bus_tx.is_empty());
    }

    let _ = eng.on_bus_events(&[HwBusEvent::IgnitionChanged(IgnitionState::Run)], 1_180);
    let _ = eng.on_gpio43_edge(true, 1_190);
    let (ack_rev, _) = eng.handle_command(
        set_setting_cmd(VehicleSettingKey::WalkAwayLock, Bool(true)),
        1_200,
    );
    assert_eq!(ack_rev.status, AckStatus::InhibitedByReverse);
    let _ = eng.on_gpio43_edge(false, 1_210);

    let mut ro_eng = MzdCoreEngine::new(
        EngineConfig {
            oem_policy: OemBusTxPolicy {
                bcm_live_tx: false,
                ..OemBusTxPolicy::default()
            },
            ..EngineConfig::default()
        },
        Arc::new(DualSourceReverse::new()),
    );
    let ssu_evs = link.handle_rx(
        VipMessage::new(MSG_SSU_CUSTOMISED, &[0x0f, 0x02, 0x02, 0x01, 0x03]),
        1_300,
    );
    let _ = ro_eng.on_bus_events(&ssu_evs, 1_300);
    assert_ne!(
        ro_eng.build_hello().verified_bcm_mask & VehicleSettingKey::WalkAwayLock.mask_bit(),
        0
    );
    let (ack_pol, out_pol) = ro_eng.handle_command(
        set_setting_cmd(VehicleSettingKey::WalkAwayLock, Bool(false)),
        1_310,
    );
    assert_eq!(ack_pol.status, AckStatus::DisabledByPolicy);
    assert!(out_pol.bus_tx.is_empty());
}

fn assert_pre_discovery_0134_hydration(link: &mut VipLinkState) {
    let mut pre_eng = new_eco_engine();
    let pre_134_off: [u8; 14] = [
        0xff, 0x1f, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
    ];
    let pre_134_evs = link.handle_rx(VipMessage::new(MSG_HEC_DISP_STATUS, &pre_134_off), 1_400);
    let pre_step = pre_eng.on_bus_events(&pre_134_evs, 1_400);
    assert!(!pre_step.broadcast_hello);
    assert!(pre_step
        .hal_events
        .iter()
        .all(|e| !matches!(e, HalEvent::VehicleSetting { .. })));
    assert_eq!(pre_eng.build_hello().verified_bcm_mask, 0);

    let golden_124: [u8; 16] = [
        0xff, 0x3f, 0x04, 0x02, 0x00, 0x02, 0x00, 0x00, 0x0e, 0x01, 0x01, 0x19, 0x03, 0x00, 0x01,
        0x00,
    ];
    let post_124_evs = link.handle_rx(VipMessage::new(MSG_HEC_DISP_CONFIG, &golden_124), 1_450);
    let post_step = pre_eng.on_bus_events(&post_124_evs, 1_450);
    assert!(post_step.broadcast_hello);
    assert!(post_step.hal_events.iter().any(|e| matches!(
        e,
        HalEvent::VehicleSetting {
            key_id: VehicleSettingKey::HudActive,
            value: Bool(false),
            ..
        }
    )));

    let mut no_hud_eng = new_eco_engine();
    let _ = no_hud_eng.on_bus_events(&pre_134_evs, 1_460);
    let mut no_hud_124 = golden_124;
    no_hud_124[9] = 0x00;
    let no_hud_evs = link.handle_rx(VipMessage::new(MSG_HEC_DISP_CONFIG, &no_hud_124), 1_470);
    let no_hud_step = no_hud_eng.on_bus_events(&no_hud_evs, 1_470);
    assert!(no_hud_step.hal_events.iter().all(|e| !matches!(
        e,
        HalEvent::VehicleSetting { key_id, .. } if key_id.is_hud()
    )));
    assert_eq!(
        no_hud_eng.build_hello().verified_bcm_mask & VehicleSettingKey::HudActive.mask_bit(),
        0
    );
}

#[test]
fn wave29_real_car_corpus_vehicle_settings_rx_interlocks_and_tx_wire_parity() {
    let mut eng = MzdCoreEngine::new(
        EngineConfig {
            bus_tx_wire_fmt: Some(format_hw_command_wire_hex),
            ..EngineConfig::default()
        },
        Arc::new(DualSourceReverse::new()),
    );
    let mut link = VipLinkState::new();
    assert_real_car_settings_corpus_discovery(&mut link, &mut eng);
    assert_hud_readbacks_and_tx_wire_parity(&mut link, &mut eng);
    assert_vehicle_settings_interlocks(&mut link, &mut eng);
    assert_pre_discovery_0134_hydration(&mut link);
}

fn assert_dcdc_0153_frame_decoding_and_fail_closed() -> ([u8; 13], [u8; 13], [u8; 13]) {
    let p_off: [u8; 13] = [
        0xff, 0x0f, 0x00, 0x00, 0x00, 0x00, 0x6b, 0x00, 0x00, 0x08, 0x00, 0x00, 0x1f,
    ];
    let f_off = DcdcControlFrame::decode(&p_off).expect("decode real-car 0x0153 #1");
    assert_eq!(f_off.forced_termination, Some(false));
    assert_eq!(f_off.dcdc_ctl_start, Some(false));
    assert_eq!(f_off.dir_cnnct_rly, Some(false));
    assert_eq!(f_off.rstrt_swtch_ctl, Some(false));
    assert_eq!(f_off.dcdc_out_u_rq, Some(107));
    assert_eq!(f_off.capa_dchrg_rq, Some(false));
    assert_eq!(f_off.dcdc_soc_chrg_over_u_rq, Some(31));

    let p_run1: [u8; 13] = [
        0xff, 0x0f, 0x00, 0x01, 0x01, 0x00, 0xaa, 0x00, 0x00, 0x08, 0x00, 0x00, 0x1f,
    ];
    let f_run1 = DcdcControlFrame::decode(&p_run1).expect("decode real-car 0x0153 #2");
    assert_eq!(f_run1.forced_termination, Some(false));
    assert_eq!(f_run1.dcdc_ctl_start, Some(true));
    assert_eq!(f_run1.dir_cnnct_rly, Some(true));
    assert_eq!(f_run1.rstrt_swtch_ctl, Some(false));
    assert_eq!(f_run1.dcdc_out_u_rq, Some(170));
    assert_eq!(f_run1.capa_dchrg_rq, Some(false));
    assert_eq!(f_run1.dcdc_soc_chrg_over_u_rq, Some(31));

    let p_run2: [u8; 13] = [
        0xff, 0x0f, 0x00, 0x01, 0x01, 0x00, 0xab, 0x00, 0x00, 0x08, 0x00, 0x00, 0x1f,
    ];
    let f_run2 = DcdcControlFrame::decode(&p_run2).expect("decode real-car 0x0153 #3");
    assert_eq!(f_run2.dcdc_ctl_start, Some(true));
    assert_eq!(f_run2.dir_cnnct_rly, Some(true));
    assert_eq!(f_run2.dcdc_out_u_rq, Some(171));
    assert_eq!(f_run2.dcdc_soc_chrg_over_u_rq, Some(31));

    let p_recov: [u8; 13] = [
        0xff, 0x0f, 0x00, 0x01, 0x00, 0x00, 0xa2, 0x00, 0x00, 0x08, 0x00, 0x00, 0x11,
    ];
    let f_recov = DcdcControlFrame::decode(&p_recov).expect("decode 12V recovery 0x0153");
    assert_eq!(f_recov.dcdc_ctl_start, Some(true));
    assert_eq!(f_recov.dir_cnnct_rly, Some(false));
    assert_eq!(f_recov.dcdc_out_u_rq, Some(162));
    assert_eq!(f_recov.dcdc_soc_chrg_over_u_rq, Some(17));

    assert_dcdc_0153_sparse_and_fail_closed();
    (p_off, p_run1, p_run2)
}

fn assert_dcdc_0153_sparse_and_fail_closed() {
    let f_sparse1 = DcdcControlFrame::decode(&[0x16, 0x01, 0x00, 0xa4]).expect("sparse 1B mask");
    assert_eq!(f_sparse1.dcdc_ctl_start, Some(true));
    assert_eq!(f_sparse1.dir_cnnct_rly, Some(false));
    assert_eq!(f_sparse1.dcdc_out_u_rq, Some(164));
    assert_eq!(f_sparse1.dcdc_soc_chrg_over_u_rq, None);

    let f_sparse2 = DcdcControlFrame::decode(&[0x80, 0x08, 0x11]).expect("sparse 2B mask");
    assert_eq!(f_sparse2.dcdc_soc_chrg_over_u_rq, Some(17));
    assert_eq!(f_sparse2.dcdc_out_u_rq, None);

    assert_eq!(DcdcControlFrame::decode(&[0x10, 0xff]), None);
    assert_eq!(DcdcControlFrame::decode(&[0x02, 0x02]), None);
    assert_eq!(DcdcControlFrame::decode(&[]), None);
    assert_eq!(DcdcControlFrame::decode(&[0x00]), None);
    assert_eq!(DcdcControlFrame::decode(&[0xff]), None);
    assert_eq!(
        DcdcControlFrame::decode(&[0xff, 0x0f, 0x00, 0x01, 0x01, 0x00, 0xaa]),
        None
    );
}

#[test]
fn wave30_dcdc_0153_real_car_corpus_replay_and_sparse_truncation() {
    let (p_off, p_run1, p_run2) = assert_dcdc_0153_frame_decoding_and_fail_closed();

    let mut link = VipLinkState::new();
    let mut eng = new_eco_engine();

    let evs1 = link.handle_rx(VipMessage::new(MSG_DCDC_CONTROL, &p_off), 1_000);
    let out1 = eng.on_bus_events(&evs1, 1_000);
    let e1 = find_eco(&out1.hal_events).expect("first 0x0153 emits immediately");
    assert_ne!(e1.valid_mask & (EEM_VALID_DCDC | EEM_VALID_REGEN_EQUIP), 0);
    assert_eq!(e1.dcdc_out_u_rq, 107);
    assert_eq!(e1.ieloop_equipped(), Some(true));
    assert!(out1.persistence.hw_prefs);

    let evs2 = link.handle_rx(VipMessage::new(MSG_DCDC_CONTROL, &p_run1), 1_040);
    let out2 = eng.on_bus_events(&evs2, 1_040);
    let e2 = find_eco(&out2.hal_events).expect("dcdc_flags edge emits immediately");
    assert_eq!(e2.dcdc_flags, DCDC_FLAG_CTL_START | DCDC_FLAG_DIR_CNNCT_RLY);
    assert_eq!(e2.dcdc_out_u_rq, 170);

    let evs3 = link.handle_rx(VipMessage::new(MSG_DCDC_CONTROL, &p_run2), 1_080);
    let out3 = eng.on_bus_events(&evs3, 1_080);
    assert!(find_eco(&out3.hal_events).is_none());
    let flush3 = eng.tick(1_240);
    let e3 = find_eco(&flush3.hal_events).expect("throttled dcdc_out_u_rq flushes at +200 ms");
    assert_eq!(e3.dcdc_out_u_rq, 171);

    let evs4 = link.handle_rx(
        VipMessage::new(MSG_REGEN_CONTROL, &[0x02, 0x02, 0x4a, 0x06, 0x00, 0x00]),
        1_300,
    );
    let out4 = eng.on_bus_events(&evs4, 1_300);
    let e4 = find_eco(&out4.hal_events).expect("0x0112 emits immediately");
    assert_ne!(e4.valid_mask & EEM_VALID_IELOOP_WARN, 0);
    assert_eq!(e4.regen_ctl_stat, 2);
    assert_eq!(e4.cap_soc_pct_warn, 0x4a);
}
