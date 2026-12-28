// SPDX-License-Identifier: GPL-3.0-or-later
//! Powertrain, extended Tier-1/Tier-2 telemetry, HUD/warnings, and GNSS conformance scenarios.

use super::client_helpers::{
    assert_legacy_received_none, connect_hal, connect_legacy_and_opt_in_clients,
    recv_event_matching, send_cmd_expect,
};
use super::{CarStimulus, ConformanceBackend};
use mzd_protocol::{
    endpoint_path, AckStatus, GnssFixObservation, GnssFixQuality, HalClient, HalCommand, HalEvent,
    HalFrame, HudGuidanceSource, StateShmReader, TimeSource, GUEST_CAP_EXTENDED_TELEMETRY,
    HUD_OWNER_NONE, HUD_TYPE_COLOR_COMBINER, STATE_SHM_FILE, VEH_CAP_FEAT_AUTO_LIGHT_OFF, WARN_BMS,
    WARN_EPB_MALFUNCTION, WARN_LOW_FUEL, WARN_MIL, WARN_OVER_REV, WARN_SRC_0102, WARN_SRC_0106,
    WARN_SRC_0143, WARN_SRC_0157, WARN_SRC_0158, WARN_TPMS,
};
use mzdd_core::time::civil_to_utc_ms;
use std::path::Path;
use std::thread;
use std::time::{Duration, Instant};

/// Scenario 11: Additive `EvtPowertrain` (`0x0016`) incremental merge across all 5 Tier-1 sources,
/// `steering_deg_x10` propagation to `state.shm` + `EvtVehicle`, and initial-connect replay.
pub fn scenario_powertrain_telemetry_merge_replay_and_steering_angle(
    b: &mut dyn ConformanceBackend,
) {
    let ctx = b.name();
    let shm = StateShmReader::open(&endpoint_path(b.run_dir(), STATE_SHM_FILE)).unwrap();
    let (mut hal, _, init) = connect_hal(b.run_dir());

    // Before any powertrain frame arrives, connect burst omits EvtPowertrain.
    assert!(
        !init.iter().any(|e| matches!(e, HalEvent::Powertrain(_))),
        "[{ctx}] fresh backend should not replay empty EvtPowertrain"
    );

    // 1. PCM throttle frame (0x015B): 25.06 km/h, 1478 RPM, pedal=145.
    b.stimulate(CarStimulus::PowertrainThrottle {
        pcm_speed_kph_x100: 2_506,
        rpm: 1_478,
        accel_pedal_raw: 145,
    });
    let pt1 = recv_event_matching(&mut hal, Duration::from_secs(1), |ev| match ev {
        HalEvent::Powertrain(pt) if pt.engine_rpm == Some(1_478) => Some(*pt),
        _ => None,
    });
    assert_eq!(pt1.pcm_speed_kph_x100, Some(2_506));
    assert_eq!(pt1.accel_pedal_raw, Some(145));
    assert_eq!(pt1.coolant_temp_c, None);

    // 2. Coolant + baro (0x0107), odometer + ambient (0x0123 0xC001), CAN battery (0x0123 0xC000), fuel (0x011B).
    b.stimulate(CarStimulus::PowertrainCoolantBaro {
        coolant_temp_c: 85,
        baro_kpa: 98,
    });
    b.stimulate(CarStimulus::PowertrainOdometerAmbient {
        odometer_km: 123_456,
        ambient_temp_c: -2,
    });
    b.stimulate(CarStimulus::PowertrainCanBatteryMv(14_500));
    b.stimulate(CarStimulus::PowertrainFuelLevel(60));

    let pt2 = recv_event_matching(&mut hal, Duration::from_secs(1), |ev| match ev {
        HalEvent::Powertrain(pt) if pt.fuel_level_raw == Some(60) => Some(*pt),
        _ => None,
    });
    assert_eq!(pt2.engine_rpm, Some(1_478));
    assert_eq!(pt2.coolant_temp_c, Some(85));
    assert_eq!(pt2.baro_kpa, Some(98));
    assert_eq!(pt2.odometer_km, Some(123_456));
    assert_eq!(pt2.ambient_temp_c, Some(-2));
    assert_eq!(pt2.can_battery_mv, Some(14_500));

    // 3. EPAS frame without bit 0 angle (`mask=0x7E` with bleed) updates torque/power, preserves steering=0.
    b.stimulate(CarStimulus::PowertrainEpas {
        steering_deg_x10: None,
        assist_power: 10,
        steering_torque: -34,
    });
    let pt3 = recv_event_matching(&mut hal, Duration::from_secs(1), |ev| match ev {
        HalEvent::Powertrain(pt) if pt.steering_torque == Some(-34) => Some(*pt),
        _ => None,
    });
    assert_eq!(pt3.epas_assist_power, Some(10));
    assert_eq!(shm.read().steering_deg_x10, 0);

    // 4. EPAS frame with valid steering angle (-24.5 deg) updates state.shm + EvtVehicle + EvtPowertrain.
    b.stimulate(CarStimulus::PowertrainEpas {
        steering_deg_x10: Some(-245),
        assist_power: 6,
        steering_torque: 32,
    });
    let pt4 = recv_event_matching(&mut hal, Duration::from_secs(1), |ev| match ev {
        HalEvent::Powertrain(pt) if pt.steering_torque == Some(32) => Some(*pt),
        _ => None,
    });
    assert_eq!(pt4.epas_assist_power, Some(6));
    assert_eq!(shm.read().steering_deg_x10, -245);

    // 5. Newly connecting client receives full merged EvtPowertrain snapshot in connect burst.
    let (mut cli2, _, init2) = connect_hal(b.run_dir());
    let replayed = init2
        .iter()
        .find_map(|ev| match ev {
            HalEvent::Powertrain(pt) => Some(*pt),
            _ => None,
        })
        .or_else(|| {
            let deadline = Instant::now() + Duration::from_secs(1);
            while Instant::now() < deadline {
                if let Ok(Some(HalFrame::Event(HalEvent::Powertrain(pt)))) = cli2.try_recv() {
                    return Some(pt);
                }
                thread::sleep(Duration::from_millis(2));
            }
            None
        })
        .unwrap_or_else(|| panic!("[{ctx}] late-connecting client missed EvtPowertrain replay"));
    assert_eq!(replayed, pt4);
}

fn is_tier1_extended_event(ev: &HalEvent) -> bool {
    matches!(
        ev,
        HalEvent::KeylessAndDriver(_)
            | HalEvent::BodyLightingWipers(_)
            | HalEvent::SafetyAndAdas(_)
            | HalEvent::VehicleClock(_)
    )
}

fn verify_live_keyless_body_safety_clock(
    b: &mut dyn ConformanceBackend,
    opt_in: &mut HalClient,
    ctx: &str,
) {
    b.stimulate(CarStimulus::KeylessStartGreen { driver_id: 2 });
    let got_k = recv_event_matching(opt_in, Duration::from_secs(1), |ev| match ev {
        HalEvent::KeylessAndDriver(k) if k.driver_id() == Some(2) && k.is_key_green() => Some(*k),
        _ => None,
    });
    assert_eq!(got_k.driver_id(), Some(2), "[{ctx}]");

    b.stimulate(CarStimulus::BodyPassengerDoorHighBeamStop);
    let got_b = recv_event_matching(opt_in, Duration::from_secs(1), |ev| match ev {
        HalEvent::BodyLightingWipers(bv)
            if bv.passenger_door_ajar() && bv.is_high_beam() && bv.is_brake_lamp_on() =>
        {
            Some(*bv)
        }
        _ => None,
    });
    assert!(got_b.any_door_ajar(), "[{ctx}]");

    b.stimulate(CarStimulus::SafetyBuckledBsmLeftTpms);
    let got_s = recv_event_matching(opt_in, Duration::from_secs(1), |ev| match ev {
        HalEvent::SafetyAndAdas(sv)
            if sv.driver_seatbelt_buckled() == Some(true)
                && sv.is_bsm_left_alert()
                && sv.is_tpms_warning() =>
        {
            Some(*sv)
        }
        _ => None,
    });
    assert!(got_s.is_tpms_warning(), "[{ctx}]");

    b.stimulate(CarStimulus::VehicleClock {
        global_real_time_ds: 0xc060_bc9f,
        ig_on_timer_s: 342,
        power_mode_raw: 7,
    });
    let got_vc = recv_event_matching(opt_in, Duration::from_secs(1), |ev| match ev {
        HalEvent::VehicleClock(vc)
            if vc.global_real_time_ds() == Some(0xc060_bc9f)
                && vc.ig_on_timer_s() == Some(342)
                && vc.power_mode_raw() == Some(7) =>
        {
            Some(*vc)
        }
        _ => None,
    });
    // Offline Guest-side GlobalRealTimeAnchor reconstruction works identically on both backends!
    let anchor =
        mzd_protocol::time_helper::GlobalRealTimeAnchor::new(1_775_835_045_000, 0xc060_bc3b)
            .expect("valid anchor");
    let obs = anchor
        .reconstruct_time_observation(&got_vc, 250)
        .expect("reconstruct VehicleBus UTC");
    assert_eq!(obs.source, TimeSource::VehicleBus, "[{ctx}]");
    assert_eq!(obs.utc_ms, Some(1_775_835_055_000), "[{ctx}]");
}

fn verify_late_keyless_body_safety_replay(run_dir: &Path, ctx: &str) {
    let (mut late, _, _) = connect_hal(run_dir);
    let (_ack, pre_ack) = send_cmd_expect(
        &mut late,
        103,
        HalCommand::GuestReady {
            caps: GUEST_CAP_EXTENDED_TELEMETRY,
        },
        AckStatus::Ok,
        ctx,
    );
    let (mut saw_k, mut saw_b, mut saw_s, mut saw_vc) = (false, false, false, false);
    for ev in pre_ack {
        match ev {
            HalEvent::KeylessAndDriver(k) => {
                assert_eq!(k.driver_id(), Some(2), "[{ctx}]");
                assert!(k.is_key_green(), "[{ctx}]");
                saw_k = true;
            }
            HalEvent::BodyLightingWipers(bv) => {
                assert!(bv.passenger_door_ajar(), "[{ctx}]");
                assert!(bv.is_high_beam(), "[{ctx}]");
                assert!(bv.is_brake_lamp_on(), "[{ctx}]");
                saw_b = true;
            }
            HalEvent::SafetyAndAdas(sv) => {
                assert_eq!(sv.driver_seatbelt_buckled(), Some(true), "[{ctx}]");
                assert!(sv.is_bsm_left_alert(), "[{ctx}]");
                assert!(sv.is_tpms_warning(), "[{ctx}]");
                saw_s = true;
            }
            HalEvent::VehicleClock(vc) => {
                assert_eq!(vc.global_real_time_ds(), Some(0xc060_bc9f), "[{ctx}]");
                assert_eq!(vc.ig_on_timer_s(), Some(342), "[{ctx}]");
                assert_eq!(vc.power_mode_raw(), Some(7), "[{ctx}]");
                saw_vc = true;
            }
            _ => {}
        }
    }
    assert!(
        saw_k && saw_b && saw_s && saw_vc,
        "[{ctx}] late opted-in client missing pre-Ack latched replay: k={saw_k} b={saw_b} s={saw_s} vc={saw_vc}"
    );
}

/// Scenario 14: Additive extended telemetry (`EvtKeylessAndDriver` `0x0019`,
/// `EvtBodyLightingWipers` `0x001A`, `EvtSafetyAndAdas` `0x001B`) strictly gated on
/// `GUEST_CAP_EXTENDED_TELEMETRY`: legacy clients never receive them; opted-in clients receive
/// live updates AND latched connect snapshots on `CmdGuestReady`.
pub fn scenario_extended_keyless_body_safety_gating_and_latched_replay(
    b: &mut dyn ConformanceBackend,
) {
    let ctx = b.name();
    let label = "0x0019..=0x001B or 0x0025";
    let (mut legacy, mut opt_in) =
        connect_legacy_and_opt_in_clients(b.run_dir(), ctx, 101, label, is_tier1_extended_event);

    verify_live_keyless_body_safety_clock(b, &mut opt_in, ctx);
    assert_legacy_received_none(&mut legacy, ctx, label, is_tier1_extended_event);
    verify_late_keyless_body_safety_replay(b.run_dir(), ctx);
}

fn is_tier2_extended_event(ev: &HalEvent) -> bool {
    matches!(
        ev,
        HalEvent::VehicleCapabilities(_)
            | HalEvent::ParkingSensors(_)
            | HalEvent::VehicleDynamics(_)
    )
}

fn verify_live_caps_parking_dynamics(
    b: &mut dyn ConformanceBackend,
    opt_in: &mut HalClient,
    ctx: &str,
) {
    b.stimulate(CarStimulus::VehicleCapabilitiesTrim);
    let got_cap = recv_event_matching(opt_in, Duration::from_secs(1), |ev| match ev {
        HalEvent::VehicleCapabilities(c)
            if c.has_bose_amp() == Some(true)
                && c.has_bsm() == Some(true)
                && c.has_ieloop() == Some(true)
                && c.has_hud_active() == Some(true)
                && c.is_lhd() == Some(true)
                && c.tire_circumference_mm() == Some(1981)
                && c.has_feature(VEH_CAP_FEAT_AUTO_LIGHT_OFF) =>
        {
            Some(*c)
        }
        _ => None,
    });
    assert_eq!(got_cap.brand, 0x07, "[{ctx}]");
    assert_eq!(got_cap.vehicle_type, 0x0036, "[{ctx}]");
    assert_eq!(got_cap.gearbox_type, 0x02, "[{ctx}]");

    b.stimulate(CarStimulus::ParkingSensorsZoneAlert);
    let got_park = recv_event_matching(opt_in, Duration::from_secs(1), |ev| match ev {
        HalEvent::ParkingSensors(p)
            if p.has_sonar()
                && p.has_view()
                && p.is_active()
                && p.is_display_requested()
                && p.zones == [1, 2, 3, 4, 5, 6]
                && p.view_system_status == 4
                && p.camera_view_status == 5 =>
        {
            Some(*p)
        }
        _ => None,
    });
    assert_eq!(got_park.front_zones(), Some([1, 2, 3]), "[{ctx}]");
    assert_eq!(got_park.rear_zones(), Some([4, 5, 6]), "[{ctx}]");

    b.stimulate(CarStimulus::VehicleDynamicsTurnAndBrake);
    let got_dyn = recv_event_matching(opt_in, Duration::from_secs(1), |ev| match ev {
        HalEvent::VehicleDynamics(d)
            if d.yaw_rate_deg_s_x10() == Some(-6)
                && d.long_accel_cm_s2() == Some(-45)
                && d.brake_pressure_kpa() == Some(-19)
                && d.lat_accel_cm_s2() == Some(-82) =>
        {
            Some(*d)
        }
        _ => None,
    });
    assert_eq!(got_dyn.yaw_sample_count, 5, "[{ctx}]");
    assert_eq!(got_dyn.brake_pressure_raw, 152, "[{ctx}]");
}

fn verify_late_caps_parking_dynamics_replay(run_dir: &Path, ctx: &str) {
    let (mut late, _, _) = connect_hal(run_dir);
    let (_ack, pre_ack) = send_cmd_expect(
        &mut late,
        203,
        HalCommand::GuestReady {
            caps: GUEST_CAP_EXTENDED_TELEMETRY,
        },
        AckStatus::Ok,
        ctx,
    );
    let (mut saw_cap, mut saw_park, mut saw_dyn) = (false, false, false);
    for ev in pre_ack {
        match ev {
            HalEvent::VehicleCapabilities(c) => {
                assert_eq!(c.tire_circumference_mm(), Some(1981), "[{ctx}]");
                assert_eq!(c.has_bose_amp(), Some(true), "[{ctx}]");
                saw_cap = true;
            }
            HalEvent::ParkingSensors(p) => {
                assert_eq!(p.zones, [1, 2, 3, 4, 5, 6], "[{ctx}]");
                assert_eq!(p.camera_view_status, 5, "[{ctx}]");
                saw_park = true;
            }
            HalEvent::VehicleDynamics(d) => {
                assert_eq!(d.yaw_rate_deg_s_x10(), Some(-6), "[{ctx}]");
                assert_eq!(d.lat_accel_cm_s2(), Some(-82), "[{ctx}]");
                saw_dyn = true;
            }
            _ => {}
        }
    }
    assert!(
        saw_cap && saw_park && saw_dyn,
        "[{ctx}] late opted-in client missing pre-Ack latched replay: cap={saw_cap} park={saw_park} dyn={saw_dyn}"
    );
}

/// Scenario 15: Additive Tier-2 extended telemetry (`EvtVehicleCapabilities` `0x0018`,
/// `EvtParkingSensors` `0x001C`, `EvtVehicleDynamics` `0x001D`) strictly gated on
/// `GUEST_CAP_EXTENDED_TELEMETRY`: legacy clients never receive them; opted-in clients receive
/// live calibrated parity (zone reordering, factory IMU/brake scaling, as-built blocks) AND
/// latched pre-`Ack::Ok` replay on `CmdGuestReady`.
pub fn scenario_extended_capabilities_parking_dynamics_gating_and_replay(
    b: &mut dyn ConformanceBackend,
) {
    let ctx = b.name();
    let label = "0x0018 / 0x001C / 0x001D";
    let (mut legacy, mut opt_in) =
        connect_legacy_and_opt_in_clients(b.run_dir(), ctx, 201, label, is_tier2_extended_event);

    verify_live_caps_parking_dynamics(b, &mut opt_in, ctx);
    assert_legacy_received_none(&mut legacy, ctx, label, is_tier2_extended_event);
    verify_late_caps_parking_dynamics_replay(b.run_dir(), ctx);
}

fn is_hud_or_warning_event(ev: &HalEvent) -> bool {
    matches!(ev, HalEvent::HudStatus(_) | HalEvent::VehicleWarnings(_))
}

fn verify_live_hud_and_warnings(
    b: &mut dyn ConformanceBackend,
    opt_in: &mut HalClient,
    expected_bits: u64,
    ctx: &str,
) {
    // 3. Stimulate EvtHudStatus (0x0124 + 0x0134 + 0x014F) + HUD owner lifecycle!
    b.stimulate(CarStimulus::HudStatusAndTsr);
    let got_hud = recv_event_matching(opt_in, Duration::from_secs(1), |ev| match ev {
        HalEvent::HudStatus(h)
            if h.is_equipped() == Some(true)
                && h.is_active() == Some(true)
                && h.hud_type() == Some(HUD_TYPE_COLOR_COMBINER)
                && h.tsr() == Some((2, 1))
                && h.owner == HUD_OWNER_NONE =>
        {
            Some(*h)
        }
        _ => None,
    });
    assert_eq!(got_hud.guidance_owner(), None, "[{ctx}]");

    let _ = send_cmd_expect(
        opt_in,
        213,
        HalCommand::SetHudNav {
            source: HudGuidanceSource::Carplay,
            maneuver: "Left".into(),
            distance_m: 150,
            road: Some("Main St".into()),
            speed_limit_kph: None,
        },
        AckStatus::Ok,
        ctx,
    );
    let _ = recv_event_matching(opt_in, Duration::from_secs(1), |ev| match ev {
        HalEvent::HudStatus(h) if h.guidance_owner() == Some(HudGuidanceSource::Carplay) => {
            Some(*h)
        }
        _ => None,
    });
    let _ = send_cmd_expect(
        opt_in,
        214,
        HalCommand::ClearHud {
            source: HudGuidanceSource::Carplay,
        },
        AckStatus::Ok,
        ctx,
    );
    let _ = recv_event_matching(opt_in, Duration::from_secs(1), |ev| match ev {
        HalEvent::HudStatus(h) if h.owner == HUD_OWNER_NONE => Some(*h),
        _ => None,
    });

    // 4. Stimulate EvtVehicleWarnings across all 5 VIP sources!
    let all_srcs = WARN_SRC_0157 | WARN_SRC_0106 | WARN_SRC_0143 | WARN_SRC_0102 | WARN_SRC_0158;
    b.stimulate(CarStimulus::VehicleWarningsMultiSource);
    let got_warn = recv_event_matching(opt_in, Duration::from_secs(1), |ev| match ev {
        HalEvent::VehicleWarnings(w)
            if w.valid_mask == all_srcs
                && w.active_warning_bits() == expected_bits
                && w.is_coolant_cold()
                && !w.is_coolant_overheat()
                && w.tpms_state_raw == 2
                && w.epb_disp_raw == 1 =>
        {
            Some(*w)
        }
        _ => None,
    });
    assert_eq!(got_warn.active_warning_count(), 6, "[{ctx}]");
}

fn verify_late_hud_and_warnings_replay(run_dir: &Path, expected_bits: u64, ctx: &str) {
    let (mut late, _, _) = connect_hal(run_dir);
    let (_ack, pre_ack) = send_cmd_expect(
        &mut late,
        215,
        HalCommand::GuestReady {
            caps: GUEST_CAP_EXTENDED_TELEMETRY,
        },
        AckStatus::Ok,
        ctx,
    );
    let (mut saw_hud, mut saw_warn) = (false, false);
    for ev in pre_ack {
        match ev {
            HalEvent::HudStatus(h) => {
                assert_eq!(h.hud_type(), Some(HUD_TYPE_COLOR_COMBINER), "[{ctx}]");
                assert_eq!(h.tsr(), Some((2, 1)), "[{ctx}]");
                assert_eq!(h.owner, HUD_OWNER_NONE, "[{ctx}]");
                saw_hud = true;
            }
            HalEvent::VehicleWarnings(w) => {
                assert_eq!(w.active_warning_bits(), expected_bits, "[{ctx}]");
                assert!(w.is_coolant_cold(), "[{ctx}]");
                saw_warn = true;
            }
            _ => {}
        }
    }
    assert!(
        saw_hud && saw_warn,
        "[{ctx}] late opted-in client missing pre-Ack latched replay: hud={saw_hud} warn={saw_warn}"
    );
}

/// Scenario 16: Additive read-only `EvtHudStatus` (`0x0020`) and `EvtVehicleWarnings` (`0x0022`)
/// strictly gated on `GUEST_CAP_EXTENDED_TELEMETRY`: legacy clients never receive them; opted-in
/// clients receive live HUD type/TSR/owner transitions + 5-source warning aggregation (with cold
/// blue coolant distinct from overheat) AND latched pre-`Ack::Ok` replay on `CmdGuestReady`.
pub fn scenario_extended_hud_status_and_vehicle_warnings_gating_and_replay(
    b: &mut dyn ConformanceBackend,
) {
    let ctx = b.name();
    let label = "0x0020 / 0x0022";
    let (mut legacy, mut opt_in) =
        connect_legacy_and_opt_in_clients(b.run_dir(), ctx, 211, label, is_hud_or_warning_event);

    let expected_bits =
        WARN_MIL | WARN_BMS | WARN_LOW_FUEL | WARN_TPMS | WARN_EPB_MALFUNCTION | WARN_OVER_REV;
    verify_live_hud_and_warnings(b, &mut opt_in, expected_bits, ctx);
    assert_legacy_received_none(&mut legacy, ctx, label, is_hud_or_warning_event);
    verify_late_hud_and_warnings_replay(b.run_dir(), expected_bits, ctx);
}

/// Scenario 13: Additive `EvtGnssFix` (`0x0017`) + verified `TLV_NMEA_SENTENCE` (`0x0019`)
/// delivery and late-connecting client snapshot replay across both `mzdd` and `mzd-vm`.
pub fn scenario_gnss_fix_event_nmea_tlvs_and_connect_replay(b: &mut dyn ConformanceBackend) {
    let ctx = b.name();
    let (mut hal, _, init) = connect_hal(b.run_dir());

    // Fresh backend without any GNSS epoch omits EvtGnssFix from connect burst.
    assert!(
        !init.iter().any(|e| matches!(e, HalEvent::GnssFix(_))),
        "[{ctx}] fresh backend should not replay empty EvtGnssFix"
    );

    let gga_body = "GPGGA,123519.000,4304.3800,N,08924.0700,W,1,08,0.9,265.4,M,-34.2,M,,";
    let gga_csum = gga_body.bytes().fold(0u8, |acc, c| acc ^ c);
    let gga = format!("${gga_body}*{gga_csum:02X}");

    let rmc_body = "GPRMC,123519.000,A,4304.3800,N,08924.0700,W,12.5,180.5,100426,,,A";
    let rmc_csum = rmc_body.bytes().fold(0u8, |acc, c| acc ^ c);
    let rmc = format!("${rmc_body}*{rmc_csum:02X}");

    let sample = GnssFixObservation {
        fix_quality: GnssFixQuality::Gps,
        satellites: 8,
        hdop_e2: Some(90),
        lat_e7: Some(430_730_000),
        lon_e7: Some(-894_011_667),
        alt_mm: Some(265_400),
        geoid_sep_mm: Some(-34_200),
        speed_cm_s: Some(643),
        heading_mdeg: Some(180_500),
        utc_ms: civil_to_utc_ms(2026, 4, 10, 12, 35, 19, 0),
        observed_mono_ms: 1_234,
        nmea_sentences: vec![gga.clone(), rmc.clone()],
    };

    b.stimulate(CarStimulus::GnssFix(sample.clone()));
    let got = recv_event_matching(&mut hal, Duration::from_secs(1), |ev| match ev {
        HalEvent::GnssFix(fix) if fix.fix_quality == GnssFixQuality::Gps => Some(fix.clone()),
        _ => None,
    });
    assert_eq!(got.satellites, 8, "[{ctx}]");
    assert_eq!(got.lat_e7, sample.lat_e7, "[{ctx}]");
    assert_eq!(got.lon_e7, sample.lon_e7, "[{ctx}]");
    assert_eq!(got.alt_mm, sample.alt_mm, "[{ctx}]");
    assert_eq!(got.geoid_sep_mm, sample.geoid_sep_mm, "[{ctx}]");
    assert_eq!(got.speed_cm_s, sample.speed_cm_s, "[{ctx}]");
    assert_eq!(got.heading_mdeg, sample.heading_mdeg, "[{ctx}]");
    assert_eq!(got.hdop_e2, sample.hdop_e2, "[{ctx}]");
    assert_eq!(got.utc_ms, sample.utc_ms, "[{ctx}]");
    assert_eq!(
        got.nmea_sentences,
        vec![gga.clone(), rmc.clone()],
        "[{ctx}]"
    );

    // Newly connecting client receives the cached EvtGnssFix snapshot in its connect burst.
    let (mut cli2, _, init2) = connect_hal(b.run_dir());
    let replayed = init2
        .iter()
        .find_map(|ev| match ev {
            HalEvent::GnssFix(fix) => Some(fix.clone()),
            _ => None,
        })
        .or_else(|| {
            let deadline = Instant::now() + Duration::from_secs(1);
            while Instant::now() < deadline {
                if let Ok(Some(HalFrame::Event(HalEvent::GnssFix(fix)))) = cli2.try_recv() {
                    return Some(fix);
                }
                thread::sleep(Duration::from_millis(2));
            }
            None
        })
        .unwrap_or_else(|| panic!("[{ctx}] late-connecting client missed EvtGnssFix replay"));
    assert_eq!(replayed.fix_quality, GnssFixQuality::Gps, "[{ctx}]");
    assert_eq!(replayed.lat_e7, sample.lat_e7, "[{ctx}]");
    assert_eq!(replayed.nmea_sentences, vec![gga, rmc], "[{ctx}]");
}
