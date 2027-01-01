// SPDX-License-Identifier: GPL-3.0-or-later
//! Core simulator injection (`mzdctl inject ...`) subcommand parsers.

use super::inject_ext::{parse_inject_disc, parse_inject_hd_radio};
use super::inject_ext::{parse_inject_gnss, parse_inject_time, parse_inject_usb_bundle};
use super::{
    err, parse_bool, parse_car_key, parse_gear, parse_scaled_i16, parse_scaled_u16,
    parse_touch_slot, ParseError,
};
use mzd_protocol::{
    CameraSignalState, HalCommand, IgnitionState, InputPhase, MzdInputEvent, ReverseSource,
    RotaryId, SimInject, VehicleGear, VideoStandard, INPUT_FLAG_SIM, MAX_PLAUSIBLE_BATTERY_MV,
};

pub(super) fn parse_inject(args: &[&str]) -> Result<Vec<HalCommand>, ParseError> {
    if args.is_empty() {
        return Err(err(
            "usage: mzdctl inject <reverse|acc|speed|battery|bose|audio-output-ready|dial|key|touch|wake|night|camera|time|gnss|hd-radio|disc|aux|usb-bundle> ...",
        ));
    }
    let sub = &args[1..];
    match args[0].to_ascii_lowercase().as_str() {
        "reverse" => parse_inject_reverse(sub),
        "acc" => parse_inject_acc(sub),
        "speed" => parse_inject_speed(sub),
        "battery" => parse_inject_battery(sub),
        "bose" => parse_inject_bose(sub),
        "audio-output-ready" | "audio_output_ready" | "tau-ready" | "tau_ready" => {
            parse_inject_audio_output_ready(sub)
        }
        "dial" => parse_inject_dial(sub),
        "key" => parse_inject_key(sub),
        "touch" => parse_inject_touch(sub),
        "wake" => {
            if !sub.is_empty() {
                return Err(err("usage: mzdctl inject wake"));
            }
            Ok(vec![HalCommand::SimInject(SimInject::DoorUnlockWake)])
        }
        "night" => parse_inject_night(sub),
        "camera" => parse_inject_camera(sub),
        "time" => parse_inject_time(sub),
        "gnss" | "gps" => parse_inject_gnss(sub),
        "hd-radio" => parse_inject_hd_radio(sub),
        "disc" => parse_inject_disc(sub),
        "aux" => {
            let connected = match sub {
                ["in"] => true,
                ["out"] => false,
                _ => return Err(err("usage: mzdctl inject aux <in|out>")),
            };
            Ok(vec![HalCommand::SimInject(SimInject::Aux { connected })])
        }
        "usb-bundle" | "usb_bundle" => parse_inject_usb_bundle(sub),
        other => Err(err(format!("unknown inject target '{other}'"))),
    }
}

fn parse_inject_reverse(args: &[&str]) -> Result<Vec<HalCommand>, ParseError> {
    let mut engaged: Option<bool> = None;
    let mut source = ReverseSource::Sim;
    let mut i = 0;
    while i < args.len() {
        match args[i] {
            "--source" => {
                let val = args
                    .get(i + 1)
                    .ok_or_else(|| err("missing value for --source"))?;
                source = match val.to_ascii_lowercase().as_str() {
                    "gpio" => ReverseSource::Gpio,
                    "vip" => ReverseSource::Vip,
                    "sim" => ReverseSource::Sim,
                    other => {
                        return Err(err(format!(
                            "invalid reverse source '{other}' (expected gpio|vip|sim)"
                        )));
                    }
                };
                i += 2;
            }
            val => {
                if engaged.is_some() {
                    return Err(err(format!(
                        "unexpected argument for inject reverse: {val}"
                    )));
                }
                engaged = Some(parse_bool(val, "reverse")?);
                i += 1;
            }
        }
    }
    let engaged = engaged
        .ok_or_else(|| err("usage: mzdctl inject reverse <on|off> [--source gpio|vip|sim]"))?;
    Ok(vec![HalCommand::SimInject(SimInject::Reverse {
        engaged,
        source,
    })])
}

fn parse_inject_acc(args: &[&str]) -> Result<Vec<HalCommand>, ParseError> {
    if args.is_empty() || args.len() > 2 {
        return Err(err("usage: mzdctl inject acc <on|off> [off|acc|run|start]"));
    }
    let on = parse_bool(args[0], "acc")?;
    let ignition = if let Some(ign) = args.get(1) {
        match ign.to_ascii_lowercase().as_str() {
            "off" => IgnitionState::Off,
            "acc" => IgnitionState::Acc,
            "run" => IgnitionState::Run,
            "start" => IgnitionState::Start,
            other => {
                return Err(err(format!(
                    "invalid ignition state '{other}' (expected off|acc|run|start)"
                )));
            }
        }
    } else if on {
        IgnitionState::Run
    } else {
        IgnitionState::Off
    };
    Ok(vec![HalCommand::SimInject(SimInject::Acc { on, ignition })])
}

fn parse_inject_speed(args: &[&str]) -> Result<Vec<HalCommand>, ParseError> {
    let mut speed_kph_x10: Option<u16> = None;
    let mut gear: Option<VehicleGear> = None;
    let mut steering_deg_x10: i16 = 0;
    let mut parking_brake: Option<bool> = None;

    let mut i = 0;
    while i < args.len() {
        match args[i] {
            "--gear" => {
                let val = args
                    .get(i + 1)
                    .ok_or_else(|| err("missing value for --gear"))?;
                gear = Some(parse_gear(val)?);
                i += 2;
            }
            "--steer" => {
                let val = args
                    .get(i + 1)
                    .ok_or_else(|| err("missing value for --steer"))?;
                steering_deg_x10 = parse_scaled_i16(val, "steer")?;
                i += 2;
            }
            "--brake" => {
                let val = args
                    .get(i + 1)
                    .ok_or_else(|| err("missing value for --brake"))?;
                parking_brake = Some(parse_bool(val, "brake")?);
                i += 2;
            }
            other if other.starts_with("--") => {
                return Err(err(format!("unknown inject speed option: {other}")));
            }
            val => {
                if speed_kph_x10.is_some() {
                    return Err(err(format!(
                        "unexpected extra argument for inject speed: {val}"
                    )));
                }
                speed_kph_x10 = Some(parse_scaled_u16(val, "speed")?);
                i += 1;
            }
        }
    }

    let speed_kph_x10 = speed_kph_x10.ok_or_else(|| {
        err("usage: mzdctl inject speed <kph> [--gear park|reverse|neutral|drive|low] [--steer <deg>] [--brake on|off]")
    })?;
    let gear = gear.unwrap_or(if speed_kph_x10 > 0 {
        VehicleGear::Drive
    } else {
        VehicleGear::Park
    });
    let parking_brake = parking_brake.unwrap_or(speed_kph_x10 == 0 && gear == VehicleGear::Park);

    Ok(vec![HalCommand::SimInject(SimInject::Vehicle {
        speed_kph_x10,
        steering_deg_x10,
        gear,
        parking_brake,
    })])
}

fn parse_inject_battery(args: &[&str]) -> Result<Vec<HalCommand>, ParseError> {
    if args.len() != 1 {
        return Err(err("usage: mzdctl inject battery <mv>"));
    }
    let mv: u16 = args[0]
        .parse()
        .map_err(|_| err(format!("invalid battery mV '{}'", args[0])))?;
    if mv > MAX_PLAUSIBLE_BATTERY_MV {
        return Err(err(format!(
            "battery {mv} mV exceeds max plausible ({MAX_PLAUSIBLE_BATTERY_MV} mV)"
        )));
    }
    Ok(vec![HalCommand::SimInject(SimInject::BatteryMv { mv })])
}

fn parse_inject_bose(args: &[&str]) -> Result<Vec<HalCommand>, ParseError> {
    if args.len() != 1 {
        return Err(err("usage: mzdctl inject bose <on|off>"));
    }
    Ok(vec![HalCommand::SimInject(SimInject::AmpProfile {
        bose_amp: parse_bool(args[0], "bose")?,
    })])
}

fn parse_inject_audio_output_ready(args: &[&str]) -> Result<Vec<HalCommand>, ParseError> {
    if args.len() != 1 {
        return Err(err("usage: mzdctl inject audio-output-ready <on|off>"));
    }
    Ok(vec![HalCommand::SimInject(SimInject::AudioOutputReady {
        ready: parse_bool(args[0], "audio-output-ready")?,
    })])
}

fn parse_inject_dial(args: &[&str]) -> Result<Vec<HalCommand>, ParseError> {
    if args.len() != 2 {
        return Err(err("usage: mzdctl inject dial <commander|volume> <delta>"));
    }
    let id = match args[0].to_ascii_lowercase().as_str() {
        "commander" | "cmd" => RotaryId::Commander,
        "volume" | "vol" => RotaryId::Volume,
        other => {
            return Err(err(format!(
                "invalid dial '{other}' (expected commander|volume)"
            )));
        }
    };
    let delta: i16 = args[1]
        .parse()
        .map_err(|_| err(format!("invalid dial delta '{}'", args[1])))?;
    let mut ev = MzdInputEvent::rotary(0, id, delta, 0);
    ev.flags |= INPUT_FLAG_SIM;
    Ok(vec![HalCommand::SimInject(SimInject::Input(ev))])
}

fn parse_inject_key(args: &[&str]) -> Result<Vec<HalCommand>, ParseError> {
    if args.is_empty() || args.len() > 2 {
        return Err(err("usage: mzdctl inject key <name> [down|up|tap]"));
    }
    let key = parse_car_key(args[0])?;
    let mode = args.get(1).copied().unwrap_or("tap").to_ascii_lowercase();
    match mode.as_str() {
        "down" => {
            let mut ev = MzdInputEvent::button(0, key, true, 0);
            ev.flags |= INPUT_FLAG_SIM;
            Ok(vec![HalCommand::SimInject(SimInject::Input(ev))])
        }
        "up" => {
            let mut ev = MzdInputEvent::button(0, key, false, 0);
            ev.flags |= INPUT_FLAG_SIM;
            Ok(vec![HalCommand::SimInject(SimInject::Input(ev))])
        }
        "tap" => {
            let mut down = MzdInputEvent::button(0, key, true, 0);
            down.flags |= INPUT_FLAG_SIM;
            let mut up = MzdInputEvent::button(0, key, false, 0);
            up.flags |= INPUT_FLAG_SIM;
            Ok(vec![
                HalCommand::SimInject(SimInject::Input(down)),
                HalCommand::SimInject(SimInject::Input(up)),
            ])
        }
        other => Err(err(format!(
            "invalid key phase '{other}' (expected down|up|tap)"
        ))),
    }
}

fn parse_inject_touch(args: &[&str]) -> Result<Vec<HalCommand>, ParseError> {
    let mut pos: Vec<&str> = Vec::new();
    let mut slot: u8 = 0;
    let mut i = 0;
    while i < args.len() {
        match args[i] {
            "--slot" => {
                let val = args
                    .get(i + 1)
                    .ok_or_else(|| err("missing value for --slot"))?;
                slot = parse_touch_slot(val)?;
                i += 2;
            }
            other if other.starts_with("--") => {
                return Err(err(format!("unknown inject touch option: {other}")));
            }
            val => {
                pos.push(val);
                i += 1;
            }
        }
    }
    if pos.len() < 3 || pos.len() > 4 {
        return Err(err(
            "usage: mzdctl inject touch <down|move|up|cancel> <x> <y> [--slot 0..3]",
        ));
    }
    let phase = match pos[0].to_ascii_lowercase().as_str() {
        "down" => InputPhase::Down,
        "move" => InputPhase::Move,
        "up" => InputPhase::Up,
        "cancel" => InputPhase::Cancel,
        other => {
            return Err(err(format!(
                "invalid touch phase '{other}' (expected down|move|up|cancel)"
            )));
        }
    };
    let x: i16 = pos[1]
        .parse()
        .map_err(|_| err(format!("invalid touch x '{}'", pos[1])))?;
    let y: i16 = pos[2]
        .parse()
        .map_err(|_| err(format!("invalid touch y '{}'", pos[2])))?;
    if !(0..=800).contains(&x) || !(0..=480).contains(&y) {
        return Err(err(format!(
            "touch ({x}, {y}) out of range (expected x in 0..=800, y in 0..=480)"
        )));
    }
    if let Some(s) = pos.get(3) {
        slot = parse_touch_slot(s)?;
    }
    let mut ev = MzdInputEvent::touch(0, slot, phase, x, y, 0);
    ev.flags |= INPUT_FLAG_SIM;
    Ok(vec![HalCommand::SimInject(SimInject::Input(ev))])
}

fn parse_inject_night(args: &[&str]) -> Result<Vec<HalCommand>, ParseError> {
    if args.is_empty() || args.len() > 2 {
        return Err(err("usage: mzdctl inject night <on|off> [dimmer_level]"));
    }
    let night_mode = parse_bool(args[0], "night")?;
    let dimmer_level: u8 = if let Some(v) = args.get(1) {
        v.parse()
            .map_err(|_| err(format!("invalid dimmer level '{v}'")))?
    } else if night_mode {
        5
    } else {
        10
    };
    Ok(vec![HalCommand::SimInject(SimInject::Illumination {
        night_mode,
        dimmer_level,
    })])
}

fn parse_inject_camera(args: &[&str]) -> Result<Vec<HalCommand>, ParseError> {
    if args.is_empty() || args.len() > 3 {
        return Err(err(
            "usage: mzdctl inject camera <unknown|no-signal|locked> [ntsc|pal] [on|off]",
        ));
    }
    let signal = match args[0].to_ascii_lowercase().as_str() {
        "unknown" => CameraSignalState::Unknown,
        "no-signal" | "no_signal" | "none" => CameraSignalState::NoSignal,
        "locked" | "lock" => CameraSignalState::Locked,
        other => {
            return Err(err(format!(
                "invalid camera signal '{other}' (expected unknown|no-signal|locked)"
            )));
        }
    };
    let standard = if let Some(std_str) = args.get(1) {
        match std_str.to_ascii_lowercase().as_str() {
            "unknown" => VideoStandard::Unknown,
            "ntsc" => VideoStandard::Ntsc,
            "pal" => VideoStandard::Pal,
            other => {
                return Err(err(format!(
                    "invalid video standard '{other}' (expected unknown|ntsc|pal)"
                )));
            }
        }
    } else {
        VideoStandard::Ntsc
    };
    let power_good = if let Some(pg) = args.get(2) {
        parse_bool(pg, "power_good")?
    } else {
        signal == CameraSignalState::Locked
    };
    Ok(vec![HalCommand::SimInject(SimInject::CameraSignal {
        signal,
        standard,
        power_good,
    })])
}
