// SPDX-License-Identifier: GPL-3.0-or-later
//! Mazda Gen-1 Public CAN powertrain & chassis RX decoders (`0x0100`, `0x0107`, `0x0119`,
//! `0x011A`, `0x011B`, `0x011E`, `0x0121`, `0x0157` maintenance, `0x015B`).

use super::constants::{
    STEERING_ANGLE_MAX_ABS_X10, STEERING_ANGLE_OFFSET_RAW, WHEEL_SPEED_OFFSET_RAW,
};
use super::wire::decode_amp_bool_flag;
use mzd_protocol::{PowertrainTelemetry, VehicleGear};
use mzdd_core::bus::{EcoBusDelta, HwBusEvent, MaintBusDelta};

/// All-`None` [`PowertrainTelemetry`] template usable in `const fn` delta constructors.
pub(super) const EMPTY_POWERTRAIN_DELTA: PowertrainTelemetry = PowertrainTelemetry {
    engine_rpm: None,
    pcm_speed_kph_x100: None,
    accel_pedal_raw: None,
    coolant_temp_c: None,
    baro_kpa: None,
    odometer_km: None,
    ambient_temp_c: None,
    can_battery_mv: None,
    fuel_level_raw: None,
    steering_torque: None,
    epas_assist_power: None,
};

/// Decoded Mazda Gen-1 Public CAN `0x0100` (`MSG_WHEEL_SPEED`) 4-wheel speed frame.
///
/// Wire layout (9 bytes when all 4 wheels present):
/// `[mask, fl_lo, fl_hi, fr_lo, fr_hi, rl_lo, rl_hi, rr_lo, rr_hi]`
/// where bits `0..=3` of `mask` select FL/FR/RL/RR and each `u16 LE` value encodes
/// `(raw - 10_000) * 0.01 km/h` (`0x2710` = `0.00 km/h`; `0xFFFF` or `< 10_000` is SNA/invalid).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct WheelSpeedFrame {
    pub front_left_kph_x100: Option<u16>,
    pub front_right_kph_x100: Option<u16>,
    pub rear_left_kph_x100: Option<u16>,
    pub rear_right_kph_x100: Option<u16>,
}

impl WheelSpeedFrame {
    pub fn decode(payload: &[u8]) -> Option<Self> {
        let mask = *payload.first()? & 0x0f;
        if mask == 0 {
            return None;
        }
        let needed = 1 + 2 * (mask.count_ones() as usize);
        if payload.len() < needed {
            return None;
        }
        let mut idx = 1usize;
        let mut wheels = [None; 4];
        let mut valid_count = 0u8;
        for (bit, slot) in wheels.iter_mut().enumerate() {
            if (mask & (1u8 << bit)) != 0 {
                let raw = u16::from_le_bytes([payload[idx], payload[idx + 1]]);
                idx += 2;
                if raw != 0xffff && raw >= WHEEL_SPEED_OFFSET_RAW {
                    *slot = Some(raw - WHEEL_SPEED_OFFSET_RAW);
                    valid_count += 1;
                }
            }
        }
        if valid_count == 0 {
            return None;
        }
        Some(Self {
            front_left_kph_x100: wheels[0],
            front_right_kph_x100: wheels[1],
            rear_left_kph_x100: wheels[2],
            rear_right_kph_x100: wheels[3],
        })
    }

    /// Mean speed across all valid wheels, rounded to `0.1 km/h` (`speed_kph_x10`).
    pub fn speed_kph_x10(&self) -> u16 {
        let mut sum: u32 = 0;
        let mut count: u32 = 0;
        for w in [
            self.front_left_kph_x100,
            self.front_right_kph_x100,
            self.rear_left_kph_x100,
            self.rear_right_kph_x100,
        ]
        .into_iter()
        .flatten()
        {
            sum += u32::from(w);
            count += 1;
        }
        if count == 0 {
            return 0;
        }
        let avg_x100 = (sum + count / 2) / count;
        ((avg_x100 + 5) / 10).min(u32::from(u16::MAX)) as u16
    }
}

/// Decoded Mazda Gen-1 Public CAN `0x011A` (`MSG_TRANS_GEAR_ENGINE_INFO`).
///
/// Uses a 1-byte PID bitmask at `payload[0]`:
/// - `bit 0` (`0x01`, 4 bytes): `[engine_load, fault_status, neutral_switch, clutch_switch]`
/// - `bit 1` (`0x02`, 8 bytes): `[od_hold_sport, od_flash, telltale_flash, quick_manual,
///   gear_pos_trg, gear_display_mode, desired_gear, change_lever_pos]`
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct TransGearFrame {
    pub engine_load: Option<u8>,
    pub neutral_switch: Option<bool>,
    pub clutch_switch: Option<bool>,
    pub gear_pos_trg: Option<u8>,
    pub desired_gear: Option<u8>,
    pub lever_pos_raw: Option<u8>,
    pub lever_gear: VehicleGear,
}

impl TransGearFrame {
    pub fn decode(payload: &[u8]) -> Option<Self> {
        let mask = *payload.first()?;
        if (mask & 0x03) == 0 {
            return None;
        }
        let mut idx = 1usize;
        let mut out = Self::default();
        if (mask & 0x01) != 0 {
            let blk = payload.get(idx..idx + 4)?;
            out.engine_load = Some(blk[0]);
            out.neutral_switch = Some(blk[2] != 0);
            out.clutch_switch = Some(blk[3] != 0);
            idx += 4;
        }
        if (mask & 0x02) != 0 {
            let blk = payload.get(idx..idx + 8)?;
            out.gear_pos_trg = Some(blk[4]);
            out.desired_gear = Some(blk[6]);
            let lever = blk[7];
            out.lever_pos_raw = Some(lever);
            out.lever_gear = match lever {
                1 => VehicleGear::Park,
                2 => VehicleGear::Reverse,
                3 => VehicleGear::Neutral,
                4 => VehicleGear::Drive,
                5 | 6 => VehicleGear::Low,
                _ => VehicleGear::Unknown,
            };
        }
        Some(out)
    }
}

/// Decoded Mazda Gen-1 Public CAN `0x015B` (`MSG_ENGINE_VEHICLE_THROTTLE`, 12 bytes).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct EngineVehicleThrottleFrame {
    pub pcm_speed_kph_x100: Option<u16>,
    pub rpm: Option<u16>,
    pub accel_pedal_raw: Option<u16>,
    pub accel_pedal_qf: u8,
    pub speed_qf: u8,
}

impl EngineVehicleThrottleFrame {
    pub fn decode(payload: &[u8]) -> Option<Self> {
        if payload.len() < 12 || (payload[0] & 0x0f) != 0x0f {
            return None;
        }
        let spd_raw = u16::from_le_bytes([payload[1], payload[2]]);
        let rpm_raw = u16::from_le_bytes([payload[3], payload[4]]);
        let ped_raw = u16::from_le_bytes([payload[5], payload[6]]);
        let pcm_speed_kph_x100 = (spd_raw < 0xfffe).then_some(spd_raw);
        let rpm = (rpm_raw < 0xfffe).then_some(rpm_raw.saturating_mul(2));
        let accel_pedal_raw = (ped_raw < 0xfffe).then_some(ped_raw);
        if pcm_speed_kph_x100.is_none() && rpm.is_none() && accel_pedal_raw.is_none() {
            return None;
        }
        Some(Self {
            pcm_speed_kph_x100,
            rpm,
            accel_pedal_raw,
            accel_pedal_qf: payload[7],
            speed_qf: payload[11],
        })
    }

    pub const fn to_powertrain_delta(&self) -> PowertrainTelemetry {
        PowertrainTelemetry {
            engine_rpm: self.rpm,
            pcm_speed_kph_x100: self.pcm_speed_kph_x100,
            accel_pedal_raw: self.accel_pedal_raw,
            ..EMPTY_POWERTRAIN_DELTA
        }
    }
}

/// Decoded Mazda Gen-1 Public CAN `0x0107` (`MSG_POWERTRAIN_DATA`, 5 bytes).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PowerTrainDataFrame {
    pub coolant_temp_c: Option<i16>,
    pub odo_roll_count: u8,
    pub fuel_pulse: u8,
    pub baro_kpa: Option<u16>,
}

impl PowerTrainDataFrame {
    pub fn decode(payload: &[u8]) -> Option<Self> {
        if payload.len() < 5 || (payload[0] & 0x0f) != 0x0f {
            return None;
        }
        let coolant_raw = payload[1];
        let baro_raw = payload[4];
        Some(Self {
            coolant_temp_c: (coolant_raw != 0xff).then_some(i16::from(coolant_raw) - 40),
            odo_roll_count: payload[2],
            fuel_pulse: payload[3],
            baro_kpa: (baro_raw != 0 && baro_raw != 0xff).then_some(u16::from(baro_raw) * 2),
        })
    }

    pub const fn to_powertrain_delta(&self) -> PowertrainTelemetry {
        PowertrainTelemetry {
            coolant_temp_c: self.coolant_temp_c,
            baro_kpa: self.baro_kpa,
            ..EMPTY_POWERTRAIN_DELTA
        }
    }
}

/// Decoded Mazda Gen-1 Public CAN `0x0121` (`MSG_ENGINE_CONF`, 1B mask `b0:0xDC25`, `b1:0xCB14`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct EngineConfFrame {
    pub fuel_type: Option<u8>,
    pub ols_variant: Option<u8>,
}

impl EngineConfFrame {
    pub fn decode(payload: &[u8]) -> Option<Self> {
        let mask = *payload.first()?;
        if (mask & 0x80) != 0 || (mask & 0x03) == 0 {
            return None;
        }
        let mut idx = 1usize;
        let mut out = Self::default();
        for bit in 0u8..2 {
            if (mask & (1u8 << bit)) != 0 {
                let v = *payload.get(idx)?;
                idx += 1;
                match bit {
                    0 if v != 0xff => out.fuel_type = Some(v),
                    1 if v != 0xff => out.ols_variant = Some(v),
                    _ => {}
                }
            }
        }
        if out.fuel_type.is_none() && out.ols_variant.is_none() {
            return None;
        }
        Some(out)
    }
}

/// Decoded Mazda Gen-1 Public CAN `0x011E` (`MSG_EATC_ENGINE_INFO`, 1B mask, `b1:0xD920` 10 B).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EngineOilInfoFrame {
    pub oil_deteriorate_lvl: u8,
    pub oil_level_monitor: Option<u8>,
    pub oil_level_sens_warn: Option<u8>,
}

impl EngineOilInfoFrame {
    pub fn decode(payload: &[u8]) -> Option<Self> {
        let mask = *payload.first()?;
        if (mask & 0x80) != 0 || (mask & 0x02) == 0 {
            return None;
        }
        let off = 1 + if (mask & 0x01) != 0 { 2 } else { 0 };
        if payload.len() < off + 10 {
            return None;
        }
        Some(Self {
            oil_deteriorate_lvl: payload[off + 5],
            oil_level_monitor: (payload[off + 8] != 0xff).then_some(payload[off + 8]),
            oil_level_sens_warn: decode_amp_bool_flag(payload[off + 9]).map(u8::from),
        })
    }
}

/// Decoded Mazda Gen-1 Public CAN `0x0157` (`MSG_PCM_WARNING_STATUS_2`, 1B mask `0x01`, 16 B)
/// oil-deterioration maintenance fields.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PcmWarningStatus2Frame {
    pub oil_deterioration_warn: Option<u8>,
    pub oil_deterioration_reset_echo: Option<u8>,
    pub oil_deterioration_active: Option<u8>,
}

impl PcmWarningStatus2Frame {
    pub fn decode(payload: &[u8]) -> Option<Self> {
        let mask = *payload.first()?;
        if (mask & 0x80) != 0 || (mask & 0x01) == 0 || payload.len() < 16 {
            return None;
        }
        let oil_deterioration_warn = (payload[7] != 0xff).then_some(payload[7]);
        let oil_deterioration_reset_echo = (payload[8] != 0xff).then_some(payload[8]);
        let oil_deterioration_active = (payload[11] != 0xff).then_some(payload[11]);
        if oil_deterioration_warn.is_none()
            && oil_deterioration_reset_echo.is_none()
            && oil_deterioration_active.is_none()
        {
            return None;
        }
        Some(Self {
            oil_deterioration_warn,
            oil_deterioration_reset_echo,
            oil_deterioration_active,
        })
    }
}

/// Decoded Mazda Gen-1 Public CAN `0x011B` (`MSG_HEC_MULTI_SWITCH_FUEL`, `mask == 0x04`, 2 bytes).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FuelLevelFrame {
    pub fuel_level_raw: u8,
}

impl FuelLevelFrame {
    pub fn decode(payload: &[u8]) -> Option<Self> {
        if payload.len() < 2 || payload[0] != 0x04 {
            return None;
        }
        let raw = payload[1];
        if raw == 0xff {
            return None;
        }
        Some(Self {
            fuel_level_raw: raw,
        })
    }

    pub const fn to_powertrain_delta(&self) -> PowertrainTelemetry {
        PowertrainTelemetry {
            fuel_level_raw: Some(self.fuel_level_raw),
            ..EMPTY_POWERTRAIN_DELTA
        }
    }
}

/// Decoded Mazda Gen-1 Public CAN `0x0119` (`MSG_EPAS_CONTROL`, PID bitmask at `payload[0]`).
/// Trailing bytes `payload[7..10]` on `mask = 0x7E` frames are intentionally ignored because
/// they retain stale `0x0116[7..10]` brake-pressure buffer bleed from the VIP staging buffer.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct EpasControlFrame {
    pub steering_deg_x10: Option<i16>,
    pub epas_assist_power: Option<u8>,
    pub steering_torque: Option<i8>,
    pub epas_angle_status: Option<u8>,
    pub epas_cont_status: Option<u8>,
    pub epas_over_temp: Option<u8>,
    pub epas_warn_buzzer: Option<u8>,
}

impl EpasControlFrame {
    pub fn decode(payload: &[u8]) -> Option<Self> {
        let mask = *payload.first()?;
        if (mask & 0x1f) == 0 {
            return None;
        }
        let mut idx = 1usize;
        let mut out = Self::default();
        if (mask & 0x01) != 0 {
            let b = payload.get(idx..idx + 2)?;
            idx += 2;
            let raw = u16::from_le_bytes([b[0], b[1]]);
            if raw < 0x7ffe {
                let deg_x10 = i32::from(raw) - i32::from(STEERING_ANGLE_OFFSET_RAW);
                if (-STEERING_ANGLE_MAX_ABS_X10..=STEERING_ANGLE_MAX_ABS_X10).contains(&deg_x10) {
                    out.steering_deg_x10 = Some(deg_x10 as i16);
                }
            }
        }
        if (mask & 0x02) != 0 {
            out.epas_assist_power = Some(*payload.get(idx)?);
            idx += 1;
        }
        if (mask & 0x04) != 0 {
            let raw = *payload.get(idx)?;
            out.steering_torque = Some((i16::from(raw) - 128) as i8);
            idx += 1;
        }
        if (mask & 0x08) != 0 {
            out.epas_angle_status = Some(*payload.get(idx)?);
            idx += 1;
        }
        if (mask & 0x10) != 0 {
            let blk = payload.get(idx..idx + 3)?;
            out.epas_cont_status = Some(blk[0]);
            out.epas_over_temp = Some(blk[1]);
            out.epas_warn_buzzer = Some(blk[2]);
        }
        Some(out)
    }

    pub const fn to_powertrain_delta(&self) -> PowertrainTelemetry {
        PowertrainTelemetry {
            steering_torque: self.steering_torque,
            epas_assist_power: self.epas_assist_power,
            ..EMPTY_POWERTRAIN_DELTA
        }
    }
}

pub(super) fn rx_wheel_speed(p: &[u8], out: &mut Vec<HwBusEvent>) {
    if let Some(ws) = WheelSpeedFrame::decode(p) {
        out.push(HwBusEvent::WheelSpeed {
            speed_kph_x10: ws.speed_kph_x10(),
            gear: VehicleGear::Unknown,
        });
    }
}

pub(super) fn rx_trans_gear(p: &[u8], out: &mut Vec<HwBusEvent>) {
    if let Some(tf) = TransGearFrame::decode(p) {
        if tf.lever_gear != VehicleGear::Unknown {
            out.push(HwBusEvent::GearChanged(tf.lever_gear));
        }
    }
}

pub(super) fn rx_engine_throttle(p: &[u8], out: &mut Vec<HwBusEvent>) {
    if let Some(f) = EngineVehicleThrottleFrame::decode(p) {
        let delta = f.to_powertrain_delta();
        if !delta.is_empty() {
            out.push(HwBusEvent::Powertrain(delta));
        }
    }
}

pub(super) fn rx_powertrain_data(p: &[u8], out: &mut Vec<HwBusEvent>) {
    if let Some(f) = PowerTrainDataFrame::decode(p) {
        let delta = f.to_powertrain_delta();
        if !delta.is_empty() {
            out.push(HwBusEvent::Powertrain(delta));
        }
        if f.odo_roll_count != 0xff || f.fuel_pulse != 0xff {
            out.push(HwBusEvent::EcoPulses {
                odo_roll_count: f.odo_roll_count,
                fuel_pulse: f.fuel_pulse,
            });
        }
    }
}

pub(super) fn rx_eatc_engine_info(p: &[u8], out: &mut Vec<HwBusEvent>) {
    if let Some(oil) = EngineOilInfoFrame::decode(p) {
        out.push(HwBusEvent::EcoUpdate(EcoBusDelta {
            oil_deteriorate_lvl: Some(oil.oil_deteriorate_lvl),
            ..EcoBusDelta::default()
        }));
        out.push(HwBusEvent::MaintUpdate(MaintBusDelta {
            oil_deteriorate_raw: Some(oil.oil_deteriorate_lvl),
            oil_level_monitor: oil.oil_level_monitor,
            oil_level_sens_warn: oil.oil_level_sens_warn,
            ..MaintBusDelta::default()
        }));
    }
}

pub(super) fn rx_engine_conf(p: &[u8], out: &mut Vec<HwBusEvent>) {
    if let Some(ec) = EngineConfFrame::decode(p) {
        if ec.fuel_type.is_some() {
            out.push(HwBusEvent::EcoUpdate(EcoBusDelta {
                fuel_type_primary: ec.fuel_type,
                ..EcoBusDelta::default()
            }));
        }
        out.push(HwBusEvent::MaintUpdate(MaintBusDelta {
            fuel_type: ec.fuel_type,
            ols_variant: ec.ols_variant,
            ..MaintBusDelta::default()
        }));
    }
}

pub(super) fn rx_fuel_level(p: &[u8], out: &mut Vec<HwBusEvent>) {
    if let Some(f) = FuelLevelFrame::decode(p) {
        out.push(HwBusEvent::Powertrain(f.to_powertrain_delta()));
    }
}

pub(super) fn rx_epas_control(p: &[u8], out: &mut Vec<HwBusEvent>) {
    if let Some(epas) = EpasControlFrame::decode(p) {
        if let Some(deg_x10) = epas.steering_deg_x10 {
            out.push(HwBusEvent::SteeringAngle(deg_x10));
        }
        let delta = epas.to_powertrain_delta();
        if !delta.is_empty() {
            out.push(HwBusEvent::Powertrain(delta));
        }
    }
}
