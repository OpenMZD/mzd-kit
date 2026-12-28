// SPDX-License-Identifier: GPL-3.0-or-later
//! Mazda Gen-1 Public CAN `0x0123` (`MSG_GCC_TELEMETRY`, little-endian `u16` sub-opcode)
//! decoder, powertrain delta projection, and exhaustive [`HwBusEvent`] dispatcher.

use super::constants::{
    GCC_SUBOP_ACU_BSM, GCC_SUBOP_ASC_ICA, GCC_SUBOP_CHASSIS_DSC, GCC_SUBOP_CMU_CONNECTIVITY,
    GCC_SUBOP_DEST_DRIVE, GCC_SUBOP_DIAG_IG_TIMER, GCC_SUBOP_EPAS_PSM, GCC_SUBOP_FSC_RVM_LKA,
    GCC_SUBOP_HVAC_EATC, GCC_SUBOP_LIGHT_LIFTGATE, GCC_SUBOP_ODOMETER_AMBIENT, GCC_SUBOP_PCS_MRCC,
    GCC_SUBOP_REGEN_AMP_ROOF, GCC_SUBOP_RUNTIME_VOLTAGE, GCC_SUBOP_TIRE_CIRCUMFERENCE,
    GCC_SUBOP_VEHICLE_SPEC,
};
use super::powertrain::EMPTY_POWERTRAIN_DELTA;
use mzd_protocol::{
    PowertrainTelemetry, VehicleClockEvent, MAX_PLAUSIBLE_BATTERY_MV, MIN_PLAUSIBLE_BATTERY_MV,
    VEHICLE_CLOCK_FLAG_HAS_GRT, VEHICLE_CLOCK_FLAG_HAS_IG_TIMER, VEHICLE_CLOCK_FLAG_HAS_POWER_MODE,
    VEHICLE_CLOCK_IG_TIMER_SNA, VEHICLE_CLOCK_POWER_MODE_SNA,
};
use mzdd_core::bus::{EcoBusDelta, HwBusEvent};

/// Decoded Mazda Gen-1 Public CAN `0x0123` (`MSG_GCC_TELEMETRY`, little-endian `u16` sub-opcode).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GccTelemetryFrame {
    DiagIgTimer {
        ig_on_timer_s: u16,
    },
    DestDrive {
        destination_region: Option<u8>,
        drive_type: Option<u8>,
    },
    ChassisDsc,
    LightLiftgate,
    EpasPsm {
        psm_type: u8,
    },
    PcsMrcc {
        pcs_mrcc_type: u8,
    },
    FscRvmLka {
        fsc_type: Option<u8>,
        rvm_type: Option<u8>,
        lka_type: Option<u8>,
    },
    AcuBsm {
        bsm_type: u8,
    },
    HvacEatc,
    AscIca {
        asc_type: Option<u8>,
        ica_type: Option<u8>,
    },
    RuntimeVoltage {
        global_real_time_ds: Option<u32>,
        power_mode_raw: u8,
        supply_voltage_mv: Option<u16>,
    },
    OdometerAmbient {
        odometer_km: Option<u32>,
        ambient_temp_c: Option<i16>,
    },
    RegenAmpRoof {
        regen_type: Option<u8>,
        amp_type: Option<u8>,
        bisg_type: Option<u8>,
    },
    CmuConnectivityPage1 {
        top_view: Option<bool>,
        rear_wide_view: Option<bool>,
        destination_1: Option<u8>,
        driver_id_ui: Option<bool>,
        carplay_oem: Option<bool>,
    },
    CmuConnectivityPage2 {
        android_auto_oem: bool,
    },
    VehicleSpec {
        brand: Option<u8>,
        vehicle_type: Option<u16>,
        engine_fuel_cap: Option<u8>,
        body_style: Option<u8>,
        gearbox_type: Option<u8>,
        steering_wheel_location: Option<u8>,
    },
    TireCircumference {
        tire_circumference_mm: u16,
    },
}

fn decode_cmu_connectivity(payload: &[u8]) -> Option<GccTelemetryFrame> {
    let page = *payload.get(2)?;
    match page {
        0x01 if payload.len() >= 16 => {
            let opt_equip = |b: u8| (b != 0xff).then_some(b != 0);
            let top_view = opt_equip(payload[5]);
            let rear_wide_view = opt_equip(payload[6]);
            let destination_1 = (payload[7] != 0xff).then_some(payload[7]);
            let driver_id_ui = opt_equip(payload[12]);
            let carplay_oem = opt_equip(payload[15]);
            if top_view.is_none()
                && rear_wide_view.is_none()
                && destination_1.is_none()
                && driver_id_ui.is_none()
                && carplay_oem.is_none()
            {
                return None;
            }
            Some(GccTelemetryFrame::CmuConnectivityPage1 {
                top_view,
                rear_wide_view,
                destination_1,
                driver_id_ui,
                carplay_oem,
            })
        }
        0x11 if payload.len() >= 12 && payload[4] != 0xff => {
            Some(GccTelemetryFrame::CmuConnectivityPage2 {
                android_auto_oem: (1..=0xfe).contains(&payload[4]),
            })
        }
        _ => None,
    }
}

fn decode_bf_low(subop: u16, payload: &[u8]) -> Option<GccTelemetryFrame> {
    match subop {
        GCC_SUBOP_DIAG_IG_TIMER => {
            if payload.len() < 7 {
                return None;
            }
            let raw_ig = u16::from_le_bytes([payload[4], payload[5]]);
            (raw_ig != VEHICLE_CLOCK_IG_TIMER_SNA).then_some(GccTelemetryFrame::DiagIgTimer {
                ig_on_timer_s: raw_ig,
            })
        }
        GCC_SUBOP_DEST_DRIVE => {
            if payload.len() < 4 || (payload[2] == 0xff && payload[3] == 0xff) {
                return None;
            }
            Some(GccTelemetryFrame::DestDrive {
                destination_region: (payload[2] != 0xff).then_some(payload[2]),
                drive_type: (payload[3] != 0xff).then_some(payload[3]),
            })
        }
        GCC_SUBOP_CHASSIS_DSC => (payload.len() >= 8 && !payload[2..8].iter().all(|&b| b == 0xff))
            .then_some(GccTelemetryFrame::ChassisDsc),
        GCC_SUBOP_LIGHT_LIFTGATE => (payload.len() >= 6
            && !payload[2..6].iter().all(|&b| b == 0xff))
        .then_some(GccTelemetryFrame::LightLiftgate),
        GCC_SUBOP_EPAS_PSM => {
            (payload.len() >= 12 && payload[7] != 0xff).then_some(GccTelemetryFrame::EpasPsm {
                psm_type: payload[7],
            })
        }
        GCC_SUBOP_PCS_MRCC => {
            (payload.len() >= 9 && payload[2] != 0xff).then_some(GccTelemetryFrame::PcsMrcc {
                pcs_mrcc_type: payload[2],
            })
        }
        _ => None,
    }
}

fn decode_bf_high(subop: u16, payload: &[u8]) -> Option<GccTelemetryFrame> {
    match subop {
        GCC_SUBOP_FSC_RVM_LKA => {
            if payload.len() < 10 {
                return None;
            }
            let fsc_type = (payload[2] != 0xff).then_some(payload[2]);
            let rvm_type = (payload[3] != 0xff).then_some(payload[3]);
            let lka_type = (payload[8] != 0xff).then_some(payload[8]);
            (fsc_type.is_some() || lka_type.is_some()).then_some(GccTelemetryFrame::FscRvmLka {
                fsc_type,
                rvm_type,
                lka_type,
            })
        }
        GCC_SUBOP_ACU_BSM => {
            (payload.len() >= 11 && payload[6] != 0xff).then_some(GccTelemetryFrame::AcuBsm {
                bsm_type: payload[6],
            })
        }
        GCC_SUBOP_HVAC_EATC => (payload.len() >= 7 && !payload[2..7].iter().all(|&b| b == 0xff))
            .then_some(GccTelemetryFrame::HvacEatc),
        GCC_SUBOP_ASC_ICA => {
            if payload.len() < 12 {
                return None;
            }
            let asc_type = (payload[2] != 0xff).then_some(payload[2]);
            let ica_type = (payload[7] != 0xff).then_some(payload[7]);
            (asc_type.is_some() || ica_type.is_some())
                .then_some(GccTelemetryFrame::AscIca { asc_type, ica_type })
        }
        GCC_SUBOP_REGEN_AMP_ROOF => {
            if payload.len() < 14 {
                return None;
            }
            let regen_type = (payload[2] != 0xff).then_some(payload[2]);
            let amp_type = (payload[7] != 0xff).then_some(payload[7]);
            let bisg_type = (payload[13] != 0xff).then_some(payload[13]);
            (regen_type.is_some() || amp_type.is_some() || bisg_type.is_some()).then_some(
                GccTelemetryFrame::RegenAmpRoof {
                    regen_type,
                    amp_type,
                    bisg_type,
                },
            )
        }
        GCC_SUBOP_CMU_CONNECTIVITY => decode_cmu_connectivity(payload),
        _ => None,
    }
}

fn decode_c_block(subop: u16, payload: &[u8]) -> Option<GccTelemetryFrame> {
    match subop {
        GCC_SUBOP_RUNTIME_VOLTAGE => {
            if payload.len() < 8 {
                return None;
            }
            let raw_grt = u32::from_le_bytes([payload[2], payload[3], payload[4], payload[5]]);
            let global_real_time_ds = (raw_grt != u32::MAX).then_some(raw_grt);
            let power_mode_raw = payload[6];
            let raw_v = payload[7];
            let mv = u16::from(raw_v).saturating_mul(250);
            let supply_voltage_mv = (raw_v != 0
                && raw_v != 0xff
                && (MIN_PLAUSIBLE_BATTERY_MV..=MAX_PLAUSIBLE_BATTERY_MV).contains(&mv))
            .then_some(mv);
            Some(GccTelemetryFrame::RuntimeVoltage {
                global_real_time_ds,
                power_mode_raw,
                supply_voltage_mv,
            })
        }
        GCC_SUBOP_ODOMETER_AMBIENT => {
            if payload.len() < 7 {
                return None;
            }
            let odo_raw = u32::from_le_bytes([payload[2], payload[3], payload[4], payload[5]]);
            let odometer_km = (odo_raw < 0xffff_fffe).then_some(odo_raw);
            let amb_raw = payload[6];
            let ambient_temp_c = (amb_raw != 0xff).then_some(i16::from(amb_raw) - 40);
            (odometer_km.is_some() || ambient_temp_c.is_some()).then_some(
                GccTelemetryFrame::OdometerAmbient {
                    odometer_km,
                    ambient_temp_c,
                },
            )
        }
        GCC_SUBOP_VEHICLE_SPEC => {
            if payload.len() < 9 || payload[2..9].iter().all(|&b| b == 0xff) {
                return None;
            }
            let raw_vtype = u16::from_le_bytes([payload[3], payload[4]]);
            Some(GccTelemetryFrame::VehicleSpec {
                brand: (payload[2] != 0xff).then_some(payload[2]),
                vehicle_type: (raw_vtype != u16::MAX).then_some(raw_vtype),
                engine_fuel_cap: (payload[5] != 0xff).then_some(payload[5]),
                body_style: (payload[6] != 0xff).then_some(payload[6]),
                gearbox_type: (payload[7] != 0xff).then_some(payload[7]),
                steering_wheel_location: (payload[8] != 0xff).then_some(payload[8]),
            })
        }
        GCC_SUBOP_TIRE_CIRCUMFERENCE => {
            if payload.len() < 4 {
                return None;
            }
            let mm = u16::from_le_bytes([payload[2], payload[3]]);
            (mm != 0 && mm != u16::MAX).then_some(GccTelemetryFrame::TireCircumference {
                tire_circumference_mm: mm,
            })
        }
        _ => None,
    }
}

impl GccTelemetryFrame {
    pub fn decode(payload: &[u8]) -> Option<Self> {
        let lo = *payload.first()?;
        let hi = *payload.get(1)?;
        let subop = u16::from_le_bytes([lo, hi]);
        match subop {
            GCC_SUBOP_DIAG_IG_TIMER
            | GCC_SUBOP_DEST_DRIVE
            | GCC_SUBOP_CHASSIS_DSC
            | GCC_SUBOP_LIGHT_LIFTGATE
            | GCC_SUBOP_EPAS_PSM
            | GCC_SUBOP_PCS_MRCC => decode_bf_low(subop, payload),
            GCC_SUBOP_FSC_RVM_LKA
            | GCC_SUBOP_ACU_BSM
            | GCC_SUBOP_HVAC_EATC
            | GCC_SUBOP_ASC_ICA
            | GCC_SUBOP_REGEN_AMP_ROOF
            | GCC_SUBOP_CMU_CONNECTIVITY => decode_bf_high(subop, payload),
            GCC_SUBOP_RUNTIME_VOLTAGE
            | GCC_SUBOP_ODOMETER_AMBIENT
            | GCC_SUBOP_VEHICLE_SPEC
            | GCC_SUBOP_TIRE_CIRCUMFERENCE => decode_c_block(subop, payload),
            _ => None,
        }
    }

    pub const fn to_powertrain_delta(&self) -> PowertrainTelemetry {
        match *self {
            Self::RuntimeVoltage {
                supply_voltage_mv, ..
            } => PowertrainTelemetry {
                can_battery_mv: supply_voltage_mv,
                ..EMPTY_POWERTRAIN_DELTA
            },
            Self::OdometerAmbient {
                odometer_km,
                ambient_temp_c,
            } => PowertrainTelemetry {
                odometer_km,
                ambient_temp_c,
                ..EMPTY_POWERTRAIN_DELTA
            },
            Self::DiagIgTimer { .. }
            | Self::DestDrive { .. }
            | Self::ChassisDsc
            | Self::LightLiftgate
            | Self::EpasPsm { .. }
            | Self::PcsMrcc { .. }
            | Self::FscRvmLka { .. }
            | Self::AcuBsm { .. }
            | Self::HvacEatc
            | Self::AscIca { .. }
            | Self::RegenAmpRoof { .. }
            | Self::CmuConnectivityPage1 { .. }
            | Self::CmuConnectivityPage2 { .. }
            | Self::VehicleSpec { .. }
            | Self::TireCircumference { .. } => EMPTY_POWERTRAIN_DELTA,
        }
    }
}

pub(super) fn push_gcc_events(payload: &[u8], now_ms: u64, out: &mut Vec<HwBusEvent>) {
    let Some(frame) = GccTelemetryFrame::decode(payload) else {
        return;
    };
    match frame {
        GccTelemetryFrame::DiagIgTimer { ig_on_timer_s } => {
            out.push(HwBusEvent::VehicleClockUpdate(VehicleClockEvent {
                observed_mono_ms: now_ms,
                ig_on_timer_s,
                flags: VEHICLE_CLOCK_FLAG_HAS_IG_TIMER,
                ..VehicleClockEvent::default()
            }));
        }
        GccTelemetryFrame::AscIca { ica_type, .. } => {
            if let Some(ica) = ica_type {
                out.push(HwBusEvent::IcaType(ica));
            }
        }
        GccTelemetryFrame::RuntimeVoltage {
            global_real_time_ds,
            power_mode_raw,
            ..
        } => {
            if let Some(ds) = global_real_time_ds {
                out.push(HwBusEvent::GlobalRealTimeDs(ds));
            }
            let mut flags = 0u8;
            if global_real_time_ds.is_some() {
                flags |= VEHICLE_CLOCK_FLAG_HAS_GRT;
            }
            let pm = if power_mode_raw != VEHICLE_CLOCK_POWER_MODE_SNA {
                flags |= VEHICLE_CLOCK_FLAG_HAS_POWER_MODE;
                power_mode_raw
            } else {
                0
            };
            if flags != 0 {
                out.push(HwBusEvent::VehicleClockUpdate(VehicleClockEvent {
                    observed_mono_ms: now_ms,
                    global_real_time_ds: global_real_time_ds.unwrap_or(0),
                    ig_on_timer_s: 0,
                    flags,
                    power_mode_raw: pm,
                }));
            }
        }
        GccTelemetryFrame::RegenAmpRoof {
            regen_type,
            bisg_type,
            ..
        } => {
            if regen_type.is_some() || bisg_type.is_some() {
                out.push(HwBusEvent::EcoUpdate(EcoBusDelta {
                    regen_type,
                    bisg_type,
                    ..EcoBusDelta::default()
                }));
            }
        }
        GccTelemetryFrame::VehicleSpec {
            engine_fuel_cap, ..
        } => {
            if let Some(fuel_cap) = engine_fuel_cap {
                out.push(HwBusEvent::EcoUpdate(EcoBusDelta {
                    fuel_type_fallback: Some(fuel_cap),
                    ..EcoBusDelta::default()
                }));
            }
        }
        // Remaining variants project strictly into capabilities / powertrain deltas below.
        GccTelemetryFrame::DestDrive { .. }
        | GccTelemetryFrame::ChassisDsc
        | GccTelemetryFrame::LightLiftgate
        | GccTelemetryFrame::EpasPsm { .. }
        | GccTelemetryFrame::PcsMrcc { .. }
        | GccTelemetryFrame::FscRvmLka { .. }
        | GccTelemetryFrame::AcuBsm { .. }
        | GccTelemetryFrame::HvacEatc
        | GccTelemetryFrame::OdometerAmbient { .. }
        | GccTelemetryFrame::CmuConnectivityPage1 { .. }
        | GccTelemetryFrame::CmuConnectivityPage2 { .. }
        | GccTelemetryFrame::TireCircumference { .. } => {}
    }
    if let Some(cap_delta) = frame.to_capabilities_delta() {
        out.push(HwBusEvent::VehicleCapabilitiesUpdate(cap_delta));
    }
    let delta = frame.to_powertrain_delta();
    if !delta.is_empty() {
        out.push(HwBusEvent::Powertrain(delta));
    }
}
