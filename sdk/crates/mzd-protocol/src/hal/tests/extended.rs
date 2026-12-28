// SPDX-License-Identifier: GPL-3.0-or-later
//! Unit tests for extended HAL telemetry frames (keyless, body, safety, clock, capabilities,
//! parking sensors, vehicle dynamics, HUD status, and vehicle warnings).

use super::super::*;

#[test]
fn keyless_driver_event_merge_and_roundtrip() {
    let mut kd = KeylessDriverEvent::default();
    assert!(kd.is_empty());
    assert_eq!(kd.engine_start_key, KEYLESS_START_KEY_UNSEEN);
    assert_eq!(kd.driver_id(), None);
    assert!(!kd.is_key_green());
    assert!(!kd.is_key_battery_low());
    assert!(!kd.is_key_not_found());

    kd.merge_from(&KeylessDriverEvent {
        valid_mask: KEYLESS_VALID_STATUS,
        transmitter_no: 2,
        door_lock_state: 1,
        key_flags: KEY_FLAG_GREEN | KEY_FLAG_BATTERY_LOW,
        lamp_key_red: 1,
        escl_display: 3,
        ..KeylessDriverEvent::default()
    });
    assert_eq!(kd.engine_start_key, KEYLESS_START_KEY_UNSEEN);
    assert_eq!(kd.driver_id(), None);
    assert!(kd.is_key_green());
    assert!(kd.is_key_battery_low());
    assert!(!kd.is_key_not_found());

    kd.merge_from(&KeylessDriverEvent {
        valid_mask: KEYLESS_VALID_START_KEY,
        engine_start_key: 3,
        ..KeylessDriverEvent::default()
    });
    assert_eq!(kd.driver_id(), Some(3));
    assert!(kd.is_key_green());

    // > 5 clamps to 0 (Unknown) per factory engine-start key rule.
    let mut kd_clamp = kd;
    kd_clamp.merge_from(&KeylessDriverEvent {
        valid_mask: KEYLESS_VALID_START_KEY,
        engine_start_key: 7,
        ..KeylessDriverEvent::default()
    });
    assert_eq!(kd_clamp.engine_start_key, 0);
    assert_eq!(kd_clamp.driver_id(), None);

    let kd_ev = HalEvent::KeylessAndDriver(kd);
    assert!(kd_ev.requires_extended_telemetry());
    let kd_wire = HalFrame::Event(kd_ev.clone()).encode().unwrap();
    assert_eq!(kd_wire.len(), MZD_HAL_HDR_SIZE + 20);
    assert_eq!(HalFrame::decode(&kd_wire).unwrap(), HalFrame::Event(kd_ev));

    let sim = HalFrame::Command {
        id: 99,
        want_ack: true,
        cmd: HalCommand::SimInject(SimInject::KeylessAndDriver(kd)),
    };
    let sim_wire = sim.encode().unwrap();
    assert_eq!(HalFrame::decode(&sim_wire).unwrap(), sim);
}

#[test]
fn body_lighting_wipers_event_merge_and_roundtrip() {
    let mut body = BodyLightingWipersEvent::default();
    assert!(!body.any_door_ajar());
    assert!(!body.is_high_beam());
    assert!(!body.is_hazard_active());
    assert!(!body.is_brake_lamp_on());
    assert!(!body.is_front_wiper_active());

    body.merge_from(&BodyLightingWipersEvent {
        valid_mask: BODY_VALID_DOORS,
        doors_ajar_mask: DOOR_AJAR_PASSENGER | DOOR_AJAR_REAR_LEFT,
        ..BodyLightingWipersEvent::default()
    });
    assert!(body.any_door_ajar());
    assert!(!body.driver_door_ajar());
    assert!(body.passenger_door_ajar());
    assert!(body.rear_left_door_ajar());
    assert!(!body.rear_right_door_ajar());

    body.merge_from(&BodyLightingWipersEvent {
        valid_mask: BODY_VALID_LIGHTS_WIPERS,
        turn_hazard_mask: TURN_HAZARD_LEFT,
        exterior_lamp_mask: EXT_LAMP_PARK | EXT_LAMP_HIGH_BEAM | EXT_LAMP_FRONT_FOG,
        headlight_mode: 3,
        rls_headlight_req: 3,
        front_wiper_state: 1,
        washer_fluid_level: 0,
        brake_fluid_level: 0,
        ..BodyLightingWipersEvent::default()
    });
    body.merge_from(&BodyLightingWipersEvent {
        valid_mask: BODY_VALID_STOP_HAZARD,
        turn_hazard_mask: TURN_HAZARD_HAZARD,
        exterior_lamp_mask: EXT_LAMP_STOP,
        ..BodyLightingWipersEvent::default()
    });
    body.merge_from(&BodyLightingWipersEvent {
        valid_mask: BODY_VALID_FBCM,
        exterior_lamp_mask: EXT_LAMP_HEADLIGHT_FAULT,
        rear_wiper_active: 1,
        oil_pressure_warn: 0,
        ..BodyLightingWipersEvent::default()
    });
    assert!(body.passenger_door_ajar());
    assert!(body.is_high_beam());
    assert!(body.is_hazard_active());
    assert!(body.is_brake_lamp_on());
    assert!(body.is_front_wiper_active());
    assert_eq!(body.turn_hazard_mask, TURN_HAZARD_LEFT | TURN_HAZARD_HAZARD);
    assert_eq!(
        body.exterior_lamp_mask,
        EXT_LAMP_PARK
            | EXT_LAMP_HIGH_BEAM
            | EXT_LAMP_FRONT_FOG
            | EXT_LAMP_STOP
            | EXT_LAMP_HEADLIGHT_FAULT
    );

    let body_ev = HalEvent::BodyLightingWipers(body);
    assert!(body_ev.requires_extended_telemetry());
    let body_wire = HalFrame::Event(body_ev.clone()).encode().unwrap();
    assert_eq!(body_wire.len(), MZD_HAL_HDR_SIZE + 24);
    assert_eq!(
        HalFrame::decode(&body_wire).unwrap(),
        HalFrame::Event(body_ev)
    );

    let sim = HalFrame::Command {
        id: 99,
        want_ack: true,
        cmd: HalCommand::SimInject(SimInject::BodyLightingWipers(body)),
    };
    let sim_wire = sim.encode().unwrap();
    assert_eq!(HalFrame::decode(&sim_wire).unwrap(), sim);
}

#[test]
fn body_lighting_wipers_rear_fog_no_latch_regression() {
    // Regression: stateless merge_from() never creates a one-way EXT_LAMP_REAR_FOG latch
    // when BODY_VALID_LIGHTS_WIPERS is already present (dual-source 0x0101||0x0122
    // coalescing lives in stateful Layer 1 MzdCoreEngine).
    let mut no_latch = BodyLightingWipersEvent {
        valid_mask: BODY_VALID_LIGHTS_WIPERS,
        ..BodyLightingWipersEvent::default()
    };
    no_latch.merge_from(&BodyLightingWipersEvent {
        valid_mask: BODY_VALID_DOORS,
        doors_ajar_mask: DOOR_AJAR_DRIVER,
        exterior_lamp_mask: EXT_LAMP_REAR_FOG,
        ..BodyLightingWipersEvent::default()
    });
    assert_eq!(no_latch.exterior_lamp_mask & EXT_LAMP_REAR_FOG, 0);
    assert!(no_latch.driver_door_ajar());

    // Before BODY_VALID_LIGHTS_WIPERS arrives, BODY_VALID_DOORS sets and clears rear fog cleanly.
    let mut doors_first = BodyLightingWipersEvent::default();
    doors_first.merge_from(&BodyLightingWipersEvent {
        valid_mask: BODY_VALID_DOORS,
        exterior_lamp_mask: EXT_LAMP_REAR_FOG,
        ..BodyLightingWipersEvent::default()
    });
    assert_ne!(doors_first.exterior_lamp_mask & EXT_LAMP_REAR_FOG, 0);
    doors_first.merge_from(&BodyLightingWipersEvent {
        valid_mask: BODY_VALID_DOORS,
        exterior_lamp_mask: 0,
        ..BodyLightingWipersEvent::default()
    });
    assert_eq!(doors_first.exterior_lamp_mask & EXT_LAMP_REAR_FOG, 0);
}

#[test]
fn safety_adas_event_merge_roundtrip_and_sim_inject() {
    let mut safety = SafetyAdasEvent::default();
    assert_eq!(safety.driver_seatbelt_buckled(), None);
    assert_eq!(safety.passenger_seatbelt_buckled(), None);
    assert!(!safety.is_tpms_warning());
    assert!(!safety.is_bsm_left_alert());
    assert!(!safety.is_bsm_right_alert());
    assert!(!safety.is_airbag_warning());

    safety.merge_from(&SafetyAdasEvent {
        valid_mask: SAFETY_VALID_RCM,
        occupant_flags: OCCUPANT_BUCKLE_DRIVER | OCCUPANT_AIRBAG_WARN,
        rcm_ril_req: 1,
        ocs_status: 1,
        pad_ind: 2,
        ..SafetyAdasEvent::default()
    });
    assert_eq!(safety.driver_seatbelt_buckled(), Some(true));
    assert_eq!(safety.passenger_seatbelt_buckled(), Some(false));
    assert!(safety.is_airbag_warning());

    safety.merge_from(&SafetyAdasEvent {
        valid_mask: SAFETY_VALID_BSM | SAFETY_VALID_TPMS | SAFETY_VALID_DSC,
        bsm_warn_left: 1,
        bsm_status: 2,
        rcta_status: 1,
        bsm_rcta_flags: BSM_RCTA_BSM_BUZZER,
        tpms_lamp: 1,
        dsc_active_flags: DSC_ACTIVE_DSC | DSC_ACTIVE_ABS,
        abs_lamp: 0,
        slip_lamp: 1,
        ..SafetyAdasEvent::default()
    });
    safety.merge_from(&SafetyAdasEvent {
        valid_mask: SAFETY_VALID_SCBS,
        scbs_status: 1,
        adas_fault_flags: ADAS_FAULT_CAM_OVERTEMP,
        ..SafetyAdasEvent::default()
    });
    safety.merge_from(&SafetyAdasEvent {
        valid_mask: SAFETY_VALID_SMARTBRAKE,
        adas_lamps_acc_ldw_hbc: [0, 0, 1],
        adas_fault_flags: ADAS_FAULT_PCS_FAIL,
        ..SafetyAdasEvent::default()
    });
    safety.merge_from(&SafetyAdasEvent {
        valid_mask: SAFETY_VALID_CCM,
        adas_fault_flags: ADAS_FAULT_RADAR_BLOCKED,
        ..SafetyAdasEvent::default()
    });
    assert!(safety.is_tpms_warning());
    assert!(safety.is_bsm_left_alert());
    assert!(!safety.is_bsm_right_alert());
    assert_eq!(
        safety.adas_fault_flags,
        ADAS_FAULT_CAM_OVERTEMP | ADAS_FAULT_PCS_FAIL | ADAS_FAULT_RADAR_BLOCKED
    );

    let safety_ev = HalEvent::SafetyAndAdas(safety);
    assert!(safety_ev.requires_extended_telemetry());
    let safety_wire = HalFrame::Event(safety_ev.clone()).encode().unwrap();
    assert_eq!(safety_wire.len(), MZD_HAL_HDR_SIZE + 32);
    assert_eq!(
        HalFrame::decode(&safety_wire).unwrap(),
        HalFrame::Event(safety_ev)
    );

    let sim = HalFrame::Command {
        id: 99,
        want_ack: true,
        cmd: HalCommand::SimInject(SimInject::SafetyAndAdas(safety)),
    };
    let sim_wire = sim.encode().unwrap();
    assert_eq!(HalFrame::decode(&sim_wire).unwrap(), sim);
}

#[test]
fn vehicle_clock_event_roundtrip_sna_rejection_and_grt_mono_anchoring() {
    let mut vc = VehicleClockEvent::default();
    assert!(vc.is_empty());
    assert_eq!(vc.global_real_time_ds(), None);
    assert_eq!(vc.ig_on_timer_s(), None);
    assert_eq!(vc.power_mode_raw(), None);

    // 1. Initial 0xBF00 (ig_on_timer_s only) sets observed_mono_ms before GRT arrives.
    vc.merge_from(&VehicleClockEvent {
        observed_mono_ms: 500,
        ig_on_timer_s: 20,
        flags: VEHICLE_CLOCK_FLAG_HAS_IG_TIMER,
        ..VehicleClockEvent::default()
    });
    assert!(!vc.is_empty());
    assert_eq!(vc.observed_mono_ms, 500);
    assert_eq!(vc.ig_on_timer_s(), Some(20));
    assert_eq!(vc.global_real_time_ds(), None);

    // 2. 0xC000 arrives with GRT + power_mode -> anchors observed_mono_ms to 1200.
    vc.merge_from(&VehicleClockEvent {
        observed_mono_ms: 1_200,
        global_real_time_ds: 0xc060_bc3b,
        flags: VEHICLE_CLOCK_FLAG_HAS_GRT | VEHICLE_CLOCK_FLAG_HAS_POWER_MODE,
        power_mode_raw: 6,
        ..VehicleClockEvent::default()
    });
    assert_eq!(vc.observed_mono_ms, 1_200);
    assert_eq!(vc.global_real_time_ds(), Some(0xc060_bc3b));
    assert_eq!(vc.ig_on_timer_s(), Some(20));
    assert_eq!(vc.power_mode_raw(), Some(6));

    // 3. Subsequent interleaved 0xBF00 updates ig_on_timer_s WITHOUT skewing GRT observed_mono_ms!
    vc.merge_from(&VehicleClockEvent {
        observed_mono_ms: 1_750,
        ig_on_timer_s: 21,
        flags: VEHICLE_CLOCK_FLAG_HAS_IG_TIMER,
        ..VehicleClockEvent::default()
    });
    assert_eq!(vc.observed_mono_ms, 1_200);
    assert_eq!(vc.ig_on_timer_s(), Some(21));

    // 4. SNA sentinels are rejected fail-closed and never overwrite valid latched values.
    vc.merge_from(&VehicleClockEvent {
        observed_mono_ms: 2_000,
        global_real_time_ds: VEHICLE_CLOCK_GRT_SNA,
        ig_on_timer_s: VEHICLE_CLOCK_IG_TIMER_SNA,
        flags: VEHICLE_CLOCK_FLAG_HAS_GRT
            | VEHICLE_CLOCK_FLAG_HAS_IG_TIMER
            | VEHICLE_CLOCK_FLAG_HAS_POWER_MODE,
        power_mode_raw: VEHICLE_CLOCK_POWER_MODE_SNA,
    });
    assert_eq!(vc.observed_mono_ms, 1_200);
    assert_eq!(vc.global_real_time_ds(), Some(0xc060_bc3b));
    assert_eq!(vc.ig_on_timer_s(), Some(21));
    assert_eq!(vc.power_mode_raw(), Some(6));

    // 5. Wire roundtrip + SimInject + extended telemetry gating check.
    let ev = HalEvent::VehicleClock(vc);
    assert!(ev.requires_extended_telemetry());
    let wire = HalFrame::Event(ev.clone()).encode().unwrap();
    assert_eq!(wire.len(), MZD_HAL_HDR_SIZE + 16);
    assert_eq!(HalFrame::decode(&wire).unwrap(), HalFrame::Event(ev));

    let sim = HalFrame::Command {
        id: 99,
        want_ack: true,
        cmd: HalCommand::SimInject(SimInject::VehicleClock(vc)),
    };
    let sim_wire = sim.encode().unwrap();
    assert_eq!(sim_wire.len(), MZD_HAL_HDR_SIZE + 4 + 16);
    assert_eq!(HalFrame::decode(&sim_wire).unwrap(), sim);
}

#[test]
fn vehicle_capabilities_merge_isolation_and_c104_sna() {
    let mut caps = VehicleCapabilitiesEvent::default();
    assert!(caps.is_empty());
    assert_eq!(caps.has_bose_amp(), None);
    assert_eq!(caps.has_bsm(), None);
    assert_eq!(caps.has_ieloop(), None);
    assert_eq!(caps.has_hud_active(), None);
    assert_eq!(caps.has_psm(), None);
    assert_eq!(caps.is_lhd(), None);
    assert_eq!(caps.tire_circumference_mm(), None);

    // Unknown upper bits are ignored fail-closed.
    caps.merge_from(&VehicleCapabilitiesEvent {
        observed_blocks_mask: 1 << 30,
        feature_flags: VEH_CAP_FEAT_BOSE,
        ..VehicleCapabilitiesEvent::default()
    });
    assert!(caps.is_empty());
    assert_eq!(caps.feature_flags, 0);

    // BF11_P1 provides fallback destination_region before BF01 arrives.
    caps.merge_from(&VehicleCapabilitiesEvent {
        observed_blocks_mask: VEH_CAP_BLK_BF11_P1,
        feature_flags: VEH_CAP_FEAT_DRIVER_ID_UI | VEH_CAP_FEAT_CARPLAY_OEM,
        destination_region: 0x05,
        ..VehicleCapabilitiesEvent::default()
    });
    assert_eq!(caps.destination_region, 0x05);
    assert!(caps.has_feature(VEH_CAP_FEAT_DRIVER_ID_UI));
    assert!(caps.has_feature(VEH_CAP_FEAT_CARPLAY_OEM));

    // BF01 overrides destination_region and sets drive_type without touching BF11_P1 bits.
    caps.merge_from(&VehicleCapabilitiesEvent {
        observed_blocks_mask: VEH_CAP_BLK_BF01,
        destination_region: 0x01,
        drive_type: 0x02,
        ..VehicleCapabilitiesEvent::default()
    });
    assert_eq!(caps.destination_region, 0x01);
    assert_eq!(caps.drive_type, 0x02);
    assert!(caps.has_feature(VEH_CAP_FEAT_DRIVER_ID_UI));

    // Subsequent BF11_P1 update does NOT clobber BF01 destination_region.
    caps.merge_from(&VehicleCapabilitiesEvent {
        observed_blocks_mask: VEH_CAP_BLK_BF11_P1,
        feature_flags: VEH_CAP_FEAT_TOP_VIEW,
        destination_region: 0x99,
        ..VehicleCapabilitiesEvent::default()
    });
    assert_eq!(caps.destination_region, 0x01);
    assert!(!caps.has_feature(VEH_CAP_FEAT_DRIVER_ID_UI));
    assert!(caps.has_feature(VEH_CAP_FEAT_TOP_VIEW));

    // C104 rejects 0 and 0xFFFF SNA, accepts 1981 mm.
    caps.merge_from(&VehicleCapabilitiesEvent {
        observed_blocks_mask: VEH_CAP_BLK_C104,
        tire_circumference_mm: u16::MAX,
        ..VehicleCapabilitiesEvent::default()
    });
    assert_eq!(caps.tire_circumference_mm(), None);
    caps.merge_from(&VehicleCapabilitiesEvent {
        observed_blocks_mask: VEH_CAP_BLK_C104,
        tire_circumference_mm: 1_981,
        ..VehicleCapabilitiesEvent::default()
    });
    assert_eq!(caps.tire_circumference_mm(), Some(1_981));
}

#[test]
fn vehicle_capabilities_wire_roundtrip_truncation_and_sim_inject() {
    let mut caps = VehicleCapabilitiesEvent::default();
    caps.merge_from(&VehicleCapabilitiesEvent {
        observed_blocks_mask: VEH_CAP_BLK_BF10 | VEH_CAP_BLK_C103 | VEH_CAP_BLK_HEC_0134,
        feature_flags: VEH_CAP_FEAT_BOSE
            | VEH_CAP_FEAT_IELOOP
            | VEH_CAP_FEAT_LHD
            | VEH_CAP_FEAT_HUD_ACTIVE,
        brand: 0x07,
        vehicle_type: 0x0036,
        body_style: 0x13,
        gearbox_type: 0x02,
        amp_type: 2,
        regen_type: 2,
        hud_type: 1,
        ..VehicleCapabilitiesEvent::default()
    });
    assert_eq!(caps.has_bose_amp(), Some(true));
    assert_eq!(caps.has_ieloop(), Some(true));
    assert_eq!(caps.is_lhd(), Some(true));
    assert_eq!(caps.has_hud_active(), Some(true));
    assert_eq!(caps.has_bsm(), None);

    let ev = HalEvent::VehicleCapabilities(caps);
    assert!(ev.requires_extended_telemetry());
    let wire = HalFrame::Event(ev.clone()).encode().unwrap();
    assert_eq!(wire.len(), MZD_HAL_HDR_SIZE + 32);
    assert_eq!(HalFrame::decode(&wire).unwrap(), HalFrame::Event(ev));

    // Truncated payload rejected fail-closed.
    let mut trunc_hdr = MzdHalHdr::new(
        HalOpcode::EvtVehicleCapabilities as u16,
        HalFlags::EVENT,
        0,
        0,
        31,
    );
    assert!(matches!(
        HalFrame::decode_parts(trunc_hdr, &[0u8; 31]),
        Err(ProtocolError::Truncated)
    ));
    trunc_hdr.payload_len = 0;
    assert!(matches!(
        HalFrame::decode_parts(trunc_hdr, &[]),
        Err(ProtocolError::Truncated)
    ));

    let sim = HalFrame::Command {
        id: 100,
        want_ack: true,
        cmd: HalCommand::SimInject(SimInject::VehicleCapabilities(caps)),
    };
    let sim_wire = sim.encode().unwrap();
    assert_eq!(sim_wire.len(), MZD_HAL_HDR_SIZE + 4 + 32);
    assert_eq!(HalFrame::decode(&sim_wire).unwrap(), sim);
}

#[test]
fn parking_sensors_merge_and_zone_helpers() {
    let mut ps = ParkingSensorsEvent::default();
    assert!(ps.is_empty());
    assert_eq!(ps.front_zones(), None);
    assert_eq!(ps.rear_zones(), None);
    assert!(!ps.any_zone_active());

    ps.merge_from(&ParkingSensorsEvent {
        valid_mask: PARKING_VALID_SONAR_0114,
        status_flags: PARKING_STATUS_ACTIVE | PARKING_STATUS_DISP_REQ,
        sys_variation: 3,
        zones: [1, 2, 0, 4, 5, 3],
        camera_view_status: 9,
        view_system_status: 9,
    });
    assert!(ps.has_sonar());
    assert!(!ps.has_view());
    assert!(ps.is_active());
    assert!(!ps.is_error());
    assert!(ps.is_display_requested());
    assert_eq!(ps.front_zones(), Some([1, 2, 0]));
    assert_eq!(ps.rear_zones(), Some([4, 5, 3]));
    assert!(ps.any_zone_active());
    assert_eq!(ps.camera_view_status, 0);
    assert_eq!(ps.view_system_status, 0);
}

#[test]
fn parking_sensors_wire_roundtrip_truncation_and_sim_inject() {
    let mut ps = ParkingSensorsEvent {
        valid_mask: PARKING_VALID_SONAR_0114,
        status_flags: PARKING_STATUS_ACTIVE | PARKING_STATUS_DISP_REQ,
        sys_variation: 3,
        zones: [1, 2, 0, 4, 5, 3],
        camera_view_status: 0,
        view_system_status: 0,
    };
    // Merging 0x0102 view preserves 0x0114 sonar verbatim.
    ps.merge_from(&ParkingSensorsEvent {
        valid_mask: PARKING_VALID_VIEW_0102,
        camera_view_status: 2,
        view_system_status: 1,
        ..ParkingSensorsEvent::default()
    });
    assert!(ps.has_sonar() && ps.has_view());
    assert_eq!(ps.zones, [1, 2, 0, 4, 5, 3]);
    assert_eq!(ps.camera_view_status, 2);
    assert_eq!(ps.view_system_status, 1);

    let ev = HalEvent::ParkingSensors(ps);
    assert!(ev.requires_extended_telemetry());
    let wire = HalFrame::Event(ev.clone()).encode().unwrap();
    assert_eq!(wire.len(), MZD_HAL_HDR_SIZE + 16);
    assert_eq!(HalFrame::decode(&wire).unwrap(), HalFrame::Event(ev));

    let trunc_hdr = MzdHalHdr::new(
        HalOpcode::EvtParkingSensors as u16,
        HalFlags::EVENT,
        0,
        0,
        15,
    );
    assert!(matches!(
        HalFrame::decode_parts(trunc_hdr, &[0u8; 15]),
        Err(ProtocolError::Truncated)
    ));

    let sim = HalFrame::Command {
        id: 101,
        want_ack: true,
        cmd: HalCommand::SimInject(SimInject::ParkingSensors(ps)),
    };
    let sim_wire = sim.encode().unwrap();
    assert_eq!(sim_wire.len(), MZD_HAL_HDR_SIZE + 4 + 16);
    assert_eq!(HalFrame::decode(&sim_wire).unwrap(), sim);
}

#[test]
fn vehicle_dynamics_factory_calibration_exactness() {
    // Verify integer brake calibration agrees 100% with IEEE-754 f64::round() across all 0..=762!
    for raw in 0u16..=762 {
        let expected = ((f64::from(raw) * 32.768) - 5000.0).round() as i16;
        assert_eq!(
            calibrate_brake_pressure_kpa(raw, 3),
            Some(expected),
            "brake_pressure_kpa mismatch at raw={raw}"
        );
    }
    assert_eq!(calibrate_brake_pressure_kpa(763, 3), None);
    assert_eq!(calibrate_brake_pressure_kpa(152, 1), None);
    assert_eq!(calibrate_brake_pressure_kpa(152, 0), None);
    assert_eq!(calibrate_brake_pressure_kpa(152, 3), Some(-19));
    assert_eq!(calibrate_brake_pressure_kpa(318, 3), Some(5420));

    // Verify integer yaw calibration agrees 100% with IEEE-754 f64::round() on representative counts.
    for cnt in [1u8, 4, 5, 6] {
        for avg in [0u32, 1154, 2032, 2047, 2048, 2841, 4093] {
            let sum = (avg * u32::from(cnt)) as u16;
            let expected =
                (((f64::from(sum) / f64::from(cnt)) - 2047.0) * 10.0 / 26.5).round() as i16;
            assert_eq!(
                calibrate_yaw_rate_deg_s_x10(sum, cnt),
                Some(expected),
                "yaw mismatch at sum={sum} cnt={cnt}"
            );
        }
        assert_eq!(
            calibrate_yaw_rate_deg_s_x10((4094 * u32::from(cnt)) as u16, cnt),
            None
        );
    }
    assert_eq!(calibrate_yaw_rate_deg_s_x10(10235, 0), None);
    assert_eq!(calibrate_yaw_rate_deg_s_x10(10235, 5), Some(0));

    // Accel range + QF checks.
    for (raw, qf, expect) in [
        (4000u16, 3u8, Some(0)),
        (3738, 3, Some(-262)),
        (4264, 3, Some(264)),
        (8191, 3, Some(4191)),
        (8192, 3, None),
        (4000, 1, None),
    ] {
        assert_eq!(calibrate_accel_cm_s2(raw, qf), expect);
    }
}

#[test]
fn vehicle_dynamics_source_group_clear_and_roundtrip() {
    let mut d = VehicleDynamicsEvent::default();
    assert!(d.is_empty());
    assert_eq!(d.yaw_rate_deg_s_x10, DYNAMICS_INVALID_I16);
    assert_eq!(d.lat_accel_cm_s2, DYNAMICS_INVALID_I16);
    assert_eq!(d.long_accel_cm_s2, DYNAMICS_INVALID_I16);
    assert_eq!(d.brake_pressure_kpa, DYNAMICS_INVALID_I16);

    d.apply_source_group(
        &VehicleDynamicsEvent {
            valid_mask: DYNAMICS_VALID_YAW
                | DYNAMICS_VALID_LONG_ACCEL
                | DYNAMICS_VALID_BRAKE_PRESSURE,
            yaw_rate_sum_raw: 11_000,
            yaw_sample_count: 5,
            yaw_rate_deg_s_x10: calibrate_yaw_rate_deg_s_x10(11_000, 5).unwrap(),
            long_accel_raw: 4_120,
            long_accel_qf: 3,
            long_accel_cm_s2: 120,
            brake_pressure_raw: 220,
            brake_pressure_qf: 3,
            brake_pressure_kpa: calibrate_brake_pressure_kpa(220, 3).unwrap(),
            ..VehicleDynamicsEvent::default()
        },
        DYNAMICS_VALID_YAW | DYNAMICS_VALID_LONG_ACCEL | DYNAMICS_VALID_BRAKE_PRESSURE,
    );
    d.apply_source_group(
        &VehicleDynamicsEvent {
            valid_mask: DYNAMICS_VALID_LAT_ACCEL,
            lat_accel_raw: 3_850,
            lat_accel_qf: 3,
            lat_accel_cm_s2: -150,
            ..VehicleDynamicsEvent::default()
        },
        DYNAMICS_VALID_LAT_ACCEL,
    );
    assert_eq!(d.lat_accel_cm_s2(), Some(-150));
    assert_eq!(d.brake_pressure_kpa(), Some(2209));

    // 0x0116 drops brake pressure to QF=0 -> clears brake bit, preserves lat accel!
    d.apply_source_group(
        &VehicleDynamicsEvent {
            valid_mask: DYNAMICS_VALID_YAW | DYNAMICS_VALID_LONG_ACCEL,
            yaw_rate_sum_raw: 10_235,
            yaw_sample_count: 5,
            yaw_rate_deg_s_x10: 0,
            long_accel_raw: 4_000,
            long_accel_qf: 3,
            long_accel_cm_s2: 0,
            brake_pressure_raw: 0xFFFF,
            brake_pressure_qf: 0,
            brake_pressure_kpa: DYNAMICS_INVALID_I16,
            ..VehicleDynamicsEvent::default()
        },
        DYNAMICS_VALID_YAW | DYNAMICS_VALID_LONG_ACCEL | DYNAMICS_VALID_BRAKE_PRESSURE,
    );
    assert_eq!(d.brake_pressure_kpa(), None);
    assert_eq!(d.brake_pressure_kpa, DYNAMICS_INVALID_I16);
    assert_eq!(d.lat_accel_cm_s2(), Some(-150));

    // Wire roundtrip + truncation + SimInject.
    let ev = HalEvent::VehicleDynamics(d);
    assert!(ev.requires_extended_telemetry());
    let wire = HalFrame::Event(ev.clone()).encode().unwrap();
    assert_eq!(wire.len(), MZD_HAL_HDR_SIZE + 24);
    assert_eq!(HalFrame::decode(&wire).unwrap(), HalFrame::Event(ev));

    let trunc_hdr = MzdHalHdr::new(
        HalOpcode::EvtVehicleDynamics as u16,
        HalFlags::EVENT,
        0,
        0,
        23,
    );
    assert!(matches!(
        HalFrame::decode_parts(trunc_hdr, &[0u8; 23]),
        Err(ProtocolError::Truncated)
    ));

    let sim = HalFrame::Command {
        id: 102,
        want_ack: true,
        cmd: HalCommand::SimInject(SimInject::VehicleDynamics(d)),
    };
    let sim_wire = sim.encode().unwrap();
    assert_eq!(sim_wire.len(), MZD_HAL_HDR_SIZE + 4 + 24);
    assert_eq!(HalFrame::decode(&sim_wire).unwrap(), sim);
}

#[test]
fn hud_status_merge_and_fail_closed_guards() {
    let mut h = HudStatusEvent::default();
    assert!(h.is_empty());
    assert_eq!(h.owner, HUD_OWNER_NONE);
    assert_eq!(h.is_equipped(), None);
    assert_eq!(h.is_active(), None);
    assert_eq!(h.hud_type(), None);
    assert_eq!(h.guidance_owner(), None);
    assert_eq!(h.tsr(), None);
    for (wire, expect) in [
        (0u8, Some(HUD_TYPE_MONO_COMBINER)),
        (1, Some(HUD_TYPE_COLOR_COMBINER)),
        (2, Some(HUD_TYPE_J78_WINDSHIELD)),
        (3, None),
        (0xFF, None),
    ] {
        assert_eq!(HudStatusEvent::map_wire_hud_type(wire), expect);
    }

    // Partial merge: equipped + active + type without clobbering owner or TSR.
    h.merge_from(&HudStatusEvent {
        valid_mask: HUD_VALID_EQUIPPED | HUD_VALID_ACTIVE | HUD_VALID_TYPE,
        equipped: 1,
        active: 1,
        hud_type: HUD_TYPE_MONO_COMBINER,
        owner: HudGuidanceSource::Carplay as u8,
        tsr_status: 9,
        tsr_mode: 9,
    });
    assert_eq!(h.is_equipped(), Some(true));
    assert_eq!(h.is_active(), Some(true));
    assert_eq!(h.hud_type(), Some(HUD_TYPE_MONO_COMBINER));
    assert_eq!(h.owner, HUD_OWNER_NONE);
    assert_eq!(h.tsr(), None);

    // Out-of-range type / SNA TSR / invalid owner / unknown mask bits fail closed.
    h.merge_from(&HudStatusEvent {
        valid_mask: HUD_VALID_TYPE | HUD_VALID_TSR | HUD_VALID_OWNER | (1 << 30),
        equipped: 0,
        active: 0,
        hud_type: 99,
        owner: 42,
        tsr_status: 0xFF,
        tsr_mode: 1,
    });
    assert_eq!(h.hud_type(), Some(HUD_TYPE_MONO_COMBINER));
    assert_eq!(h.tsr(), None);
    assert!(!h.has_valid(HUD_VALID_OWNER));
    assert_eq!(h.valid_mask & (1 << 30), 0);
}

#[test]
fn hud_status_wire_roundtrip_truncation_and_sim_inject() {
    let mut h = HudStatusEvent {
        valid_mask: HUD_VALID_EQUIPPED | HUD_VALID_ACTIVE | HUD_VALID_TYPE,
        equipped: 1,
        active: 1,
        hud_type: HUD_TYPE_MONO_COMBINER,
        owner: HUD_OWNER_NONE,
        tsr_status: 0,
        tsr_mode: 0,
    };
    // Valid TSR and owner updates merge cleanly without wiping equipped/active/type.
    h.merge_from(&HudStatusEvent {
        valid_mask: HUD_VALID_TSR | HUD_VALID_OWNER,
        owner: HudGuidanceSource::Guest as u8,
        tsr_status: 2,
        tsr_mode: 1,
        ..HudStatusEvent::default()
    });
    assert_eq!(h.is_equipped(), Some(true));
    assert_eq!(h.is_active(), Some(true));
    assert_eq!(h.hud_type(), Some(HUD_TYPE_MONO_COMBINER));
    assert_eq!(h.guidance_owner(), Some(HudGuidanceSource::Guest));
    assert_eq!(h.tsr(), Some((1, 2)));

    let ev = HalEvent::HudStatus(h);
    assert!(ev.requires_extended_telemetry());
    let wire = HalFrame::Event(ev.clone()).encode().unwrap();
    assert_eq!(wire.len(), MZD_HAL_HDR_SIZE + 12);
    assert_eq!(HalFrame::decode(&wire).unwrap(), HalFrame::Event(ev));

    let trunc_hdr = MzdHalHdr::new(HalOpcode::EvtHudStatus as u16, HalFlags::EVENT, 0, 0, 11);
    assert!(matches!(
        HalFrame::decode_parts(trunc_hdr, &[0u8; 11]),
        Err(ProtocolError::Truncated)
    ));

    let sim = HalFrame::Command {
        id: 103,
        want_ack: true,
        cmd: HalCommand::SimInject(SimInject::HudStatus(h)),
    };
    let sim_wire = sim.encode().unwrap();
    assert_eq!(sim_wire.len(), MZD_HAL_HDR_SIZE + 4 + 12);
    assert_eq!(HalFrame::decode(&sim_wire).unwrap(), sim);
}

#[test]
fn vehicle_warnings_disjoint_source_merge_and_clear() {
    let mut w = VehicleWarningsEvent::default();
    assert!(w.is_empty());
    assert!(!w.any_warning_active());
    assert_eq!(w.active_warning_count(), 0);
    assert!(!w.is_coolant_cold());
    assert!(!w.is_coolant_overheat());

    // 0x0157 sets MIL + BATTERY_CHARGING; bits outside 0x0157 mask in delta are ignored.
    w.merge_from(&VehicleWarningsEvent {
        valid_mask: WARN_SRC_0157 | (1 << 29),
        warning_bits_lo: WARN_MIL | WARN_BATTERY_CHARGING | WARN_LOW_FUEL,
        tpms_state_raw: 2,
        coolant_warn_raw: 1,
        epb_disp_raw: 1,
    });
    assert_eq!(w.valid_mask, WARN_SRC_0157);
    assert!(w.has_warning(WARN_MIL));
    assert!(w.has_warning(WARN_BATTERY_CHARGING));
    assert!(!w.has_warning(WARN_LOW_FUEL));
    assert_eq!(w.active_warning_count(), 2);
    assert_eq!(w.tpms_state_raw, 0);
    assert_eq!(w.coolant_warn_raw, 0);
    assert_eq!(w.epb_disp_raw, 0);

    // 0x0143 sets cold blue lamp (coolant_warn_raw=3 -> NOT overheat!) + LOW_FUEL + TPMS.
    w.merge_from(&VehicleWarningsEvent {
        valid_mask: WARN_SRC_0143,
        warning_bits_lo: WARN_LOW_FUEL | WARN_TPMS,
        tpms_state_raw: 1,
        coolant_warn_raw: 3,
        epb_disp_raw: 0,
    });
    assert!(w.has_warning(WARN_MIL));
    assert!(w.has_warning(WARN_BATTERY_CHARGING));
    assert!(w.has_warning(WARN_LOW_FUEL));
    assert!(w.has_warning(WARN_TPMS));
    assert!(w.is_coolant_cold());
    assert!(!w.is_coolant_overheat());
    assert_eq!(w.active_warning_count(), 4);
}

#[test]
fn vehicle_warnings_wire_roundtrip_truncation_and_sim_inject() {
    let mut w = VehicleWarningsEvent {
        valid_mask: WARN_SRC_0157 | WARN_SRC_0143,
        warning_bits_lo: WARN_MIL | WARN_BATTERY_CHARGING | WARN_LOW_FUEL | WARN_TPMS,
        tpms_state_raw: 1,
        coolant_warn_raw: 3,
        epb_disp_raw: 0,
    };
    // 0x0157 clears to 0 -> clears MIL & BATTERY_CHARGING while preserving 0x0143 warnings!
    w.merge_from(&VehicleWarningsEvent {
        valid_mask: WARN_SRC_0157,
        warning_bits_lo: 0,
        ..VehicleWarningsEvent::default()
    });
    assert!(!w.has_warning(WARN_MIL));
    assert!(!w.has_warning(WARN_BATTERY_CHARGING));
    assert!(w.has_warning(WARN_LOW_FUEL));
    assert!(w.has_warning(WARN_TPMS));
    assert_eq!(w.active_warning_count(), 2);

    // 0x0106 + 0x0102 + 0x0158 merge cleanly.
    w.merge_from(&VehicleWarningsEvent {
        valid_mask: WARN_SRC_0106 | WARN_SRC_0102 | WARN_SRC_0158,
        warning_bits_lo: WARN_BMS | WARN_EPB_MALFUNCTION | WARN_OVER_REV,
        epb_disp_raw: 1,
        ..VehicleWarningsEvent::default()
    });
    assert!(w.has_warning(WARN_BMS));
    assert!(w.has_warning(WARN_EPB_MALFUNCTION));
    assert!(w.has_warning(WARN_OVER_REV));
    assert_eq!(w.epb_disp_raw, 1);
    assert_eq!(w.active_warning_count(), 5);

    let ev = HalEvent::VehicleWarnings(w);
    assert!(ev.requires_extended_telemetry());
    let wire = HalFrame::Event(ev.clone()).encode().unwrap();
    assert_eq!(wire.len(), MZD_HAL_HDR_SIZE + 24);
    assert_eq!(HalFrame::decode(&wire).unwrap(), HalFrame::Event(ev));

    let trunc_hdr = MzdHalHdr::new(
        HalOpcode::EvtVehicleWarnings as u16,
        HalFlags::EVENT,
        0,
        0,
        23,
    );
    assert!(matches!(
        HalFrame::decode_parts(trunc_hdr, &[0u8; 23]),
        Err(ProtocolError::Truncated)
    ));

    let sim = HalFrame::Command {
        id: 104,
        want_ack: true,
        cmd: HalCommand::SimInject(SimInject::VehicleWarnings(w)),
    };
    let sim_wire = sim.encode().unwrap();
    assert_eq!(sim_wire.len(), MZD_HAL_HDR_SIZE + 4 + 24);
    assert_eq!(HalFrame::decode(&sim_wire).unwrap(), sim);
}
