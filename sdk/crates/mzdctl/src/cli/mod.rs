// SPDX-License-Identifier: GPL-3.0-or-later
//! Zero-dependency command-line parser for `mzdctl`.

mod commands;
mod inject;
mod inject_ext;

use commands::{
    parse_backlight_scale, parse_brightness, parse_bt, parse_coex, parse_disc, parse_eq,
    parse_evict_wifi_sta, parse_hd_radio, parse_media_source, parse_mute, parse_night_trim,
    parse_radio_search, parse_seek, parse_theme, parse_tune, parse_usb_update, parse_vol,
    parse_watch,
};
use inject::parse_inject;
use mzd_protocol::{AudioStream, CarKey, HalCommand, UsbUpdateMode, VehicleGear};
use std::path::PathBuf;

pub const DEFAULT_TIMEOUT_MS: u64 = 3_000;
pub const APPLY_STAGED_DEFAULT_TIMEOUT_MS: u64 = 15_000;

/// Parsed top-level CLI invocation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedCli {
    pub run_dir: Option<PathBuf>,
    pub timeout_ms: u64,
    pub json: bool,
    pub action: Action,
}

/// Top-level `mzdctl` subcommand.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Action {
    Help,
    Version,
    Status,
    Diag,
    BtInfo,
    Watch {
        hal: bool,
        input: bool,
        count: Option<usize>,
    },
    /// One or more binary HAL commands executed sequentially with ACK verification.
    Commands(Vec<HalCommand>),
}

/// Parse error with concise actionable message.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{0}")]
pub struct ParseError(pub String);

pub(super) fn err(msg: impl Into<String>) -> ParseError {
    ParseError(msg.into())
}

pub fn usage_text() -> &'static str {
    "\
mzdctl — zero-bloat CLI for mzd-kit (/run/mzd/*)

USAGE:
  mzdctl [GLOBAL OPTS] <COMMAND> [ARGS...]

GLOBAL OPTIONS:
  -r, --run-dir <DIR>       Override $MZD_RUN_DIR (default: /run/mzd)
  -t, --timeout-ms <MS>     ACK wait timeout in ms (default: 3000; 15000 for apply-staged-update / usb-update staged)
      --json                Emit machine-readable JSON (CLI-side only)
  -h, --help                Show this help text
  -V, --version             Show version

COMMANDS:
  status [--json]                     Read 64 B state.shm snapshot (< 50 ns)
  diag [--json]                       Dump mzdd 64 KiB in-memory flight recorder
  watch [--json] [--hal-only|--input-only] [--count N]
                                      Stream hal.sock and input.sock events
  vol <0..100> [--stream media|nav|voice|call|chime]
                                      Set volume (alias: set-volume)
  mute <on|off>                       Set music mute (alias: set-mute)
  brightness <0..100>                 Set backlight % (alias: set-brightness)
  night-trim <-5..=5>                 Set Stock 74.00.324A night trim step
  backlight-scale <0..100> [ramp_ms]  Transient LVDS PWM scale & ramp (0..=3000 ms;
                                      resets to 100% if zero Guests are connected)
  theme <day|night|auto>              Set night mode (alias: set-night-mode)
  eq <param> <val>                    Set EQ (bass|treble|fade|balance|
                                      speed_volume|centerpoint|audiopilot)
  media-source <guest|tuner|disc|aux> Play Guest media, the FM/AM tuner, the CD drive or AUX
                                      (alias: set-media-source; resets to guest if zero
                                      Guests are connected)
  tune <fm|am> <khz>                  Tune radio frequency (kHz)
  seek <up|down>                      Seek radio station
  radio-search <scan|list|stop>       Play each station for five seconds, or find
                                      the strongest ones
  hd-radio <on|off>                   Use HD Radio on all stations or on none
  hd-radio tune <khz> <1..8>          Tune an HD Radio channel of an FM station
  disc <play|pause|next|previous|forward|rewind|eject>
                                      Control the CD drive (play ends forward/rewind)
  disc repeat <off|track|folder> | disc shuffle <off|folder|disc>
  disc track <n> [listing]            Play a track (of a folder listing on a data disc)
  disc list <playing|root|parent <listing>|folder <listing> <n>>
  bt <info|pair|cancel|clear|connect <addr>|disconnect <addr>|forget <addr>>
                                      Inspect or control Bluetooth adapter/devices (alias: bt-info)
  coex <wifi|bt>                      Set WL1285Q radio coex priority
  evict-wifi-sta <ipv4|all>           Evict local AP wlan0 STA (IPv4 or all non-service)
  reboot-stock                        Request safe reboot to Stock OS
  enter-boot-menu                     Request safe entry into standalone mzd-boot menu
  uninstall                           Request interlock-guarded uninstall to Stock OS
  usb-update [install|try|staged]     Request USB OS install (default), try-live, or staged OTA
  apply-staged-update                 Verify, promote, and apply staged OTA on p4 into Stage 2
  inject <target> [args...]           Simulator injection (0x0F00, mzd-vm / simulator only):
    inject reverse <on|off> [--source gpio|vip|sim]
    inject acc <on|off> [off|acc|run|start]
    inject speed <kph> [--gear park|reverse|neutral|drive|low] [--steer <deg>] [--brake on|off]
    inject battery <mv>
    inject bose <on|off>
    inject audio-output-ready <on|off>
    inject dial <commander|volume> <delta>
    inject key <name> [down|up|tap]
    inject touch <down|move|up|cancel> <x> <y> [--slot 0..3]
    inject wake
    inject night <on|off> [dimmer_level]
    inject camera <unknown|no-signal|locked> [ntsc|pal] [on|off]
    inject time <gnss|rtc|vehicle-bus|sim> <utc_ms|invalid> [--offset-min N] [--dst-min N] [--uncertainty-ms N]
    inject gnss <invalid|gps|dgps|dr> [--lat DEG --lon DEG] [--sats N] [--alt-m M] [--speed-kph K] [--hdg DEG] [--hdop H] [--utc-ms MS] [--nmea SENTENCE]
    inject hd-radio <unknown|off|analog|acquiring|digital|weak> [channel] [number of channels] [--station|--title|--artist|--album TEXT]...
    inject disc <insert audio|insert data|eject|error <unreadable|unsupported|too-hot|other>>
    inject aux <in|out>
    inject usb-bundle <insert [name] [--dir PATH] [--sha256 HEX] [--no-install]|remove>
"
}

fn require_no_args(cmd: &str, sub: &[&str]) -> Result<(), ParseError> {
    if let Some(first) = sub.first() {
        return Err(err(format!("unexpected argument for {cmd}: {first}")));
    }
    Ok(())
}

fn dispatch_subcommand(cmd: &str, sub: &[&str]) -> Result<Action, ParseError> {
    match cmd {
        "help" => Ok(Action::Help),
        "status" => {
            require_no_args("status", sub)?;
            Ok(Action::Status)
        }
        "diag" => {
            require_no_args("diag", sub)?;
            Ok(Action::Diag)
        }
        "bt-info" => {
            require_no_args("bt-info", sub)?;
            Ok(Action::BtInfo)
        }
        "watch" => parse_watch(sub),
        "vol" | "set-volume" => Ok(Action::Commands(vec![parse_vol(sub)?])),
        "mute" | "set-mute" => Ok(Action::Commands(vec![parse_mute(sub)?])),
        "brightness" | "set-brightness" => Ok(Action::Commands(vec![parse_brightness(sub)?])),
        "night-trim" | "set-night-trim" => Ok(Action::Commands(vec![parse_night_trim(sub)?])),
        "backlight-scale" | "set-backlight-scale" => {
            Ok(Action::Commands(vec![parse_backlight_scale(sub)?]))
        }
        "theme" | "set-night-mode" => Ok(Action::Commands(vec![parse_theme(sub)?])),
        "eq" | "set-eq" => Ok(Action::Commands(vec![parse_eq(sub)?])),
        "media-source" | "set-media-source" => Ok(Action::Commands(vec![parse_media_source(sub)?])),
        "radio-search" => Ok(Action::Commands(vec![parse_radio_search(sub)?])),
        "hd-radio" => Ok(Action::Commands(vec![HalCommand::HdRadio(parse_hd_radio(
            sub,
        )?)])),
        "disc" => Ok(Action::Commands(vec![HalCommand::Disc(parse_disc(sub)?)])),
        "tune" | "tune-radio" => Ok(Action::Commands(vec![parse_tune(sub)?])),
        "seek" | "seek-radio" => Ok(Action::Commands(vec![parse_seek(sub)?])),
        "bt" => {
            if sub
                .first()
                .is_some_and(|s| s.eq_ignore_ascii_case("info") || s.eq_ignore_ascii_case("status"))
            {
                require_no_args("bt info", &sub[1..])?;
                Ok(Action::BtInfo)
            } else {
                Ok(Action::Commands(vec![parse_bt(sub)?]))
            }
        }
        "coex" | "radio-coex" => Ok(Action::Commands(vec![parse_coex(sub)?])),
        "evict-wifi-sta" => Ok(Action::Commands(vec![parse_evict_wifi_sta(sub)?])),
        "reboot-stock" => {
            require_no_args("reboot-stock", sub)?;
            Ok(Action::Commands(vec![HalCommand::RebootStock]))
        }
        "enter-boot-menu" => {
            require_no_args("enter-boot-menu", sub)?;
            Ok(Action::Commands(vec![HalCommand::EnterBootMenu]))
        }
        "uninstall" => {
            require_no_args("uninstall", sub)?;
            Ok(Action::Commands(vec![HalCommand::Uninstall]))
        }
        "usb-update" => Ok(Action::Commands(vec![parse_usb_update(sub)?])),
        "apply-staged-update" => {
            require_no_args("apply-staged-update", sub)?;
            Ok(Action::Commands(vec![HalCommand::UsbUpdate {
                mode: UsbUpdateMode::ApplyStaged,
            }]))
        }
        "inject" => Ok(Action::Commands(parse_inject(sub)?)),
        other => Err(err(format!("unknown command '{other}' (see --help)"))),
    }
}

pub fn parse_args(args: &[String]) -> Result<ParsedCli, ParseError> {
    let mut run_dir: Option<PathBuf> = None;
    let mut timeout_ms: Option<u64> = None;
    let mut json = false;
    let mut rest: Vec<&str> = Vec::with_capacity(args.len());

    // First pass: extract global flags wherever they appear, preserving negative numbers as args.
    let mut i = 0;
    while i < args.len() {
        let a = args[i].as_str();
        match a {
            "-h" | "--help" => {
                return Ok(ParsedCli {
                    run_dir,
                    timeout_ms: timeout_ms.unwrap_or(DEFAULT_TIMEOUT_MS),
                    json,
                    action: Action::Help,
                });
            }
            "-V" | "--version" => {
                return Ok(ParsedCli {
                    run_dir,
                    timeout_ms: timeout_ms.unwrap_or(DEFAULT_TIMEOUT_MS),
                    json,
                    action: Action::Version,
                });
            }
            "--json" => {
                json = true;
                i += 1;
            }
            "-r" | "--run-dir" => {
                let val = args
                    .get(i + 1)
                    .ok_or_else(|| err("missing value for --run-dir"))?;
                if val.is_empty() {
                    return Err(err("--run-dir cannot be empty"));
                }
                run_dir = Some(PathBuf::from(val));
                i += 2;
            }
            "-t" | "--timeout-ms" => {
                let val = args
                    .get(i + 1)
                    .ok_or_else(|| err("missing value for --timeout-ms"))?;
                let ms: u64 = val
                    .parse()
                    .map_err(|_| err(format!("invalid --timeout-ms: {val}")))?;
                if ms == 0 || ms > 60_000 {
                    return Err(err("--timeout-ms must be in 1..=60000"));
                }
                timeout_ms = Some(ms);
                i += 2;
            }
            _ => {
                rest.push(a);
                i += 1;
            }
        }
    }

    if rest.is_empty() {
        return Err(err("missing command (run `mzdctl --help`)"));
    }

    let action = dispatch_subcommand(rest[0], &rest[1..])?;
    let default_timeout = match &action {
        Action::Commands(cmds)
            if cmds.iter().any(|c| {
                matches!(
                    c,
                    HalCommand::UsbUpdate {
                        mode: UsbUpdateMode::ApplyStaged
                    }
                )
            }) =>
        {
            APPLY_STAGED_DEFAULT_TIMEOUT_MS
        }
        _ => DEFAULT_TIMEOUT_MS,
    };
    Ok(ParsedCli {
        run_dir,
        timeout_ms: timeout_ms.unwrap_or(default_timeout),
        json,
        action,
    })
}

pub(super) fn parse_touch_slot(s: &str) -> Result<u8, ParseError> {
    let slot: u8 = s
        .parse()
        .map_err(|_| err(format!("invalid touch slot '{s}' (expected 0..=3)")))?;
    if slot > 3 {
        return Err(err(format!("touch slot {slot} out of range (0..=3)")));
    }
    Ok(slot)
}

pub(super) fn parse_audio_stream(s: &str) -> Result<AudioStream, ParseError> {
    match s.to_ascii_lowercase().as_str() {
        "media" => Ok(AudioStream::Media),
        "nav" => Ok(AudioStream::Nav),
        "voice" => Ok(AudioStream::Voice),
        "call" => Ok(AudioStream::Call),
        "chime" => Ok(AudioStream::Chime),
        other => Err(err(format!(
            "invalid stream '{other}' (expected media|nav|voice|call|chime)"
        ))),
    }
}

pub(super) fn parse_bool(s: &str, name: &str) -> Result<bool, ParseError> {
    match s.to_ascii_lowercase().as_str() {
        "on" | "true" | "1" | "yes" => Ok(true),
        "off" | "false" | "0" | "no" => Ok(false),
        other => Err(err(format!(
            "invalid {name} value '{other}' (expected on|off)"
        ))),
    }
}

pub(super) fn parse_gear(s: &str) -> Result<VehicleGear, ParseError> {
    match s.to_ascii_lowercase().as_str() {
        "unknown" => Ok(VehicleGear::Unknown),
        "park" | "p" => Ok(VehicleGear::Park),
        "reverse" | "r" => Ok(VehicleGear::Reverse),
        "neutral" | "n" => Ok(VehicleGear::Neutral),
        "drive" | "d" => Ok(VehicleGear::Drive),
        "low" | "l" => Ok(VehicleGear::Low),
        other => Err(err(format!(
            "invalid gear '{other}' (expected unknown|park|reverse|neutral|drive|low)"
        ))),
    }
}

pub(super) fn parse_car_key(s: &str) -> Result<CarKey, ParseError> {
    let norm = s.to_ascii_lowercase().replace('_', "-");
    match norm.as_str() {
        "nav" => Ok(CarKey::Nav),
        "home" => Ok(CarKey::Home),
        "music" => Ok(CarKey::Music),
        "back" => Ok(CarKey::Back),
        "favorites" | "fav" => Ok(CarKey::Favorites),
        "commander-push" | "push" | "enter" | "select" => Ok(CarKey::CommanderPush),
        "commander-up" | "up" => Ok(CarKey::CommanderUp),
        "commander-down" | "down" => Ok(CarKey::CommanderDown),
        "commander-left" | "left" => Ok(CarKey::CommanderLeft),
        "commander-right" | "right" => Ok(CarKey::CommanderRight),
        "swc-vol-up" | "vol-up" => Ok(CarKey::SwcVolUp),
        "swc-vol-down" | "vol-down" => Ok(CarKey::SwcVolDown),
        "swc-mute" | "mute" => Ok(CarKey::SwcMute),
        "swc-track-next" | "track-next" | "next" => Ok(CarKey::SwcTrackNext),
        "swc-track-prev" | "track-prev" | "prev" => Ok(CarKey::SwcTrackPrev),
        "swc-voice" | "voice" => Ok(CarKey::SwcVoice),
        "swc-call-answer" | "call-answer" | "answer" => Ok(CarKey::SwcCallAnswer),
        "swc-call-hangup" | "call-hangup" | "hangup" => Ok(CarKey::SwcCallHangup),
        other => Err(err(format!("unknown CarKey '{other}'"))),
    }
}

/// Parse non-negative decimal with 0.1 precision into `u16` tenths (e.g. `"54.5"` -> `545`).
pub(super) fn parse_scaled_u16(s: &str, name: &str) -> Result<u16, ParseError> {
    let val: f64 = s
        .parse()
        .map_err(|_| err(format!("invalid {name} value '{s}'")))?;
    if !val.is_finite() || val < 0.0 || val > 6553.5 {
        return Err(err(format!("{name} '{s}' out of range (0.0..=6553.5)")));
    }
    Ok((val * 10.0).round() as u16)
}

/// Parse signed decimal with 0.1 precision into `i16` tenths (e.g. `"-14.5"` -> `-145`).
pub(super) fn parse_scaled_i16(s: &str, name: &str) -> Result<i16, ParseError> {
    let val: f64 = s
        .parse()
        .map_err(|_| err(format!("invalid {name} value '{s}'")))?;
    if !val.is_finite() || !(-3276.8..=3276.7).contains(&val) {
        return Err(err(format!("{name} '{s}' out of range (-3276.8..=3276.7)")));
    }
    Ok((val * 10.0).round() as i16)
}
