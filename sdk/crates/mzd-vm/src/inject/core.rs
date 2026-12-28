// SPDX-License-Identifier: GPL-3.0-or-later
//! Core vehicle, input, audio/camera/tuner, time, Bluetooth, USB-bundle, and script-control parsers.
#![forbid(unsafe_code)]

use super::{DEFAULT_WAIT_READY_TIMEOUT_MS, SimAction, parse_car_key, parse_on_off};
use mzd_protocol::{
    BluetoothDevice, CameraSignalState, IgnitionState, InputPhase, MzdInputEvent, RadioBand,
    ReverseSource, RotaryId, SimInject, TimeObservation, TimeSource, UsbBundleInfo, VehicleGear,
    VideoStandard,
};
use std::path::PathBuf;

pub(super) fn parse_reverse(args: &[&str]) -> Result<SimAction, String> {
    let engaged = parse_on_off(args.first().copied(), "reverse")?;
    let source = match args.get(1).copied().unwrap_or("sim") {
        "gpio" => ReverseSource::Gpio,
        "vip" => ReverseSource::Vip,
        "sim" | "both" => ReverseSource::Sim,
        other => return Err(format!("invalid reverse source '{other}' (gpio|vip|sim)")),
    };
    Ok(SimAction::Inject(SimInject::Reverse { engaged, source }))
}

pub(super) fn parse_acc(args: &[&str]) -> Result<SimAction, String> {
    let on = parse_on_off(args.first().copied(), "acc")?;
    let ignition = match args.get(1).copied() {
        Some("off") => IgnitionState::Off,
        Some("acc") => IgnitionState::Acc,
        Some("on" | "run") => IgnitionState::Run,
        Some("start") => IgnitionState::Start,
        Some(other) => {
            return Err(format!(
                "invalid ignition state '{other}' (off|acc|run|start)"
            ));
        }
        None => {
            if on {
                IgnitionState::Run
            } else {
                IgnitionState::Off
            }
        }
    };
    Ok(SimAction::Inject(SimInject::Acc { on, ignition }))
}

pub(super) fn parse_battery(args: &[&str]) -> Result<SimAction, String> {
    let raw = args
        .first()
        .ok_or_else(|| "usage: battery <millivolts>".to_string())?;
    let mv: u16 = raw
        .parse()
        .map_err(|_| format!("invalid battery_mv '{raw}'"))?;
    Ok(SimAction::Inject(SimInject::BatteryMv { mv }))
}

pub(super) fn parse_vehicle(args: &[&str]) -> Result<SimAction, String> {
    if args.len() < 3 {
        return Err(
            "usage: vehicle <kph> <steer_deg> <park|reverse|neutral|drive|low> [brake_on|brake_off]"
                .to_string(),
        );
    }
    let kph: f32 = args[0]
        .parse()
        .map_err(|_| format!("invalid kph '{}'", args[0]))?;
    if !(0.0..=300.0).contains(&kph) {
        return Err(format!("speed out of range (0..300 kph): {kph}"));
    }
    let steer: f32 = args[1]
        .parse()
        .map_err(|_| format!("invalid steer_deg '{}'", args[1]))?;
    if !(-720.0..=720.0).contains(&steer) {
        return Err(format!("steering out of range (-720..720 deg): {steer}"));
    }
    let gear = match args[2] {
        "unknown" => VehicleGear::Unknown,
        "park" | "p" | "P" => VehicleGear::Park,
        "reverse" | "r" | "R" => VehicleGear::Reverse,
        "neutral" | "n" | "N" => VehicleGear::Neutral,
        "drive" | "d" | "D" => VehicleGear::Drive,
        "low" | "l" | "L" => VehicleGear::Low,
        other => return Err(format!("invalid gear '{other}'")),
    };
    let parking_brake = match args.get(3).copied().unwrap_or("brake_off") {
        "brake_on" | "on" | "1" => true,
        "brake_off" | "off" | "0" => false,
        other => return Err(format!("invalid parking brake '{other}'")),
    };
    Ok(SimAction::Inject(SimInject::Vehicle {
        speed_kph_x10: (kph * 10.0).round() as u16,
        steering_deg_x10: (steer * 10.0).round() as i16,
        gear,
        parking_brake,
    }))
}

pub(super) fn parse_night(args: &[&str]) -> Result<SimAction, String> {
    let night_mode = parse_on_off(args.first().copied(), "night")?;
    let dimmer_level = match args.get(1) {
        Some(s) => s
            .parse::<u8>()
            .map_err(|_| format!("invalid dimmer level '{s}' (0..100)"))?
            .min(100),
        None => {
            if night_mode {
                35
            } else {
                85
            }
        }
    };
    Ok(SimAction::Inject(SimInject::Illumination {
        night_mode,
        dimmer_level,
    }))
}

pub(super) fn parse_dial(args: &[&str]) -> Result<SimAction, String> {
    if args.len() < 2 {
        return Err("usage: dial <commander|volume> <delta>".to_string());
    }
    let id = match args[0] {
        "commander" | "cmd" => RotaryId::Commander,
        "volume" | "vol" => RotaryId::Volume,
        other => return Err(format!("invalid dial '{other}' (commander|volume)")),
    };
    let delta: i16 = args[1]
        .parse()
        .map_err(|_| format!("invalid dial delta '{}'", args[1]))?;
    Ok(SimAction::Inject(SimInject::Input(MzdInputEvent::rotary(
        0, id, delta, 0,
    ))))
}

pub(super) fn parse_button(args: &[&str]) -> Result<SimAction, String> {
    let Some(&raw_key) = args.first() else {
        return Err("usage: button <key> [down|up|tap]".to_string());
    };
    let key = parse_car_key(raw_key)?;
    match args.get(1).copied().unwrap_or("tap") {
        "tap" => Ok(SimAction::ButtonTap(key)),
        "down" => Ok(SimAction::Inject(SimInject::Input(MzdInputEvent::button(
            0, key, true, 0,
        )))),
        "up" => Ok(SimAction::Inject(SimInject::Input(MzdInputEvent::button(
            0, key, false, 0,
        )))),
        other => Err(format!("invalid button phase '{other}' (down|up|tap)")),
    }
}

pub(super) fn parse_touch(args: &[&str]) -> Result<SimAction, String> {
    if args.len() < 3 {
        return Err("usage: touch <down|move|up|cancel> <x> <y> [slot]".to_string());
    }
    let phase = match args[0] {
        "up" => InputPhase::Up,
        "down" => InputPhase::Down,
        "move" => InputPhase::Move,
        "cancel" => InputPhase::Cancel,
        other => return Err(format!("invalid touch phase '{other}'")),
    };
    let x: i16 = args[1]
        .parse()
        .map_err(|_| format!("invalid touch x '{}'", args[1]))?;
    let y: i16 = args[2]
        .parse()
        .map_err(|_| format!("invalid touch y '{}'", args[2]))?;
    let slot: u8 = match args.get(3) {
        Some(s) => s.parse().map_err(|_| format!("invalid touch slot '{s}'"))?,
        None => 0,
    };
    Ok(SimAction::Inject(SimInject::Input(MzdInputEvent::touch(
        0, slot, phase, x, y, 0,
    ))))
}

pub(super) fn parse_bose(args: &[&str]) -> Result<SimAction, String> {
    let bose_amp = parse_on_off(args.first().copied(), "bose")?;
    Ok(SimAction::Inject(SimInject::AmpProfile { bose_amp }))
}

pub(super) fn parse_camera(args: &[&str]) -> Result<SimAction, String> {
    let signal = match args.first().copied() {
        Some("unknown") => CameraSignalState::Unknown,
        Some("no-signal" | "nosignal" | "none") => CameraSignalState::NoSignal,
        Some("locked" | "lock" | "ok") => CameraSignalState::Locked,
        Some(other) => {
            return Err(format!(
                "invalid camera signal '{other}' (unknown|no-signal|locked)"
            ));
        }
        None => return Err("usage: camera <unknown|no-signal|locked> [ntsc|pal]".to_string()),
    };
    let standard = match args.get(1).copied().unwrap_or("ntsc") {
        "ntsc" => VideoStandard::Ntsc,
        "pal" => VideoStandard::Pal,
        "unknown" => VideoStandard::Unknown,
        other => return Err(format!("invalid video standard '{other}' (ntsc|pal)")),
    };
    Ok(SimAction::Inject(SimInject::CameraSignal {
        signal,
        standard,
        power_good: signal == CameraSignalState::Locked,
    }))
}

pub(super) fn parse_tuner(args: &[&str]) -> Result<SimAction, String> {
    let band = match args.first().copied() {
        Some("fm" | "FM") => RadioBand::Fm,
        Some("am" | "AM") => RadioBand::Am,
        Some(other) => return Err(format!("invalid tuner band '{other}' (fm|am)")),
        None => return Err("usage: tuner <fm|am> <freq_khz> [station]".to_string()),
    };
    let raw_freq = args
        .get(1)
        .ok_or_else(|| "usage: tuner <fm|am> <freq_khz> [station]".to_string())?;
    let freq_khz: u32 = raw_freq
        .parse()
        .map_err(|_| format!("invalid tuner freq_khz '{raw_freq}'"))?;
    let station = args.get(2).map(|s| (*s).to_string());
    Ok(SimAction::Inject(SimInject::Tuner {
        band,
        freq_khz,
        signal: 85,
        stereo: band == RadioBand::Fm,
        station,
        radio_text: None,
    }))
}

pub(super) fn parse_time(args: &[&str]) -> Result<SimAction, String> {
    if args.len() < 2 {
        return Err(
            "usage: time <gnss|rtc|vehicle-bus|sim> <utc_ms|invalid> [utc_offset_min] [dst_offset_min] [uncertainty_ms]"
                .to_string(),
        );
    }
    let source = match args[0] {
        "gnss" | "gps" => TimeSource::Gnss,
        "rtc" => TimeSource::Rtc,
        "vehicle-bus" | "vehicle_bus" | "bus" => TimeSource::VehicleBus,
        "sim" => TimeSource::Sim,
        "unknown" => TimeSource::Unknown,
        other => {
            return Err(format!(
                "invalid time source '{other}' (gnss|rtc|vehicle-bus|sim)"
            ));
        }
    };
    let obs = if args[1].eq_ignore_ascii_case("invalid") || args[1].eq_ignore_ascii_case("none") {
        TimeObservation::invalid(source, 0)
    } else {
        let utc_ms: i64 = args[1]
            .parse()
            .map_err(|_| format!("invalid utc_ms '{}' (i64 or 'invalid')", args[1]))?;
        let parse_opt_i16 = |tok: Option<&&str>, name: &str| -> Result<Option<i16>, String> {
            match tok.copied() {
                None | Some("-" | "none") => Ok(None),
                Some(s) => s
                    .parse::<i16>()
                    .map(Some)
                    .map_err(|_| format!("invalid {name} '{s}'")),
            }
        };
        let utc_offset_min = parse_opt_i16(args.get(2), "utc_offset_min")?;
        let dst_offset_min = parse_opt_i16(args.get(3), "dst_offset_min")?;
        let uncertainty_ms = match args.get(4).copied() {
            None | Some("-" | "none") => None,
            Some(s) => Some(
                s.parse::<u32>()
                    .map_err(|_| format!("invalid uncertainty_ms '{s}'"))?,
            ),
        };
        TimeObservation {
            source,
            valid: true,
            observed_mono_ms: 0,
            utc_ms: Some(utc_ms),
            utc_offset_min,
            dst_offset_min,
            uncertainty_ms,
        }
    };
    Ok(SimAction::Inject(SimInject::TimeObservation(obs)))
}

pub(super) fn parse_usb_bundle(args: &[&str]) -> Result<SimAction, String> {
    let sub = args.first().copied().ok_or_else(|| {
        "usage: usb-bundle <insert [name] [--dir PATH] [--sha256 HEX] [--no-install] | remove>"
            .to_string()
    })?;
    match sub {
        "remove" | "removed" | "eject" | "clear" | "off" => Ok(SimAction::Inject(
            SimInject::UsbBundle(UsbBundleInfo::absent()),
        )),
        "insert" | "ready" | "on" => parse_usb_bundle_insert(&args[1..]),
        other => Err(format!(
            "invalid usb-bundle action '{other}' (expected insert|remove)"
        )),
    }
}

fn parse_usb_bundle_insert(opts: &[&str]) -> Result<SimAction, String> {
    let mut name = "Simulated OS".to_string();
    let mut version = String::new();
    let mut board = "mazda-gen1-imx6q".to_string();
    let mut sha256 = "0".repeat(64);
    let mut bundle_dir = "/run/mzd/usb-bundle/sim".to_string();
    let mut can_install = true;
    let mut i = 0;
    while i < opts.len() {
        match opts[i] {
            "--name" => {
                i += 1;
                name = opts
                    .get(i)
                    .ok_or_else(|| "--name requires value".to_string())?
                    .to_string();
            }
            "--version" => {
                i += 1;
                version = opts
                    .get(i)
                    .ok_or_else(|| "--version requires value".to_string())?
                    .to_string();
            }
            "--board" => {
                i += 1;
                board = opts
                    .get(i)
                    .ok_or_else(|| "--board requires value".to_string())?
                    .to_string();
            }
            "--sha256" => {
                i += 1;
                sha256 = opts
                    .get(i)
                    .ok_or_else(|| "--sha256 requires value".to_string())?
                    .to_string();
            }
            "--dir" | "--path" => {
                i += 1;
                bundle_dir = opts
                    .get(i)
                    .ok_or_else(|| "--dir requires path".to_string())?
                    .to_string();
            }
            "--no-install" => can_install = false,
            "--can-install" => can_install = true,
            other if i == 0 && !other.starts_with('-') => name = other.to_string(),
            other => return Err(format!("unknown usb-bundle option '{other}'")),
        }
        i += 1;
    }
    Ok(SimAction::Inject(SimInject::UsbBundle(UsbBundleInfo {
        present: true,
        can_install,
        has_initramfs: true,
        schema: 1,
        kernel_bytes: 4 * 1024 * 1024,
        initramfs_bytes: 2 * 1024 * 1024,
        total_bytes: 6 * 1024 * 1024,
        name,
        version,
        board,
        sha256,
        bundle_dir,
    })))
}

pub(super) fn parse_bt_ssp(args: &[&str]) -> Result<SimAction, String> {
    let Some(&first) = args.first() else {
        return Err("usage: bt-ssp <clear | <address> <passkey> [name...]>".to_string());
    };
    if matches!(first, "clear" | "off" | "cancel") {
        return Ok(SimAction::Inject(SimInject::BtSsp {
            address: String::new(),
            name: String::new(),
            passkey: 0,
            clear: true,
        }));
    }
    let raw_passkey = args
        .get(1)
        .ok_or_else(|| "usage: bt-ssp <address> <passkey> [name...]".to_string())?;
    let passkey = raw_passkey
        .parse::<u32>()
        .map_err(|_| format!("invalid bt-ssp passkey '{raw_passkey}'"))?;
    let name = if args.len() > 2 {
        args[2..].join(" ")
    } else {
        "Simulated Phone".to_string()
    };
    Ok(SimAction::Inject(SimInject::BtSsp {
        address: first.to_string(),
        name,
        passkey,
        clear: false,
    }))
}

pub(super) fn parse_bt_device(args: &[&str]) -> Result<SimAction, String> {
    let Some(&first) = args.first() else {
        return Err(
            "usage: bt-device <clear | <address> <name...> [connected|connecting|paired]>"
                .to_string(),
        );
    };
    if matches!(first, "clear" | "none") {
        return Ok(SimAction::Inject(SimInject::BtDevices(Vec::new())));
    }
    if args.len() < 2 {
        return Err(
            "usage: bt-device <address> <name...> [connected|connecting|paired]".to_string(),
        );
    }
    let parse_bt_state = |s: &str| -> Option<(bool, bool)> {
        match s {
            "connected" | "on" => Some((true, false)),
            "connecting" => Some((false, true)),
            "paired" | "disconnected" | "off" => Some((false, false)),
            _ => None,
        }
    };
    let mut name_parts: Vec<&str> = Vec::new();
    let mut explicit_state: Option<(bool, bool)> = None;
    let mut i = 1;
    while i < args.len() {
        if args[i] == "--state" {
            i += 1;
            let raw = args
                .get(i)
                .copied()
                .ok_or_else(|| "--state requires connected|connecting|paired".to_string())?;
            explicit_state = Some(parse_bt_state(raw).ok_or_else(|| {
                format!("invalid bt-device state '{raw}' (expected connected|connecting|paired)")
            })?);
        } else {
            name_parts.push(args[i]);
        }
        i += 1;
    }
    let (connected, connecting) = if let Some(st) = explicit_state {
        st
    } else if name_parts.len() >= 2
        && let Some(st) = parse_bt_state(name_parts[name_parts.len() - 1])
    {
        name_parts.pop();
        st
    } else {
        (false, false)
    };
    let name = name_parts.join(" ");
    if name.is_empty() {
        return Err(
            "usage: bt-device <address> <name...> [connected|connecting|paired]".to_string(),
        );
    }
    Ok(SimAction::Inject(SimInject::BtDevices(vec![
        BluetoothDevice {
            address: first.to_string(),
            name,
            connected,
            connecting,
        },
    ])))
}

pub(super) fn parse_screenshot(args: &[&str]) -> Result<SimAction, String> {
    let raw = args
        .first()
        .ok_or_else(|| "usage: screenshot <FILE.png>".to_string())?;
    Ok(SimAction::Screenshot(PathBuf::from(raw)))
}

pub(super) fn parse_sleep(args: &[&str]) -> Result<SimAction, String> {
    let raw = args
        .first()
        .ok_or_else(|| "usage: sleep <ms>".to_string())?;
    let ms: u64 = raw
        .parse()
        .map_err(|_| format!("invalid sleep ms '{raw}'"))?;
    Ok(SimAction::SleepMs(ms))
}

pub(super) fn parse_wait_ready(args: &[&str]) -> Result<SimAction, String> {
    let timeout_ms = match args.first() {
        Some(raw) => {
            let ms: u64 = raw
                .parse()
                .map_err(|_| format!("invalid wait-ready timeout_ms '{raw}'"))?;
            if ms == 0 {
                return Err("wait-ready timeout_ms must be >= 1".to_string());
            }
            ms
        }
        None => DEFAULT_WAIT_READY_TIMEOUT_MS,
    };
    Ok(SimAction::WaitReady { timeout_ms })
}
