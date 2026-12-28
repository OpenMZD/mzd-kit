// SPDX-License-Identifier: GPL-3.0-or-later
//! Mazda Gen-1 Public CAN keyless (`0x0105`, `0x0176`), body/lighting/wipers (`0x0101`, `0x0120`,
//! `0x0122`, `0x0162`), and safety/ADAS (`0x0104`, `0x010C`, `0x010D`, `0x010E`, `0x0110`, `0x0151`)
//! RX decoders.

use super::wire::validate_slot0_1b_mask;
use mzd_protocol::{
    BodyLightingWipersEvent, KeylessDriverEvent, SafetyAdasEvent, VehicleCapabilitiesEvent,
    ADAS_FAULT_ACC_FAIL, ADAS_FAULT_DRSS_FAIL, ADAS_FAULT_PCS_FAIL, ADAS_FAULT_RADAR_BLOCKED,
    ADAS_FAULT_SCBS_BLOCKED, ADAS_FAULT_SCBS_UNAVAIL, BODY_VALID_DOORS, BODY_VALID_FBCM,
    BODY_VALID_LIGHTS_WIPERS, BODY_VALID_STOP_HAZARD, BSM_RCTA_BSM_BUZZER, BSM_RCTA_BSM_OFF,
    BSM_RCTA_BUZZER, BSM_RCTA_LEFT, BSM_RCTA_OFF, BSM_RCTA_RIGHT, DOOR_AJAR_DRIVER,
    DOOR_AJAR_PASSENGER, DOOR_AJAR_REAR_LEFT, DOOR_AJAR_REAR_RIGHT, DSC_ACTIVE_ABS,
    DSC_ACTIVE_BRAKE_ASSIST, DSC_ACTIVE_BRAKE_LAMP_REQ, DSC_ACTIVE_DSC, DSC_ACTIVE_TCS,
    EXT_LAMP_FRONT_FOG, EXT_LAMP_HEADLIGHT_FAULT, EXT_LAMP_HIGH_BEAM, EXT_LAMP_PARK,
    EXT_LAMP_REAR_FOG, EXT_LAMP_STOP, KEYLESS_START_KEY_UNSEEN, KEYLESS_VALID_START_KEY,
    KEYLESS_VALID_STATUS, KEY_FLAG_BATTERY_LOW, KEY_FLAG_BUZZER, KEY_FLAG_GREEN,
    KEY_FLAG_NOT_FOUND, KEY_FLAG_POWER_NOT_OFF, KEY_FLAG_SYSTEM_CHECK, OCCUPANT_AIRBAG_WARN,
    OCCUPANT_BUCKLE_DRIVER, OCCUPANT_BUCKLE_PASSENGER, OCCUPANT_CRASH_FUEL_CUTOFF,
    OCCUPANT_DEPLOY_FRONT, OCCUPANT_DEPLOY_REAR, SAFETY_VALID_BSM, SAFETY_VALID_CCM,
    SAFETY_VALID_DSC, SAFETY_VALID_RCM, SAFETY_VALID_SCBS, SAFETY_VALID_SMARTBRAKE,
    SAFETY_VALID_TPMS, TURN_HAZARD_ESS, TURN_HAZARD_HAZARD, TURN_HAZARD_LEFT, TURN_HAZARD_RIGHT,
    VEH_CAP_BLK_WIPER_0101, VEH_CAP_FEAT_AUTO_LIGHT_OFF,
};
use mzdd_core::bus::HwBusEvent;

/// Decode Mazda Gen-1 Public CAN `0x0105` (`KeyLessControl_Status`, `14 B`, `p[0] == 0x01`).
pub fn decode_keyless_control_status(payload: &[u8]) -> Option<KeylessDriverEvent> {
    if payload.len() < 14 || payload[0] != 0x01 {
        return None;
    }
    let mut key_flags = 0u8;
    if payload[4] != 0 {
        key_flags |= KEY_FLAG_GREEN;
    }
    if payload[9] != 0 {
        key_flags |= KEY_FLAG_BATTERY_LOW;
    }
    if payload[10] != 0 {
        key_flags |= KEY_FLAG_NOT_FOUND;
    }
    if payload[8] != 0 {
        key_flags |= KEY_FLAG_POWER_NOT_OFF;
    }
    if payload[3] != 0 {
        key_flags |= KEY_FLAG_BUZZER;
    }
    if payload[13] != 0 {
        key_flags |= KEY_FLAG_SYSTEM_CHECK;
    }
    Some(KeylessDriverEvent {
        valid_mask: KEYLESS_VALID_STATUS,
        engine_start_key: KEYLESS_START_KEY_UNSEEN,
        transmitter_no: payload[11],
        door_lock_state: payload[12],
        key_flags,
        lamp_key_red: payload[5],
        escl_display: payload[6],
    })
}

/// Decode Mazda Gen-1 Public CAN `0x0176` (`SmartKeyless_Status` `Eng_StartKey`, `2 B`, `p[0] == 0x01`).
///
/// Maps `0 = Unknown`, `1..=5 = Driver 1..=5`, and clamps any value `> 5` to `0`.
pub fn decode_smart_keyless_key_id(payload: &[u8]) -> Option<KeylessDriverEvent> {
    if payload.len() < 2 || payload[0] != 0x01 {
        return None;
    }
    let start_key = if payload[1] <= 5 {
        u16::from(payload[1])
    } else {
        0
    };
    Some(KeylessDriverEvent {
        valid_mask: KEYLESS_VALID_START_KEY,
        engine_start_key: start_key,
        ..KeylessDriverEvent::default()
    })
}

/// Decode Mazda Gen-1 Public CAN `0x0122` (`GatewayInformation1`, `6 B`, `p[0] == 0x01`).
///
/// Door byte order: `p[1]` Rear-Right, `p[2]` Rear-Left, `p[3]` Front-Passenger,
/// `p[4]` Front-Driver, `p[5]` Rear Fog indicator. Trunk/hood ajar are not exposed on Gen-1 VIP.
pub fn decode_gateway_information_1(payload: &[u8]) -> Option<BodyLightingWipersEvent> {
    if payload.len() < 6 || payload[0] != 0x01 {
        return None;
    }
    let mut doors = 0u8;
    if payload[4] != 0 {
        doors |= DOOR_AJAR_DRIVER;
    }
    if payload[3] != 0 {
        doors |= DOOR_AJAR_PASSENGER;
    }
    if payload[2] != 0 {
        doors |= DOOR_AJAR_REAR_LEFT;
    }
    if payload[1] != 0 {
        doors |= DOOR_AJAR_REAR_RIGHT;
    }
    let ext_lamps = if payload[5] != 0 {
        EXT_LAMP_REAR_FOG
    } else {
        0
    };
    Some(BodyLightingWipersEvent {
        valid_mask: BODY_VALID_DOORS,
        doors_ajar_mask: doors,
        exterior_lamp_mask: ext_lamps,
        ..BodyLightingWipersEvent::default()
    })
}

/// Decode Mazda Gen-1 Public CAN `0x0101` (`WiperControl_Status`, `15 B`, bulk `p[0] = 0x0F`).
pub fn decode_wiper_lights_turn_status(payload: &[u8]) -> Option<BodyLightingWipersEvent> {
    if !validate_slot0_1b_mask(payload, 15) {
        return None;
    }
    let mut turn_hazard = 0u8;
    if payload[2] != 0 {
        turn_hazard |= TURN_HAZARD_LEFT;
    }
    if payload[1] != 0 {
        turn_hazard |= TURN_HAZARD_RIGHT;
    }
    if payload[3] != 0 {
        turn_hazard |= TURN_HAZARD_ESS;
    }
    let mut ext_lamps = 0u8;
    if payload[8] != 0 {
        ext_lamps |= EXT_LAMP_PARK;
    }
    if payload[4] != 0 {
        ext_lamps |= EXT_LAMP_HIGH_BEAM;
    }
    if payload[6] != 0 {
        ext_lamps |= EXT_LAMP_FRONT_FOG;
    }
    if payload[7] != 0 {
        ext_lamps |= EXT_LAMP_REAR_FOG;
    }
    Some(BodyLightingWipersEvent {
        valid_mask: BODY_VALID_LIGHTS_WIPERS,
        turn_hazard_mask: turn_hazard,
        exterior_lamp_mask: ext_lamps,
        headlight_mode: payload[5],
        rls_headlight_req: payload[10],
        front_wiper_state: payload[12],
        rls_wiper_req: payload[13],
        // On 0x0101 fluid-level signals (`0=Normal`, `1=Low`, `2=Unused/Not-Equipped`, `3=SNA`),
        // only `== 1` asserts an active low-fluid warning.
        washer_fluid_level: u8::from(payload[11] == 1),
        brake_fluid_level: u8::from(payload[14] == 1),
        ..BodyLightingWipersEvent::default()
    })
}

/// Decode Mazda Gen-1 Public CAN `0x0120` (`TPMSLamp_Control`, `7 B`, `p[0] == 0x01`).
pub fn decode_tpms_lamp_control(
    payload: &[u8],
) -> Option<(BodyLightingWipersEvent, SafetyAdasEvent)> {
    if payload.len() < 7 || payload[0] != 0x01 {
        return None;
    }
    let body = BodyLightingWipersEvent {
        valid_mask: BODY_VALID_STOP_HAZARD,
        turn_hazard_mask: if payload[5] != 0 {
            TURN_HAZARD_HAZARD
        } else {
            0
        },
        exterior_lamp_mask: if payload[6] != 0 { EXT_LAMP_STOP } else { 0 },
        ..BodyLightingWipersEvent::default()
    };
    let safety = SafetyAdasEvent {
        valid_mask: SAFETY_VALID_TPMS,
        tpms_buzzer: u8::from(payload[1] == 1),
        tpms_display: if matches!(payload[2], 1 | 2) {
            payload[2]
        } else {
            0
        },
        tpms_lamp: if matches!(payload[3], 1 | 2) {
            payload[3]
        } else {
            0
        },
        ..SafetyAdasEvent::default()
    };
    Some((body, safety))
}

/// Decode Mazda Gen-1 Public CAN `0x0162` (`FBCM_InfoGroup`, `9 B`, `p[0] == 0x01`).
pub fn decode_fbcm_info_group(payload: &[u8]) -> Option<BodyLightingWipersEvent> {
    if payload.len() < 9 || payload[0] != 0x01 {
        return None;
    }
    Some(BodyLightingWipersEvent {
        valid_mask: BODY_VALID_FBCM,
        exterior_lamp_mask: if payload[8] == 1 {
            EXT_LAMP_HEADLIGHT_FAULT
        } else {
            0
        },
        rear_wiper_active: u8::from(payload[1] != 0),
        oil_pressure_warn: if matches!(payload[7], 1 | 2) {
            payload[7]
        } else {
            0
        },
        ..BodyLightingWipersEvent::default()
    })
}

/// Decode Mazda Gen-1 Public CAN `0x010D` (`RCM_Control_Status`, `11 B`, `p[0] == 0x01`).
/// `OCCUPANT_CRASH_FUEL_CUTOFF` is asserted strictly when `payload[1] == 0x0A` (`6` is normal).
pub fn decode_rcm_airbag_seatbelt_status(payload: &[u8]) -> Option<SafetyAdasEvent> {
    if payload.len() < 11 || payload[0] != 0x01 {
        return None;
    }
    let mut occ = 0u8;
    if payload[9] != 0 {
        occ |= OCCUPANT_BUCKLE_DRIVER;
    }
    if payload[10] != 0 {
        occ |= OCCUPANT_BUCKLE_PASSENGER;
    }
    if payload[6] != 0 {
        occ |= OCCUPANT_AIRBAG_WARN;
    }
    if payload[1] == 0x0A {
        occ |= OCCUPANT_CRASH_FUEL_CUTOFF;
    }
    if payload[3] != 0 {
        occ |= OCCUPANT_DEPLOY_FRONT;
    }
    if payload[4] != 0 {
        occ |= OCCUPANT_DEPLOY_REAR;
    }
    Some(SafetyAdasEvent {
        valid_mask: SAFETY_VALID_RCM,
        occupant_flags: occ,
        rcm_ril_req: payload[5],
        pad_ind: payload[7],
        ocs_status: payload[8],
        ..SafetyAdasEvent::default()
    })
}

/// Decode Mazda Gen-1 Public CAN `0x0110` (`BSM_Control`, `14 B`, `p[0] == 0x01`).
pub fn decode_bsm_blind_spot_status(payload: &[u8]) -> Option<SafetyAdasEvent> {
    if payload.len() < 14 || payload[0] != 0x01 {
        return None;
    }
    let mut flags = 0u8;
    if payload[1] != 0 {
        flags |= BSM_RCTA_BSM_BUZZER;
    }
    if payload[2] != 0 {
        flags |= BSM_RCTA_BSM_OFF;
    }
    if payload[8] != 0 || payload[9] != 0 {
        flags |= BSM_RCTA_LEFT;
    }
    if payload[6] != 0 || payload[7] != 0 {
        flags |= BSM_RCTA_RIGHT;
    }
    if payload[10] != 0 {
        flags |= BSM_RCTA_BUZZER;
    }
    if payload[11] != 0 {
        flags |= BSM_RCTA_OFF;
    }
    Some(SafetyAdasEvent {
        valid_mask: SAFETY_VALID_BSM,
        bsm_warn_right: payload[3],
        bsm_warn_left: payload[4],
        bsm_status: payload[5],
        rcta_status: payload[12],
        bsm_rcta_flags: flags,
        ..SafetyAdasEvent::default()
    })
}

/// Decode Mazda Gen-1 Public CAN `0x0104` (`DSCControl_Status`, `14 B`, `p[0] == 0x01`).
pub fn decode_dsc_control_status(payload: &[u8]) -> Option<SafetyAdasEvent> {
    if payload.len() < 14 || payload[0] != 0x01 {
        return None;
    }
    let mut flags = 0u8;
    if payload[1] != 0 {
        flags |= DSC_ACTIVE_ABS;
    }
    if payload[2] != 0 {
        flags |= DSC_ACTIVE_BRAKE_ASSIST;
    }
    if payload[3] != 0 {
        flags |= DSC_ACTIVE_DSC;
    }
    if payload[5] != 0 {
        flags |= DSC_ACTIVE_TCS;
    }
    if payload[11] != 0 {
        flags |= DSC_ACTIVE_BRAKE_LAMP_REQ;
    }
    Some(SafetyAdasEvent {
        valid_mask: SAFETY_VALID_DSC,
        dsc_active_flags: flags,
        abs_lamp: payload[10],
        slip_lamp: payload[13],
        ..SafetyAdasEvent::default()
    })
}

/// Decoded Mazda Gen-1 Public CAN `0x010C` (`SCBS_Control`, `12 B`, `p[0] == 0x01`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ScbsControlFrame {
    pub safety: SafetyAdasEvent,
    pub cam_overtemp_raw: bool,
}

/// Decode Mazda Gen-1 Public CAN `0x010C` (`SCBS_Control`, `12 B`, `p[0] == 0x01`) with raw
/// `Camera_high_temperature` (`p[10]`) separated for corroboration.
pub fn decode_scbs_control_frame(payload: &[u8]) -> Option<ScbsControlFrame> {
    if payload.len() < 12 || payload[0] != 0x01 {
        return None;
    }
    let mut faults = 0u8;
    if payload[3] == 1 {
        faults |= ADAS_FAULT_SCBS_UNAVAIL;
    }
    if payload[2] == 1 {
        faults |= ADAS_FAULT_SCBS_BLOCKED;
    }
    Some(ScbsControlFrame {
        safety: SafetyAdasEvent {
            valid_mask: SAFETY_VALID_SCBS,
            scbs_status: payload[11],
            adas_fault_flags: faults,
            ..SafetyAdasEvent::default()
        },
        cam_overtemp_raw: payload[10] == 1,
    })
}

/// Decode Mazda Gen-1 Public CAN `0x010C` (`SCBS_Control`, `12 B`, `p[0] == 0x01`).
pub fn decode_scbs_control_status(payload: &[u8]) -> Option<SafetyAdasEvent> {
    decode_scbs_control_frame(payload).map(|f| f.safety)
}

/// Decode Mazda Gen-1 Public CAN `0x010E` (`SmartBrake_System`, `15 B`, `p[0] == 0x01`).
pub fn decode_smart_brake_system_status(payload: &[u8]) -> Option<SafetyAdasEvent> {
    if payload.len() < 15 || payload[0] != 0x01 {
        return None;
    }
    let mut faults = 0u8;
    if payload[13] == 1 {
        faults |= ADAS_FAULT_ACC_FAIL;
    }
    if payload[14] == 1 {
        faults |= ADAS_FAULT_PCS_FAIL;
    }
    Some(SafetyAdasEvent {
        valid_mask: SAFETY_VALID_SMARTBRAKE,
        adas_lamps_acc_ldw_hbc: [payload[1], payload[2], payload[3]],
        adas_fault_flags: faults,
        ..SafetyAdasEvent::default()
    })
}

/// Decode Mazda Gen-1 Public CAN `0x0151` (`CCM_Information`, `9 B`, bulk `p[0] = 0x7F`).
pub fn decode_ccm_information(payload: &[u8]) -> Option<SafetyAdasEvent> {
    if !validate_slot0_1b_mask(payload, 9) {
        return None;
    }
    let mut faults = 0u8;
    if (1..=7).contains(&payload[5]) {
        faults |= ADAS_FAULT_RADAR_BLOCKED;
    }
    if payload[2] == 1 {
        faults |= ADAS_FAULT_DRSS_FAIL;
    }
    Some(SafetyAdasEvent {
        valid_mask: SAFETY_VALID_CCM,
        adas_fault_flags: faults,
        ..SafetyAdasEvent::default()
    })
}

pub(super) fn rx_wiper_lights_turn_status(p: &[u8], out: &mut Vec<HwBusEvent>) {
    if let Some(body) = decode_wiper_lights_turn_status(p) {
        out.push(HwBusEvent::BodyLightingWipersUpdate(body));
        if p[9] != 0xff {
            out.push(HwBusEvent::VehicleCapabilitiesUpdate(
                VehicleCapabilitiesEvent {
                    observed_blocks_mask: VEH_CAP_BLK_WIPER_0101,
                    feature_flags: if p[9] != 0 {
                        VEH_CAP_FEAT_AUTO_LIGHT_OFF
                    } else {
                        0
                    },
                    ..VehicleCapabilitiesEvent::default()
                },
            ));
        }
    }
}

pub(super) fn rx_dsc_control_status(p: &[u8], out: &mut Vec<HwBusEvent>) {
    if let Some(safety) = decode_dsc_control_status(p) {
        out.push(HwBusEvent::SafetyAdasUpdate(safety));
    }
}

pub(super) fn rx_keyless_control_status(p: &[u8], out: &mut Vec<HwBusEvent>) {
    if let Some(k) = decode_keyless_control_status(p) {
        out.push(HwBusEvent::KeylessDriverUpdate(k));
    }
}

pub(super) fn rx_scbs_control_status(p: &[u8], out: &mut Vec<HwBusEvent>) {
    if let Some(frame) = decode_scbs_control_frame(p) {
        out.push(HwBusEvent::ScbsControlUpdate {
            safety: frame.safety,
            cam_overtemp_raw: frame.cam_overtemp_raw,
        });
    }
}

pub(super) fn rx_rcm_airbag_seatbelt_status(p: &[u8], out: &mut Vec<HwBusEvent>) {
    if let Some(safety) = decode_rcm_airbag_seatbelt_status(p) {
        out.push(HwBusEvent::SafetyAdasUpdate(safety));
    }
}

pub(super) fn rx_smart_brake_system_status(p: &[u8], out: &mut Vec<HwBusEvent>) {
    if let Some(safety) = decode_smart_brake_system_status(p) {
        out.push(HwBusEvent::SafetyAdasUpdate(safety));
    }
}

pub(super) fn rx_bsm_blind_spot_status(p: &[u8], out: &mut Vec<HwBusEvent>) {
    if let Some(safety) = decode_bsm_blind_spot_status(p) {
        out.push(HwBusEvent::SafetyAdasUpdate(safety));
    }
}

pub(super) fn rx_tpms_lamp_control(p: &[u8], out: &mut Vec<HwBusEvent>) {
    if let Some((body, safety)) = decode_tpms_lamp_control(p) {
        out.push(HwBusEvent::BodyLightingWipersUpdate(body));
        out.push(HwBusEvent::SafetyAdasUpdate(safety));
    }
}

pub(super) fn rx_gateway_information_1(p: &[u8], out: &mut Vec<HwBusEvent>) {
    if let Some(body) = decode_gateway_information_1(p) {
        out.push(HwBusEvent::BodyLightingWipersUpdate(body));
    }
}

pub(super) fn rx_ccm_information(p: &[u8], out: &mut Vec<HwBusEvent>) {
    if let Some(safety) = decode_ccm_information(p) {
        out.push(HwBusEvent::SafetyAdasUpdate(safety));
    }
}

pub(super) fn rx_fbcm_info_group(p: &[u8], out: &mut Vec<HwBusEvent>) {
    if let Some(body) = decode_fbcm_info_group(p) {
        out.push(HwBusEvent::BodyLightingWipersUpdate(body));
    }
}

pub(super) fn rx_smart_keyless_key_id(p: &[u8], out: &mut Vec<HwBusEvent>) {
    if let Some(k) = decode_smart_keyless_key_id(p) {
        out.push(HwBusEvent::KeylessDriverUpdate(k));
    }
}
