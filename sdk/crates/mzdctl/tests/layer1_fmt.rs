// SPDX-License-Identifier: GPL-3.0-or-later
//! Integration tests for `mzdctl` text & JSON formatting of extended telemetry and additive
//! Layer-1 contract events (`DisplayPowerMode`, `EvtBtDeviceBonded`, `EvtBtPairingEnded`).

use mzd_protocol::{
    BtPairingEndReason, DisplayPowerMode, HalEvent, HalFrame, HudGuidanceSource, HudStatusEvent,
    IgnitionState, MzdFlags, MzdStateShm, ParkingSensorsEvent, PowerPhase,
    VehicleCapabilitiesEvent, VehicleDynamicsEvent, VehicleWarningsEvent,
    DYNAMICS_VALID_BRAKE_PRESSURE, DYNAMICS_VALID_YAW, HUD_TYPE_COLOR_COMBINER, HUD_VALID_ACTIVE,
    HUD_VALID_EQUIPPED, HUD_VALID_OWNER, HUD_VALID_TSR, HUD_VALID_TYPE, PARKING_STATUS_ACTIVE,
    PARKING_VALID_SONAR_0114, PARKING_VALID_VIEW_0102, VEH_CAP_BLK_BF10, VEH_CAP_BLK_C104,
    VEH_CAP_FEAT_BOSE, WARN_MIL, WARN_SRC_0143, WARN_SRC_0157,
};
use mzdctl::fmt::{
    format_hal_frame_json, format_hal_frame_text, format_status_json, format_status_text,
};

#[test]
fn format_tier2_extended_telemetry_events_text_and_json() {
    let cap = HalFrame::Event(HalEvent::VehicleCapabilities(VehicleCapabilitiesEvent {
        observed_blocks_mask: VEH_CAP_BLK_BF10 | VEH_CAP_BLK_C104,
        feature_flags: VEH_CAP_FEAT_BOSE,
        tire_circumference_mm: 1981,
        amp_type: 2,
        ..VehicleCapabilitiesEvent::default()
    }));
    let cap_txt = format_hal_frame_text(&cap);
    let cap_json = format_hal_frame_json(&cap);
    assert!(cap_txt.contains("vehicle_capabilities") && cap_txt.contains("tire_mm=1981"));
    assert!(
        cap_json.contains("\"type\":\"vehicle_capabilities\"")
            && cap_json.contains("\"tire_circumference_mm\":1981")
    );

    let park = HalFrame::Event(HalEvent::ParkingSensors(ParkingSensorsEvent {
        valid_mask: PARKING_VALID_SONAR_0114 | PARKING_VALID_VIEW_0102,
        status_flags: PARKING_STATUS_ACTIVE,
        sys_variation: 2,
        zones: [1, 2, 3, 4, 5, 6],
        camera_view_status: 5,
        view_system_status: 4,
    }));
    let park_txt = format_hal_frame_text(&park);
    let park_json = format_hal_frame_json(&park);
    assert!(park_txt.contains("zones=[1,2,3,4,5,6]"));
    assert!(
        park_json.contains("\"type\":\"parking_sensors\"")
            && park_json.contains("\"zones\":[1,2,3,4,5,6]")
    );

    let dyn_ev = HalFrame::Event(HalEvent::VehicleDynamics(VehicleDynamicsEvent {
        valid_mask: DYNAMICS_VALID_YAW | DYNAMICS_VALID_BRAKE_PRESSURE,
        yaw_rate_sum_raw: 10_152,
        yaw_sample_count: 5,
        yaw_rate_deg_s_x10: -6,
        brake_pressure_raw: 152,
        brake_pressure_qf: 3,
        brake_pressure_kpa: -19,
        ..VehicleDynamicsEvent::default()
    }));
    let dyn_txt = format_hal_frame_text(&dyn_ev);
    let dyn_json = format_hal_frame_json(&dyn_ev);
    assert!(dyn_txt.contains("yaw=-0.6deg/s") && dyn_txt.contains("lat=SNA"));
    assert!(
        dyn_json.contains("\"type\":\"vehicle_dynamics\"")
            && dyn_json.contains("\"yaw_rate_deg_s_x10\":-6")
            && dyn_json.contains("\"lat_accel_cm_s2\":null")
            && dyn_json.contains("\"brake_pressure_kpa\":-19")
    );

    let hud = HalFrame::Event(HalEvent::HudStatus(HudStatusEvent {
        valid_mask: HUD_VALID_EQUIPPED
            | HUD_VALID_ACTIVE
            | HUD_VALID_TYPE
            | HUD_VALID_TSR
            | HUD_VALID_OWNER,
        equipped: 1,
        active: 1,
        hud_type: HUD_TYPE_COLOR_COMBINER,
        owner: HudGuidanceSource::Carplay as u8,
        tsr_mode: 2,
        tsr_status: 1,
    }));
    let hud_txt = format_hal_frame_text(&hud);
    let hud_json = format_hal_frame_json(&hud);
    assert!(
        hud_txt.contains("hud_status")
            && hud_txt.contains("owner=carplay")
            && hud_txt.contains("tsr=2/1")
    );
    assert!(
        hud_json.contains("\"type\":\"hud_status\"")
            && hud_json.contains("\"hud_type\":2")
            && hud_json.contains("\"tsr_mode\":2")
            && hud_json.contains("\"tsr_status\":1")
    );

    let warn = HalFrame::Event(HalEvent::VehicleWarnings(VehicleWarningsEvent {
        valid_mask: WARN_SRC_0157 | WARN_SRC_0143,
        warning_bits_lo: WARN_MIL,
        coolant_warn_raw: 3,
        tpms_state_raw: 0,
        epb_disp_raw: 0,
    }));
    let warn_txt = format_hal_frame_text(&warn);
    let warn_json = format_hal_frame_json(&warn);
    assert!(
        warn_txt.contains("vehicle_warnings")
            && warn_txt.contains("count=1")
            && warn_txt.contains("coolant_raw=3")
    );
    assert!(
        warn_json.contains("\"type\":\"vehicle_warnings\"")
            && warn_json.contains("\"active_warning_count\":1")
            && warn_json.contains("\"coolant_warn_raw\":3")
    );
}

#[test]
fn format_layer1_bt_edge_events_and_display_power_mode() {
    let bonded = HalFrame::Event(HalEvent::BtDeviceBonded {
        mac: "02:00:00:00:00:11".to_string(),
        name: "Driver \"Phone\"".to_string(),
        connected: true,
        repaired: true,
    });
    let bonded_txt = format_hal_frame_text(&bonded);
    let bonded_json = format_hal_frame_json(&bonded);
    assert!(
        bonded_txt.contains("bt_device_bonded")
            && bonded_txt.contains("02:00:00:00:00:11")
            && bonded_txt.contains("repaired=true")
    );
    assert!(
        bonded_json.contains("\"type\":\"bt_device_bonded\"")
            && bonded_json.contains("\"repaired\":true")
            && bonded_json.contains("Driver \\\"Phone\\\"")
    );

    let ended = HalFrame::Event(HalEvent::BtPairingEnded {
        reason: BtPairingEndReason::TimedOut,
    });
    let ended_txt = format_hal_frame_text(&ended);
    let ended_json = format_hal_frame_json(&ended);
    assert!(ended_txt.contains("bt_pairing_ended") && ended_txt.contains("timed_out"));
    assert!(
        ended_json.contains("\"type\":\"bt_pairing_ended\"")
            && ended_json.contains("\"reason\":\"timed_out\"")
    );

    let power = HalFrame::Event(HalEvent::Power {
        acc_on: false,
        ignition: IgnitionState::Start,
        battery_mv: Some(11_800),
        prewake_active: false,
        stealth_dark: false,
        quiescing: false,
        power_hold_active: false,
        battery_fresh: true,
        power_phase: PowerPhase::AccOffDebounce,
        display_power_mode: DisplayPowerMode::Awake,
    });
    assert!(format_hal_frame_text(&power).contains("display_mode=awake"));
    assert!(format_hal_frame_json(&power).contains("\"display_power_mode\":\"awake\""));

    let shm = MzdStateShm {
        flags: MzdFlags::HAS_DISPLAY_POWER_MODE | MzdFlags::STEALTH_DARK,
        power_phase: PowerPhase::PreWake as u8,
        display_power_mode: DisplayPowerMode::StealthDark as u8,
        ..MzdStateShm::default()
    };
    assert!(format_status_text(&shm).contains("display_mode=stealth_dark"));
    assert!(format_status_json(&shm).contains("\"display_power_mode\":\"stealth_dark\""));
}
