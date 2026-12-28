// SPDX-License-Identifier: GPL-3.0-or-later
//! Mazda Gen-1 Public CAN parking sensors & camera view (`0x0102`, `0x0114`) and vehicle dynamics
//! (`0x0116` yaw/longitudinal-accel/brake-pressure, `0x0169` lateral acceleration) RX decoders.

use mzd_protocol::{
    calibrate_accel_cm_s2, calibrate_brake_pressure_kpa, calibrate_yaw_rate_deg_s_x10,
    ParkingSensorsEvent, VehicleDynamicsEvent, DYNAMICS_VALID_BRAKE_PRESSURE,
    DYNAMICS_VALID_LAT_ACCEL, DYNAMICS_VALID_LONG_ACCEL, DYNAMICS_VALID_YAW, PARKING_STATUS_ACTIVE,
    PARKING_STATUS_DISP_REQ, PARKING_STATUS_ERROR, PARKING_VALID_SONAR_0114,
    PARKING_VALID_VIEW_0102,
};
use mzdd_core::bus::HwBusEvent;

/// Decode Mazda Gen-1 Public CAN `0x0114` (`ParkingSensorInfo`, `11 B`, `p[0] == 0x01`, `PID 0xDA20`).
///
/// Normalizes Mazda's wire zone order (`p[3]=FC, p[4]=FR, p[5]=FL, p[6]=RC, p[7]=RR, p[8]=RL`)
/// into `[front_l, front_c, front_r, rear_l, rear_c, rear_r]`.
pub fn decode_parking_sensor_info(payload: &[u8]) -> Option<ParkingSensorsEvent> {
    if payload.len() < 11 || payload[0] != 0x01 {
        return None;
    }
    let mut status_flags = 0u8;
    if payload[1] != 0 {
        status_flags |= PARKING_STATUS_ACTIVE;
    }
    if payload[2] != 0 {
        status_flags |= PARKING_STATUS_ERROR;
    }
    if payload[10] != 0 {
        status_flags |= PARKING_STATUS_DISP_REQ;
    }
    Some(ParkingSensorsEvent {
        valid_mask: PARKING_VALID_SONAR_0114,
        status_flags,
        sys_variation: payload[9],
        zones: [
            payload[5], payload[3], payload[4], payload[8], payload[6], payload[7],
        ],
        ..ParkingSensorsEvent::default()
    })
}

/// Decode Mazda Gen-1 Public CAN `0x0102` (`ParkingAssistance`, `10 B`, `p[0] == 0x01`, `PID 0xFE01`).
pub fn decode_parking_assistance(payload: &[u8]) -> Option<ParkingSensorsEvent> {
    if payload.len() < 10 || payload[0] != 0x01 {
        return None;
    }
    Some(ParkingSensorsEvent {
        valid_mask: PARKING_VALID_VIEW_0102,
        view_system_status: payload[7],
        camera_view_status: payload[9],
        ..ParkingSensorsEvent::default()
    })
}

/// Decode Mazda Gen-1 Public CAN `0x0116` (`YawRate_BrakeControl`, HS-CAN `0x078`, 1-byte PID mask
/// `0x07`, 10 B full frame = 3 × 3-byte PIDs: yaw sum/count, longitudinal accel, brake pressure).
///
/// Returns `(delta, source_mask)` where `source_mask` contains all sensors present in `payload[0]`
/// so SNA values (`qf != 3`, `sample_count == 0`, out-of-range) clear stale validity bits in
/// `MzdCoreEngine` without affecting `0x0169` lateral acceleration.
pub fn decode_yaw_brake_dynamics(payload: &[u8]) -> Option<(VehicleDynamicsEvent, u32)> {
    let mask = *payload.first()?;
    if (mask & 0x80) != 0 || (mask & 0x07) == 0 {
        return None;
    }
    let needed = 1 + 3 * ((mask & 0x07).count_ones() as usize);
    if payload.len() < needed {
        return None;
    }
    let mut idx = 1usize;
    let mut ev = VehicleDynamicsEvent::default();
    let mut source_mask = 0u32;

    if (mask & 0x01) != 0 {
        source_mask |= DYNAMICS_VALID_YAW;
        let sum_raw = u16::from_le_bytes([payload[idx], payload[idx + 1]]);
        let cnt = payload[idx + 2];
        idx += 3;
        ev.yaw_rate_sum_raw = sum_raw;
        ev.yaw_sample_count = cnt;
        if let Some(yaw_x10) = calibrate_yaw_rate_deg_s_x10(sum_raw, cnt) {
            ev.yaw_rate_deg_s_x10 = yaw_x10;
            ev.valid_mask |= DYNAMICS_VALID_YAW;
        }
    }
    if (mask & 0x02) != 0 {
        source_mask |= DYNAMICS_VALID_LONG_ACCEL;
        let qf = payload[idx];
        let raw = u16::from_le_bytes([payload[idx + 1], payload[idx + 2]]);
        idx += 3;
        ev.long_accel_qf = qf;
        ev.long_accel_raw = raw;
        if let Some(cm_s2) = calibrate_accel_cm_s2(raw, qf) {
            ev.long_accel_cm_s2 = cm_s2;
            ev.valid_mask |= DYNAMICS_VALID_LONG_ACCEL;
        }
    }
    if (mask & 0x04) != 0 {
        source_mask |= DYNAMICS_VALID_BRAKE_PRESSURE;
        let raw = u16::from_le_bytes([payload[idx], payload[idx + 1]]);
        let qf = payload[idx + 2];
        ev.brake_pressure_raw = raw;
        ev.brake_pressure_qf = qf;
        if let Some(kpa) = calibrate_brake_pressure_kpa(raw, qf) {
            ev.brake_pressure_kpa = kpa;
            ev.valid_mask |= DYNAMICS_VALID_BRAKE_PRESSURE;
        }
    }

    Some((ev, source_mask))
}

/// Decode Mazda Gen-1 Public CAN `0x0169` (`PT_BMS_Info` / `0xD902` Lateral Acceleration, HS-CAN
/// `0x079`, strictly `4 B` with `p[0] == 0x02`).
pub fn decode_lateral_accel_dynamics(payload: &[u8]) -> Option<(VehicleDynamicsEvent, u32)> {
    if payload.len() < 4 || payload[0] != 0x02 {
        return None;
    }
    let qf = payload[1];
    let raw = u16::from_le_bytes([payload[2], payload[3]]);
    let mut ev = VehicleDynamicsEvent {
        lat_accel_qf: qf,
        lat_accel_raw: raw,
        ..VehicleDynamicsEvent::default()
    };
    if let Some(cm_s2) = calibrate_accel_cm_s2(raw, qf) {
        ev.lat_accel_cm_s2 = cm_s2;
        ev.valid_mask |= DYNAMICS_VALID_LAT_ACCEL;
    }
    Some((ev, DYNAMICS_VALID_LAT_ACCEL))
}

pub(super) fn rx_parking_sensor_info(p: &[u8], out: &mut Vec<HwBusEvent>) {
    if let Some(parking) = decode_parking_sensor_info(p) {
        out.push(HwBusEvent::ParkingSensorsUpdate(parking));
    }
}

pub(super) fn rx_yaw_brake_dynamics(p: &[u8], out: &mut Vec<HwBusEvent>) {
    if let Some((delta, source_mask)) = decode_yaw_brake_dynamics(p) {
        out.push(HwBusEvent::VehicleDynamicsUpdate { delta, source_mask });
    }
}

pub(super) fn rx_lateral_accel_dynamics(p: &[u8], out: &mut Vec<HwBusEvent>) {
    if let Some((delta, source_mask)) = decode_lateral_accel_dynamics(p) {
        out.push(HwBusEvent::VehicleDynamicsUpdate { delta, source_mask });
    }
}
