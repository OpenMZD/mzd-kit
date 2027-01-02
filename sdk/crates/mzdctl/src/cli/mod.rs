// SPDX-License-Identifier: GPL-3.0-or-later
//! Zero-dependency command-line parser for `mzdctl`.

mod commands;

use commands::{
    parse_backlight_scale, parse_brightness, parse_bt, parse_coex, parse_eq, parse_evict_wifi_sta,
    parse_mute, parse_night_trim, parse_seek, parse_theme, parse_tune, parse_usb_update, parse_vol,
    parse_watch,
};
use mzd_protocol::{AudioStream, HalCommand, UsbUpdateMode};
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
    /// Binary HAL command executed with ACK verification.
    Command(HalCommand),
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
  tune <fm|am> <khz>                  Tune radio frequency (kHz)
  seek <up|down>                      Seek radio station
  bt <info|pair|cancel|clear|connect <addr>|disconnect <addr>|forget <addr>>
                                      Inspect or control Bluetooth adapter/devices (alias: bt-info)
  coex <wifi|bt>                      Set WL1285Q radio coex priority
  evict-wifi-sta <ipv4|all>           Evict local AP wlan0 STA (IPv4 or all non-service)
  reboot-stock                        Request safe reboot to Stock OS
  enter-boot-menu                     Request safe entry into standalone mzd-boot menu
  uninstall                           Request interlock-guarded uninstall to Stock OS
  usb-update [install|try|staged]     Request USB OS install (default), try-live, or staged OTA
  apply-staged-update                 Verify, promote, and apply staged OTA on p4 into Stage 2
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
        "vol" | "set-volume" => Ok(Action::Command(parse_vol(sub)?)),
        "mute" | "set-mute" => Ok(Action::Command(parse_mute(sub)?)),
        "brightness" | "set-brightness" => Ok(Action::Command(parse_brightness(sub)?)),
        "night-trim" | "set-night-trim" => Ok(Action::Command(parse_night_trim(sub)?)),
        "backlight-scale" | "set-backlight-scale" => {
            Ok(Action::Command(parse_backlight_scale(sub)?))
        }
        "theme" | "set-night-mode" => Ok(Action::Command(parse_theme(sub)?)),
        "eq" | "set-eq" => Ok(Action::Command(parse_eq(sub)?)),
        "tune" | "tune-radio" => Ok(Action::Command(parse_tune(sub)?)),
        "seek" | "seek-radio" => Ok(Action::Command(parse_seek(sub)?)),
        "bt" => {
            if sub
                .first()
                .is_some_and(|s| s.eq_ignore_ascii_case("info") || s.eq_ignore_ascii_case("status"))
            {
                require_no_args("bt info", &sub[1..])?;
                Ok(Action::BtInfo)
            } else {
                Ok(Action::Command(parse_bt(sub)?))
            }
        }
        "coex" | "radio-coex" => Ok(Action::Command(parse_coex(sub)?)),
        "evict-wifi-sta" => Ok(Action::Command(parse_evict_wifi_sta(sub)?)),
        "reboot-stock" => {
            require_no_args("reboot-stock", sub)?;
            Ok(Action::Command(HalCommand::RebootStock))
        }
        "enter-boot-menu" => {
            require_no_args("enter-boot-menu", sub)?;
            Ok(Action::Command(HalCommand::EnterBootMenu))
        }
        "uninstall" => {
            require_no_args("uninstall", sub)?;
            Ok(Action::Command(HalCommand::Uninstall))
        }
        "usb-update" => Ok(Action::Command(parse_usb_update(sub)?)),
        "apply-staged-update" => {
            require_no_args("apply-staged-update", sub)?;
            Ok(Action::Command(HalCommand::UsbUpdate {
                mode: UsbUpdateMode::ApplyStaged,
            }))
        }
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
        Action::Command(HalCommand::UsbUpdate {
            mode: UsbUpdateMode::ApplyStaged,
        }) => APPLY_STAGED_DEFAULT_TIMEOUT_MS,
        _ => DEFAULT_TIMEOUT_MS,
    };
    Ok(ParsedCli {
        run_dir,
        timeout_ms: timeout_ms.unwrap_or(default_timeout),
        json,
        action,
    })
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
