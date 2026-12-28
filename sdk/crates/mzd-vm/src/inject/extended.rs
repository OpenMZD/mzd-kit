// SPDX-License-Identifier: GPL-3.0-or-later
//! Extended telemetry inject parsers: capabilities, parking/sonar, dynamics/IMU, hud-status, warnings.
#![forbid(unsafe_code)]

use super::{FlagCursor, SimAction, set_flag_u8, set_flag_u32};
use mzd_protocol::{
    DYNAMICS_VALID_BRAKE_PRESSURE, DYNAMICS_VALID_LAT_ACCEL, DYNAMICS_VALID_LONG_ACCEL,
    DYNAMICS_VALID_YAW, HUD_OWNER_NONE, HUD_TYPE_COLOR_COMBINER, HUD_TYPE_J78_WINDSHIELD,
    HUD_TYPE_MONO_COMBINER, HUD_TYPE_NONE, HUD_VALID_ACTIVE, HUD_VALID_EQUIPPED, HUD_VALID_OWNER,
    HUD_VALID_TSR, HUD_VALID_TYPE, HudGuidanceSource, HudStatusEvent, PARKING_STATUS_ACTIVE,
    PARKING_STATUS_DISP_REQ, PARKING_STATUS_ERROR, PARKING_VALID_SONAR_0114,
    PARKING_VALID_VIEW_0102, ParkingSensorsEvent, SimInject, VEH_CAP_BLK_BF01, VEH_CAP_BLK_BF04,
    VEH_CAP_BLK_BF05, VEH_CAP_BLK_BF06, VEH_CAP_BLK_BF07, VEH_CAP_BLK_BF10, VEH_CAP_BLK_BF11_P1,
    VEH_CAP_BLK_BF11_P2, VEH_CAP_BLK_C103, VEH_CAP_BLK_C104, VEH_CAP_BLK_HEC_0134,
    VEH_CAP_BLK_WIPER_0101, VEH_CAP_FEAT_AA_OEM, VEH_CAP_FEAT_AUTO_LIGHT_OFF, VEH_CAP_FEAT_BISG,
    VEH_CAP_FEAT_BOSE, VEH_CAP_FEAT_BSM, VEH_CAP_FEAT_CARPLAY_OEM, VEH_CAP_FEAT_DRIVER_ID_UI,
    VEH_CAP_FEAT_FSC_LKA, VEH_CAP_FEAT_HUD_ACTIVE, VEH_CAP_FEAT_IELOOP, VEH_CAP_FEAT_LHD,
    VEH_CAP_FEAT_MRCC_PCS, VEH_CAP_FEAT_PSM, VEH_CAP_FEAT_REAR_WIDE_VIEW, VEH_CAP_FEAT_TOP_VIEW,
    VehicleCapabilitiesEvent, VehicleDynamicsEvent, VehicleWarningsEvent, WARN_ACTIVE_BONNET,
    WARN_AFTER_RUN_COOL, WARN_AWD_4X4, WARN_BATTERY_CHARGING, WARN_BMS, WARN_BRAKE_SW_FAIL,
    WARN_COOLANT_TEMP_HIGH, WARN_DPF, WARN_EPB_MALFUNCTION, WARN_EPB_RED, WARN_ETC,
    WARN_EVP_MALFUNCTION, WARN_FREEZE_ICE, WARN_FUEL_CAP_OFF, WARN_FUEL_FILTER, WARN_GLOBAL_CONFIG,
    WARN_GLOWPLUG, WARN_LOW_FUEL, WARN_MIL, WARN_OIL_DETERIORATE, WARN_OIL_LEVEL,
    WARN_OIL_LEVEL_PT, WARN_OIL_PRESSURE, WARN_OIL_PSOL, WARN_OVER_REV, WARN_REGEN_BRK_FAIL,
    WARN_RUNFLAT, WARN_SEDIMENT, WARN_SRC_0102, WARN_SRC_0106, WARN_SRC_0143, WARN_SRC_0157,
    WARN_SRC_0158, WARN_TPMS,
};

fn cap_bool_flag(flag: &str) -> Option<(u32, u32)> {
    match flag {
        "--bisg" => Some((VEH_CAP_FEAT_BISG, VEH_CAP_BLK_BF10)),
        "--fsc-lka" => Some((VEH_CAP_FEAT_FSC_LKA, VEH_CAP_BLK_BF06)),
        "--hud-active" => Some((VEH_CAP_FEAT_HUD_ACTIVE, VEH_CAP_BLK_HEC_0134)),
        "--auto-light-off" => Some((VEH_CAP_FEAT_AUTO_LIGHT_OFF, VEH_CAP_BLK_WIPER_0101)),
        "--carplay-oem" => Some((VEH_CAP_FEAT_CARPLAY_OEM, VEH_CAP_BLK_BF11_P1)),
        "--top-view" => Some((VEH_CAP_FEAT_TOP_VIEW, VEH_CAP_BLK_BF11_P1)),
        "--rear-wide" => Some((VEH_CAP_FEAT_REAR_WIDE_VIEW, VEH_CAP_BLK_BF11_P1)),
        "--driver-id-ui" => Some((VEH_CAP_FEAT_DRIVER_ID_UI, VEH_CAP_BLK_BF11_P1)),
        "--aa-oem" => Some((VEH_CAP_FEAT_AA_OEM, VEH_CAP_BLK_BF11_P2)),
        "--lhd" => Some((VEH_CAP_FEAT_LHD, VEH_CAP_BLK_C103)),
        _ => None,
    }
}

pub(super) fn parse_capabilities(args: &[&str]) -> Result<SimAction, String> {
    let mut c = VehicleCapabilitiesEvent::default();
    let mut reset = false;
    let mut cur = FlagCursor::new(args);
    while let Some(flag) = cur.next_flag() {
        if let Some((feat_bit, blk_bit)) = cap_bool_flag(flag) {
            set_flag_u32(&mut c.feature_flags, feat_bit, cur.next_on_off(flag)?);
            c.observed_blocks_mask |= blk_bit;
            continue;
        }
        match flag {
            "--reset" => reset = true,
            "--bose" => {
                let on = cur.next_on_off(flag)?;
                set_flag_u32(&mut c.feature_flags, VEH_CAP_FEAT_BOSE, on);
                c.amp_type = if on { 2 } else { 0 };
                c.observed_blocks_mask |= VEH_CAP_BLK_BF10;
            }
            "--ieloop" => {
                let on = cur.next_on_off(flag)?;
                set_flag_u32(&mut c.feature_flags, VEH_CAP_FEAT_IELOOP, on);
                c.regen_type = if on { 2 } else { 0 };
                c.observed_blocks_mask |= VEH_CAP_BLK_BF10;
            }
            "--bsm" => {
                let on = cur.next_on_off(flag)?;
                set_flag_u32(&mut c.feature_flags, VEH_CAP_FEAT_BSM, on);
                c.bsm_type = if on { 2 } else { 0 };
                c.observed_blocks_mask |= VEH_CAP_BLK_BF07;
            }
            "--psm" => {
                let on = cur.next_on_off(flag)?;
                set_flag_u32(&mut c.feature_flags, VEH_CAP_FEAT_PSM, on);
                c.psm_type = u8::from(on);
                c.observed_blocks_mask |= VEH_CAP_BLK_BF04;
            }
            "--mrcc" => {
                let on = cur.next_on_off(flag)?;
                set_flag_u32(&mut c.feature_flags, VEH_CAP_FEAT_MRCC_PCS, on);
                c.pcs_mrcc_type = if on { 7 } else { 0 };
                c.observed_blocks_mask |= VEH_CAP_BLK_BF05;
            }
            "--hud-type" => {
                c.hud_type = cur.next_parsed("--hud-type", "u8")?;
                c.observed_blocks_mask |= VEH_CAP_BLK_HEC_0134;
            }
            "--brand" => {
                c.brand = cur.next_parsed("--brand", "u8")?;
                c.observed_blocks_mask |= VEH_CAP_BLK_C103;
            }
            "--vehicle-type" => {
                c.vehicle_type = cur.next_parsed("--vehicle-type", "u16")?;
                c.observed_blocks_mask |= VEH_CAP_BLK_C103;
            }
            "--body-style" => {
                c.body_style = cur.next_parsed("--body-style", "u8")?;
                c.observed_blocks_mask |= VEH_CAP_BLK_C103;
            }
            "--fuel-cap" => {
                c.fuel_capability = cur.next_parsed("--fuel-cap", "u8")?;
                c.observed_blocks_mask |= VEH_CAP_BLK_C103;
            }
            "--gearbox" => {
                c.gearbox_type = cur.next_parsed("--gearbox", "u8")?;
                c.observed_blocks_mask |= VEH_CAP_BLK_C103;
            }
            "--tire-mm" => {
                let mm: u16 = cur.next_parsed("--tire-mm", "u16 (1..=65534)")?;
                if mm == 0 || mm == u16::MAX {
                    return Err("--tire-mm must be in 1..=65534 (0/65535 SNA)".to_string());
                }
                c.tire_circumference_mm = mm;
                c.observed_blocks_mask |= VEH_CAP_BLK_C104;
            }
            "--dest" => {
                c.destination_region = cur.next_parsed("--dest", "u8")?;
                c.observed_blocks_mask |= VEH_CAP_BLK_BF01;
            }
            "--drive" => {
                c.drive_type = cur.next_parsed("--drive", "u8")?;
                c.observed_blocks_mask |= VEH_CAP_BLK_BF01;
            }
            other => return Err(format!("unknown capabilities option '{other}'")),
        }
    }
    if reset {
        Ok(SimAction::Inject(SimInject::VehicleCapabilities(
            VehicleCapabilitiesEvent::default(),
        )))
    } else if c.is_empty() {
        Err(
            "capabilities requires at least one flag (e.g. --bose, --bsm, --tire-mm, --reset)"
                .to_string(),
        )
    } else {
        Ok(SimAction::Inject(SimInject::VehicleCapabilities(c)))
    }
}

pub(super) fn parse_parking(args: &[&str]) -> Result<SimAction, String> {
    let mut p = ParkingSensorsEvent::default();
    let mut reset = false;
    let mut cur = FlagCursor::new(args);
    while let Some(flag) = cur.next_flag() {
        match flag {
            "--reset" => reset = true,
            "--active" => {
                set_flag_u8(
                    &mut p.status_flags,
                    PARKING_STATUS_ACTIVE,
                    cur.next_on_off(flag)?,
                );
                p.valid_mask |= PARKING_VALID_SONAR_0114;
            }
            "--error" => {
                set_flag_u8(
                    &mut p.status_flags,
                    PARKING_STATUS_ERROR,
                    cur.next_on_off(flag)?,
                );
                p.valid_mask |= PARKING_VALID_SONAR_0114;
            }
            "--disp-req" => {
                set_flag_u8(
                    &mut p.status_flags,
                    PARKING_STATUS_DISP_REQ,
                    cur.next_on_off(flag)?,
                );
                p.valid_mask |= PARKING_VALID_SONAR_0114;
            }
            "--sys-var" => {
                p.sys_variation = cur.next_parsed("--sys-var", "u8")?;
                p.valid_mask |= PARKING_VALID_SONAR_0114;
            }
            "--zones" => {
                let raw = cur.next_value("--zones requires FL,FC,FR,RL,RC,RR (0..=7)")?;
                let parts: Vec<&str> = raw.split(',').collect();
                if parts.len() != 6 {
                    return Err(format!(
                        "--zones requires 6 comma-separated values FL,FC,FR,RL,RC,RR (got {})",
                        parts.len()
                    ));
                }
                for (idx, part) in parts.iter().enumerate() {
                    let v: u8 = part
                        .trim()
                        .parse()
                        .map_err(|_| format!("invalid --zones element '{part}'"))?;
                    if v > 7 {
                        return Err(format!("--zones level out of range (0..=7): {v}"));
                    }
                    p.zones[idx] = v;
                }
                p.valid_mask |= PARKING_VALID_SONAR_0114;
            }
            "--cam-view" => {
                p.camera_view_status = cur.next_parsed("--cam-view", "u8")?;
                p.valid_mask |= PARKING_VALID_VIEW_0102;
            }
            "--view-sys" => {
                p.view_system_status = cur.next_parsed("--view-sys", "u8")?;
                p.valid_mask |= PARKING_VALID_VIEW_0102;
            }
            other => return Err(format!("unknown parking option '{other}'")),
        }
    }
    if reset {
        Ok(SimAction::Inject(SimInject::ParkingSensors(
            ParkingSensorsEvent::default(),
        )))
    } else if p.is_empty() {
        Err(
            "parking requires at least one flag (e.g. --active, --zones, --cam-view, --reset)"
                .to_string(),
        )
    } else {
        Ok(SimAction::Inject(SimInject::ParkingSensors(p)))
    }
}

fn parse_accel_cm_s2(cur: &mut FlagCursor<'_>, flag: &str) -> Result<(u16, i16), String> {
    let m_s2: f64 = cur.next_parsed(flag, "m/s^2 (-40.0..=41.91)")?;
    if !m_s2.is_finite() || !(-40.0..=41.91).contains(&m_s2) {
        return Err(format!("{flag} out of range (-40.0..=41.91 m/s^2): {m_s2}"));
    }
    let cm_s2 = (m_s2 * 100.0).round() as i16;
    Ok(((i32::from(cm_s2) + 4000) as u16, cm_s2))
}

pub(super) fn parse_dynamics(args: &[&str]) -> Result<SimAction, String> {
    let mut d = VehicleDynamicsEvent::default();
    let mut reset = false;
    let mut cur = FlagCursor::new(args);
    while let Some(flag) = cur.next_flag() {
        match flag {
            "--reset" => reset = true,
            "--yaw" => {
                let deg_s: f64 = cur.next_parsed("--yaw", "deg/s (-77.0..=77.0)")?;
                if !deg_s.is_finite() || !(-77.0..=77.0).contains(&deg_s) {
                    return Err(format!("--yaw out of range (-77.0..=77.0 deg/s): {deg_s}"));
                }
                let cnt: u8 = 5;
                d.yaw_sample_count = cnt;
                d.yaw_rate_sum_raw = ((deg_s * 26.5 + 2047.0) * f64::from(cnt))
                    .round()
                    .clamp(0.0, 20_465.0) as u16;
                d.yaw_rate_deg_s_x10 = (deg_s * 10.0).round() as i16;
                d.valid_mask |= DYNAMICS_VALID_YAW;
            }
            "--long-accel" => {
                let (raw, cm_s2) = parse_accel_cm_s2(&mut cur, "--long-accel")?;
                d.long_accel_qf = 3;
                d.long_accel_raw = raw;
                d.long_accel_cm_s2 = cm_s2;
                d.valid_mask |= DYNAMICS_VALID_LONG_ACCEL;
            }
            "--lat-accel" => {
                let (raw, cm_s2) = parse_accel_cm_s2(&mut cur, "--lat-accel")?;
                d.lat_accel_qf = 3;
                d.lat_accel_raw = raw;
                d.lat_accel_cm_s2 = cm_s2;
                d.valid_mask |= DYNAMICS_VALID_LAT_ACCEL;
            }
            "--brake-kpa" => {
                let kpa: i16 = cur.next_parsed("--brake-kpa", "kPa (-5000..=19969)")?;
                if !(-5_000..=19_969).contains(&kpa) {
                    return Err(format!(
                        "--brake-kpa out of range (-5000..=19969 kPa): {kpa}"
                    ));
                }
                d.brake_pressure_qf = 3;
                d.brake_pressure_raw =
                    (((i64::from(kpa) + 5_000) * 1_000 + 16_384) / 32_768).clamp(0, 762) as u16;
                d.brake_pressure_kpa = kpa;
                d.valid_mask |= DYNAMICS_VALID_BRAKE_PRESSURE;
            }
            other => return Err(format!("unknown dynamics option '{other}'")),
        }
    }
    if reset {
        Ok(SimAction::Inject(SimInject::VehicleDynamics(
            VehicleDynamicsEvent::default(),
        )))
    } else if !d.has_any_valid_sensor() {
        Err(
            "dynamics requires at least one flag (e.g. --yaw, --long-accel, --lat-accel, --brake-kpa, --reset)"
                .to_string(),
        )
    } else {
        Ok(SimAction::Inject(SimInject::VehicleDynamics(d)))
    }
}

pub(super) fn parse_hud_status(args: &[&str]) -> Result<SimAction, String> {
    let mut h = HudStatusEvent::default();
    let mut reset = false;
    let mut cur = FlagCursor::new(args);
    while let Some(flag) = cur.next_flag() {
        match flag {
            "--reset" => reset = true,
            "--equipped" => {
                h.equipped = u8::from(cur.next_on_off(flag)?);
                h.valid_mask |= HUD_VALID_EQUIPPED;
            }
            "--active" => {
                h.active = u8::from(cur.next_on_off(flag)?);
                h.valid_mask |= HUD_VALID_ACTIVE;
            }
            "--type" => {
                let raw = cur.next_value("--type requires none|mono|color|j78|0..3")?;
                h.hud_type = match raw.to_ascii_lowercase().as_str() {
                    "none" | "0" => HUD_TYPE_NONE,
                    "mono" | "mono-combiner" | "1" => HUD_TYPE_MONO_COMBINER,
                    "color" | "color-combiner" | "2" => HUD_TYPE_COLOR_COMBINER,
                    "j78" | "windshield" | "3" => HUD_TYPE_J78_WINDSHIELD,
                    other => {
                        return Err(format!(
                            "invalid --type '{other}' (expected none|mono|color|j78|0..3)"
                        ));
                    }
                };
                h.valid_mask |= HUD_VALID_TYPE;
            }
            "--owner" => {
                let raw = cur.next_value("--owner requires none|native|carplay|guest|0..2")?;
                h.owner = match raw.to_ascii_lowercase().as_str() {
                    "none" | "off" | "255" => HUD_OWNER_NONE,
                    "native" | "native-maps" | "0" => HudGuidanceSource::NativeMaps as u8,
                    "carplay" | "1" => HudGuidanceSource::Carplay as u8,
                    "guest" | "2" => HudGuidanceSource::Guest as u8,
                    other => {
                        return Err(format!(
                            "invalid --owner '{other}' (expected none|native|carplay|guest|0..2)"
                        ));
                    }
                };
                h.valid_mask |= HUD_VALID_OWNER;
            }
            "--tsr-mode" => {
                let v: u8 = cur.next_parsed("--tsr-mode", "0..254")?;
                if v == 0xFF {
                    return Err("--tsr-mode 255 is SNA; expected 0..=254".to_string());
                }
                h.tsr_mode = v;
                h.valid_mask |= HUD_VALID_TSR;
            }
            "--tsr-status" => {
                let v: u8 = cur.next_parsed("--tsr-status", "0..254")?;
                if v == 0xFF {
                    return Err("--tsr-status 255 is SNA; expected 0..=254".to_string());
                }
                h.tsr_status = v;
                h.valid_mask |= HUD_VALID_TSR;
            }
            other => return Err(format!("unknown hud-status option '{other}'")),
        }
    }
    if reset {
        Ok(SimAction::Inject(SimInject::HudStatus(
            HudStatusEvent::default(),
        )))
    } else if h.is_empty() {
        Err(
            "hud-status requires at least one flag (e.g. --equipped, --active, --type, --owner, --tsr-mode, --tsr-status, --reset)"
                .to_string(),
        )
    } else {
        Ok(SimAction::Inject(SimInject::HudStatus(h)))
    }
}

fn warning_flag_spec(flag: &str) -> Option<(u32, u64)> {
    match flag {
        "--mil" => Some((WARN_SRC_0157, WARN_MIL)),
        "--glowplug" => Some((WARN_SRC_0157, WARN_GLOWPLUG)),
        "--battery" => Some((WARN_SRC_0157, WARN_BATTERY_CHARGING)),
        "--fuel-cap" => Some((WARN_SRC_0157, WARN_FUEL_CAP_OFF)),
        "--oil-pressure" => Some((WARN_SRC_0157, WARN_OIL_PRESSURE)),
        "--fuel-filter" => Some((WARN_SRC_0157, WARN_FUEL_FILTER)),
        "--oil-dtr" => Some((WARN_SRC_0157, WARN_OIL_DETERIORATE)),
        "--dpf" => Some((WARN_SRC_0157, WARN_DPF)),
        "--sediment" => Some((WARN_SRC_0157, WARN_SEDIMENT)),
        "--oil-level" => Some((WARN_SRC_0157, WARN_OIL_LEVEL)),
        "--etc" => Some((WARN_SRC_0157, WARN_ETC)),
        "--after-run-cool" => Some((WARN_SRC_0157, WARN_AFTER_RUN_COOL)),
        "--global-config" => Some((WARN_SRC_0106, WARN_GLOBAL_CONFIG)),
        "--oil-psol" => Some((WARN_SRC_0106, WARN_OIL_PSOL)),
        "--brake-sw" => Some((WARN_SRC_0106, WARN_BRAKE_SW_FAIL)),
        "--bms" => Some((WARN_SRC_0106, WARN_BMS)),
        "--regen-brk" => Some((WARN_SRC_0106, WARN_REGEN_BRK_FAIL)),
        "--coolant-high" => Some((WARN_SRC_0143, WARN_COOLANT_TEMP_HIGH)),
        "--freeze" => Some((WARN_SRC_0143, WARN_FREEZE_ICE)),
        "--low-fuel" => Some((WARN_SRC_0143, WARN_LOW_FUEL)),
        "--tpms" => Some((WARN_SRC_0143, WARN_TPMS)),
        "--awd" => Some((WARN_SRC_0143, WARN_AWD_4X4)),
        "--epb-red" => Some((WARN_SRC_0102, WARN_EPB_RED)),
        "--epb-fault" => Some((WARN_SRC_0102, WARN_EPB_MALFUNCTION)),
        "--bonnet" => Some((WARN_SRC_0102, WARN_ACTIVE_BONNET)),
        "--evp" => Some((WARN_SRC_0102, WARN_EVP_MALFUNCTION)),
        "--runflat" => Some((WARN_SRC_0102, WARN_RUNFLAT)),
        "--oil-level-pt" => Some((WARN_SRC_0158, WARN_OIL_LEVEL_PT)),
        "--over-rev" => Some((WARN_SRC_0158, WARN_OVER_REV)),
        _ => None,
    }
}

fn apply_warning_toggle(w: &mut VehicleWarningsEvent, src: u32, bit: u64, on: bool) {
    w.valid_mask |= src;
    if on {
        w.warning_bits_lo |= bit;
        if bit == WARN_COOLANT_TEMP_HIGH && !(1..=2).contains(&w.coolant_warn_raw) {
            w.coolant_warn_raw = 1;
        } else if bit == WARN_TPMS && !(1..=5).contains(&w.tpms_state_raw) {
            w.tpms_state_raw = 1;
        } else if bit == WARN_EPB_MALFUNCTION && w.epb_disp_raw != 1 {
            w.epb_disp_raw = 1;
        }
    } else {
        w.warning_bits_lo &= !bit;
        if bit == WARN_COOLANT_TEMP_HIGH && (w.coolant_warn_raw == 1 || w.coolant_warn_raw == 2) {
            w.coolant_warn_raw = 0;
        } else if bit == WARN_TPMS && (1..=5).contains(&w.tpms_state_raw) {
            w.tpms_state_raw = 0;
        } else if bit == WARN_EPB_MALFUNCTION && w.epb_disp_raw == 1 {
            w.epb_disp_raw = 0;
        }
    }
}

pub(super) fn parse_warnings(args: &[&str]) -> Result<SimAction, String> {
    const ALL_WARN_SRCS: u32 =
        WARN_SRC_0157 | WARN_SRC_0106 | WARN_SRC_0143 | WARN_SRC_0102 | WARN_SRC_0158;
    let mut w = VehicleWarningsEvent::default();
    let mut reset = false;
    let mut cur = FlagCursor::new(args);
    while let Some(flag) = cur.next_flag() {
        if let Some((src, bit)) = warning_flag_spec(flag) {
            apply_warning_toggle(&mut w, src, bit, cur.next_on_off(flag)?);
            continue;
        }
        match flag {
            "--reset" => reset = true,
            "--clear" => {
                w.valid_mask |= ALL_WARN_SRCS;
                w.warning_bits_lo = 0;
                w.coolant_warn_raw = 0;
                w.tpms_state_raw = 0;
                w.epb_disp_raw = 0;
            }
            "--coolant-raw" => {
                let v: u8 = cur.next_parsed("--coolant-raw", "0..254")?;
                if v == 0xFF {
                    return Err("--coolant-raw 255 is SNA; expected 0..=254".to_string());
                }
                w.valid_mask |= WARN_SRC_0143;
                w.coolant_warn_raw = v;
                if v == 1 || v == 2 {
                    w.warning_bits_lo |= WARN_COOLANT_TEMP_HIGH;
                } else {
                    w.warning_bits_lo &= !WARN_COOLANT_TEMP_HIGH;
                }
            }
            "--tpms-raw" => {
                let v: u8 = cur.next_parsed("--tpms-raw", "0..254")?;
                if v == 0xFF {
                    return Err("--tpms-raw 255 is SNA; expected 0..=254".to_string());
                }
                w.valid_mask |= WARN_SRC_0143;
                w.tpms_state_raw = v;
                if (1..=5).contains(&v) {
                    w.warning_bits_lo |= WARN_TPMS;
                } else {
                    w.warning_bits_lo &= !WARN_TPMS;
                }
            }
            "--epb-raw" => {
                let v: u8 = cur.next_parsed("--epb-raw", "0..254")?;
                if v == 0xFF {
                    return Err("--epb-raw 255 is SNA; expected 0..=254".to_string());
                }
                w.valid_mask |= WARN_SRC_0102;
                w.epb_disp_raw = v;
                if v == 1 {
                    w.warning_bits_lo |= WARN_EPB_MALFUNCTION;
                } else {
                    w.warning_bits_lo &= !WARN_EPB_MALFUNCTION;
                }
            }
            other => return Err(format!("unknown warnings option '{other}'")),
        }
    }
    if reset {
        Ok(SimAction::Inject(SimInject::VehicleWarnings(
            VehicleWarningsEvent::default(),
        )))
    } else if w.is_empty() {
        Err(
            "warnings requires at least one flag (e.g. --mil on, --coolant-raw 3, --clear, --reset)"
                .to_string(),
        )
    } else {
        Ok(SimAction::Inject(SimInject::VehicleWarnings(w)))
    }
}
