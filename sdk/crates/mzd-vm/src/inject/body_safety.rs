// SPDX-License-Identifier: GPL-3.0-or-later
//! Keyless/driver, body lighting/wipers, safety/ADAS, and BCM vehicle-clock inject parsers.
#![forbid(unsafe_code)]

use super::{FlagCursor, SimAction, set_flag_u8};
use mzd_protocol::{
    BODY_VALID_DOORS, BODY_VALID_FBCM, BODY_VALID_LIGHTS_WIPERS, BODY_VALID_STOP_HAZARD,
    BSM_RCTA_BSM_OFF, BSM_RCTA_LEFT, BSM_RCTA_OFF, BSM_RCTA_RIGHT, BodyLightingWipersEvent,
    DOOR_AJAR_DRIVER, DOOR_AJAR_PASSENGER, DOOR_AJAR_REAR_LEFT, DOOR_AJAR_REAR_RIGHT,
    EXT_LAMP_FRONT_FOG, EXT_LAMP_HIGH_BEAM, EXT_LAMP_PARK, EXT_LAMP_REAR_FOG, EXT_LAMP_STOP,
    KEY_FLAG_BATTERY_LOW, KEY_FLAG_GREEN, KEY_FLAG_NOT_FOUND, KEYLESS_VALID_START_KEY,
    KEYLESS_VALID_STATUS, KeylessDriverEvent, OCCUPANT_AIRBAG_WARN, OCCUPANT_BUCKLE_DRIVER,
    OCCUPANT_BUCKLE_PASSENGER, SAFETY_VALID_BSM, SAFETY_VALID_RCM, SAFETY_VALID_TPMS,
    SafetyAdasEvent, SimInject, TURN_HAZARD_HAZARD, TURN_HAZARD_LEFT, TURN_HAZARD_RIGHT,
    VEHICLE_CLOCK_FLAG_HAS_GRT, VEHICLE_CLOCK_FLAG_HAS_IG_TIMER, VEHICLE_CLOCK_FLAG_HAS_POWER_MODE,
    VEHICLE_CLOCK_GRT_SNA, VEHICLE_CLOCK_IG_TIMER_SNA, VEHICLE_CLOCK_POWER_MODE_SNA,
    VehicleClockEvent,
};

pub(super) fn parse_keyless(args: &[&str]) -> Result<SimAction, String> {
    let mut k = KeylessDriverEvent::default();
    let mut reset = false;
    let mut cur = FlagCursor::new(args);
    while let Some(flag) = cur.next_flag() {
        match flag {
            "--reset" => reset = true,
            "--driver" => {
                let raw_s = cur.next_value("--driver requires 0..5|unknown")?;
                k.engine_start_key = if raw_s.eq_ignore_ascii_case("unknown")
                    || raw_s.eq_ignore_ascii_case("none")
                {
                    0
                } else {
                    let n: u16 = raw_s
                        .parse()
                        .map_err(|_| format!("invalid --driver '{raw_s}'"))?;
                    if n > 5 {
                        return Err(format!("--driver out of range (0..=5): {n}"));
                    }
                    n
                };
                k.valid_mask |= KEYLESS_VALID_START_KEY;
            }
            "--tx-no" => {
                k.transmitter_no = cur.next_parsed("--tx-no", "u8")?;
                k.valid_mask |= KEYLESS_VALID_STATUS;
            }
            "--door-lock" => {
                k.door_lock_state = cur.next_parsed("--door-lock", "u8")?;
                k.valid_mask |= KEYLESS_VALID_STATUS;
            }
            "--key-green" => {
                set_flag_u8(&mut k.key_flags, KEY_FLAG_GREEN, cur.next_on_off(flag)?);
                k.valid_mask |= KEYLESS_VALID_STATUS;
            }
            "--key-batt-low" => {
                set_flag_u8(
                    &mut k.key_flags,
                    KEY_FLAG_BATTERY_LOW,
                    cur.next_on_off(flag)?,
                );
                k.valid_mask |= KEYLESS_VALID_STATUS;
            }
            "--key-not-found" => {
                set_flag_u8(&mut k.key_flags, KEY_FLAG_NOT_FOUND, cur.next_on_off(flag)?);
                k.valid_mask |= KEYLESS_VALID_STATUS;
            }
            other => return Err(format!("unknown keyless option '{other}'")),
        }
    }
    if reset {
        Ok(SimAction::Inject(SimInject::KeylessAndDriver(
            KeylessDriverEvent::default(),
        )))
    } else if k.valid_mask == 0 {
        Err("keyless requires at least one flag (e.g. --driver, --key-green, --reset)".to_string())
    } else {
        Ok(SimAction::Inject(SimInject::KeylessAndDriver(k)))
    }
}

enum BodyBitField {
    Door,
    TurnHazard,
    ExteriorLamp,
}

fn body_bit_flag(flag: &str) -> Option<(BodyBitField, u8, u32)> {
    match flag {
        "--door-drv" => Some((BodyBitField::Door, DOOR_AJAR_DRIVER, BODY_VALID_DOORS)),
        "--door-psngr" => Some((BodyBitField::Door, DOOR_AJAR_PASSENGER, BODY_VALID_DOORS)),
        "--door-rl" => Some((BodyBitField::Door, DOOR_AJAR_REAR_LEFT, BODY_VALID_DOORS)),
        "--door-rr" => Some((BodyBitField::Door, DOOR_AJAR_REAR_RIGHT, BODY_VALID_DOORS)),
        "--turn-left" => Some((
            BodyBitField::TurnHazard,
            TURN_HAZARD_LEFT,
            BODY_VALID_LIGHTS_WIPERS,
        )),
        "--turn-right" => Some((
            BodyBitField::TurnHazard,
            TURN_HAZARD_RIGHT,
            BODY_VALID_LIGHTS_WIPERS,
        )),
        "--hazard" => Some((
            BodyBitField::TurnHazard,
            TURN_HAZARD_HAZARD,
            BODY_VALID_STOP_HAZARD,
        )),
        "--high-beam" => Some((
            BodyBitField::ExteriorLamp,
            EXT_LAMP_HIGH_BEAM,
            BODY_VALID_LIGHTS_WIPERS,
        )),
        "--front-fog" => Some((
            BodyBitField::ExteriorLamp,
            EXT_LAMP_FRONT_FOG,
            BODY_VALID_LIGHTS_WIPERS,
        )),
        "--rear-fog" => Some((
            BodyBitField::ExteriorLamp,
            EXT_LAMP_REAR_FOG,
            BODY_VALID_LIGHTS_WIPERS,
        )),
        "--park-lamps" => Some((
            BodyBitField::ExteriorLamp,
            EXT_LAMP_PARK,
            BODY_VALID_LIGHTS_WIPERS,
        )),
        "--brake-lamp" => Some((
            BodyBitField::ExteriorLamp,
            EXT_LAMP_STOP,
            BODY_VALID_STOP_HAZARD,
        )),
        _ => None,
    }
}

pub(super) fn parse_body(args: &[&str]) -> Result<SimAction, String> {
    let mut b = BodyLightingWipersEvent::default();
    let mut reset = false;
    let mut cur = FlagCursor::new(args);
    while let Some(flag) = cur.next_flag() {
        if let Some((field, bit, valid)) = body_bit_flag(flag) {
            let on = cur.next_on_off(flag)?;
            let target = match field {
                BodyBitField::Door => &mut b.doors_ajar_mask,
                BodyBitField::TurnHazard => &mut b.turn_hazard_mask,
                BodyBitField::ExteriorLamp => &mut b.exterior_lamp_mask,
            };
            set_flag_u8(target, bit, on);
            b.valid_mask |= valid;
            continue;
        }
        match flag {
            "--reset" => reset = true,
            "--rear-wiper" => {
                b.rear_wiper_active = u8::from(cur.next_on_off(flag)?);
                b.valid_mask |= BODY_VALID_FBCM;
            }
            "--headlight-mode" => {
                b.headlight_mode = cur.next_parsed("--headlight-mode", "u8")?;
                b.valid_mask |= BODY_VALID_LIGHTS_WIPERS;
            }
            "--front-wiper" => {
                b.front_wiper_state = cur.next_parsed("--front-wiper", "u8")?;
                b.valid_mask |= BODY_VALID_LIGHTS_WIPERS;
            }
            "--washer-fluid" => {
                b.washer_fluid_level = cur.next_parsed("--washer-fluid", "u8")?;
                b.valid_mask |= BODY_VALID_LIGHTS_WIPERS;
            }
            "--brake-fluid" => {
                b.brake_fluid_level = cur.next_parsed("--brake-fluid", "u8")?;
                b.valid_mask |= BODY_VALID_LIGHTS_WIPERS;
            }
            "--oil-press-warn" => {
                b.oil_pressure_warn = cur.next_parsed("--oil-press-warn", "u8")?;
                b.valid_mask |= BODY_VALID_FBCM;
            }
            other => return Err(format!("unknown body option '{other}'")),
        }
    }
    if reset {
        Ok(SimAction::Inject(SimInject::BodyLightingWipers(
            BodyLightingWipersEvent::default(),
        )))
    } else if b.valid_mask == 0 {
        Err(
            "body requires at least one flag (e.g. --door-drv, --high-beam, --hazard, --reset)"
                .to_string(),
        )
    } else {
        Ok(SimAction::Inject(SimInject::BodyLightingWipers(b)))
    }
}

pub(super) fn parse_safety(args: &[&str]) -> Result<SimAction, String> {
    // Preserve healthy parked Mazda3 GT RCM/BSM baselines (`ocs_status = 1`, `pad_ind = 2`,
    // `bsm_status = 1`, `rcta_status = 1`) unless explicitly overridden or `--reset`.
    let mut s = SafetyAdasEvent {
        ocs_status: 1,
        pad_ind: 2,
        bsm_status: 1,
        rcta_status: 1,
        ..SafetyAdasEvent::default()
    };
    let mut reset = false;
    let mut cur = FlagCursor::new(args);
    while let Some(flag) = cur.next_flag() {
        match flag {
            "--reset" => reset = true,
            "--belt-drv" => {
                set_flag_u8(
                    &mut s.occupant_flags,
                    OCCUPANT_BUCKLE_DRIVER,
                    cur.next_on_off(flag)?,
                );
                s.valid_mask |= SAFETY_VALID_RCM;
            }
            "--belt-psngr" => {
                set_flag_u8(
                    &mut s.occupant_flags,
                    OCCUPANT_BUCKLE_PASSENGER,
                    cur.next_on_off(flag)?,
                );
                s.valid_mask |= SAFETY_VALID_RCM;
            }
            "--airbag-warn" => {
                set_flag_u8(
                    &mut s.occupant_flags,
                    OCCUPANT_AIRBAG_WARN,
                    cur.next_on_off(flag)?,
                );
                s.valid_mask |= SAFETY_VALID_RCM;
            }
            "--bsm-off" => {
                set_flag_u8(
                    &mut s.bsm_rcta_flags,
                    BSM_RCTA_BSM_OFF,
                    cur.next_on_off(flag)?,
                );
                s.valid_mask |= SAFETY_VALID_BSM;
            }
            flag @ ("--rcta-off" | "--rcta-left" | "--rcta-right") => {
                let mask = match flag {
                    "--rcta-left" => BSM_RCTA_LEFT,
                    "--rcta-right" => BSM_RCTA_RIGHT,
                    _ => BSM_RCTA_OFF,
                };
                set_flag_u8(&mut s.bsm_rcta_flags, mask, cur.next_on_off(flag)?);
                s.valid_mask |= SAFETY_VALID_BSM;
            }
            "--tpms-buzz" => {
                s.tpms_buzzer = u8::from(cur.next_on_off(flag)?);
                s.valid_mask |= SAFETY_VALID_TPMS;
            }
            "--bsm-left" => {
                s.bsm_warn_left = cur.next_parsed("--bsm-left", "u8")?;
                s.valid_mask |= SAFETY_VALID_BSM;
            }
            "--bsm-right" => {
                s.bsm_warn_right = cur.next_parsed("--bsm-right", "u8")?;
                s.valid_mask |= SAFETY_VALID_BSM;
            }
            "--bsm-status" => {
                s.bsm_status = cur.next_parsed("--bsm-status", "u8")?;
                s.valid_mask |= SAFETY_VALID_BSM;
            }
            "--rcta-status" => {
                s.rcta_status = cur.next_parsed("--rcta-status", "u8")?;
                s.valid_mask |= SAFETY_VALID_BSM;
            }
            "--tpms-lamp" => {
                s.tpms_lamp = cur.next_parsed("--tpms-lamp", "u8")?;
                s.valid_mask |= SAFETY_VALID_TPMS;
            }
            "--tpms-disp" => {
                s.tpms_display = cur.next_parsed("--tpms-disp", "u8")?;
                s.valid_mask |= SAFETY_VALID_TPMS;
            }
            other => return Err(format!("unknown safety option '{other}'")),
        }
    }
    if reset {
        Ok(SimAction::Inject(SimInject::SafetyAndAdas(
            SafetyAdasEvent::default(),
        )))
    } else if s.valid_mask == 0 {
        Err(
            "safety requires at least one flag (e.g. --belt-drv, --bsm-left, --tpms-lamp, --reset)"
                .to_string(),
        )
    } else {
        Ok(SimAction::Inject(SimInject::SafetyAndAdas(s)))
    }
}

pub(super) fn parse_vehicle_clock(args: &[&str]) -> Result<SimAction, String> {
    if args.is_empty() {
        return Err(
            "usage: vehicle-clock [--grt-ds N] [--ig-timer N] [--power-mode N] [--mono-ms N] [--reset]"
                .to_string(),
        );
    }
    let mut vc = VehicleClockEvent::default();
    let mut reset = false;
    let mut cur = FlagCursor::new(args);
    while let Some(flag) = cur.next_flag() {
        match flag {
            "--reset" => reset = true,
            "--grt-ds" => {
                let raw: u32 = cur.next_parsed("--grt-ds", "u32")?;
                if raw == VEHICLE_CLOCK_GRT_SNA {
                    return Err("--grt-ds must be < 0xFFFFFFFF (SNA sentinel)".to_string());
                }
                vc.global_real_time_ds = raw;
                vc.flags |= VEHICLE_CLOCK_FLAG_HAS_GRT;
            }
            "--ig-timer" => {
                let raw: u16 = cur.next_parsed("--ig-timer", "u16")?;
                if raw == VEHICLE_CLOCK_IG_TIMER_SNA {
                    return Err("--ig-timer must be < 0xFFFF (SNA sentinel)".to_string());
                }
                vc.ig_on_timer_s = raw;
                vc.flags |= VEHICLE_CLOCK_FLAG_HAS_IG_TIMER;
            }
            "--power-mode" => {
                let raw: u8 = cur.next_parsed("--power-mode", "u8")?;
                if raw == VEHICLE_CLOCK_POWER_MODE_SNA {
                    return Err("--power-mode must be < 0xFF (SNA sentinel)".to_string());
                }
                vc.power_mode_raw = raw;
                vc.flags |= VEHICLE_CLOCK_FLAG_HAS_POWER_MODE;
            }
            "--mono-ms" => {
                vc.observed_mono_ms = cur.next_parsed("--mono-ms", "u64")?;
            }
            other => return Err(format!("unknown vehicle-clock option '{other}'")),
        }
    }
    if reset {
        Ok(SimAction::Inject(SimInject::VehicleClock(
            VehicleClockEvent::default(),
        )))
    } else if vc.is_empty() {
        Err(
            "vehicle-clock requires at least one flag (e.g. --grt-ds, --ig-timer, --power-mode, --reset)"
                .to_string(),
        )
    } else {
        Ok(SimAction::Inject(SimInject::VehicleClock(vc)))
    }
}
