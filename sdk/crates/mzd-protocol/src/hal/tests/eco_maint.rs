// SPDX-License-Identifier: GPL-3.0-or-later
//! Unit tests for `EnergyEconomyEvent`, `MaintenanceEvent`, and `MaintenanceAction`.

use super::super::*;

#[test]
fn energy_economy_and_maintenance_event_roundtrip() {
    assert_eq!(GUEST_CAP_EXTENDED_TELEMETRY, 1 << 2);

    let eem = EnergyEconomyEvent {
        valid_mask: EEM_VALID_PULSES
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
            | EEM_VALID_OIL_DETERIOR,
        odo_pulse_total: 12_345,
        fuel_pulse_total: 6_789,
        cluster_avg_fuel_raw: 793,
        svd_fuel_rate_raw: 32_500,
        svd_fuel_ieloop_raw: 1_250,
        regen_power_iel_raw: 1_000,
        elec_load_iel_raw: 578,
        istop_flags: ISTOP_FLAG_READY | ISTOP_FLAG_PT_READY | ISTOP_FLAG_LAMP_GREEN,
        regen_bar_lvl: 6,
        cap_charge_bar_lvl: 2,
        cap_to_elec_active: 1,
        energy_flow_state: 4,
        cap_soc_level: 5,
        cap_soc_pct_warn: 78,
        siss_status: 1,
        siss_engine_state: 3,
        cyl_state: 2,
        dist_unit_cfg: 2,
        fuel_unit_cfg: 1,
        regen_type: 1,
        bisg_type: 0,
        fuel_type: 1,
        oil_deteriorate_lvl: 9,
        trip_reset_sync_mode: 1,
        dcdc_flags: DCDC_FLAG_CTL_START | DCDC_FLAG_DIR_CNNCT_RLY,
        dcdc_out_u_rq: 170,
        dcdc_soc_chrg_over_u_rq: 31,
        regen_ctl_stat: 2,
    };
    let eem_ev = HalEvent::EnergyEconomy(eem);
    assert!(eem_ev.requires_extended_telemetry());
    let eem_wire = HalFrame::Event(eem_ev.clone()).encode().unwrap();
    assert_eq!(eem_wire.len(), MZD_HAL_HDR_SIZE + 48);
    // Verify trailing _reserved[4] (bytes 44..48 of payload) remain zero-filled.
    assert_eq!(&eem_wire[MZD_HAL_HDR_SIZE + 44..], &[0, 0, 0, 0]);
    assert_eq!(
        HalFrame::decode(&eem_wire).unwrap(),
        HalFrame::Event(eem_ev)
    );

    let maint = MaintenanceEvent {
        valid_mask: MAINT_VALID_OIL_DTR_PCT
            | MAINT_VALID_OIL_DTR_WARN
            | MAINT_VALID_OIL_DTR_ACTIVE
            | MAINT_VALID_OIL_DTR_RESET_ECHO
            | MAINT_VALID_OIL_LEVEL_MONITOR
            | MAINT_VALID_OIL_LEVEL_SENS_WARN
            | MAINT_VALID_MAINT_WRENCH
            | MAINT_VALID_FUEL_TYPE
            | MAINT_VALID_OLS_VARIANT,
        oil_deterioration_pct: 80,
        oil_deterioration_warn: 0,
        oil_deterioration_active: 1,
        oil_deterioration_reset_echo: 0,
        oil_level_monitor: 4,
        oil_level_sens_warn: 0,
        maint_wrench_active: 1,
        fuel_type: 1,
        ols_variant: 2,
    };
    let maint_ev = HalEvent::Maintenance(maint);
    assert!(maint_ev.requires_extended_telemetry());
    assert!(!HalEvent::DoorUnlockWake.requires_extended_telemetry());
    let maint_wire = HalFrame::Event(maint_ev.clone()).encode().unwrap();
    assert_eq!(maint_wire.len(), MZD_HAL_HDR_SIZE + 24);
    assert_eq!(
        HalFrame::decode(&maint_wire).unwrap(),
        HalFrame::Event(maint_ev)
    );

    let act = MaintenanceAction {
        action: MAINT_ACTION_SET_SCHEDULED_DIST,
        value_u8: 0,
        distance_u32: 12_000,
    };
    let act_frame = HalFrame::Command {
        id: 91,
        want_ack: true,
        cmd: HalCommand::MaintenanceAction(act),
    };
    let act_wire = act_frame.encode().unwrap();
    assert_eq!(act_wire.len(), MZD_HAL_HDR_SIZE + 8);
    assert_eq!(HalFrame::decode(&act_wire).unwrap(), act_frame);
}

#[test]
fn maintenance_action_validate_and_extended_truncation() {
    // Single-source `MaintenanceAction::validate()` bounds coverage:
    assert_eq!(
        MaintenanceAction::set_scheduled_dist(MAINT_SCHED_DIST_MAX).validate(),
        Ok(MaintenanceActionKind::SetScheduledDist)
    );
    assert!(
        MaintenanceAction::set_scheduled_dist(MAINT_SCHED_DIST_MAX + 1)
            .validate()
            .is_err()
    );
    for action in [
        MAINT_ACTION_RESET_SCHEDULED_MAINT,
        MAINT_ACTION_RESET_TIRE_ROTATION,
        MAINT_ACTION_RESET_OIL_CHANGE,
        MAINT_ACTION_RESET_AVG_FUEL,
    ] {
        assert!(MaintenanceAction {
            action,
            value_u8: 0,
            distance_u32: 0,
        }
        .validate()
        .is_ok());
        assert!(MaintenanceAction {
            action,
            value_u8: 1,
            distance_u32: 0,
        }
        .validate()
        .is_ok());
        assert!(MaintenanceAction {
            action,
            value_u8: 2,
            distance_u32: 0,
        }
        .validate()
        .is_err());
    }
    let period_cases = [
        (MAINT_ACTION_SET_SCHEDULED_PERIOD, 31, false),
        (MAINT_ACTION_SET_SCHEDULED_PERIOD, 67, true),
        (MAINT_ACTION_SET_SCHEDULED_PERIOD, 68, false),
        (MAINT_ACTION_SET_OIL_MONITOR_MODE, 2, true),
        (MAINT_ACTION_SET_OIL_MONITOR_MODE, 3, false),
        (9, 0, false),
    ];
    for (action, value_u8, expect_ok) in period_cases {
        let res = MaintenanceAction {
            action,
            value_u8,
            distance_u32: 0,
        }
        .validate();
        assert_eq!(res.is_ok(), expect_ok, "action={action} v={value_u8}");
    }

    // Truncated payloads fail closed.
    for (op, flags, bad_len) in [
        (HalOpcode::EvtKeylessAndDriver, HalFlags::EVENT, 19u32),
        (HalOpcode::EvtBodyLightingWipers, HalFlags::EVENT, 23u32),
        (HalOpcode::EvtSafetyAndAdas, HalFlags::EVENT, 31u32),
        (HalOpcode::EvtEnergyEconomy, HalFlags::EVENT, 47u32),
        (HalOpcode::EvtMaintenance, HalFlags::EVENT, 23u32),
        (HalOpcode::EvtVehicleClock, HalFlags::EVENT, 15u32),
        (HalOpcode::CmdMaintenanceAction, HalFlags::CMD, 7u32),
    ] {
        let mut bad = Vec::new();
        bad.extend_from_slice(&MzdHalHdr::new(op as u16, flags, 0, 1, bad_len).to_le_bytes());
        bad.resize(MZD_HAL_HDR_SIZE + bad_len as usize, 0);
        assert!(matches!(
            HalFrame::decode(&bad),
            Err(ProtocolError::Truncated)
        ));
    }
}

#[test]
fn energy_economy_dcdc_unvalidated_and_equipment_rules() {
    let empty = EnergyEconomyEvent::default();
    assert!(empty.is_empty());
    assert!(!empty.dcdc_valid());
    assert_eq!(empty.dcdc_ctl_start(), None);
    assert_eq!(empty.dcdc_direct_connect_relay(), None);
    assert_eq!(empty.dcdc_forced_termination(), None);
    assert!(!empty.dcdc_charging_12v_recovery());
    assert_eq!(empty.ieloop_equipped(), None);
    assert_eq!(empty.istop_equipped(), None);

    // Even with non-zero raw fields, helpers remain gated on their respective valid_mask bits.
    let unvalidated = EnergyEconomyEvent {
        regen_type: 2,
        fuel_type: 10,
        dcdc_flags: DCDC_FLAG_CTL_START | DCDC_FLAG_DIR_CNNCT_RLY | DCDC_FLAG_FORCED_TERM,
        dcdc_out_u_rq: 170,
        dcdc_soc_chrg_over_u_rq: 17,
        ..EnergyEconomyEvent::default()
    };
    assert!(!unvalidated.dcdc_valid());
    assert_eq!(unvalidated.dcdc_ctl_start(), None);
    assert_eq!(unvalidated.dcdc_direct_connect_relay(), None);
    assert_eq!(unvalidated.dcdc_forced_termination(), None);
    assert!(!unvalidated.dcdc_charging_12v_recovery());
    assert_eq!(unvalidated.ieloop_equipped(), None);
    assert_eq!(unvalidated.istop_equipped(), None);
}

#[test]
fn energy_economy_dcdc_bypass_and_sim_inject_roundtrip() {
    // US i-ELOOP (regen_type=2), non-i-stop (fuel_type=1), 12V recovery cap (over_u=17).
    let us_ieloop = EnergyEconomyEvent {
        valid_mask: EEM_VALID_DCDC
            | EEM_VALID_REGEN_EQUIP
            | EEM_VALID_FUEL_EQUIP
            | EEM_VALID_EQUIP_FLAGS
            | EEM_VALID_IELOOP_WARN,
        regen_type: 2,
        fuel_type: 1,
        dcdc_flags: DCDC_FLAG_CTL_START,
        dcdc_out_u_rq: 162,
        dcdc_soc_chrg_over_u_rq: 17,
        regen_ctl_stat: 2,
        ..EnergyEconomyEvent::default()
    };
    assert!(us_ieloop.dcdc_valid());
    assert_eq!(us_ieloop.dcdc_ctl_start(), Some(true));
    assert_eq!(us_ieloop.dcdc_direct_connect_relay(), Some(false));
    assert_eq!(us_ieloop.dcdc_forced_termination(), Some(false));
    assert!(us_ieloop.dcdc_charging_12v_recovery());
    assert_eq!(us_ieloop.ieloop_equipped(), Some(true));
    assert_eq!(us_ieloop.istop_equipped(), Some(false));

    // Factory OEM energy-economy equipment rule: i-ELOOP iff regen_type == 2;
    // i-stop iff fuel_type in {10, 11}.
    for (regen_type, fuel_type, expect_ieloop, expect_istop) in
        [(0u8, 10u8, false, true), (1, 11, false, true)]
    {
        let ev = EnergyEconomyEvent {
            valid_mask: EEM_VALID_REGEN_EQUIP | EEM_VALID_FUEL_EQUIP | EEM_VALID_EQUIP_FLAGS,
            regen_type,
            fuel_type,
            ..EnergyEconomyEvent::default()
        };
        assert_eq!(ev.ieloop_equipped(), Some(expect_ieloop));
        assert_eq!(ev.istop_equipped(), Some(expect_istop));
    }

    // Direct-connect bypass relay closed + full 25V regen unlocked (over_u=31).
    let bypass = EnergyEconomyEvent {
        valid_mask: EEM_VALID_DCDC,
        dcdc_flags: DCDC_FLAG_CTL_START | DCDC_FLAG_DIR_CNNCT_RLY | DCDC_FLAG_FORCED_TERM,
        dcdc_out_u_rq: 171,
        dcdc_soc_chrg_over_u_rq: 31,
        ..EnergyEconomyEvent::default()
    };
    assert_eq!(bypass.dcdc_direct_connect_relay(), Some(true));
    assert_eq!(bypass.dcdc_forced_termination(), Some(true));
    assert!(!bypass.dcdc_charging_12v_recovery());

    // SimInject::EnergyEconomy (kind 15) wire round-trip (4 B header + 48 B payload).
    let sim_frame = HalFrame::Command {
        id: 77,
        want_ack: true,
        cmd: HalCommand::SimInject(SimInject::EnergyEconomy(us_ieloop)),
    };
    let wire = sim_frame.encode().unwrap();
    assert_eq!(wire.len(), MZD_HAL_HDR_SIZE + 4 + 48);
    assert_eq!(wire[MZD_HAL_HDR_SIZE], 15);
    assert_eq!(HalFrame::decode(&wire).unwrap(), sim_frame);
}

#[test]
fn energy_economy_units_mpg_and_cap_bars() {
    let empty = EnergyEconomyEvent::default();
    assert_eq!(empty.fuel_unit(None), FuelEconomyUnit::LPer100Km);
    assert_eq!(empty.fuel_unit(Some(true)), FuelEconomyUnit::MpgUs);
    assert_eq!(empty.cluster_avg_fuel_l_per_100km_x100(), None);
    assert_eq!(empty.cluster_avg_fuel_us_mpg_x10(), None);
    assert_eq!(empty.cap_charge_bars(), None);
    assert_eq!(empty.cap_soc_pct(), None);

    // Cluster fuel unit selection (MpgUs vs KmPerL vs LPer100Km) & override.
    let jp_metric = EnergyEconomyEvent {
        valid_mask: EEM_VALID_UNITS,
        dist_unit_cfg: 1,
        fuel_unit_cfg: 2,
        ..EnergyEconomyEvent::default()
    };
    assert_eq!(jp_metric.fuel_unit(None), FuelEconomyUnit::KmPerL);
    assert_eq!(jp_metric.fuel_unit(Some(true)), FuelEconomyUnit::MpgUs);

    let us_imperial = EnergyEconomyEvent {
        valid_mask: EEM_VALID_UNITS,
        dist_unit_cfg: 2,
        fuel_unit_cfg: 2,
        ..EnergyEconomyEvent::default()
    };
    assert_eq!(us_imperial.fuel_unit(None), FuelEconomyUnit::MpgUs);
    assert_eq!(us_imperial.fuel_unit(Some(false)), FuelEconomyUnit::KmPerL);

    // Cluster avg fuel L/100km & exact 0.1 US MPG conversion + clamp + div-by-zero safety.
    for (raw, expected_l100, expected_mpg_x10) in [
        (0u16, Some(0), Some(999)),
        (235, Some(235), Some(999)),
        (236, Some(236), Some(997)),
        (793, Some(793), Some(297)),
        (16_100, Some(16_100), Some(15)),
        (16_101, None, None),
        (0xFFFD, None, None),
        (0xFFFF, None, None),
    ] {
        let ev = EnergyEconomyEvent {
            valid_mask: EEM_VALID_CLUSTER_AVG,
            cluster_avg_fuel_raw: raw,
            ..EnergyEconomyEvent::default()
        };
        assert_eq!(ev.cluster_avg_fuel_l_per_100km_x100(), expected_l100);
        assert_eq!(ev.cluster_avg_fuel_us_mpg_x10(), expected_mpg_x10);
    }

    // Capacitor bars: 0x0147 (0..=6) takes precedence over 0x0179 (1..=6; 0/7/8 -> None).
    let bars_0147 = EnergyEconomyEvent {
        valid_mask: EEM_VALID_IELOOP_BARS | EEM_VALID_IELOOP_FLOW,
        cap_charge_bar_lvl: 4,
        cap_soc_level: 0,
        ..EnergyEconomyEvent::default()
    };
    assert_eq!(bars_0147.cap_charge_bars(), Some(4));
    for (soc, expect) in [
        (0u8, None),
        (1, Some(1)),
        (6, Some(6)),
        (7, None),
        (8, None),
    ] {
        let ev = EnergyEconomyEvent {
            valid_mask: EEM_VALID_IELOOP_FLOW,
            cap_soc_level: soc,
            ..EnergyEconomyEvent::default()
        };
        assert_eq!(ev.cap_charge_bars(), expect);
    }
}

#[test]
fn energy_economy_watts_and_regen_active_precedence() {
    let empty = EnergyEconomyEvent::default();
    assert_eq!(empty.regen_watts(), None);
    assert_eq!(empty.elec_load_watts(), None);
    assert!(!empty.is_regen_active());

    // Capacitor SOC % (0..=100; 0xFF SNA -> None) and live Watts (0xFFFF SNA -> None).
    assert_eq!(
        EnergyEconomyEvent {
            valid_mask: EEM_VALID_IELOOP_WARN,
            cap_soc_pct_warn: 82,
            ..EnergyEconomyEvent::default()
        }
        .cap_soc_pct(),
        Some(82)
    );
    assert_eq!(
        EnergyEconomyEvent {
            valid_mask: EEM_VALID_IELOOP_WARN,
            cap_soc_pct_warn: 0xFF,
            ..EnergyEconomyEvent::default()
        }
        .cap_soc_pct(),
        None
    );

    let live_w = EnergyEconomyEvent {
        valid_mask: EEM_VALID_IELOOP_TOTALS,
        regen_power_iel_raw: 1_850,
        elec_load_iel_raw: 420,
        ..EnergyEconomyEvent::default()
    };
    assert_eq!(live_w.regen_watts(), Some(1_850));
    assert_eq!(live_w.elec_load_watts(), Some(420));
    assert!(live_w.is_regen_active());

    let sna_w = EnergyEconomyEvent {
        valid_mask: EEM_VALID_IELOOP_TOTALS,
        regen_power_iel_raw: 0xFFFF,
        elec_load_iel_raw: 0xFFFF,
        ..EnergyEconomyEvent::default()
    };
    assert_eq!(sna_w.regen_watts(), None);
    assert_eq!(sna_w.elec_load_watts(), None);

    // Live 0x0149 == 0 W overrides stale latched 0x0147 regen_bar_lvl=6.
    let stale_bar = EnergyEconomyEvent {
        valid_mask: EEM_VALID_IELOOP_TOTALS | EEM_VALID_IELOOP_BARS | EEM_VALID_IELOOP_WARN,
        regen_power_iel_raw: 0,
        regen_bar_lvl: 6,
        regen_ctl_stat: 2,
        ..EnergyEconomyEvent::default()
    };
    assert!(!stale_bar.is_regen_active());

    // Fallback to 0x0147 or 0x0112 when 0x0149 is absent or SNA (`regen_bar_lvl == 0` must NOT
    // shadow `0x0112` `regen_ctl_stat == 2`, and out-of-range SNA `regen_bar_lvl` must be false).
    assert!(EnergyEconomyEvent {
        valid_mask: EEM_VALID_IELOOP_TOTALS | EEM_VALID_IELOOP_BARS,
        regen_power_iel_raw: 0xFFFF,
        regen_bar_lvl: 3,
        ..EnergyEconomyEvent::default()
    }
    .is_regen_active());
    assert!(EnergyEconomyEvent {
        valid_mask: EEM_VALID_IELOOP_BARS | EEM_VALID_IELOOP_WARN,
        regen_bar_lvl: 0,
        regen_ctl_stat: 2,
        ..EnergyEconomyEvent::default()
    }
    .is_regen_active());
    assert!(EnergyEconomyEvent {
        valid_mask: EEM_VALID_IELOOP_TOTALS | EEM_VALID_IELOOP_BARS | EEM_VALID_IELOOP_WARN,
        regen_power_iel_raw: 0xFFFF,
        regen_bar_lvl: 0,
        regen_ctl_stat: 2,
        ..EnergyEconomyEvent::default()
    }
    .is_regen_active());
    for bad_bar in [11u8, 0x0F, 0xFF] {
        assert!(!EnergyEconomyEvent {
            valid_mask: EEM_VALID_IELOOP_BARS,
            regen_bar_lvl: bad_bar,
            ..EnergyEconomyEvent::default()
        }
        .is_regen_active());
    }
    assert!(EnergyEconomyEvent {
        valid_mask: EEM_VALID_IELOOP_WARN,
        regen_ctl_stat: 2,
        ..EnergyEconomyEvent::default()
    }
    .is_regen_active());
    assert!(!EnergyEconomyEvent {
        valid_mask: EEM_VALID_IELOOP_WARN,
        regen_ctl_stat: 1,
        ..EnergyEconomyEvent::default()
    }
    .is_regen_active());
}

#[test]
fn maintenance_action_period_encoder_exhaustive_bounds() {
    // Exhaustive day-to-period checks across negative, 0..=30, 31..=1080, overflow & None.
    let cases = [
        (None, MAINT_SCHED_PERIOD_INACTIVE),
        (Some(i32::MIN), 0),
        (Some(-1), 0),
        (Some(0), 0),
        (Some(1), 1),
        (Some(30), 30),
        (Some(31), 32),
        (Some(60), 32),
        (Some(61), 33),
        (Some(1_050), 65),
        (Some(1_051), 66),
        (Some(1_080), 66),
        (Some(1_081), MAINT_SCHED_PERIOD_INACTIVE),
        (Some(i32::MAX), MAINT_SCHED_PERIOD_INACTIVE),
    ];
    for (days, expected) in cases {
        assert_eq!(
            MaintenanceAction::encode_scheduled_period_days(days),
            expected,
            "days={days:?}"
        );
    }
    for d in -5..=1_100 {
        let enc = MaintenanceAction::encode_scheduled_period_days(Some(d));
        assert_ne!(enc, 31, "days={d} must never encode invalid wire value 31");
        assert!(
            MaintenanceAction::set_scheduled_period_days(Some(d))
                .validate()
                .is_ok(),
            "days={d} encoded {enc} failed validate()"
        );
    }
}

#[test]
fn maintenance_action_typed_constructors_validate() {
    // Every typed constructor must pass validate() with exact wire fields.
    let cases = [
        (
            MaintenanceAction::poll_engine_conf(),
            MaintenanceActionKind::PollEngineConf,
            0,
            0,
        ),
        (
            MaintenanceAction::reset_oil_deterioration(),
            MaintenanceActionKind::ResetOilDeterioration,
            0,
            0,
        ),
        (
            MaintenanceAction::clear_scheduled_dist(),
            MaintenanceActionKind::SetScheduledDist,
            0,
            MAINT_SCHED_DIST_MAX,
        ),
        (
            MaintenanceAction::clear_scheduled_period(),
            MaintenanceActionKind::SetScheduledPeriod,
            MAINT_SCHED_PERIOD_INACTIVE,
            0,
        ),
        (
            MaintenanceAction::set_scheduled_period_days(None),
            MaintenanceActionKind::SetScheduledPeriod,
            MAINT_SCHED_PERIOD_INACTIVE,
            0,
        ),
        (
            MaintenanceAction::clear_scheduled_maint(),
            MaintenanceActionKind::ResetScheduledMaint,
            0,
            0,
        ),
        (
            MaintenanceAction::set_scheduled_maint_due(),
            MaintenanceActionKind::ResetScheduledMaint,
            1,
            0,
        ),
        (
            MaintenanceAction::clear_tire_rotation(),
            MaintenanceActionKind::ResetTireRotation,
            0,
            0,
        ),
        (
            MaintenanceAction::set_tire_rotation_due(),
            MaintenanceActionKind::ResetTireRotation,
            1,
            0,
        ),
        (
            MaintenanceAction::clear_oil_change(),
            MaintenanceActionKind::ResetOilChange,
            0,
            0,
        ),
        (
            MaintenanceAction::set_oil_change_due(),
            MaintenanceActionKind::ResetOilChange,
            1,
            0,
        ),
        (
            MaintenanceAction::reset_avg_fuel(),
            MaintenanceActionKind::ResetAvgFuel,
            1,
            0,
        ),
        (
            MaintenanceAction::set_oil_monitor_fixed(),
            MaintenanceActionKind::SetOilMonitorMode,
            1,
            0,
        ),
        (
            MaintenanceAction::set_oil_monitor_flexible(),
            MaintenanceActionKind::SetOilMonitorMode,
            2,
            0,
        ),
    ];
    for (act, expected_kind, expected_v, expected_d) in cases {
        assert_eq!(act.validate(), Ok(expected_kind));
        assert_eq!(act.value_u8, expected_v);
        assert_eq!(act.distance_u32, expected_d);
    }
}

#[test]
fn maintenance_event_helpers_enforce_valid_bits_and_sna() {
    let mut m = MaintenanceEvent::default();
    assert_eq!(m.oil_life_pct(), None);
    assert!(!m.is_oil_warning_active());
    assert!(!m.is_wrench_active());

    // oil_deterioration_pct == 0xFF (SNA) or > 100 rejected even with valid bit set.
    m.valid_mask = MAINT_VALID_OIL_DTR_PCT;
    m.oil_deterioration_pct = 0xFF;
    assert_eq!(m.oil_life_pct(), None);
    m.oil_deterioration_pct = 101;
    assert_eq!(m.oil_life_pct(), None);

    // 100 = fresh oil, 0 = oil change due.
    m.oil_deterioration_pct = 100;
    assert_eq!(m.oil_life_pct(), Some(100));
    m.oil_deterioration_pct = 0;
    assert_eq!(m.oil_life_pct(), Some(0));

    // Warning / wrench strictly gated by valid bits.
    m.oil_deterioration_warn = 1;
    m.maint_wrench_active = 1;
    assert!(!m.is_oil_warning_active());
    assert!(!m.is_wrench_active());
    m.valid_mask |= MAINT_VALID_OIL_DTR_WARN | MAINT_VALID_MAINT_WRENCH;
    assert!(m.is_oil_warning_active());
    assert!(m.is_wrench_active());
}

#[test]
fn energy_economy_km_per_l_helper_matches_factory_formula_and_clamp() {
    let mut e = EnergyEconomyEvent::default();
    assert_eq!(e.cluster_avg_fuel_km_per_l_x10(), None);

    e.valid_mask = EEM_VALID_CLUSTER_AVG;
    // <= 166 clamps to 60.0 km/L (600) with div-by-zero protection.
    for raw in [0u16, 1, 100, 166] {
        e.cluster_avg_fuel_raw = raw;
        assert_eq!(e.cluster_avg_fuel_km_per_l_x10(), Some(600), "raw={raw}");
    }
    // Strictly monotonic across boundary: 167 -> 59.9 km/L (599).
    e.cluster_avg_fuel_raw = 167;
    assert_eq!(e.cluster_avg_fuel_km_per_l_x10(), Some(599));
    // Real-car sample: 7.93 L/100km -> 12.6 km/L (126).
    e.cluster_avg_fuel_raw = 793;
    assert_eq!(e.cluster_avg_fuel_km_per_l_x10(), Some(126));
    // Upper bound 161.00 L/100km -> 0.6 km/L (6).
    e.cluster_avg_fuel_raw = 16_100;
    assert_eq!(e.cluster_avg_fuel_km_per_l_x10(), Some(6));
    // Over-range & SNA return None.
    for raw in [16_101u16, 0xFFFD, 0xFFFF] {
        e.cluster_avg_fuel_raw = raw;
        assert_eq!(e.cluster_avg_fuel_km_per_l_x10(), None, "raw={raw}");
    }
}

#[test]
fn energy_economy_merge_from_preserves_dcdc_flags_on_ff_sentinel() {
    // Fresh state with sentinel 0xFF initializes dcdc_flags to 0 (never leaking 0xFF).
    let mut fresh = EnergyEconomyEvent::default();
    fresh.merge_from(&EnergyEconomyEvent {
        valid_mask: EEM_VALID_DCDC,
        dcdc_flags: 0xFF,
        dcdc_out_u_rq: 145,
        dcdc_soc_chrg_over_u_rq: 17,
        ..EnergyEconomyEvent::default()
    });
    assert_eq!(fresh.dcdc_flags, 0);
    assert_eq!(fresh.dcdc_out_u_rq, 145);
    assert_eq!(fresh.dcdc_soc_chrg_over_u_rq, 17);

    // Existing DCDC_FLAG_CTL_START stays intact across sparse voltage-only merge (dcdc_flags=0xFF).
    let mut live = EnergyEconomyEvent {
        valid_mask: EEM_VALID_DCDC,
        dcdc_flags: DCDC_FLAG_CTL_START,
        dcdc_out_u_rq: 160,
        dcdc_soc_chrg_over_u_rq: 31,
        ..EnergyEconomyEvent::default()
    };
    live.merge_from(&EnergyEconomyEvent {
        valid_mask: EEM_VALID_DCDC,
        dcdc_flags: 0xFF,
        dcdc_out_u_rq: 0,
        dcdc_soc_chrg_over_u_rq: 17,
        ..EnergyEconomyEvent::default()
    });
    assert_eq!(live.dcdc_flags, DCDC_FLAG_CTL_START);
    assert_eq!(live.dcdc_out_u_rq, 160);
    assert_eq!(live.dcdc_soc_chrg_over_u_rq, 17);

    // Explicit dcdc_flags = 0 clears DCDC_FLAG_CTL_START cleanly.
    live.merge_from(&EnergyEconomyEvent {
        valid_mask: EEM_VALID_DCDC,
        dcdc_flags: 0,
        dcdc_out_u_rq: 0,
        dcdc_soc_chrg_over_u_rq: 0,
        ..EnergyEconomyEvent::default()
    });
    assert_eq!(live.dcdc_flags, 0);
    assert_eq!(live.dcdc_out_u_rq, 160);
    assert_eq!(live.dcdc_soc_chrg_over_u_rq, 17);
}
