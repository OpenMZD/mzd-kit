// SPDX-License-Identifier: GPL-3.0-or-later
//! Powertrain, energy-economy (i-ELOOP / DC-DC), and maintenance inject parsers.
#![forbid(unsafe_code)]

use super::{FlagCursor, SimAction, set_flag_u8};
use mzd_protocol::{
    DCDC_FLAG_CAPA_DCHRG, DCDC_FLAG_CTL_START, DCDC_FLAG_DIR_CNNCT_RLY, DCDC_FLAG_FORCED_TERM,
    DCDC_FLAG_RSTRT_SWTCH, EEM_VALID_CLUSTER_AVG, EEM_VALID_DCDC, EEM_VALID_EQUIP_FLAGS,
    EEM_VALID_FUEL_EQUIP, EEM_VALID_IELOOP_BARS, EEM_VALID_IELOOP_TOTALS, EEM_VALID_IELOOP_WARN,
    EEM_VALID_REGEN_EQUIP, EEM_VALID_UNITS, EnergyEconomyEvent, MAINT_VALID_FUEL_TYPE,
    MAINT_VALID_MAINT_WRENCH, MAINT_VALID_OIL_DTR_ACTIVE, MAINT_VALID_OIL_DTR_PCT,
    MAINT_VALID_OIL_DTR_RESET_ECHO, MAINT_VALID_OIL_DTR_WARN, MAINT_VALID_OIL_LEVEL_MONITOR,
    MAINT_VALID_OIL_LEVEL_SENS_WARN, MAINT_VALID_OLS_VARIANT, MaintenanceEvent,
    PowertrainTelemetry, SimInject,
};

fn dcdc_flag_bit(flag: &str) -> Option<u8> {
    match flag {
        "--ctl-start" => Some(DCDC_FLAG_CTL_START),
        "--dir-rly" => Some(DCDC_FLAG_DIR_CNNCT_RLY),
        "--forced-term" => Some(DCDC_FLAG_FORCED_TERM),
        "--rstrt-swtch" => Some(DCDC_FLAG_RSTRT_SWTCH),
        "--capa-dchrg" => Some(DCDC_FLAG_CAPA_DCHRG),
        _ => None,
    }
}

fn parse_eco_scalar_flag(
    flag: &str,
    cur: &mut FlagCursor<'_>,
    eem: &mut EnergyEconomyEvent,
) -> Result<bool, String> {
    match flag {
        "--bars" | "--cap-bar" => {
            let v: u8 = cur.next_parsed("--bars", "0..=6")?;
            if v > 6 {
                return Err(format!("--bars out of range (0..=6): {v}"));
            }
            eem.cap_charge_bar_lvl = v;
            eem.valid_mask |= EEM_VALID_IELOOP_BARS;
        }
        "--regen-bar" => {
            let v: u8 = cur.next_parsed("--regen-bar", "0..=10")?;
            if v > 10 {
                return Err(format!("--regen-bar out of range (0..=10): {v}"));
            }
            eem.regen_bar_lvl = v;
            eem.valid_mask |= EEM_VALID_IELOOP_BARS;
        }
        "--cap-to-elec" => {
            eem.cap_to_elec_active = u8::from(cur.next_on_off("--cap-to-elec")?);
            eem.valid_mask |= EEM_VALID_IELOOP_BARS;
        }
        "--avg-fuel" => {
            let raw_s = cur.next_value("--avg-fuel requires 0..=16100 or sna")?;
            eem.cluster_avg_fuel_raw = if raw_s.eq_ignore_ascii_case("sna") {
                0xFFFF
            } else {
                raw_s
                    .parse::<u16>()
                    .map_err(|_| format!("invalid --avg-fuel '{raw_s}'"))?
            };
            eem.valid_mask |= EEM_VALID_CLUSTER_AVG;
        }
        "--dist-unit" => {
            let raw_s = cur.next_value("--dist-unit requires km|mi|1|2")?;
            eem.dist_unit_cfg = match raw_s {
                "1" | "km" | "metric" => 1,
                "2" | "mi" | "miles" | "imperial" => 2,
                other => {
                    return Err(format!(
                        "invalid --dist-unit '{other}' (expected km|mi|1|2)"
                    ));
                }
            };
            eem.valid_mask |= EEM_VALID_UNITS;
        }
        "--fuel-unit" => {
            let raw_s = cur.next_value("--fuel-unit requires l100km|kml|1|2")?;
            eem.fuel_unit_cfg = match raw_s {
                "1" | "l100km" | "l/100km" => 1,
                "2" | "kml" | "km/l" => 2,
                other => {
                    return Err(format!(
                        "invalid --fuel-unit '{other}' (expected l100km|kml|1|2)"
                    ));
                }
            };
            eem.valid_mask |= EEM_VALID_UNITS;
        }
        _ => return Ok(false),
    }
    Ok(true)
}

pub(super) fn parse_energy_economy(args: &[&str]) -> Result<SimAction, String> {
    let mut eem = EnergyEconomyEvent {
        regen_bar_lvl: 0xFF,
        cap_charge_bar_lvl: 0xFF,
        cap_to_elec_active: 0xFF,
        energy_flow_state: 0xFF,
        cap_soc_level: 0xFF,
        cap_soc_pct_warn: 0xFF,
        regen_ctl_stat: 0xFF,
        dcdc_flags: 0xFF,
        svd_fuel_rate_raw: 0xFFFF,
        svd_fuel_ieloop_raw: 0xFFFF,
        regen_power_iel_raw: 0xFFFF,
        elec_load_iel_raw: 0xFFFF,
        ..EnergyEconomyEvent::default()
    };
    let mut dcdc_flags_explicit = false;
    let mut reset = false;
    let mut cur = FlagCursor::new(args);
    while let Some(flag) = cur.next_flag() {
        if let Some(bit) = dcdc_flag_bit(flag) {
            let on = cur.next_on_off(flag)?;
            if !dcdc_flags_explicit {
                eem.dcdc_flags = 0;
                dcdc_flags_explicit = true;
            }
            set_flag_u8(&mut eem.dcdc_flags, bit, on);
            eem.valid_mask |= EEM_VALID_DCDC;
            continue;
        }
        if parse_eco_scalar_flag(flag, &mut cur, &mut eem)? {
            continue;
        }
        match flag {
            "--reset" => reset = true,
            "--out-u" => {
                eem.dcdc_out_u_rq = cur.next_parsed("--out-u", "0..=255")?;
                eem.valid_mask |= EEM_VALID_DCDC;
            }
            "--over-u" => {
                eem.dcdc_soc_chrg_over_u_rq = cur.next_parsed("--over-u", "0..=255")?;
                eem.valid_mask |= EEM_VALID_DCDC;
            }
            "--regen-ctl" => {
                let v: u8 = cur.next_parsed("--regen-ctl", "0..=2")?;
                if v > 2 {
                    return Err(format!("--regen-ctl out of range (0..=2): {v}"));
                }
                eem.regen_ctl_stat = v;
                eem.valid_mask |= EEM_VALID_IELOOP_WARN;
            }
            "--soc" => {
                let v: u8 = cur.next_parsed("--soc", "0..=100")?;
                if v > 100 {
                    return Err(format!("--soc out of range (0..=100): {v}"));
                }
                eem.cap_soc_pct_warn = v;
                eem.valid_mask |= EEM_VALID_IELOOP_WARN;
            }
            "--regen-type" => {
                eem.regen_type = cur.next_parsed("--regen-type", "u8")?;
                eem.valid_mask |= EEM_VALID_REGEN_EQUIP | EEM_VALID_EQUIP_FLAGS;
            }
            "--fuel-type" => {
                eem.fuel_type = cur.next_parsed("--fuel-type", "u8")?;
                eem.valid_mask |= EEM_VALID_FUEL_EQUIP | EEM_VALID_EQUIP_FLAGS;
            }
            "--regen-w" => {
                eem.regen_power_iel_raw = cur.next_parsed("--regen-w", "u16")?;
                eem.valid_mask |= EEM_VALID_IELOOP_TOTALS;
            }
            "--load-w" => {
                eem.elec_load_iel_raw = cur.next_parsed("--load-w", "u16")?;
                eem.valid_mask |= EEM_VALID_IELOOP_TOTALS;
            }
            other => return Err(format!("unknown energy-economy option '{other}'")),
        }
    }
    if reset {
        Ok(SimAction::Inject(SimInject::EnergyEconomy(
            EnergyEconomyEvent::default(),
        )))
    } else if eem.valid_mask == 0 {
        Err(
            "eco requires at least one flag (e.g. --bars, --avg-fuel, --soc, --regen-w, --reset)"
                .to_string(),
        )
    } else {
        Ok(SimAction::Inject(SimInject::EnergyEconomy(eem)))
    }
}

pub(super) fn parse_powertrain(args: &[&str]) -> Result<SimAction, String> {
    let mut pt = PowertrainTelemetry::default();
    let mut reset = false;
    let mut cur = FlagCursor::new(args);
    while let Some(flag) = cur.next_flag() {
        match flag {
            "--reset" => reset = true,
            "--rpm" => pt.engine_rpm = Some(cur.next_parsed("--rpm", "u16")?),
            "--speed" => {
                let kph: f32 = cur.next_parsed("--speed", "kph")?;
                if !(0.0..=300.0).contains(&kph) {
                    return Err(format!("--speed out of range (0..300 kph): {kph}"));
                }
                pt.pcm_speed_kph_x100 = Some((kph * 100.0).round() as u16);
            }
            "--pedal" => pt.accel_pedal_raw = Some(cur.next_parsed("--pedal", "u16")?),
            "--coolant" => pt.coolant_temp_c = Some(cur.next_parsed("--coolant", "i16 deg C")?),
            "--baro" => pt.baro_kpa = Some(cur.next_parsed("--baro", "u16 kPa")?),
            "--odo" => pt.odometer_km = Some(cur.next_parsed("--odo", "u32 km")?),
            "--ambient" => pt.ambient_temp_c = Some(cur.next_parsed("--ambient", "i16 deg C")?),
            "--batt-mv" => pt.can_battery_mv = Some(cur.next_parsed("--batt-mv", "u16 mV")?),
            "--fuel" => pt.fuel_level_raw = Some(cur.next_parsed("--fuel", "u8")?),
            "--torque" => pt.steering_torque = Some(cur.next_parsed("--torque", "i8")?),
            "--epas" => pt.epas_assist_power = Some(cur.next_parsed("--epas", "u8")?),
            other => return Err(format!("unknown powertrain option '{other}'")),
        }
    }
    if reset {
        Ok(SimAction::Inject(SimInject::Powertrain(
            PowertrainTelemetry::default(),
        )))
    } else if pt.is_empty() {
        Err(
            "powertrain requires at least one flag (e.g. --rpm, --coolant, --odo, --reset)"
                .to_string(),
        )
    } else {
        Ok(SimAction::Inject(SimInject::Powertrain(pt)))
    }
}

pub(super) fn parse_maintenance(args: &[&str]) -> Result<SimAction, String> {
    let mut m = MaintenanceEvent::default();
    let mut reset = false;
    let mut cur = FlagCursor::new(args);
    while let Some(flag) = cur.next_flag() {
        match flag {
            "--reset" => reset = true,
            "--oil-life" => {
                let raw_s = cur.next_value("--oil-life requires 0..=100 or sna")?;
                m.oil_deterioration_pct = if raw_s.eq_ignore_ascii_case("sna") {
                    0xFF
                } else {
                    let v: u8 = raw_s
                        .parse()
                        .map_err(|_| format!("invalid --oil-life '{raw_s}'"))?;
                    if v > 100 {
                        return Err(format!("--oil-life out of range (0..=100): {v}"));
                    }
                    v
                };
                m.valid_mask |= MAINT_VALID_OIL_DTR_PCT;
            }
            "--oil-warn" => {
                m.oil_deterioration_warn = u8::from(cur.next_on_off("--oil-warn")?);
                m.valid_mask |= MAINT_VALID_OIL_DTR_WARN;
            }
            "--oil-active" => {
                m.oil_deterioration_active = u8::from(cur.next_on_off("--oil-active")?);
                m.valid_mask |= MAINT_VALID_OIL_DTR_ACTIVE;
            }
            "--oil-reset-echo" => {
                m.oil_deterioration_reset_echo = u8::from(cur.next_on_off("--oil-reset-echo")?);
                m.valid_mask |= MAINT_VALID_OIL_DTR_RESET_ECHO;
            }
            "--oil-level" => {
                m.oil_level_monitor = cur.next_parsed("--oil-level", "u8")?;
                m.valid_mask |= MAINT_VALID_OIL_LEVEL_MONITOR;
            }
            "--oil-level-warn" => {
                m.oil_level_sens_warn = u8::from(cur.next_on_off("--oil-level-warn")?);
                m.valid_mask |= MAINT_VALID_OIL_LEVEL_SENS_WARN;
            }
            "--wrench" => {
                m.maint_wrench_active = u8::from(cur.next_on_off("--wrench")?);
                m.valid_mask |= MAINT_VALID_MAINT_WRENCH;
            }
            "--fuel-type" => {
                m.fuel_type = cur.next_parsed("--fuel-type", "u8")?;
                m.valid_mask |= MAINT_VALID_FUEL_TYPE;
            }
            "--ols-variant" => {
                m.ols_variant = cur.next_parsed("--ols-variant", "u8")?;
                m.valid_mask |= MAINT_VALID_OLS_VARIANT;
            }
            other => return Err(format!("unknown maintenance option '{other}'")),
        }
    }
    if reset {
        Ok(SimAction::Inject(SimInject::Maintenance(
            MaintenanceEvent::default(),
        )))
    } else if m.valid_mask == 0 {
        Err(
            "maintenance requires at least one flag (e.g. --oil-life, --oil-warn, --wrench, --reset)"
                .to_string(),
        )
    } else {
        Ok(SimAction::Inject(SimInject::Maintenance(m)))
    }
}
