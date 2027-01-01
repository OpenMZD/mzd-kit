// SPDX-License-Identifier: GPL-3.0-or-later
//! Extended simulator injection (`time`, `gnss`, `usb-bundle`) subcommand parsers.

use super::{err, ParseError};
use mzd_protocol::{
    is_valid_gnss_nmea_sentence, GnssFixObservation, GnssFixQuality, HalCommand, SimInject,
    TimeObservation, TimeSource, UsbBundleInfo, MAX_GNSS_NMEA_SENTENCES,
};
use mzd_protocol::{DiscFault, DiscKind, HdRadioState, HdRadioStatus, SimDisc, HD_CHANNELS};

pub(super) fn parse_inject_time(args: &[&str]) -> Result<Vec<HalCommand>, ParseError> {
    if args.len() < 2 {
        return Err(err(
            "usage: mzdctl inject time <gnss|rtc|vehicle-bus|sim> <utc_ms|invalid> [--offset-min N] [--dst-min N] [--uncertainty-ms N]",
        ));
    }
    let source = match args[0].to_ascii_lowercase().as_str() {
        "gnss" | "gps" => TimeSource::Gnss,
        "rtc" => TimeSource::Rtc,
        "vehicle-bus" | "vehicle_bus" | "bus" => TimeSource::VehicleBus,
        "sim" => TimeSource::Sim,
        "unknown" => TimeSource::Unknown,
        other => {
            return Err(err(format!(
                "invalid time source '{other}' (expected gnss|rtc|vehicle-bus|sim)"
            )));
        }
    };
    let raw_utc = args[1];
    let (valid, utc_ms) =
        if raw_utc.eq_ignore_ascii_case("invalid") || raw_utc.eq_ignore_ascii_case("none") {
            (false, None)
        } else {
            let ms: i64 = raw_utc.parse().map_err(|_| {
                err(format!(
                    "invalid utc_ms '{raw_utc}' (expected i64 or 'invalid')"
                ))
            })?;
            (true, Some(ms))
        };

    let mut utc_offset_min: Option<i16> = None;
    let mut dst_offset_min: Option<i16> = None;
    let mut uncertainty_ms: Option<u32> = None;
    let mut i = 2;
    while i < args.len() {
        match args[i] {
            "--offset-min" => {
                let val = args
                    .get(i + 1)
                    .ok_or_else(|| err("missing value for --offset-min"))?;
                let m: i16 = val
                    .parse()
                    .map_err(|_| err(format!("invalid --offset-min '{val}'")))?;
                utc_offset_min = Some(m);
                i += 2;
            }
            "--dst-min" => {
                let val = args
                    .get(i + 1)
                    .ok_or_else(|| err("missing value for --dst-min"))?;
                let m: i16 = val
                    .parse()
                    .map_err(|_| err(format!("invalid --dst-min '{val}'")))?;
                dst_offset_min = Some(m);
                i += 2;
            }
            "--uncertainty-ms" => {
                let val = args
                    .get(i + 1)
                    .ok_or_else(|| err("missing value for --uncertainty-ms"))?;
                let u: u32 = val
                    .parse()
                    .map_err(|_| err(format!("invalid --uncertainty-ms '{val}'")))?;
                uncertainty_ms = Some(u);
                i += 2;
            }
            other => {
                return Err(err(format!("unknown inject time option: {other}")));
            }
        }
    }

    let obs = if valid {
        TimeObservation {
            source,
            valid: true,
            observed_mono_ms: 0,
            utc_ms,
            utc_offset_min,
            dst_offset_min,
            uncertainty_ms,
        }
    } else {
        TimeObservation::invalid(source, 0)
    };
    Ok(vec![HalCommand::SimInject(SimInject::TimeObservation(obs))])
}

fn apply_gnss_option(
    fix: &mut GnssFixObservation,
    flag: &str,
    val: &str,
) -> Result<(), ParseError> {
    match flag {
        "--lat" => {
            let deg: f64 = val
                .parse()
                .map_err(|_| err(format!("invalid --lat '{val}'")))?;
            if !deg.is_finite() || !(-90.0..=90.0).contains(&deg) {
                return Err(err(format!("--lat '{val}' out of range -90..=90")));
            }
            fix.lat_e7 = Some((deg * 1e7).round() as i32);
        }
        "--lon" => {
            let deg: f64 = val
                .parse()
                .map_err(|_| err(format!("invalid --lon '{val}'")))?;
            if !deg.is_finite() || !(-180.0..=180.0).contains(&deg) {
                return Err(err(format!("--lon '{val}' out of range -180..=180")));
            }
            fix.lon_e7 = Some((deg * 1e7).round() as i32);
        }
        "--sats" => {
            fix.satellites = val
                .parse()
                .map_err(|_| err(format!("invalid --sats '{val}'")))?;
        }
        "--alt-m" => {
            let m: f64 = val
                .parse()
                .map_err(|_| err(format!("invalid --alt-m '{val}'")))?;
            if !m.is_finite() {
                return Err(err(format!("invalid --alt-m '{val}'")));
            }
            fix.alt_mm = Some((m * 1000.0).round() as i32);
        }
        "--speed-kph" => {
            let kph: f64 = val
                .parse()
                .map_err(|_| err(format!("invalid --speed-kph '{val}'")))?;
            if !kph.is_finite() || kph < 0.0 {
                return Err(err(format!("invalid --speed-kph '{val}'")));
            }
            fix.speed_cm_s = Some((kph * (100_000.0 / 3_600.0)).round() as u32);
        }
        "--hdg" => {
            let deg: f64 = val
                .parse()
                .map_err(|_| err(format!("invalid --hdg '{val}'")))?;
            if !deg.is_finite() || !(0.0..=360.0).contains(&deg) {
                return Err(err(format!("--hdg '{val}' out of range 0..=360")));
            }
            fix.heading_mdeg = Some((deg * 1000.0).round() as u32);
        }
        "--hdop" => {
            let h: f64 = val
                .parse()
                .map_err(|_| err(format!("invalid --hdop '{val}'")))?;
            if !h.is_finite() || h < 0.0 {
                return Err(err(format!("invalid --hdop '{val}'")));
            }
            fix.hdop_e2 = Some((h * 100.0).round().min(f64::from(u16::MAX)) as u16);
        }
        "--utc-ms" => {
            fix.utc_ms = Some(
                val.parse()
                    .map_err(|_| err(format!("invalid --utc-ms '{val}'")))?,
            );
        }
        "--nmea" => {
            if fix.nmea_sentences.len() >= MAX_GNSS_NMEA_SENTENCES {
                return Err(err(format!(
                    "too many --nmea sentences (max {MAX_GNSS_NMEA_SENTENCES})"
                )));
            }
            if !is_valid_gnss_nmea_sentence(val) {
                return Err(err(format!(
                    "invalid or bad-checksum NMEA sentence '{val}'"
                )));
            }
            fix.nmea_sentences.push(val.to_owned());
        }
        other => {
            return Err(err(format!("unknown inject gnss option: {other}")));
        }
    }
    Ok(())
}

pub(super) fn parse_inject_gnss(args: &[&str]) -> Result<Vec<HalCommand>, ParseError> {
    if args.is_empty() {
        return Err(err(
            "usage: mzdctl inject gnss <invalid|gps|dgps|dr> [--lat DEG --lon DEG] [--sats N] [--alt-m M] [--speed-kph K] [--hdg DEG] [--hdop H] [--utc-ms MS] [--nmea SENTENCE]",
        ));
    }
    let fix_quality = match args[0].to_ascii_lowercase().as_str() {
        "invalid" | "none" => GnssFixQuality::Invalid,
        "gps" => GnssFixQuality::Gps,
        "dgps" => GnssFixQuality::Dgps,
        "dr" | "dead-reckoning" | "dead_reckoning" => GnssFixQuality::DeadReckoning,
        other => {
            return Err(err(format!(
                "invalid gnss quality '{other}' (expected invalid|gps|dgps|dr)"
            )));
        }
    };
    let mut fix = GnssFixObservation {
        fix_quality,
        ..GnssFixObservation::default()
    };
    let mut i = 1;
    while i < args.len() {
        let flag = args[i];
        if matches!(
            flag,
            "--lat"
                | "--lon"
                | "--sats"
                | "--alt-m"
                | "--speed-kph"
                | "--hdg"
                | "--hdop"
                | "--utc-ms"
                | "--nmea"
        ) {
            let val = args
                .get(i + 1)
                .ok_or_else(|| err(format!("missing {flag} value")))?;
            apply_gnss_option(&mut fix, flag, val)?;
            i += 2;
        } else {
            return Err(err(format!("unknown inject gnss option: {flag}")));
        }
    }
    if fix.lat_e7.is_some() != fix.lon_e7.is_some() {
        return Err(err("--lat and --lon must be specified together"));
    }
    Ok(vec![HalCommand::SimInject(SimInject::GnssFix(fix))])
}

pub(super) fn parse_inject_hd_radio(args: &[&str]) -> Result<Vec<HalCommand>, ParseError> {
    let usage = || {
        err("usage: mzdctl inject hd-radio <unknown|off|analog|acquiring|digital|weak> [channel] [number of channels] [--station|--title|--artist|--album TEXT]...")
    };
    let mut state = HdRadioState {
        on: true,
        ..HdRadioState::default()
    };
    let mut positional = Vec::new();
    let mut args = args.iter();
    while let Some(&arg) = args.next() {
        let text = match arg {
            "--station" => &mut state.station,
            "--title" => &mut state.title,
            "--artist" => &mut state.artist,
            "--album" => &mut state.album,
            other => {
                positional.push(other);
                continue;
            }
        };
        *text = Some(args.next().ok_or_else(usage)?.to_string());
    }
    let number = |at: usize| match positional.get(at) {
        Some(raw) => raw.parse::<u8>().map_err(|_| usage()),
        None => Ok(1),
    };
    let (channel, count) = (number(1)?, number(2)?);
    let is_known = HD_CHANNELS.contains(&channel) && HD_CHANNELS.contains(&count);
    if !is_known || positional.len() > 3 {
        return Err(usage());
    }
    state.status = match positional.first().copied() {
        Some("unknown") => HdRadioStatus::Unknown,
        Some("off") => HdRadioStatus::Off,
        Some("analog") => HdRadioStatus::Analog,
        Some("acquiring") => HdRadioStatus::Acquiring,
        Some("digital") => HdRadioStatus::Digital,
        Some("weak") => HdRadioStatus::Weak,
        _ => return Err(usage()),
    };
    state.channel = channel;
    state.channels = u8::MAX >> (8 - count);
    Ok(vec![HalCommand::SimInject(SimInject::HdRadio(state))])
}

pub(super) fn parse_inject_disc(args: &[&str]) -> Result<Vec<HalCommand>, ParseError> {
    let sim = match args {
        ["insert", "audio"] => SimDisc::Insert(DiscKind::Audio),
        ["insert", "data"] => SimDisc::Insert(DiscKind::Data),
        ["eject"] => SimDisc::Eject,
        ["error", "unreadable"] => SimDisc::Fault(DiscFault::Unreadable),
        ["error", "unsupported"] => SimDisc::Fault(DiscFault::Unsupported),
        ["error", "too-hot"] => SimDisc::Fault(DiscFault::TooHot),
        ["error", "other"] => SimDisc::Fault(DiscFault::Other),
        _ => {
            return Err(err(
                "usage: mzdctl inject disc <insert audio|insert data|eject|error <unreadable|unsupported|too-hot|other>>",
            ))
        }
    };
    Ok(vec![HalCommand::SimInject(SimInject::Disc(sim))])
}

pub(super) fn parse_inject_usb_bundle(args: &[&str]) -> Result<Vec<HalCommand>, ParseError> {
    if args.is_empty() {
        return Err(err(
            "usage: mzdctl inject usb-bundle <insert [name] [--dir PATH] [--sha256 HEX] [--no-install]|remove>",
        ));
    }
    match args[0].to_ascii_lowercase().as_str() {
        "remove" | "eject" | "clear" => {
            if args.len() != 1 {
                return Err(err("usage: mzdctl inject usb-bundle remove"));
            }
            Ok(vec![HalCommand::SimInject(SimInject::UsbBundle(
                UsbBundleInfo::absent(),
            ))])
        }
        "insert" | "add" => {
            let mut name = "Simulated OS".to_owned();
            let mut version = String::new();
            let mut name_set = false;
            let mut bundle_dir = "/run/mzd/usb-bundle/sim".to_owned();
            let mut sha256 =
                "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef".to_owned();
            let mut can_install = true;
            let mut i = 1;
            while i < args.len() {
                match args[i] {
                    "--version" => {
                        let val = args
                            .get(i + 1)
                            .ok_or_else(|| err("missing value for --version"))?;
                        version = (*val).to_owned();
                        i += 2;
                    }
                    "--dir" => {
                        let val = args
                            .get(i + 1)
                            .ok_or_else(|| err("missing value for --dir"))?;
                        bundle_dir = (*val).to_owned();
                        i += 2;
                    }
                    "--sha256" => {
                        let val = args
                            .get(i + 1)
                            .ok_or_else(|| err("missing value for --sha256"))?;
                        sha256 = (*val).to_owned();
                        i += 2;
                    }
                    "--no-install" => {
                        can_install = false;
                        i += 1;
                    }
                    other if other.starts_with("--") => {
                        return Err(err(format!("unknown inject usb-bundle option: {other}")));
                    }
                    val => {
                        if name_set {
                            return Err(err(format!(
                                "unexpected extra argument for inject usb-bundle insert: {val}"
                            )));
                        }
                        name = (*val).to_owned();
                        name_set = true;
                        i += 1;
                    }
                }
            }
            Ok(vec![HalCommand::SimInject(SimInject::UsbBundle(
                UsbBundleInfo {
                    present: true,
                    can_install,
                    has_initramfs: true,
                    schema: 1,
                    kernel_bytes: 4_123_456,
                    initramfs_bytes: 5_123_456,
                    total_bytes: 9_292_590,
                    name,
                    version,
                    board: "mazda-gen1-imx6q".to_owned(),
                    sha256,
                    bundle_dir,
                },
            ))])
        }
        other => Err(err(format!(
            "invalid usb-bundle action '{other}' (expected insert|remove)"
        ))),
    }
}
