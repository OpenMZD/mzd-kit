// SPDX-License-Identifier: GPL-3.0-or-later
use super::*;
use mzd_protocol::{HalCommand, HalEvent, GUEST_CAP_EXTENDED_TELEMETRY};
use mzdd_core::engine::{EngineConfig, MzdCoreEngine};
use mzdd_core::reverse::DualSourceReverse;
use std::sync::Arc;

fn new_test_engine() -> MzdCoreEngine {
    MzdCoreEngine::new(EngineConfig::default(), Arc::new(DualSourceReverse::new()))
}

fn find_keyless(events: &[HalEvent]) -> Option<KeylessDriverEvent> {
    events.iter().find_map(|e| match e {
        HalEvent::KeylessAndDriver(v) => Some(*v),
        _ => None,
    })
}

fn find_body(events: &[HalEvent]) -> Option<BodyLightingWipersEvent> {
    events.iter().find_map(|e| match e {
        HalEvent::BodyLightingWipers(v) => Some(*v),
        _ => None,
    })
}

fn find_safety(events: &[HalEvent]) -> Option<SafetyAdasEvent> {
    events.iter().find_map(|e| match e {
        HalEvent::SafetyAndAdas(v) => Some(*v),
        _ => None,
    })
}

fn assert_keyless_0105_and_0176_replay(link: &mut VipLinkState, eng: &mut MzdCoreEngine) {
    // Real-car 0x0105 (14 B): Key_Green_Cntrl (p[4]=1), then ESCL_Display (p[6]=3).
    let f_0105_green: [u8; 14] = [0x01, 0, 0, 0, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0];
    let f_0105_escl: [u8; 14] = [0x01, 0, 0, 0, 0, 0, 3, 0, 0, 0, 0, 0, 0, 0];
    let evs = link.handle_rx(
        VipMessage::new(MSG_KEYLESS_CONTROL_STATUS, &f_0105_green),
        100,
    );
    let out = eng.on_bus_events(&evs, 100);
    let k1 = find_keyless(&out.hal_events).expect("0x0105 green frame emits EvtKeylessAndDriver");
    assert!(k1.is_key_green());
    assert!(!k1.is_key_battery_low());
    assert!(!k1.is_key_not_found());
    assert_eq!(k1.driver_id(), None);
    assert_eq!(k1.engine_start_key, KEYLESS_START_KEY_UNSEEN);

    let evs = link.handle_rx(
        VipMessage::new(MSG_KEYLESS_CONTROL_STATUS, &f_0105_escl),
        110,
    );
    let out = eng.on_bus_events(&evs, 110);
    let k2 =
        find_keyless(&out.hal_events).expect("0x0105 ESCL transition emits EvtKeylessAndDriver");
    assert!(!k2.is_key_green());
    assert_eq!(k2.escl_display, 3);

    // Statically decoded 0x0176 (2 B): Driver 3 valid, value > 5 clamped to 0 (Unknown).
    let evs = link.handle_rx(
        VipMessage::new(MSG_SMART_KEYLESS_KEY_ID, &[0x01, 0x03]),
        120,
    );
    let out = eng.on_bus_events(&evs, 120);
    let k3 = find_keyless(&out.hal_events).unwrap();
    assert_eq!(k3.engine_start_key, 3);
    assert_eq!(k3.driver_id(), Some(3));
    assert_eq!(k3.escl_display, 3);

    let evs = link.handle_rx(
        VipMessage::new(MSG_SMART_KEYLESS_KEY_ID, &[0x01, 0x07]),
        130,
    );
    let out = eng.on_bus_events(&evs, 130);
    let k4 = find_keyless(&out.hal_events).unwrap();
    assert_eq!(k4.engine_start_key, 0);
    assert_eq!(k4.driver_id(), None);
}

fn assert_body_0122_and_0101_replay(link: &mut VipLinkState, eng: &mut MzdCoreEngine) {
    // Real-car 0x0122 (6 B): Front Passenger door ajar (p[3]=1), plus explicit 4-door bit order check.
    let f_0122_psngr: [u8; 6] = [0x01, 0x00, 0x00, 0x01, 0x00, 0x00];
    let evs = link.handle_rx(
        VipMessage::new(MSG_GATEWAY_INFORMATION_1, &f_0122_psngr),
        200,
    );
    let out = eng.on_bus_events(&evs, 200);
    let b1 = find_body(&out.hal_events).unwrap();
    assert!(b1.any_door_ajar());
    assert!(b1.passenger_door_ajar());
    assert!(!b1.driver_door_ajar());
    assert!(!b1.rear_left_door_ajar());
    assert!(!b1.rear_right_door_ajar());

    let d_rr = decode_gateway_information_1(&[0x01, 1, 0, 0, 0, 0]).unwrap();
    assert!(d_rr.rear_right_door_ajar() && !d_rr.rear_left_door_ajar());
    let d_rl = decode_gateway_information_1(&[0x01, 0, 1, 0, 0, 0]).unwrap();
    assert!(d_rl.rear_left_door_ajar() && !d_rl.driver_door_ajar());
    let d_drv = decode_gateway_information_1(&[0x01, 0, 0, 0, 1, 1]).unwrap();
    assert!(d_drv.driver_door_ajar());
    assert_ne!(d_drv.exterior_lamp_mask & EXT_LAMP_REAR_FOG, 0);

    // Real-car 0x0101 (15 B, mask=0x0F): left turn + headlight=3 + park=1 + front fog=1 + rls=3.
    let f_0101_live: [u8; 15] = [
        0x0f, 0x00, 0x01, 0x00, 0x00, 0x03, 0x01, 0x00, 0x01, 0x01, 0x03, 0x00, 0x01, 0x00, 0x00,
    ];
    let evs = link.handle_rx(
        VipMessage::new(MSG_WIPER_LIGHTS_TURN_STATUS, &f_0101_live),
        210,
    );
    let out = eng.on_bus_events(&evs, 210);
    let b2 = find_body(&out.hal_events).unwrap();
    assert!(b2.passenger_door_ajar());
    assert_ne!(b2.turn_hazard_mask & TURN_HAZARD_LEFT, 0);
    assert_eq!(b2.turn_hazard_mask & TURN_HAZARD_RIGHT, 0);
    assert_eq!(b2.headlight_mode, 3);
    assert_eq!(b2.rls_headlight_req, 3);
    assert_ne!(b2.exterior_lamp_mask & EXT_LAMP_PARK, 0);
    assert_ne!(b2.exterior_lamp_mask & EXT_LAMP_FRONT_FOG, 0);
    assert!(b2.is_front_wiper_active());
}

fn assert_body_0120_and_0162_replay(link: &mut VipLinkState, eng: &mut MzdCoreEngine) {
    // Real-car 0x0120 (7 B): stop lamp ON (p[6]=1) + indirect TPMS idle, then indirect TPMS warning.
    let f_0120_stop: [u8; 7] = [0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x01];
    let evs = link.handle_rx(VipMessage::new(MSG_TPMS_LAMP_CONTROL, &f_0120_stop), 220);
    assert_eq!(evs.len(), 2, "0x0120 must emit both Body and Safety deltas");
    let out = eng.on_bus_events(&evs, 220);
    let b3 = find_body(&out.hal_events).unwrap();
    assert!(b3.is_brake_lamp_on());
    assert!(!b3.is_hazard_active());
    let s1 = find_safety(&out.hal_events).unwrap();
    assert!(!s1.is_tpms_warning());

    let (_, tpms_warn) =
        decode_tpms_lamp_control(&[0x01, 0x01, 0x02, 0x01, 0x00, 0x01, 0x00]).unwrap();
    assert!(tpms_warn.is_tpms_warning());
    assert_eq!(tpms_warn.tpms_buzzer, 1);
    assert_eq!(tpms_warn.tpms_display, 2);
    assert_eq!(tpms_warn.tpms_lamp, 1);

    // Real-car 0x0162 (9 B): healthy idle + rear wiper/oil/headlight fault check.
    let f_0162_idle: [u8; 9] = [0x01, 0, 0, 0, 0, 0, 0, 0, 0];
    let evs = link.handle_rx(VipMessage::new(MSG_FBCM_INFO_GROUP, &f_0162_idle), 230);
    let out = eng.on_bus_events(&evs, 230);
    let b4 = find_body(&out.hal_events).unwrap();
    assert_ne!(b4.valid_mask & BODY_VALID_FBCM, 0);
    assert_eq!(b4.rear_wiper_active, 0);
    assert_eq!(b4.oil_pressure_warn, 0);

    let fbcm_fault = decode_fbcm_info_group(&[0x01, 1, 0, 0, 0, 0, 0, 2, 1]).unwrap();
    assert_eq!(fbcm_fault.rear_wiper_active, 1);
    assert_eq!(fbcm_fault.oil_pressure_warn, 2);
    assert_ne!(fbcm_fault.exterior_lamp_mask & EXT_LAMP_HEADLIGHT_FAULT, 0);
}

fn assert_safety_rcm_and_bsm_replay(link: &mut VipLinkState, eng: &mut MzdCoreEngine) {
    // Real-car 0x010D (11 B): unbuckled -> buckled (p[9]=1, p[7]=4, p[8]=2), plus 0x0A crash trigger.
    let f_010d_unbuckled: [u8; 11] = [0x01, 0x06, 0x01, 0, 0, 0, 0, 0x02, 0x01, 0x00, 0x00];
    let f_010d_buckled: [u8; 11] = [0x01, 0x06, 0x01, 0, 0, 0, 0, 0x04, 0x02, 0x01, 0x00];
    let evs = link.handle_rx(
        VipMessage::new(MSG_RCM_AIRBAG_SEATBELT_STATUS, &f_010d_unbuckled),
        300,
    );
    let out = eng.on_bus_events(&evs, 300);
    let s_rcm0 = find_safety(&out.hal_events).unwrap();
    assert_eq!(s_rcm0.driver_seatbelt_buckled(), Some(false));
    assert_eq!(s_rcm0.passenger_seatbelt_buckled(), Some(false));
    assert_eq!(s_rcm0.pad_ind, 2);
    assert_eq!(s_rcm0.ocs_status, 1);
    assert_eq!(s_rcm0.occupant_flags & OCCUPANT_CRASH_FUEL_CUTOFF, 0);
    assert!(!s_rcm0.is_airbag_warning());

    let evs = link.handle_rx(
        VipMessage::new(MSG_RCM_AIRBAG_SEATBELT_STATUS, &f_010d_buckled),
        310,
    );
    let out = eng.on_bus_events(&evs, 310);
    let s_rcm1 = find_safety(&out.hal_events).unwrap();
    assert_eq!(s_rcm1.driver_seatbelt_buckled(), Some(true));
    assert_eq!(s_rcm1.pad_ind, 4);
    assert_eq!(s_rcm1.ocs_status, 2);

    let crash = decode_rcm_airbag_seatbelt_status(&[
        0x01, 0x0a, 0x00, 0x01, 0x00, 0x01, 0x01, 0x02, 0x01, 0x01, 0x01,
    ])
    .unwrap();
    assert_ne!(crash.occupant_flags & OCCUPANT_CRASH_FUEL_CUTOFF, 0);
    assert_ne!(crash.occupant_flags & OCCUPANT_DEPLOY_FRONT, 0);
    assert!(crash.is_airbag_warning());
    assert_eq!(crash.passenger_seatbelt_buckled(), Some(true));

    // Real-car 0x0110 (14 B): left BSM alert (p[4]=1, bsm_status=2, rcta_status=1).
    let f_0110_bsm_l: [u8; 14] = [0x01, 0, 0, 0, 1, 2, 0, 0, 0, 0, 0, 0, 1, 0];
    let evs = link.handle_rx(
        VipMessage::new(MSG_BSM_BLIND_SPOT_STATUS, &f_0110_bsm_l),
        320,
    );
    let out = eng.on_bus_events(&evs, 320);
    let s_bsm = find_safety(&out.hal_events).unwrap();
    assert!(s_bsm.is_bsm_left_alert());
    assert!(!s_bsm.is_bsm_right_alert());
    assert_eq!(s_bsm.bsm_status, 2);
    assert_eq!(s_bsm.rcta_status, 1);
}

fn assert_safety_adas_and_corroboration_replay(link: &mut VipLinkState, eng: &mut MzdCoreEngine) {
    // Real-car 0x0104 (14 B), 0x010C (12 B), 0x010E (15 B), 0x0151 (9 B, mask=0x7F).
    let f_0104_idle: [u8; 14] = [0x01, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0];
    let f_010c_overtemp: [u8; 12] = [0x01, 0, 0, 0, 0, 1, 0x7f, 3, 0, 0, 1, 1];
    let f_010e_hbc: [u8; 15] = [0x01, 0, 0, 1, 0, 0, 0, 0, 0, 2, 3, 0, 0, 0, 0];
    let f_0151_idle: [u8; 9] = [0x7f, 0, 0, 0, 0, 0, 0, 0, 0];
    for (id, bytes) in [
        (MSG_DSC_CONTROL_STATUS, &f_0104_idle[..]),
        (MSG_SCBS_CONTROL_STATUS, &f_010c_overtemp[..]),
        (MSG_SMART_BRAKE_SYSTEM_STATUS, &f_010e_hbc[..]),
        (MSG_CCM_INFORMATION, &f_0151_idle[..]),
    ] {
        let evs = link.handle_rx(VipMessage::new(id, bytes), 330);
        let _ = eng.on_bus_events(&evs, 330);
    }
    let (_, ready_out) = eng.handle_command(
        HalCommand::GuestReady {
            caps: GUEST_CAP_EXTENDED_TELEMETRY,
        },
        340,
    );
    let final_safety = find_safety(&ready_out.unicast_events).unwrap();
    assert_eq!(
        final_safety.valid_mask,
        SAFETY_VALID_RCM
            | SAFETY_VALID_BSM
            | SAFETY_VALID_TPMS
            | SAFETY_VALID_DSC
            | SAFETY_VALID_SCBS
            | SAFETY_VALID_SMARTBRAKE
            | SAFETY_VALID_CCM
    );
    assert_eq!(final_safety.scbs_status, 1);
    assert_eq!(final_safety.adas_fault_flags & ADAS_FAULT_CAM_OVERTEMP, 0);
    assert_eq!(final_safety.adas_lamps_acc_ldw_hbc, [0, 0, 1]);

    // Corroborating with 0x010E HBC_Status_Lamp == 3 sets ADAS_FAULT_CAM_OVERTEMP cleanly
    // once ignition has settled past the 5 s allowable gate (`0x0167`).
    let evs_5s = link.handle_rx(
        VipMessage::new(MSG_IGNITION_STATUS_5SEC, &[0x01, 0x05]),
        345,
    );
    let _ = eng.on_bus_events(&evs_5s, 345);
    let f_010e_hbc_overtemp: [u8; 15] = [0x01, 0, 0, 3, 0, 0, 0, 0, 0, 2, 3, 0, 0, 0, 0];
    let evs_corr = link.handle_rx(
        VipMessage::new(MSG_SMART_BRAKE_SYSTEM_STATUS, &f_010e_hbc_overtemp),
        350,
    );
    let _ = eng.on_bus_events(&evs_corr, 350);
    let out_corr = eng.tick(350 + mzdd_core::engine::WARNING_SET_DEBOUNCE_DEFAULT_MS);
    let corr_safety = find_safety(&out_corr.hal_events).expect(
        "corroborated HBC==3 + 0x010C p[10]=1 must emit ADAS_FAULT_CAM_OVERTEMP after 1 s debounce",
    );
    assert_ne!(corr_safety.adas_fault_flags & ADAS_FAULT_CAM_OVERTEMP, 0);

    let ccm_fault = decode_ccm_information(&[0x7f, 0, 1, 0, 0, 1, 0, 0, 0]).unwrap();
    assert_eq!(
        ccm_fault.adas_fault_flags,
        ADAS_FAULT_DRSS_FAIL | ADAS_FAULT_RADAR_BLOCKED
    );
}

fn assert_keyless_body_safety_fail_closed_truncation() {
    assert!(decode_keyless_control_status(&[0x01; 13]).is_none());
    assert!(decode_keyless_control_status(&[0x02; 14]).is_none());
    assert!(decode_smart_keyless_key_id(&[0x01]).is_none());
    assert!(decode_smart_keyless_key_id(&[0x00, 0x01]).is_none());
    assert!(decode_gateway_information_1(&[0x01; 5]).is_none());
    assert!(decode_gateway_information_1(&[0x81; 6]).is_none());
    assert!(decode_wiper_lights_turn_status(&[0x0f; 14]).is_none());
    assert!(decode_wiper_lights_turn_status(&[0x00; 15]).is_none());
    assert!(decode_wiper_lights_turn_status(&[0x8f; 15]).is_none());
    assert!(decode_tpms_lamp_control(&[0x01; 6]).is_none());
    assert!(decode_fbcm_info_group(&[0x01; 8]).is_none());
    assert!(decode_rcm_airbag_seatbelt_status(&[0x01; 10]).is_none());
    assert!(decode_bsm_blind_spot_status(&[0x01; 13]).is_none());
    assert!(decode_dsc_control_status(&[0x01; 13]).is_none());
    assert!(decode_scbs_control_status(&[0x01; 11]).is_none());
    assert!(decode_smart_brake_system_status(&[0x01; 14]).is_none());
    assert!(decode_ccm_information(&[0x7f; 8]).is_none());
    assert!(decode_ccm_information(&[0x80; 9]).is_none());
}

#[test]
fn real_car_corpus_golden_replay_keyless_body_and_safety_decoders() {
    let mut link = VipLinkState::default();
    let mut eng = new_test_engine();
    assert_keyless_0105_and_0176_replay(&mut link, &mut eng);
    assert_body_0122_and_0101_replay(&mut link, &mut eng);
    assert_body_0120_and_0162_replay(&mut link, &mut eng);
    assert_safety_rcm_and_bsm_replay(&mut link, &mut eng);
    assert_safety_adas_and_corroboration_replay(&mut link, &mut eng);
    assert_keyless_body_safety_fail_closed_truncation();
}

#[test]
fn real_car_010c_5hz_chatter_emits_zero_spurious_events_and_0123_clock_end_to_end() {
    let mut link = VipLinkState::default();
    let mut eng = new_test_engine();

    // Real 2016 Mazda3 BM frames: 0x0118 (SCBS_OnOff=1), 0x0123 BF09 (ICA_Types=2),
    // 0x010E (LDW=0, HBC=1), plus 50 frames of 5 Hz toggling 0x010C p[10] (0 <-> 1).
    let f_0118: [u8; 11] = [
        0x1f, 0x00, 0x01, 0x01, 0x64, 0x00, 0x01, 0x00, 0x00, 0x04, 0x00,
    ];
    let f_bf09_bm: [u8; 12] = [
        0x09, 0xbf, 0x03, 0x00, 0x00, 0x00, 0x00, 0x02, 0x00, 0x00, 0x00, 0x00,
    ];
    let f_010e_norm: [u8; 15] = [0x01, 0, 0, 1, 0, 0, 0, 0, 0, 2, 3, 0, 0, 0, 0];
    for (id, bytes, t) in [
        (MSG_HEC_ILLUMINATION_STATUS, &f_0118[..], 100u64),
        (MSG_GCC_TELEMETRY, &f_bf09_bm[..], 110),
        (MSG_SMART_BRAKE_SYSTEM_STATUS, &f_010e_norm[..], 120),
    ] {
        let evs = link.handle_rx(VipMessage::new(id, bytes), t);
        let _ = eng.on_bus_events(&evs, t);
    }

    let mut safety_emits = 0usize;
    for i in 0u64..50 {
        let t = 200 + i * 100;
        let f_010c: [u8; 12] = [0x01, 0, 0, 0, 0, 1, 0x7f, 3, 0, 0, (i & 1) as u8, 1];
        let evs = link.handle_rx(VipMessage::new(MSG_SCBS_CONTROL_STATUS, &f_010c), t);
        let out = eng.on_bus_events(&evs, t);
        for ev in &out.hal_events {
            if let HalEvent::SafetyAndAdas(s) = ev {
                safety_emits += 1;
                assert_eq!(s.adas_fault_flags & ADAS_FAULT_CAM_OVERTEMP, 0);
            }
        }
    }
    assert_eq!(
        safety_emits, 1,
        "50 toggling 0x010C frames on ICA_Types=2 BM must emit strictly 1 initial snapshot"
    );

    // Real 0x0123 0xC000 + 0xBF00 end-to-end VIP -> EvtVehicleClock (0x0025) + rate limit.
    let f_c000_a: [u8; 8] = [0x00, 0xc0, 0x3b, 0xbc, 0x60, 0xc0, 0x06, 0x38];
    let f_bf00_a: [u8; 7] = [0x00, 0xbf, 0x04, 0x3d, 0x14, 0x00, 0x85];
    let out_c0 = eng.on_bus_events(
        &link.handle_rx(VipMessage::new(MSG_GCC_TELEMETRY, &f_c000_a), 10_000),
        10_000,
    );
    assert!(out_c0.hal_events.iter().any(|e| matches!(
        e,
        HalEvent::VehicleClock(vc)
            if vc.observed_mono_ms == 10_000
                && vc.global_real_time_ds() == Some(0xc060_bc3b)
                && vc.power_mode_raw() == Some(6)
    )));
    let out_bf = eng.on_bus_events(
        &link.handle_rx(VipMessage::new(MSG_GCC_TELEMETRY, &f_bf00_a), 10_300),
        10_300,
    );
    assert!(out_bf.hal_events.iter().any(|e| matches!(
        e,
        HalEvent::VehicleClock(vc)
            if vc.observed_mono_ms == 10_000
                && vc.ig_on_timer_s() == Some(20)
    )));

    // Replayed cleanly on CmdGuestReady(GUEST_CAP_EXTENDED_TELEMETRY).
    let (_, ready) = eng.handle_command(
        HalCommand::GuestReady {
            caps: GUEST_CAP_EXTENDED_TELEMETRY,
        },
        10_400,
    );
    assert!(ready.unicast_events.iter().any(|e| matches!(
        e,
        HalEvent::VehicleClock(vc)
            if vc.global_real_time_ds() == Some(0xc060_bc3b)
                && vc.ig_on_timer_s() == Some(20)
                && vc.power_mode_raw() == Some(6)
    )));
}

fn assert_0134_partial_sna_fail_closed() {
    let mut l_type_first = VipLinkState::new();
    let ev_sna_act = l_type_first.handle_rx(
        VipMessage::new(
            MSG_HEC_DISP_STATUS,
            &[0xff, 0x1f, 0, 0, 0, 0, 0, 0, 0, 0, 0xff, 2, 0, 0],
        ),
        240,
    );
    assert!(
        !ev_sna_act
            .iter()
            .any(|e| matches!(e, HwBusEvent::VehicleCapabilitiesUpdate(_))),
        "0x0134 with p[10]=0xFF SNA must not fabricate has_hud_active() == Some(false)"
    );
    let ev_then_act = l_type_first.handle_rx(
        VipMessage::new(MSG_HEC_DISP_STATUS, &[0x80, 0x02, 0x01]),
        245,
    );
    assert!(ev_then_act.iter().any(|e| matches!(
        e,
        HwBusEvent::VehicleCapabilitiesUpdate(c)
            if c.observed_blocks_mask == VEH_CAP_BLK_HEC_0134
                && c.has_hud_active() == Some(true)
                && c.hud_type == 2
    )));

    let mut l_act_first = VipLinkState::new();
    let ev_sna_type = l_act_first.handle_rx(
        VipMessage::new(
            MSG_HEC_DISP_STATUS,
            &[0xff, 0x1f, 0, 0, 0, 0, 0, 0, 0, 0, 1, 0xff, 0, 0],
        ),
        240,
    );
    assert!(
        !ev_sna_type
            .iter()
            .any(|e| matches!(e, HwBusEvent::VehicleCapabilitiesUpdate(_))),
        "0x0134 with p[11]=0xFF SNA must not fabricate hud_type == 0"
    );
    let ev_then_type = l_act_first.handle_rx(
        VipMessage::new(MSG_HEC_DISP_STATUS, &[0x80, 0x04, 0x02]),
        245,
    );
    assert!(ev_then_type.iter().any(|e| matches!(
        e,
        HwBusEvent::VehicleCapabilitiesUpdate(c)
            if c.observed_blocks_mask == VEH_CAP_BLK_HEC_0134
                && c.has_hud_active() == Some(true)
                && c.hud_type == 2
    )));
}

fn assert_0123_and_0134_0101_capabilities_convergence(
    link: &mut VipLinkState,
    eng: &mut MzdCoreEngine,
) -> VehicleCapabilitiesEvent {
    let gcc_frames: &[&[u8]] = &[
        &[0x01, 0xbf, 0x02, 0x01],
        &[0x02, 0xbf, 0x02, 0, 0, 0, 0, 0],
        &[0x03, 0xbf, 0x01, 0, 0, 0],
        &[0x04, 0xbf, 0, 0, 0, 0, 0, 0x03, 0, 0, 0, 0],
        &[0x05, 0xbf, 0x07, 0, 0, 0, 0, 0, 0],
        &[0x06, 0xbf, 0x02, 0x01, 0, 0, 0, 0, 0x01, 0],
        &[0x07, 0xbf, 0, 0, 0, 0, 0x02, 0, 0, 0, 0],
        &[0x08, 0xbf, 0x02, 0x01, 0x02, 0, 0],
        &[0x09, 0xbf, 0x03, 0, 0, 0, 0, 0x02, 0, 0, 0, 0],
        &[0x10, 0xbf, 0x02, 0, 0, 0, 0, 0x02, 0, 0, 0, 0, 0, 0x00],
        &[
            0x11, 0xbf, 0x01, 0, 0, 0x01, 0x02, 0x09, 0, 0, 0, 0, 0x01, 0, 0, 0x01,
        ],
        &[0x11, 0xbf, 0x11, 0, 0x01, 0, 0, 0, 0, 0, 0, 0],
        &[0x03, 0xc1, 0x07, 0x36, 0x00, 0x00, 0x13, 0x02, 0x01],
        &[0x04, 0xc1, 0xbd, 0x07],
    ];
    for (i, payload) in gcc_frames.iter().enumerate() {
        let t = 100 + (i as u64) * 10;
        let evs = link.handle_rx(VipMessage::new(MSG_GCC_TELEMETRY, payload), t);
        let _ = eng.on_bus_events(&evs, t);
    }

    assert_0134_partial_sna_fail_closed();

    let evs_0134_fuel_only = link.handle_rx(
        VipMessage::new(MSG_HEC_DISP_STATUS, &[0x80, 0x10, 0x01]),
        250,
    );
    assert!(!evs_0134_fuel_only
        .iter()
        .any(|e| matches!(e, HwBusEvent::VehicleCapabilitiesUpdate(_))));
    let evs_0134_act = link.handle_rx(
        VipMessage::new(
            MSG_HEC_DISP_STATUS,
            &[0xff, 0x1f, 0, 0, 0, 0, 0, 0, 0, 0, 1, 0, 0, 0],
        ),
        260,
    );
    let _ = eng.on_bus_events(&evs_0134_act, 260);
    let evs_0134_type = link.handle_rx(
        VipMessage::new(MSG_HEC_DISP_STATUS, &[0x80, 0x04, 0x02]),
        270,
    );
    let _ = eng.on_bus_events(&evs_0134_type, 270);

    let evs_0101 = link.handle_rx(
        VipMessage::new(
            MSG_WIPER_LIGHTS_TURN_STATUS,
            &[0x0f, 0, 0, 0, 0, 0, 0, 0, 0, 1, 0, 0, 0, 0, 0],
        ),
        280,
    );
    let _ = eng.on_bus_events(&evs_0101, 280);
    let evs_0101_sna = link.handle_rx(
        VipMessage::new(
            MSG_WIPER_LIGHTS_TURN_STATUS,
            &[0x0f, 0, 0, 0, 0, 0, 0, 0, 0, 0xff, 0, 0, 0, 0, 0],
        ),
        285,
    );
    assert!(!evs_0101_sna
        .iter()
        .any(|e| matches!(e, HwBusEvent::VehicleCapabilitiesUpdate(_))));

    let caps = eng.vehicle_capabilities();
    assert_full_capabilities_fields(&caps);
    caps
}

fn assert_full_capabilities_fields(caps: &VehicleCapabilitiesEvent) {
    assert_eq!(caps.observed_blocks_mask, 0xFFFF);
    assert_eq!(caps.destination_region, 2);
    assert_eq!(caps.drive_type, 1);
    assert_eq!(caps.brand, 0x07);
    assert_eq!(caps.vehicle_type, 0x0036);
    assert_eq!(caps.body_style, 0x13);
    assert_eq!(caps.gearbox_type, 0x02);
    assert_eq!(caps.amp_type, 2);
    assert_eq!(caps.bsm_type, 2);
    assert_eq!(caps.regen_type, 2);
    assert_eq!(caps.pcs_mrcc_type, 7);
    assert_eq!(caps.psm_type, 3);
    assert_eq!(caps.hud_type, 2);
    assert_eq!(caps.tire_circumference_mm(), Some(1981));
    assert_full_capabilities_features(caps);
}

fn assert_full_capabilities_features(caps: &VehicleCapabilitiesEvent) {
    assert_eq!(caps.has_bose_amp(), Some(true));
    assert_eq!(caps.has_bsm(), Some(true));
    assert_eq!(caps.has_ieloop(), Some(true));
    assert_eq!(caps.has_hud_active(), Some(true));
    assert_eq!(caps.has_psm(), Some(true));
    assert_eq!(caps.is_lhd(), Some(true));
    assert!(caps.has_feature(VEH_CAP_FEAT_MRCC_PCS));
    assert!(caps.has_feature(VEH_CAP_FEAT_FSC_LKA));
    assert!(caps.has_feature(VEH_CAP_FEAT_AUTO_LIGHT_OFF));
    assert!(caps.has_feature(VEH_CAP_FEAT_DRIVER_ID_UI));
    assert!(caps.has_feature(VEH_CAP_FEAT_CARPLAY_OEM));
    assert!(caps.has_feature(VEH_CAP_FEAT_AA_OEM));
    assert!(caps.has_feature(VEH_CAP_FEAT_TOP_VIEW));
    assert!(caps.has_feature(VEH_CAP_FEAT_REAR_WIDE_VIEW));
    assert!(!caps.has_feature(VEH_CAP_FEAT_BISG));
}

fn assert_0123_partial_sna_preserves_latched_caps(
    link: &mut VipLinkState,
    eng: &mut MzdCoreEngine,
    caps: &VehicleCapabilitiesEvent,
) {
    assert!(GccTelemetryFrame::decode(&[0x04, 0xc1, 0x00, 0x00]).is_none());
    assert!(GccTelemetryFrame::decode(&[0x04, 0xc1, 0xff, 0xff]).is_none());
    assert!(GccTelemetryFrame::decode(&[0x11, 0xbf, 0x02, 0, 0, 0, 0, 0, 0, 0, 0, 0]).is_none());
    assert!(GccTelemetryFrame::decode(&[0x11, 0xbf, 0x01, 0, 0]).is_none());
    assert!(GccTelemetryFrame::decode(&[0x07, 0xbf, 0, 0, 0, 0, 0xff, 0, 0, 0, 0]).is_none());

    let partial_bf10 = [0x10, 0xbf, 0xff, 0, 0, 0, 0, 0xff, 0, 0, 0, 0, 0, 0x00];
    let evs_partial_bf10 = link.handle_rx(VipMessage::new(MSG_GCC_TELEMETRY, &partial_bf10), 290);
    assert!(evs_partial_bf10
        .iter()
        .any(|e| matches!(e, HwBusEvent::EcoUpdate(d) if d.bisg_type == Some(0))));
    assert!(!evs_partial_bf10
        .iter()
        .any(|e| matches!(e, HwBusEvent::VehicleCapabilitiesUpdate(_))));

    let partial_c103 = [0x03, 0xc1, 0xff, 0xff, 0xff, 0x0a, 0xff, 0xff, 0xff];
    let evs_partial_c103 = link.handle_rx(VipMessage::new(MSG_GCC_TELEMETRY, &partial_c103), 291);
    assert!(evs_partial_c103
        .iter()
        .any(|e| matches!(e, HwBusEvent::EcoUpdate(d) if d.fuel_type_fallback == Some(0x0a))));
    assert!(!evs_partial_c103
        .iter()
        .any(|e| matches!(e, HwBusEvent::VehicleCapabilitiesUpdate(_))));

    let partial_bf01 = [0x01, 0xbf, 0xff, 0x01];
    let evs_partial_bf01 = link.handle_rx(VipMessage::new(MSG_GCC_TELEMETRY, &partial_bf01), 292);
    assert!(!evs_partial_bf01
        .iter()
        .any(|e| matches!(e, HwBusEvent::VehicleCapabilitiesUpdate(_))));

    assert!(
        GccTelemetryFrame::decode(&[0x06, 0xbf, 0x00, 0, 0, 0, 0, 0, 0xff, 0])
            .and_then(|f| f.to_capabilities_delta())
            .is_none()
    );
    let bf06_proven = GccTelemetryFrame::decode(&[0x06, 0xbf, 0x02, 0, 0, 0, 0, 0, 0xff, 0])
        .and_then(|f| f.to_capabilities_delta())
        .expect("BF06 with proven fsc_type=2 should still assert FSC_LKA");
    assert!(bf06_proven.has_feature(VEH_CAP_FEAT_FSC_LKA));

    assert!(GccTelemetryFrame::decode(&[
        0x11, 0xbf, 0x01, 0x00, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff,
        0xff,
    ])
    .is_none());
    assert!(GccTelemetryFrame::decode(&[
        0x11, 0xbf, 0x01, 0, 0, 0x01, 0x02, 0xff, 0, 0, 0, 0, 0x01, 0, 0, 0x01,
    ])
    .and_then(|f| f.to_capabilities_delta())
    .is_none());

    let mut cold_eng = new_test_engine();
    let bf11_only = [
        0x11, 0xbf, 0x01, 0, 0, 0x00, 0x00, 0x09, 0, 0, 0, 0, 0x00, 0, 0, 0x00,
    ];
    let _ = cold_eng.on_bus_events(
        &link.handle_rx(VipMessage::new(MSG_GCC_TELEMETRY, &bf11_only), 293),
        293,
    );
    let _ = cold_eng.on_bus_events(&evs_partial_bf01, 294);
    let _ = cold_eng.on_bus_events(&evs_partial_bf10, 295);
    let _ = cold_eng.on_bus_events(&evs_partial_c103, 296);
    let cold_caps = cold_eng.vehicle_capabilities();
    assert_eq!(cold_caps.observed_blocks_mask, VEH_CAP_BLK_BF11_P1);
    assert_eq!(cold_caps.destination_region, 9);
    assert_eq!(cold_caps.has_bose_amp(), None);
    assert_eq!(cold_caps.has_ieloop(), None);
    assert_eq!(cold_caps.is_lhd(), None);

    let _ = eng.on_bus_events(&evs_partial_bf01, 294);
    let _ = eng.on_bus_events(&evs_partial_bf10, 295);
    let _ = eng.on_bus_events(&evs_partial_c103, 296);
    assert_eq!(eng.vehicle_capabilities(), *caps);
}

fn assert_0114_0102_parking_replay(
    link: &mut VipLinkState,
    eng: &mut MzdCoreEngine,
) -> ParkingSensorsEvent {
    let p_0114 = [0x01, 1, 0, 2, 3, 1, 5, 6, 4, 0x02, 1];
    let p_0102 = [0x01, 0, 0, 0, 0, 0, 0, 0x04, 0, 0x05];
    let _ = eng.on_bus_events(
        &link.handle_rx(VipMessage::new(MSG_PARKING_SENSOR_INFO, &p_0114), 300),
        300,
    );
    let _ = eng.on_bus_events(
        &link.handle_rx(VipMessage::new(MSG_PARKING_ASSISTANCE, &p_0102), 310),
        310,
    );
    let park = eng.parking_sensors();
    assert_eq!(
        park.valid_mask,
        PARKING_VALID_SONAR_0114 | PARKING_VALID_VIEW_0102
    );
    assert!(park.is_active() && !park.is_error() && park.is_display_requested());
    assert_eq!(park.sys_variation, 2);
    assert_eq!(park.zones, [1, 2, 3, 4, 5, 6]);
    assert_eq!(park.view_system_status, 4);
    assert_eq!(park.camera_view_status, 5);
    assert!(decode_parking_sensor_info(&[0x01; 10]).is_none());
    assert!(decode_parking_sensor_info(&[0x02; 11]).is_none());
    assert!(decode_parking_assistance(&[0x01; 9]).is_none());
    assert!(decode_parking_assistance(&[0x02; 10]).is_none());
    park
}

fn assert_0116_0169_0119_dynamics_replay(
    link: &mut VipLinkState,
    eng: &mut MzdCoreEngine,
) -> VehicleDynamicsEvent {
    let real_0116 = [0x07, 0xa8, 0x27, 0x05, 0x03, 0x73, 0x0f, 0x98, 0x00, 0x03];
    let real_0169 = [0x02, 0x03, 0x4e, 0x0f];
    let _ = eng.on_bus_events(
        &link.handle_rx(VipMessage::new(MSG_YAW_RATE_BRAKE_CONTROL, &real_0116), 400),
        400,
    );
    let _ = eng.on_bus_events(
        &link.handle_rx(VipMessage::new(MSG_PT_BMS_INFO, &real_0169), 410),
        410,
    );
    let dyn_ev = eng.vehicle_dynamics();
    assert_eq!(
        dyn_ev.valid_mask,
        DYNAMICS_VALID_YAW
            | DYNAMICS_VALID_LONG_ACCEL
            | DYNAMICS_VALID_BRAKE_PRESSURE
            | DYNAMICS_VALID_LAT_ACCEL
    );
    assert_eq!(dyn_ev.yaw_rate_deg_s_x10(), Some(-6));
    assert_eq!(dyn_ev.long_accel_cm_s2(), Some(-45));
    assert_eq!(dyn_ev.brake_pressure_kpa(), Some(-19));
    assert_eq!(dyn_ev.lat_accel_cm_s2(), Some(-82));

    let (sparse_yaw, sparse_src) =
        decode_yaw_brake_dynamics(&[0x01, 0x20, 0x20, 0x04]).expect("sparse 0x0116 yaw-only");
    assert_eq!(sparse_src, DYNAMICS_VALID_YAW);
    assert_eq!(sparse_yaw.valid_mask, DYNAMICS_VALID_YAW);
    assert_eq!(sparse_yaw.long_accel_cm_s2, DYNAMICS_INVALID_I16);

    assert!(decode_lateral_accel_dynamics(&[0x01, 0x03, 0x4e, 0x0f]).is_none());
    assert!(decode_lateral_accel_dynamics(&[0x03, 0x03, 0x4e, 0x0f]).is_none());
    assert!(decode_lateral_accel_dynamics(&[0x82, 0x03, 0x4e, 0x0f]).is_none());
    assert!(decode_lateral_accel_dynamics(&[0x02, 0x03, 0x4e]).is_none());
    assert!(decode_yaw_brake_dynamics(&[0x07; 9]).is_none());
    assert!(decode_yaw_brake_dynamics(&[0x87; 10]).is_none());
    assert!(decode_yaw_brake_dynamics(&[0x00; 10]).is_none());

    let raw_119_bleed = [0x7e, 0x0a, 0x5e, 0x00, 0x00, 0x00, 0x00, 0x98, 0x00, 0x03];
    let evs_119 = link.handle_rx(VipMessage::new(MSG_EPAS_CONTROL, &raw_119_bleed), 420);
    assert!(!evs_119.iter().any(|e| matches!(
        e,
        HwBusEvent::VehicleDynamicsUpdate { .. } | HwBusEvent::SteeringAngle(_)
    )));
    dyn_ev
}

#[test]
fn tier2_0123_capabilities_0134_0101_0114_0102_0116_0169_decoders_and_0119_bleed_isolation() {
    let mut link = VipLinkState::default();
    let mut eng = new_test_engine();
    let caps = assert_0123_and_0134_0101_capabilities_convergence(&mut link, &mut eng);
    assert_0123_partial_sna_preserves_latched_caps(&mut link, &mut eng, &caps);
    let park = assert_0114_0102_parking_replay(&mut link, &mut eng);
    let dyn_ev = assert_0116_0169_0119_dynamics_replay(&mut link, &mut eng);

    let (_, ready) = eng.handle_command(
        HalCommand::GuestReady {
            caps: GUEST_CAP_EXTENDED_TELEMETRY,
        },
        500,
    );
    assert!(ready
        .unicast_events
        .iter()
        .any(|e| matches!(e, HalEvent::VehicleCapabilities(c) if c == &caps)));
    assert!(ready
        .unicast_events
        .iter()
        .any(|e| matches!(e, HalEvent::ParkingSensors(p) if p == &park)));
    assert!(ready
        .unicast_events
        .iter()
        .any(|e| matches!(e, HalEvent::VehicleDynamics(d) if d == &dyn_ev)));
}

fn assert_0157_0106_0143_warning_decoders() -> ([u8; 16], [u8; 14], [u8; 13]) {
    let mut p_0157_healthy = [0u8; 16];
    p_0157_healthy[0] = 0x01;
    p_0157_healthy[15] = 0x01;
    let w_0157_h = decode_pcm_warning_status_2_warnings(&p_0157_healthy).unwrap();
    assert_eq!(w_0157_h.valid_mask, WARN_SRC_0157);
    assert_eq!(w_0157_h.warning_bits_lo, 0);

    let p_0157_all = [0x01, 2, 1, 1, 1, 1, 1, 1, 0, 1, 1, 0, 2, 2, 1, 1];
    let w_0157_all = decode_pcm_warning_status_2_warnings(&p_0157_all).unwrap();
    assert_eq!(
        w_0157_all.warning_bits_lo,
        WARN_MIL
            | WARN_GLOWPLUG
            | WARN_BATTERY_CHARGING
            | WARN_FUEL_CAP_OFF
            | WARN_OIL_PRESSURE
            | WARN_FUEL_FILTER
            | WARN_OIL_DETERIORATE
            | WARN_DPF
            | WARN_SEDIMENT
            | WARN_OIL_LEVEL
            | WARN_ETC
            | WARN_AFTER_RUN_COOL
    );
    for &idx in &[1usize, 2, 3, 4, 5, 6, 7, 9, 10, 12, 13, 14] {
        let mut bad = p_0157_healthy;
        bad[idx] = 0xff;
        assert!(decode_pcm_warning_status_2_warnings(&bad).is_none());
    }
    assert!(decode_pcm_warning_status_2_warnings(&[0x01; 15]).is_none());
    assert!(decode_pcm_warning_status_2_warnings(&[0x02; 16]).is_none());

    let p_0106_healthy = [0x01, 0x05, 0, 0, 0, 0, 0, 0x03, 0, 0, 0, 0, 0x09, 0];
    let w_0106_h = decode_pcm_warning_status_1_warnings(&p_0106_healthy).unwrap();
    assert_eq!(w_0106_h.valid_mask, WARN_SRC_0106);
    assert_eq!(w_0106_h.warning_bits_lo, 0);

    let p_0106_all = [0x01, 0x05, 0, 0, 1, 1, 0, 0x03, 1, 0, 1, 1, 0x09, 0];
    let w_0106_all = decode_pcm_warning_status_1_warnings(&p_0106_all).unwrap();
    assert_eq!(
        w_0106_all.warning_bits_lo,
        WARN_GLOBAL_CONFIG | WARN_OIL_PSOL | WARN_BRAKE_SW_FAIL | WARN_BMS | WARN_REGEN_BRK_FAIL
    );
    for &idx in &[4usize, 5, 8, 10, 11] {
        let mut bad = p_0106_healthy;
        bad[idx] = 0xff;
        assert!(decode_pcm_warning_status_1_warnings(&bad).is_none());
    }
    assert!(decode_pcm_warning_status_1_warnings(&[0x01; 13]).is_none());

    let p_0143_cold = [0xff, 0x0f, 0, 0, 3, 0, 0, 0, 0, 0, 0, 0, 0];
    let w_0143_cold = decode_cluster_warnings_telltales(&p_0143_cold).unwrap();
    assert_eq!(w_0143_cold.valid_mask, WARN_SRC_0143);
    assert_eq!(w_0143_cold.warning_bits_lo, 0);
    assert!(w_0143_cold.is_coolant_cold());
    assert!(!w_0143_cold.is_coolant_overheat());

    let p_0143_all = [0xff, 0x0f, 0, 1, 2, 1, 1, 0, 4, 0, 1, 0, 0];
    let w_0143_all = decode_cluster_warnings_telltales(&p_0143_all).unwrap();
    assert_eq!(
        w_0143_all.warning_bits_lo,
        WARN_COOLANT_TEMP_HIGH | WARN_FREEZE_ICE | WARN_LOW_FUEL | WARN_TPMS | WARN_AWD_4X4
    );
    assert!(w_0143_all.is_coolant_overheat());
    assert_eq!(w_0143_all.tpms_state_raw, 4);
    let p_0143_bulk = [0x01, 0, 1, 1, 1, 1, 0, 2, 0, 1, 0, 0];
    let w_0143_bulk = decode_cluster_warnings_telltales(&p_0143_bulk).unwrap();
    assert_eq!(w_0143_bulk.warning_bits_lo, w_0143_all.warning_bits_lo);
    assert_eq!(w_0143_bulk.coolant_warn_raw, 1);
    assert!(decode_cluster_warnings_telltales(&[0x04, 1]).is_none());
    let mut p_0143_sna = p_0143_cold;
    p_0143_sna[8] = 0xff;
    assert!(decode_cluster_warnings_telltales(&p_0143_sna).is_none());

    (p_0157_healthy, p_0106_healthy, p_0143_cold)
}

fn assert_0102_0158_014f_warning_and_tsr_decoders() -> ([u8; 10], VehicleWarningsEvent, [u8; 8]) {
    let p_0102_all = [0x01, 2, 1, 3, 0, 1, 1, 0x02, 0x00, 0x01];
    let w_0102_all = decode_parking_assistance_warnings(&p_0102_all).unwrap();
    assert_eq!(w_0102_all.valid_mask, WARN_SRC_0102);
    assert_eq!(
        w_0102_all.warning_bits_lo,
        WARN_EPB_RED
            | WARN_EPB_MALFUNCTION
            | WARN_ACTIVE_BONNET
            | WARN_EVP_MALFUNCTION
            | WARN_RUNFLAT
    );
    assert_eq!(w_0102_all.epb_disp_raw, 1);
    for idx in 1..=6 {
        let mut bad = [0x01, 0, 0, 0, 0, 0, 0, 0, 0, 0];
        bad[idx] = 0xff;
        assert!(decode_parking_assistance_warnings(&bad).is_none());
    }

    let p_0158_healthy = [0x1f, 0, 0, 0, 0x03, 0, 0x10, 0x02];
    let w_0158_h = decode_powertrain_group_warnings(&p_0158_healthy).unwrap();
    assert_eq!(w_0158_h.valid_mask, WARN_SRC_0158);
    assert_eq!(w_0158_h.warning_bits_lo, 0);
    let p_0158_all = [0x1f, 1, 0, 1, 0x03, 0, 0x10, 0x02];
    let w_0158_all = decode_powertrain_group_warnings(&p_0158_all).unwrap();
    assert_eq!(
        w_0158_all.warning_bits_lo,
        WARN_OIL_LEVEL_PT | WARN_OVER_REV
    );
    assert!(decode_powertrain_group_warnings(&[0x1f, 0xff, 0, 0, 3, 0, 0, 0]).is_none());
    assert!(decode_powertrain_group_warnings(&[0x1f, 0, 0, 0xff, 3, 0, 0, 0]).is_none());
    assert!(decode_powertrain_group_warnings(&[0x01, 1, 0, 1, 3, 0, 0, 0]).is_none());

    assert_eq!(decode_tsr_control(&[0x01, 2, 1]), Some((2, 1)));
    assert!(decode_tsr_control(&[0x01, 0xff, 1]).is_none());
    assert!(decode_tsr_control(&[0x01, 2, 0xff]).is_none());
    assert!(decode_tsr_control(&[0x02, 2, 1]).is_none());
    assert!(decode_tsr_control(&[0x01, 2]).is_none());

    (p_0102_all, w_0102_all, p_0158_healthy)
}

#[test]
fn hud_status_tsr_and_vehicle_warnings_decoders_and_engine_e2e() {
    let (p_0157_healthy, p_0106_healthy, p_0143_cold) = assert_0157_0106_0143_warning_decoders();
    let (p_0102_all, w_0102_all, p_0158_healthy) = assert_0102_0158_014f_warning_and_tsr_decoders();

    let mut link = VipLinkState::new();
    let mut eng = new_test_engine();
    let p_0124_eq = [
        0xff, 0x3f, 0x00, 0x02, 0x00, 0x01, 0x00, 0x00, 0x0d, 0x01, 0x00, 0x19, 0x03, 0x00, 0x01,
        0x00,
    ];
    let p_0134_mono = [
        0xff, 0x1f, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x01,
    ];
    for (id, bytes) in [
        (MSG_IGNITION_STATUS_5SEC, &[0x01, 0x05][..]),
        (MSG_HEC_DISP_CONFIG, p_0124_eq.as_slice()),
        (MSG_HEC_DISP_STATUS, p_0134_mono.as_slice()),
        (MSG_TSR_CONTROL, &[0x01, 0x01, 0x02]),
        (MSG_PCM_WARNING_STATUS_2, &p_0157_healthy),
        (MSG_PCM_WARNING_STATUS_1, &p_0106_healthy),
        (MSG_CLUSTER_WARNINGS, &p_0143_cold),
        (MSG_PARKING_ASSISTANCE, &p_0102_all),
        (MSG_POWERTRAIN_WARNINGS, &p_0158_healthy),
    ] {
        let evs = link.handle_rx(VipMessage::new(id, bytes), 100);
        let _ = eng.on_bus_events(&evs, 100);
    }
    let _ = eng.tick(100 + mzdd_core::engine::WARNING_SET_DEBOUNCE_DEFAULT_MS);
    let hs = eng.hud_status();
    assert_eq!(
        hs.valid_mask,
        HUD_VALID_EQUIPPED | HUD_VALID_ACTIVE | HUD_VALID_TYPE | HUD_VALID_TSR | HUD_VALID_OWNER
    );
    assert_eq!(hs.is_equipped(), Some(true));
    assert_eq!(hs.is_active(), Some(true));
    assert_eq!(hs.hud_type(), Some(HUD_TYPE_MONO_COMBINER));
    assert_eq!(hs.tsr(), Some((1, 2)));
    assert_eq!(hs.owner, HUD_OWNER_NONE);

    let vw = eng.vehicle_warnings();
    assert_eq!(
        vw.valid_mask,
        WARN_SRC_0157 | WARN_SRC_0106 | WARN_SRC_0143 | WARN_SRC_0102 | WARN_SRC_0158
    );
    assert_eq!(vw.active_warning_bits(), w_0102_all.warning_bits_lo);
    assert!(vw.is_coolant_cold());

    let (_, ready) = eng.handle_command(
        HalCommand::GuestReady {
            caps: GUEST_CAP_EXTENDED_TELEMETRY,
        },
        200,
    );
    assert!(ready
        .unicast_events
        .iter()
        .any(|e| matches!(e, HalEvent::HudStatus(h) if h == &hs)));
    assert!(ready
        .unicast_events
        .iter()
        .any(|e| matches!(e, HalEvent::VehicleWarnings(w) if w == &vw)));

    let mut eng_no_hud = new_test_engine();
    let mut p_0124_no = p_0124_eq;
    p_0124_no[9] = 0x00;
    let mut p_0134_no = p_0134_mono;
    p_0134_no[10] = 0x00;
    p_0134_no[11] = 0x00;
    let _ = eng_no_hud.on_bus_events(
        &link.handle_rx(VipMessage::new(MSG_HEC_DISP_CONFIG, &p_0124_no), 300),
        300,
    );
    let _ = eng_no_hud.on_bus_events(
        &link.handle_rx(VipMessage::new(MSG_HEC_DISP_STATUS, &p_0134_no), 310),
        310,
    );
    assert_eq!(eng_no_hud.hud_status().is_equipped(), Some(false));
    assert_eq!(eng_no_hud.hud_status().is_active(), Some(false));
    assert_eq!(eng_no_hud.hud_status().hud_type, HUD_TYPE_NONE);
    assert_eq!(eng_no_hud.hud_status().hud_type(), Some(HUD_TYPE_NONE));
}

fn assert_0167_and_0143_washer_equip_decoders() -> [u8; 13] {
    for valid in [0u8, 2, 4, 5, 6] {
        assert_eq!(decode_ignition_timer_5sec(&[0x01, valid]), Some(valid));
    }
    assert_eq!(decode_ignition_timer_5sec(&[0x02, 5]), None);
    assert_eq!(decode_ignition_timer_5sec(&[0x04, 5]), None);
    assert_eq!(decode_ignition_timer_5sec(&[0x00, 5]), None);
    assert_eq!(decode_ignition_timer_5sec(&[0x01]), None);
    assert_eq!(decode_ignition_timer_5sec(&[0x81, 5]), None);
    assert_eq!(decode_ignition_timer_5sec(&[0x81, 5, 0]), None);
    for invalid in [1u8, 3, 7, 0xff] {
        assert_eq!(decode_ignition_timer_5sec(&[0x01, invalid]), None);
    }

    let mut p143 = [0xff, 0x0f, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0];
    assert_eq!(decode_cluster_washer_level_equipped(&p143), Some(false));
    p143[7] = 1;
    assert_eq!(decode_cluster_washer_level_equipped(&p143), Some(true));
    p143[7] = 2;
    assert_eq!(decode_cluster_washer_level_equipped(&p143), None);
    p143[7] = 0xff;
    assert_eq!(decode_cluster_washer_level_equipped(&p143), None);

    let mut p143_bulk = [0x01, 0, 0, 0, 0, 0, 1, 0, 0, 0, 0, 0];
    assert_eq!(decode_cluster_washer_level_equipped(&p143_bulk), Some(true));
    p143_bulk[6] = 0;
    assert_eq!(
        decode_cluster_washer_level_equipped(&p143_bulk),
        Some(false)
    );
    p143_bulk[6] = 0xff;
    assert_eq!(decode_cluster_washer_level_equipped(&p143_bulk), None);
    assert_eq!(decode_cluster_washer_level_equipped(&[0x04, 1]), None);
    p143
}

fn assert_adas_sna_and_oor_guards() {
    let scbs_sna =
        decode_scbs_control_frame(&[0x01, 0, 0xff, 0xff, 0, 1, 0, 0, 0, 0, 0xff, 1]).unwrap();
    assert_eq!(scbs_sna.safety.adas_fault_flags, 0);
    assert!(!scbs_sna.cam_overtemp_raw);
    let scbs_oor = decode_scbs_control_frame(&[0x01, 0, 2, 3, 0, 1, 0, 0, 0, 0, 2, 1]).unwrap();
    assert_eq!(scbs_oor.safety.adas_fault_flags, 0);
    assert!(!scbs_oor.cam_overtemp_raw);

    let sb_sna =
        decode_smart_brake_system_status(&[0x01, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0xff, 0xff])
            .unwrap();
    assert_eq!(sb_sna.adas_fault_flags, 0);
    let sb_oor =
        decode_smart_brake_system_status(&[0x01, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 2, 2])
            .unwrap();
    assert_eq!(sb_oor.adas_fault_flags, 0);

    let ccm_sna = decode_ccm_information(&[0x7f, 0, 0xff, 0, 0, 0xff, 0, 0, 0]).unwrap();
    assert_eq!(ccm_sna.adas_fault_flags, 0);
    let ccm_oor = decode_ccm_information(&[0x7f, 0, 2, 0, 0, 8, 0, 0, 0]).unwrap();
    assert_eq!(ccm_oor.adas_fault_flags, 0);
    let ccm_max_valid = decode_ccm_information(&[0x7f, 0, 1, 0, 0, 7, 0, 0, 0]).unwrap();
    assert_eq!(
        ccm_max_valid.adas_fault_flags,
        ADAS_FAULT_DRSS_FAIL | ADAS_FAULT_RADAR_BLOCKED
    );
}

fn assert_fbcm_and_wiper_sna_and_oor_guards() {
    let fbcm_sna = decode_fbcm_info_group(&[0x01, 0, 0, 0, 0, 0, 0, 0xff, 0xff]).unwrap();
    assert_eq!(fbcm_sna.exterior_lamp_mask & EXT_LAMP_HEADLIGHT_FAULT, 0);
    assert_eq!(fbcm_sna.oil_pressure_warn, 0);
    for oor in [3u8, 4, 0xfe] {
        let fbcm_oor = decode_fbcm_info_group(&[0x01, 0, 0, 0, 0, 0, 0, oor, oor]).unwrap();
        assert_eq!(fbcm_oor.exterior_lamp_mask & EXT_LAMP_HEADLIGHT_FAULT, 0);
        assert_eq!(fbcm_oor.oil_pressure_warn, 0);
    }
    for ok in [1u8, 2] {
        let fbcm_ok = decode_fbcm_info_group(&[0x01, 0, 0, 0, 0, 0, 0, ok, 1]).unwrap();
        assert_eq!(fbcm_ok.oil_pressure_warn, ok);
        assert_ne!(fbcm_ok.exterior_lamp_mask & EXT_LAMP_HEADLIGHT_FAULT, 0);
    }

    let wiper_sna =
        decode_wiper_lights_turn_status(&[0x0f, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0xff, 0, 0, 0xff])
            .unwrap();
    assert_eq!(wiper_sna.washer_fluid_level, 0);
    assert_eq!(wiper_sna.brake_fluid_level, 0);
    for oor in [2u8, 3, 4, 0xfe] {
        let wiper_oor =
            decode_wiper_lights_turn_status(&[0x0f, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, oor, 0, 0, oor])
                .unwrap();
        assert_eq!(wiper_oor.washer_fluid_level, 0);
        assert_eq!(wiper_oor.brake_fluid_level, 0);
    }
    let wiper_low =
        decode_wiper_lights_turn_status(&[0x0f, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1, 0, 0, 1]).unwrap();
    assert_eq!(wiper_low.washer_fluid_level, 1);
    assert_eq!(wiper_low.brake_fluid_level, 1);
}

fn assert_tpms_sna_and_oor_guards() {
    let (_, tpms_sna) = decode_tpms_lamp_control(&[0x01, 0xff, 0xff, 0xff, 0, 0, 0]).unwrap();
    assert!(!tpms_sna.is_tpms_warning());
    assert_eq!(tpms_sna.tpms_buzzer, 0);
    assert_eq!(tpms_sna.tpms_display, 0);
    assert_eq!(tpms_sna.tpms_lamp, 0);
    for oor in [3u8, 4, 0xfe] {
        let (_, tpms_oor) = decode_tpms_lamp_control(&[0x01, oor, oor, oor, 0, 0, 0]).unwrap();
        assert!(!tpms_oor.is_tpms_warning());
        assert_eq!(tpms_oor.tpms_buzzer, 0);
        assert_eq!(tpms_oor.tpms_display, 0);
        assert_eq!(tpms_oor.tpms_lamp, 0);
    }
    for ok in [1u8, 2] {
        let (_, tpms_ok) = decode_tpms_lamp_control(&[0x01, 1, ok, ok, 0, 0, 0]).unwrap();
        assert!(tpms_ok.is_tpms_warning());
        assert_eq!(tpms_ok.tpms_buzzer, 1);
        assert_eq!(tpms_ok.tpms_display, ok);
        assert_eq!(tpms_ok.tpms_lamp, ok);
    }
}

#[test]
fn ignition_5sec_0167_washer_equip_0143_and_sna_rejection_decoders() {
    let mut p143 = assert_0167_and_0143_washer_equip_decoders();
    assert_adas_sna_and_oor_guards();
    assert_fbcm_and_wiper_sna_and_oor_guards();
    assert_tpms_sna_and_oor_guards();

    let mut link = VipLinkState::new();
    let evs_118 = link.handle_rx(
        VipMessage::new(
            MSG_HEC_ILLUMINATION_STATUS,
            &[0x01, 0, 0, 0, 0x05, 0, 1, 0, 0, 0x04, 0],
        ),
        100,
    );
    assert!(evs_118
        .iter()
        .any(|e| matches!(e, HwBusEvent::IgnitionCtrlRaw(4))));
    let evs_167 = link.handle_rx(
        VipMessage::new(MSG_IGNITION_STATUS_5SEC, &[0x01, 0x05]),
        200,
    );
    assert!(evs_167
        .iter()
        .any(|e| matches!(e, HwBusEvent::IgnitionTimer5SecRaw(5))));
    let evs_167_6s = link.handle_rx(
        VipMessage::new(MSG_IGNITION_STATUS_5SEC, &[0x04, 0x05]),
        210,
    );
    assert!(evs_167_6s.is_empty());
    p143[7] = 1;
    let evs_143 = link.handle_rx(VipMessage::new(MSG_CLUSTER_WARNINGS, &p143), 300);
    assert!(evs_143
        .iter()
        .any(|e| matches!(e, HwBusEvent::WasherLevelEquipped(true))));
}
