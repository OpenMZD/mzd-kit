// SPDX-License-Identifier: GPL-3.0-or-later
//! Standard `mzdctl` subcommand parsers (audio, display, tuner, Bluetooth, lifecycle).

use super::{err, parse_audio_stream, parse_bool, Action, ParseError};
use mzd_protocol::{
    AudioEqParam, AudioStream, HalCommand, NightModePolicy, RadioBand, UsbUpdateMode,
};
use mzd_protocol::{
    DiscCommand, DiscRepeat, DiscShuffle, HdRadioCommand, MediaSource, RadioSearchCommand,
};

pub(super) fn parse_watch(args: &[&str]) -> Result<Action, ParseError> {
    let mut hal = true;
    let mut input = true;
    let mut hal_only = false;
    let mut input_only = false;
    let mut count: Option<usize> = None;
    let mut i = 0;
    while i < args.len() {
        match args[i] {
            "--hal-only" => {
                hal_only = true;
                i += 1;
            }
            "--input-only" => {
                input_only = true;
                i += 1;
            }
            "--count" | "-n" => {
                let val = args
                    .get(i + 1)
                    .ok_or_else(|| err("missing value for --count"))?;
                let n: usize = val
                    .parse()
                    .map_err(|_| err(format!("invalid --count: {val}")))?;
                if n == 0 {
                    return Err(err("--count must be >= 1"));
                }
                count = Some(n);
                i += 2;
            }
            other => return Err(err(format!("unknown watch option: {other}"))),
        }
    }
    if hal_only && input_only {
        return Err(err("--hal-only and --input-only are mutually exclusive"));
    }
    if hal_only {
        input = false;
    } else if input_only {
        hal = false;
    }
    Ok(Action::Watch { hal, input, count })
}

pub(super) fn parse_vol(args: &[&str]) -> Result<HalCommand, ParseError> {
    let mut level: Option<u8> = None;
    let mut stream: Option<AudioStream> = None;
    let mut i = 0;
    while i < args.len() {
        match args[i] {
            "--stream" | "-s" => {
                let val = args
                    .get(i + 1)
                    .ok_or_else(|| err("missing value for --stream"))?;
                stream = Some(parse_audio_stream(val)?);
                i += 2;
            }
            other if other.starts_with("--") => {
                return Err(err(format!("unknown vol option: {other}")));
            }
            val => {
                if level.is_some() {
                    return Err(err(format!("unexpected extra argument for vol: {val}")));
                }
                let n: u8 = val
                    .parse()
                    .map_err(|_| err(format!("invalid volume '{val}' (expected 0..=100)")))?;
                if n > 100 {
                    return Err(err(format!("volume {n} out of range (0..=100)")));
                }
                level = Some(n);
                i += 1;
            }
        }
    }
    let level = level.ok_or_else(|| err("usage: mzdctl vol <0..100> [--stream media|nav|call]"))?;
    Ok(HalCommand::SetVolume { level, stream })
}

pub(super) fn parse_mute(args: &[&str]) -> Result<HalCommand, ParseError> {
    if args.len() != 1 {
        return Err(err("usage: mzdctl mute <on|off>"));
    }
    Ok(HalCommand::SetMute {
        muted: parse_bool(args[0], "mute")?,
    })
}

pub(super) fn parse_brightness(args: &[&str]) -> Result<HalCommand, ParseError> {
    if args.len() != 1 {
        return Err(err("usage: mzdctl brightness <0..100>"));
    }
    let percent: u8 = args[0].parse().map_err(|_| {
        err(format!(
            "invalid brightness '{}' (expected 0..=100)",
            args[0]
        ))
    })?;
    if percent > 100 {
        return Err(err(format!("brightness {percent} out of range (0..=100)")));
    }
    Ok(HalCommand::SetBrightness { percent })
}

pub(super) fn parse_night_trim(args: &[&str]) -> Result<HalCommand, ParseError> {
    if args.len() != 1 {
        return Err(err("usage: mzdctl night-trim <-5..=5>"));
    }
    let step: i8 = args[0].parse().map_err(|_| {
        err(format!(
            "invalid night-trim step '{}' (expected -5..=5)",
            args[0]
        ))
    })?;
    if !(-5..=5).contains(&step) {
        return Err(err(format!("night-trim step {step} out of range (-5..=5)")));
    }
    Ok(HalCommand::SetNightTrimStep { step })
}

pub(super) fn parse_backlight_scale(args: &[&str]) -> Result<HalCommand, ParseError> {
    if args.is_empty() || args.len() > 2 {
        return Err(err("usage: mzdctl backlight-scale <0..100> [ramp_ms]"));
    }
    let scale_pct: u8 = args[0].parse().map_err(|_| {
        err(format!(
            "invalid backlight-scale '{}' (expected 0..=100)",
            args[0]
        ))
    })?;
    if scale_pct > 100 {
        return Err(err(format!(
            "backlight-scale {scale_pct} out of range (0..=100)"
        )));
    }
    let ramp_ms: u16 = if args.len() == 2 {
        let parsed: u16 = args[1].parse().map_err(|_| {
            err(format!(
                "invalid ramp_ms '{}' (expected 0..={})",
                args[1],
                mzd_protocol::BACKLIGHT_SCALE_MAX_RAMP_MS
            ))
        })?;
        if parsed > mzd_protocol::BACKLIGHT_SCALE_MAX_RAMP_MS {
            return Err(err(format!(
                "ramp_ms {parsed} out of range (0..={})",
                mzd_protocol::BACKLIGHT_SCALE_MAX_RAMP_MS
            )));
        }
        parsed
    } else {
        0
    };
    Ok(HalCommand::SetBacklightScale { scale_pct, ramp_ms })
}

pub(super) fn parse_coex(args: &[&str]) -> Result<HalCommand, ParseError> {
    if args.len() != 1 {
        return Err(err("usage: mzdctl coex <wifi|bt>"));
    }
    let wifi_priority = match args[0].to_ascii_lowercase().as_str() {
        "wifi" | "0" => true,
        "bt" | "coex" | "1" => false,
        other => {
            return Err(err(format!(
                "invalid coex mode '{other}' (expected wifi|bt)"
            )));
        }
    };
    Ok(HalCommand::SetRadioCoex { wifi_priority })
}

pub(super) fn parse_evict_wifi_sta(args: &[&str]) -> Result<HalCommand, ParseError> {
    if args.len() != 1 {
        return Err(err("usage: mzdctl evict-wifi-sta <ipv4|all>"));
    }
    let ipv4 = if args[0].eq_ignore_ascii_case("all") {
        [0, 0, 0, 0]
    } else {
        args[0]
            .parse::<std::net::Ipv4Addr>()
            .map(|ip| ip.octets())
            .map_err(|_| {
                err(format!(
                    "invalid evict-wifi-sta target '{}' (expected IPv4 or all)",
                    args[0]
                ))
            })?
    };
    Ok(HalCommand::EvictWifiSta { ipv4 })
}

pub(super) fn parse_theme(args: &[&str]) -> Result<HalCommand, ParseError> {
    if args.len() != 1 {
        return Err(err("usage: mzdctl theme <day|night|auto>"));
    }
    let mode = match args[0].to_ascii_lowercase().as_str() {
        "auto" => NightModePolicy::Auto,
        "day" => NightModePolicy::Day,
        "night" => NightModePolicy::Night,
        other => {
            return Err(err(format!(
                "invalid theme '{other}' (expected day|night|auto)"
            )));
        }
    };
    Ok(HalCommand::SetNightMode { mode })
}

pub(super) fn parse_eq(args: &[&str]) -> Result<HalCommand, ParseError> {
    if args.len() != 2 {
        return Err(err("usage: mzdctl eq <param> <val>"));
    }
    let (param, min, max) = match args[0].to_ascii_lowercase().as_str() {
        "bass" => (AudioEqParam::Bass, -6i8, 6i8),
        "treble" => (AudioEqParam::Treble, -6, 6),
        "fade" => (AudioEqParam::Fade, -8, 8),
        "balance" | "bal" => (AudioEqParam::Balance, -8, 8),
        "speed_volume" | "speed-volume" | "alc" => (AudioEqParam::SpeedVolume, 0, 7),
        "centerpoint" => (AudioEqParam::Centerpoint, 0, 1),
        "audiopilot" => (AudioEqParam::Audiopilot, 0, 1),
        other => {
            return Err(err(format!(
                "unknown eq param '{other}' (expected bass|treble|fade|balance|speed_volume|centerpoint|audiopilot)"
            )));
        }
    };
    let value: i8 = args[1].parse().map_err(|_| {
        err(format!(
            "invalid eq value '{}' (expected integer {min}..={max})",
            args[1]
        ))
    })?;
    if value < min || value > max {
        return Err(err(format!(
            "eq {} value {value} out of range ({min}..={max})",
            args[0]
        )));
    }
    Ok(HalCommand::SetEq { param, value })
}

pub(super) fn parse_media_source(args: &[&str]) -> Result<HalCommand, ParseError> {
    if args.len() != 1 {
        return Err(err("usage: mzdctl media-source <guest|tuner|disc|aux>"));
    }
    let source = match args[0].to_ascii_lowercase().as_str() {
        "guest" => MediaSource::Guest,
        "tuner" => MediaSource::Tuner,
        "disc" => MediaSource::Disc,
        "aux" => MediaSource::Aux,
        other => {
            return Err(err(format!(
                "invalid media source '{other}' (expected guest|tuner|disc|aux)"
            )))
        }
    };
    Ok(HalCommand::SetMediaSource { source })
}

pub(super) fn parse_tune(args: &[&str]) -> Result<HalCommand, ParseError> {
    if args.len() != 2 {
        return Err(err("usage: mzdctl tune <fm|am> <khz>"));
    }
    let band = match args[0].to_ascii_lowercase().as_str() {
        "fm" => RadioBand::Fm,
        "am" => RadioBand::Am,
        other => {
            return Err(err(format!(
                "invalid radio band '{other}' (expected fm|am)"
            )));
        }
    };
    let freq_khz: u32 = args[1]
        .parse()
        .map_err(|_| err(format!("invalid frequency '{}' (expected kHz)", args[1])))?;
    if freq_khz == 0 {
        return Err(err("frequency must be > 0 kHz"));
    }
    Ok(HalCommand::TuneRadio { band, freq_khz })
}

pub(super) fn parse_seek(args: &[&str]) -> Result<HalCommand, ParseError> {
    if args.len() != 1 {
        return Err(err("usage: mzdctl seek <up|down>"));
    }
    let up = match args[0].to_ascii_lowercase().as_str() {
        "up" => true,
        "down" => false,
        other => {
            return Err(err(format!(
                "invalid seek direction '{other}' (expected up|down)"
            )));
        }
    };
    Ok(HalCommand::SeekRadio { up })
}

pub(super) fn parse_radio_search(args: &[&str]) -> Result<HalCommand, ParseError> {
    Ok(HalCommand::RadioSearch(match args {
        ["scan"] => RadioSearchCommand::Scan,
        ["list"] => RadioSearchCommand::List,
        ["stop"] => RadioSearchCommand::Stop,
        _ => return Err(err("usage: mzdctl radio-search <scan|list|stop>")),
    }))
}

pub(super) fn parse_hd_radio(args: &[&str]) -> Result<HdRadioCommand, ParseError> {
    let usage = || err("usage: mzdctl hd-radio <on|off|tune <khz> <1..8>>");
    match args {
        ["on"] => Ok(HdRadioCommand::SetOn(true)),
        ["off"] => Ok(HdRadioCommand::SetOn(false)),
        ["tune", freq_khz, channel] => Ok(HdRadioCommand::Tune {
            freq_khz: freq_khz.parse().map_err(|_| usage())?,
            channel: channel.parse().map_err(|_| usage())?,
        }),
        _ => Err(usage()),
    }
}

pub(super) fn parse_disc(args: &[&str]) -> Result<DiscCommand, ParseError> {
    fn num<T: std::str::FromStr>(raw: &str) -> Result<T, ParseError> {
        raw.parse()
            .map_err(|_| err(format!("invalid disc number '{raw}'")))
    }
    Ok(match args {
        ["play"] => DiscCommand::Play,
        ["pause"] => DiscCommand::Pause,
        ["next"] => DiscCommand::Next,
        ["previous"] => DiscCommand::Previous,
        ["forward"] => DiscCommand::FastForward,
        ["rewind"] => DiscCommand::Rewind,
        ["eject"] => DiscCommand::Eject,
        ["repeat", "off"] => DiscCommand::SetRepeat(DiscRepeat::Off),
        ["repeat", "track"] => DiscCommand::SetRepeat(DiscRepeat::Track),
        ["repeat", "folder"] => DiscCommand::SetRepeat(DiscRepeat::Folder),
        ["shuffle", "off"] => DiscCommand::SetShuffle(DiscShuffle::Off),
        ["shuffle", "folder"] => DiscCommand::SetShuffle(DiscShuffle::Folder),
        ["shuffle", "disc"] => DiscCommand::SetShuffle(DiscShuffle::Disc),
        ["track", track] => DiscCommand::PlayTrack {
            list: 0,
            track: num(track)?,
        },
        ["track", track, list] => DiscCommand::PlayTrack {
            list: num(list)?,
            track: num(track)?,
        },
        ["list", "playing"] => DiscCommand::ListPlaying,
        ["list", "root"] => DiscCommand::ListRoot,
        ["list", "parent", list] => DiscCommand::ListParent { list: num(list)? },
        ["list", "folder", list, folder] => DiscCommand::ListFolder {
            list: num(list)?,
            folder: num(folder)?,
        },
        _ => {
            return Err(err(
                "usage: mzdctl disc <play|pause|next|previous|forward|rewind|eject|repeat|shuffle|track|list> ...",
            ))
        }
    })
}

pub(super) fn parse_bt(args: &[&str]) -> Result<HalCommand, ParseError> {
    if args.is_empty() {
        return Err(err(
            "usage: mzdctl bt <info|pair|cancel|clear|connect <addr>|disconnect <addr>|forget <addr>>",
        ));
    }
    match args[0].to_ascii_lowercase().as_str() {
        "pair" => {
            if args.len() != 1 {
                return Err(err("usage: mzdctl bt pair"));
            }
            Ok(HalCommand::BtStartPairing)
        }
        "cancel" => {
            if args.len() != 1 {
                return Err(err("usage: mzdctl bt cancel"));
            }
            Ok(HalCommand::BtCancelPairing)
        }
        "clear" => {
            if args.len() != 1 {
                return Err(err("usage: mzdctl bt clear"));
            }
            Ok(HalCommand::BtClearAll)
        }
        "connect" => Ok(HalCommand::BtConnect {
            address: require_bt_addr(args, "connect")?,
        }),
        "disconnect" => Ok(HalCommand::BtDisconnect {
            address: require_bt_addr(args, "disconnect")?,
        }),
        "forget" => Ok(HalCommand::BtForget {
            address: require_bt_addr(args, "forget")?,
        }),
        other => Err(err(format!(
            "unknown bt subcommand '{other}' (expected info|pair|cancel|clear|connect|disconnect|forget)"
        ))),
    }
}

fn require_bt_addr(args: &[&str], sub: &str) -> Result<String, ParseError> {
    if args.len() != 2 || args[1].is_empty() {
        return Err(err(format!("usage: mzdctl bt {sub} <AA:BB:CC:DD:EE:FF>")));
    }
    let addr = args[1];
    let bytes = addr.as_bytes();
    let valid = bytes.len() == 17
        && bytes.iter().enumerate().all(|(idx, b)| {
            if idx % 3 == 2 {
                *b == b':'
            } else {
                b.is_ascii_hexdigit()
            }
        });
    if !valid {
        return Err(err(format!(
            "invalid Bluetooth address '{addr}' (expected AA:BB:CC:DD:EE:FF)"
        )));
    }
    Ok(addr.to_ascii_uppercase())
}

pub(super) fn parse_usb_update(args: &[&str]) -> Result<HalCommand, ParseError> {
    if args.is_empty() {
        return Ok(HalCommand::UsbUpdate {
            mode: UsbUpdateMode::Install,
        });
    }
    if args.len() != 1 {
        return Err(err("usage: mzdctl usb-update [install|try|staged]"));
    }
    let mode = match args[0].to_ascii_lowercase().as_str() {
        "install" => UsbUpdateMode::Install,
        "try" | "live" | "try-live" => UsbUpdateMode::Try,
        "staged" | "apply-staged" | "apply-staged-update" => UsbUpdateMode::ApplyStaged,
        other => {
            return Err(err(format!(
                "invalid usb-update mode '{other}' (expected install|try|staged)"
            )));
        }
    };
    Ok(HalCommand::UsbUpdate { mode })
}
