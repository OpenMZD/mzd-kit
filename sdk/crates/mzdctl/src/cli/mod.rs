// SPDX-License-Identifier: GPL-3.0-or-later
//! Zero-dependency command-line parser for `mzdctl`.

mod commands;
mod inject;
mod inject_ext;

use commands::{
    parse_backlight_scale, parse_brightness, parse_bt, parse_coex, parse_eq, parse_mute,
    parse_night_trim, parse_seek, parse_theme, parse_tune, parse_usb_update, parse_vol,
    parse_watch,
};
use inject::parse_inject;
use mzd_protocol::{AudioStream, CarKey, HalCommand, VehicleGear};
use std::path::PathBuf;

pub const DEFAULT_TIMEOUT_MS: u64 = 3_000;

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
    Watch {
        hal: bool,
        input: bool,
        count: Option<usize>,
    },
    /// One or more binary HAL commands executed sequentially with ACK verification.
    Commands(Vec<HalCommand>),
}

/// Parse error with concise actionable message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParseError(pub String);

impl std::fmt::Display for ParseError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for ParseError {}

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
  -t, --timeout-ms <MS>     ACK wait timeout in ms (default: 3000)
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
  tune <fm|am> <khz>                  Tune radio frequency (kHz)
  seek <up|down>                      Seek radio station
  bt <pair|cancel|clear|connect <addr>|disconnect <addr>|forget <addr>>
                                      Control Bluetooth pairing/devices
  coex <wifi|bt>                      Set WL1285Q radio coex priority
  reboot-stock                        Request safe reboot to Stock OS
  enter-boot-menu                     Request safe entry into standalone mzd-boot menu
  uninstall                           Request interlock-guarded uninstall to Stock OS
  usb-update [install|try]            Request USB OS install (default) or try-live
  inject <target> [args...]           Simulator injection (0x0F00, mzd-vm / simulator only):
    inject reverse <on|off> [--source gpio|vip|sim]
    inject acc <on|off> [off|acc|run|start]
    inject speed <kph> [--gear park|reverse|neutral|drive|low] [--steer <deg>] [--brake on|off]
    inject battery <mv>
    inject bose <on|off>
    inject dial <commander|volume> <delta>
    inject key <name> [down|up|tap]
    inject touch <down|move|up|cancel> <x> <y> [--slot 0..3]
    inject wake
    inject night <on|off> [dimmer_level]
    inject camera <unknown|no-signal|locked> [ntsc|pal] [on|off]
    inject time <gnss|rtc|vehicle-bus|sim> <utc_ms|invalid> [--offset-min N] [--dst-min N] [--uncertainty-ms N]
    inject gnss <invalid|gps|dgps|dr> [--lat DEG --lon DEG] [--sats N] [--alt-m M] [--speed-kph K] [--hdg DEG] [--hdop H] [--utc-ms MS] [--nmea SENTENCE]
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
        "tune" | "tune-radio" => Ok(Action::Commands(vec![parse_tune(sub)?])),
        "seek" | "seek-radio" => Ok(Action::Commands(vec![parse_seek(sub)?])),
        "bt" => Ok(Action::Commands(vec![parse_bt(sub)?])),
        "coex" | "radio-coex" => Ok(Action::Commands(vec![parse_coex(sub)?])),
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
        "inject" => Ok(Action::Commands(parse_inject(sub)?)),
        other => Err(err(format!("unknown command '{other}' (see --help)"))),
    }
}

pub fn parse_args(args: &[String]) -> Result<ParsedCli, ParseError> {
    let mut run_dir: Option<PathBuf> = None;
    let mut timeout_ms: u64 = DEFAULT_TIMEOUT_MS;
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
                    timeout_ms,
                    json,
                    action: Action::Help,
                });
            }
            "-V" | "--version" => {
                return Ok(ParsedCli {
                    run_dir,
                    timeout_ms,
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
                timeout_ms = ms;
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
    Ok(ParsedCli {
        run_dir,
        timeout_ms,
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
