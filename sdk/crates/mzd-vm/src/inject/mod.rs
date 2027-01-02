// SPDX-License-Identifier: GPL-3.0-or-later
//! Human-ergonomic virtual CMU event injection (`0x0F00` `CmdSimInject` binary C-ABI).
//!
//! Uses canonical `mzd-protocol` types (`CarKey`, `InputPhase`, `RotaryId`, `SimInject`,
//! `HalClient`) so every injected frame matches `sdk/include/mzd.h` and `mzdd-core` bit-for-bit.
#![forbid(unsafe_code)]

mod body_safety;
mod core;
mod extended;
mod powertrain;
mod runner;

#[cfg(test)]
mod tests;

use mzd_protocol::{DiscFault, DiscKind, HD_CHANNELS, HdRadioState, HdRadioStatus, SimDisc};

pub use runner::{
    ScriptRunSummary, format_vm_ok_line, run_actions, run_actions_cancelable,
    run_actions_cancelable_summary, send_action, wait_for_guest_ready, wait_for_guest_ready_until,
};

use mzd_protocol::{CarKey, HalCommand, MzdInputEvent, SimInject};
use std::path::PathBuf;

/// Default timeout (`10 s`) for script `wait-ready` when no explicit `timeout_ms` is given.
pub const DEFAULT_WAIT_READY_TIMEOUT_MS: u64 = 10_000;

/// Single-source-of-truth specification for one `mzd-vm inject` / `--script` DSL command.
///
/// Consumed directly by `mzd-vm --help` and `xtask docs` (`docs/BUILD_AN_OS.md`) so the CLI
/// help output, parser, and documentation stay mechanically synchronized.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ScriptCommandDoc {
    pub command: &'static str,
    pub syntax: &'static str,
    pub summary: &'static str,
}

/// Complete `mzd-vm inject` / `--script` command reference (single source of truth).
pub const SCRIPT_COMMANDS: &[ScriptCommandDoc] = &[
    ScriptCommandDoc {
        command: "wait-ready",
        syntax: "wait-ready [timeout_ms]",
        summary: "Wait for Guest CmdGuestReady / healthy (default 10000 ms)",
    },
    ScriptCommandDoc {
        command: "reverse",
        syntax: "reverse <on|off> [gpio|vip|sim|both]",
        summary: "Toggle FMVSS 111 Reverse signal & trigger DRM failover",
    },
    ScriptCommandDoc {
        command: "acc",
        syntax: "acc <on|off> [off|acc|run|on|start]",
        summary: "Set ACC power rail and ignition state (ACC off triggers EvtShutdownRequested)",
    },
    ScriptCommandDoc {
        command: "door-wake",
        syntax: "door-wake",
        summary: "Emit Door-Open Stealth Pre-Wake (EvtDoorUnlockWake)",
    },
    ScriptCommandDoc {
        command: "battery",
        syntax: "battery <millivolts>",
        summary: "Inject 12 V automotive battery voltage (0..=20000 mV)",
    },
    ScriptCommandDoc {
        command: "vehicle",
        syntax: "vehicle <kph> <steer_deg> <park|reverse|neutral|drive|low> [brake_on|brake_off]",
        summary: "Inject vehicle speed, steering angle, gear, and parking brake",
    },
    ScriptCommandDoc {
        command: "powertrain",
        syntax: "powertrain [--rpm N] [--speed KPH] [--pedal N] [--coolant C] [--baro KPA] [--odo KM] [--ambient C] [--batt-mv MV] [--fuel N] [--torque N] [--epas N] [--reset]",
        summary: "Merge (or --reset) EvtPowertrain fields (RPM, PCM speed, temps, odometer)",
    },
    ScriptCommandDoc {
        command: "night",
        syntax: "night <on|off> [dimmer_0_100]",
        summary: "Set CAN illumination night mode and dimmer level (0..=100)",
    },
    ScriptCommandDoc {
        command: "dial",
        syntax: "dial <commander|volume> <delta>",
        summary: "Rotate Commander or Volume dial by signed detent delta",
    },
    ScriptCommandDoc {
        command: "button",
        syntax: "button <key> [down|up|tap]",
        summary: "Press/release/tap a CarKey (nav|home|music|back|fav|select|up|down|left|right|swc-vol-up|swc-vol-down|swc-mute|swc-next|swc-prev|swc-voice|swc-answer|swc-hangup)",
    },
    ScriptCommandDoc {
        command: "touch",
        syntax: "touch <down|move|up|cancel> <x> <y> [slot]",
        summary: "Inject 800x480 touchscreen event (slot 0..=3)",
    },
    ScriptCommandDoc {
        command: "bose",
        syntax: "bose <on|off>",
        summary: "Switch Bose vs Standard amp profile (re-broadcasts HalHello + EvtAudio)",
    },
    ScriptCommandDoc {
        command: "audio-output-ready",
        syntax: "audio-output-ready <on|off>",
        summary: "Simulate physical TAU audio sink presence (off = no-TAU bench CMU, on = car TAU)",
    },
    ScriptCommandDoc {
        command: "camera",
        syntax: "camera <unknown|no-signal|locked> [ntsc|pal]",
        summary: "Set backup camera decoder lock state & video standard",
    },
    ScriptCommandDoc {
        command: "tuner",
        syntax: "tuner <fm|am> <freq_khz> [station]",
        summary: "Inject FM/AM tuner frequency and optional RDS PS station name",
    },
    ScriptCommandDoc {
        command: "hd-radio",
        syntax: "hd-radio <unknown|off|analog|acquiring|digital|weak> [channel] [number_of_channels] [title...]",
        summary: "Let the tuner report this about HD Radio until the next station is tuned",
    },
    ScriptCommandDoc {
        command: "disc",
        syntax: "disc <insert <audio|data>|eject|error <unreadable|unsupported|too-hot|other>>",
        summary: "Put a disc with invented names into the CD drive, push it out, or let the drive fail",
    },
    ScriptCommandDoc {
        command: "aux",
        syntax: "aux <in|out>",
        summary: "Plug something into the AUX jack, or pull it out",
    },
    ScriptCommandDoc {
        command: "time",
        syntax: "time <gnss|rtc|vehicle-bus|sim> <utc_ms|invalid> [utc_off_min] [dst_min] [unc_ms]",
        summary: "Inject a normalized EvtTimeObservation sample",
    },
    ScriptCommandDoc {
        command: "vehicle-clock",
        syntax: "vehicle-clock [--grt-ds N] [--ig-timer N] [--power-mode N] [--mono-ms N] [--reset]",
        summary: "Merge (or --reset) BCM GlobalRealTime / IG-on timer EvtVehicleClock (0x0025) fields",
    },
    ScriptCommandDoc {
        command: "eco",
        syntax: "eco [--bars 0..6] [--regen-bar 0..10] [--cap-to-elec on|off] [--avg-fuel RAW] [--dist-unit km|mi|1|2] [--fuel-unit l100km|kml|1|2] [--soc 0..100] [--regen-ctl 0..2] [--regen-w W] [--load-w W] [--regen-type N] [--fuel-type N] [--ctl-start|--dir-rly|--forced-term|--rstrt-swtch|--capa-dchrg on|off] [--out-u N] [--over-u N] [--reset]",
        summary: "Merge (or --reset) i-ELOOP / Fuel Economy / DC-DC EvtEnergyEconomy fields",
    },
    ScriptCommandDoc {
        command: "maintenance",
        syntax: "maintenance [--oil-life 0..100|sna] [--oil-warn on|off] [--oil-active on|off] [--oil-reset-echo on|off] [--oil-level N] [--oil-level-warn on|off] [--wrench on|off] [--fuel-type N] [--ols-variant N] [--reset]",
        summary: "Merge (or --reset) oil-life & wrench EvtMaintenance fields",
    },
    ScriptCommandDoc {
        command: "keyless",
        syntax: "keyless [--driver 0..5|unknown] [--tx-no N] [--door-lock N] [--key-green|--key-batt-low|--key-not-found on|off] [--reset]",
        summary: "Merge per VIP source group (0x0105 / 0x0176; or --reset) EvtKeylessAndDriver fields (pass co-grouped flags in one command)",
    },
    ScriptCommandDoc {
        command: "body",
        syntax: "body [--door-drv|--door-psngr|--door-rl|--door-rr|--turn-left|--turn-right|--hazard|--high-beam|--front-fog|--rear-fog|--park-lamps|--brake-lamp|--rear-wiper on|off] [--headlight-mode N] [--front-wiper N] [--washer-fluid N] [--brake-fluid N] [--oil-press-warn N] [--reset]",
        summary: "Merge per VIP source group (0x0122 doors / 0x0101 lights+wipers / 0x0120 stop+hazard / 0x0162 FBCM; or --reset) EvtBodyLightingWipers fields (pass co-grouped flags in one command)",
    },
    ScriptCommandDoc {
        command: "safety",
        syntax: "safety [--belt-drv|--belt-psngr|--airbag-warn|--bsm-off|--rcta-off|--rcta-left|--rcta-right|--tpms-buzz on|off] [--bsm-left N] [--bsm-right N] [--bsm-status N] [--rcta-status N] [--tpms-lamp N] [--tpms-disp N] [--reset]",
        summary: "Merge per VIP source group (0x010D RCM / 0x0110 BSM+RCTA / 0x0120 TPMS; or --reset) EvtSafetyAndAdas fields (pass co-grouped flags in one command)",
    },
    ScriptCommandDoc {
        command: "capabilities",
        syntax: "capabilities [--bose|--bsm|--ieloop|--bisg|--hud-active|--psm|--mrcc|--fsc-lka|--auto-light-off|--carplay-oem|--aa-oem|--top-view|--rear-wide|--driver-id-ui|--lhd on|off] [--hud-type N] [--tire-mm N] [--brand N] [--vehicle-type N] [--body-style N] [--fuel-cap N] [--gearbox N] [--dest N] [--drive N] [--reset]",
        summary: "Merge per GCC/HEC block (0x0123 / 0x0134 / 0x0101; or --reset) EvtVehicleCapabilities (0x0018) fields",
    },
    ScriptCommandDoc {
        command: "parking",
        syntax: "parking [--active|--error|--disp-req on|off] [--sys-var N] [--zones FL,FC,FR,RL,RC,RR] [--cam-view N] [--view-sys N] [--reset]",
        summary: "Merge per source group (0x0114 sonar / 0x0102 view; or --reset) EvtParkingSensors (0x001C) fields",
    },
    ScriptCommandDoc {
        command: "dynamics",
        syntax: "dynamics [--yaw DEG_S] [--long-accel M_S2] [--lat-accel M_S2] [--brake-kpa KPA] [--reset]",
        summary: "Merge calibrated IMU/brake EvtVehicleDynamics (0x001D) sensors (or --reset)",
    },
    ScriptCommandDoc {
        command: "hud-status",
        syntax: "hud-status [--equipped on|off] [--active on|off] [--type none|mono|color|j78|0..3] [--owner none|native|carplay|guest|0..2] [--tsr-mode N] [--tsr-status N] [--reset]",
        summary: "Merge (or --reset) Active Driving Display & TSR EvtHudStatus (0x0020) fields",
    },
    ScriptCommandDoc {
        command: "warnings",
        syntax: "warnings [--mil|--glowplug|--battery|--fuel-cap|--oil-pressure|--fuel-filter|--oil-dtr|--dpf|--sediment|--oil-level|--etc|--after-run-cool|--global-config|--oil-psol|--brake-sw|--bms|--regen-brk|--coolant-high|--freeze|--low-fuel|--tpms|--awd|--epb-red|--epb-fault|--bonnet|--evp|--runflat|--oil-level-pt|--over-rev on|off] [--coolant-raw N] [--tpms-raw N] [--epb-raw N] [--clear] [--reset]",
        summary: "Merge per VIP source (0x0157 / 0x0106 / 0x0143 / 0x0102 / 0x0158; or --clear / --reset) EvtVehicleWarnings (0x0022) telltales",
    },
    ScriptCommandDoc {
        command: "bt-ssp",
        syntax: "bt-ssp <clear | <address> <passkey> [name...]>",
        summary: "Emit EvtBtSspRequest pairing prompt or clear with EvtBtSspCleared",
    },
    ScriptCommandDoc {
        command: "bt-device",
        syntax: "bt-device <clear | <address> <name...> [connected|connecting|paired]>",
        summary: "Replace simulated Bluetooth paired-device list (supports multi-word/quoted names) and emit EvtBluetooth",
    },
    ScriptCommandDoc {
        command: "usb-bundle",
        syntax: "usb-bundle <insert [name] [--version V] [--dir PATH] [--sha256 HEX] [--no-install] | remove>",
        summary: "Simulate inserting or removing a verified USB OS bundle",
    },
    ScriptCommandDoc {
        command: "screenshot",
        syntax: "screenshot <FILE.png>",
        summary: "Capture current 800x480 framebuffer (display.shm / camera.shm) to PNG",
    },
    ScriptCommandDoc {
        command: "sleep",
        syntax: "sleep <ms>",
        summary: "Pause script execution for <ms> milliseconds",
    },
];

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SimAction {
    Inject(SimInject),
    ButtonTap(CarKey),
    SleepMs(u64),
    Screenshot(PathBuf),
    WaitReady { timeout_ms: u64 },
}

impl SimAction {
    /// Expand this action into one or more canonical [`HalCommand::SimInject`] commands.
    pub fn to_commands(&self) -> Vec<HalCommand> {
        match self {
            SimAction::Inject(inj) => vec![HalCommand::SimInject(inj.clone())],
            SimAction::ButtonTap(key) => vec![
                HalCommand::SimInject(SimInject::Input(MzdInputEvent::button(0, *key, true, 0))),
                HalCommand::SimInject(SimInject::Input(MzdInputEvent::button(0, *key, false, 0))),
            ],
            SimAction::SleepMs(_) | SimAction::Screenshot(_) | SimAction::WaitReady { .. } => {
                Vec::new()
            }
        }
    }
}

/// Parse one command tokenized by whitespace (from CLI args, REPL line, or scenario script).
pub fn parse_command(tokens: &[&str]) -> Result<SimAction, String> {
    let Some(&cmd) = tokens.first() else {
        return Err("empty inject command".to_string());
    };
    let args = &tokens[1..];
    match cmd {
        "reverse" => core::parse_reverse(args),
        "acc" => core::parse_acc(args),
        "door-wake" | "door_wake" => Ok(SimAction::Inject(SimInject::DoorUnlockWake)),
        "battery" => core::parse_battery(args),
        "vehicle" => core::parse_vehicle(args),
        "night" => core::parse_night(args),
        "dial" => core::parse_dial(args),
        "button" => core::parse_button(args),
        "touch" => core::parse_touch(args),
        "bose" => core::parse_bose(args),
        "audio-output-ready" | "audio_output_ready" | "tau-ready" | "tau_ready" => {
            core::parse_audio_output_ready(args)
        }
        "hd-radio" => {
            let usage = || {
                "usage: hd-radio <unknown|off|analog|acquiring|digital|weak> [channel] [number_of_channels] [title...]"
                    .to_string()
            };
            let number = |at: usize| match tokens.get(at) {
                Some(raw) => raw.parse().map_err(|_| usage()),
                None => Ok(1u8),
            };
            let (channel, count) = (number(2)?, number(3)?);
            if !HD_CHANNELS.contains(&channel) || !HD_CHANNELS.contains(&count) {
                return Err(usage());
            }
            let title = tokens.get(4..).unwrap_or_default().join(" ");
            Ok(SimAction::Inject(SimInject::HdRadio(HdRadioState {
                status: match tokens.get(1).copied() {
                    Some("unknown") => HdRadioStatus::Unknown,
                    Some("off") => HdRadioStatus::Off,
                    Some("analog") => HdRadioStatus::Analog,
                    Some("acquiring") => HdRadioStatus::Acquiring,
                    Some("digital") => HdRadioStatus::Digital,
                    Some("weak") => HdRadioStatus::Weak,
                    _ => return Err(usage()),
                },
                on: true,
                channel,
                channels: u8::MAX >> (8 - count),
                title: (!title.is_empty()).then_some(title),
                ..HdRadioState::default()
            })))
        }
        "disc" => {
            let sim = match tokens[1..] {
                ["insert", "audio"] => SimDisc::Insert(DiscKind::Audio),
                ["insert", "data"] => SimDisc::Insert(DiscKind::Data),
                ["eject"] => SimDisc::Eject,
                ["error", "unreadable"] => SimDisc::Fault(DiscFault::Unreadable),
                ["error", "unsupported"] => SimDisc::Fault(DiscFault::Unsupported),
                ["error", "too-hot"] => SimDisc::Fault(DiscFault::TooHot),
                ["error", "other"] => SimDisc::Fault(DiscFault::Other),
                _ => {
                    return Err(
                        "usage: disc <insert <audio|data>|eject|error <unreadable|unsupported|too-hot|other>>"
                            .to_string(),
                    );
                }
            };
            Ok(SimAction::Inject(SimInject::Disc(sim)))
        }
        "aux" => {
            let connected = match tokens[1..] {
                ["in"] => true,
                ["out"] => false,
                _ => return Err("usage: aux <in|out>".to_string()),
            };
            Ok(SimAction::Inject(SimInject::Aux { connected }))
        }
        "camera" => core::parse_camera(args),
        "tuner" => core::parse_tuner(args),
        "time" => core::parse_time(args),
        "usb-bundle" | "usb_bundle" => core::parse_usb_bundle(args),
        "bt-ssp" | "bt_ssp" => core::parse_bt_ssp(args),
        "bt-device" | "bt_device" => core::parse_bt_device(args),
        "screenshot" => core::parse_screenshot(args),
        "sleep" => core::parse_sleep(args),
        "wait-ready" | "wait_ready" => core::parse_wait_ready(args),
        "energy-economy" | "energy_economy" | "eco" => powertrain::parse_energy_economy(args),
        "powertrain" | "pt" => powertrain::parse_powertrain(args),
        "maintenance" | "maint" => powertrain::parse_maintenance(args),
        "keyless" => body_safety::parse_keyless(args),
        "body" => body_safety::parse_body(args),
        "safety" => body_safety::parse_safety(args),
        "vehicle-clock" | "vehicle_clock" => body_safety::parse_vehicle_clock(args),
        "capabilities" | "caps" => extended::parse_capabilities(args),
        "parking" | "sonar" => extended::parse_parking(args),
        "dynamics" | "imu" => extended::parse_dynamics(args),
        "hud-status" | "hud_status" | "hud" => extended::parse_hud_status(args),
        "warnings" | "warn" => extended::parse_warnings(args),
        other => {
            let names: Vec<&str> = SCRIPT_COMMANDS.iter().map(|c| c.command).collect();
            Err(format!(
                "unknown inject command '{other}' (try: {})",
                names.join(", ")
            ))
        }
    }
}

/// Tokenize one scenario script line with shell-style `"..."` / `'...'` quoting and `#` comments.
fn tokenize_script_line(raw_line: &str) -> Result<Vec<String>, String> {
    let mut tokens = Vec::new();
    let mut cur = String::new();
    let mut in_token = false;
    let mut quote: Option<char> = None;
    let mut chars = raw_line.chars().peekable();

    while let Some(ch) = chars.next() {
        if let Some(q) = quote {
            if ch == q {
                quote = None;
            } else if ch == '\\' && q == '"' {
                if let Some(&next) = chars.peek()
                    && matches!(next, '"' | '\\')
                {
                    cur.push(chars.next().unwrap());
                } else {
                    cur.push(ch);
                }
            } else {
                cur.push(ch);
            }
            continue;
        }
        match ch {
            '#' => break,
            c if c.is_whitespace() => {
                if in_token {
                    tokens.push(std::mem::take(&mut cur));
                    in_token = false;
                }
            }
            '"' | '\'' => {
                quote = Some(ch);
                in_token = true;
            }
            other => {
                cur.push(other);
                in_token = true;
            }
        }
    }
    if quote.is_some() {
        return Err("unterminated quote".to_string());
    }
    if in_token {
        tokens.push(cur);
    }
    Ok(tokens)
}

/// Parse a multi-line scenario script (ignoring blank lines and `#` comments).
pub fn parse_script(text: &str) -> Result<Vec<SimAction>, String> {
    let mut actions = Vec::new();
    for (idx, raw_line) in text.lines().enumerate() {
        let owned_tokens =
            tokenize_script_line(raw_line).map_err(|e| format!("script line {}: {e}", idx + 1))?;
        if owned_tokens.is_empty() {
            continue;
        }
        let tokens: Vec<&str> = owned_tokens.iter().map(String::as_str).collect();
        let action = parse_command(&tokens).map_err(|e| format!("script line {}: {e}", idx + 1))?;
        actions.push(action);
    }
    Ok(actions)
}

/// Parse canonical `PROTOCOL_V1` [`CarKey`] names (`0=Nav, 1=Home, 2=Music, 3=Back, 4=Favorites,
/// 5=CommanderPush, 6..=9=Up/Down/Left/Right, 10..=17=SWC`).
pub fn parse_car_key(raw: &str) -> Result<CarKey, String> {
    match raw {
        "nav" => Ok(CarKey::Nav),
        "home" => Ok(CarKey::Home),
        "music" | "audio" => Ok(CarKey::Music),
        "back" => Ok(CarKey::Back),
        "fav" | "favorites" | "star" => Ok(CarKey::Favorites),
        "select" | "enter" | "push" | "commander-push" => Ok(CarKey::CommanderPush),
        "up" | "commander-up" => Ok(CarKey::CommanderUp),
        "down" | "commander-down" => Ok(CarKey::CommanderDown),
        "left" | "commander-left" => Ok(CarKey::CommanderLeft),
        "right" | "commander-right" => Ok(CarKey::CommanderRight),
        "swc-vol-up" | "vol-up" => Ok(CarKey::SwcVolUp),
        "swc-vol-down" | "vol-down" => Ok(CarKey::SwcVolDown),
        "swc-mute" | "vol-mute" | "mute" => Ok(CarKey::SwcMute),
        "swc-next" | "track-next" => Ok(CarKey::SwcTrackNext),
        "swc-prev" | "track-prev" => Ok(CarKey::SwcTrackPrev),
        "swc-voice" | "voice" => Ok(CarKey::SwcVoice),
        "swc-answer" | "call-answer" => Ok(CarKey::SwcCallAnswer),
        "swc-hangup" | "call-hangup" => Ok(CarKey::SwcCallHangup),
        other => other
            .parse::<u8>()
            .ok()
            .and_then(|v| CarKey::try_from(v).ok())
            .ok_or_else(|| format!("unknown CarKey '{other}'")),
    }
}

pub(super) fn parse_on_off(raw: Option<&str>, name: &str) -> Result<bool, String> {
    match raw {
        Some("on" | "1" | "true") => Ok(true),
        Some("off" | "0" | "false") => Ok(false),
        Some(other) => Err(format!("invalid {name} value '{other}' (expected on|off)")),
        None => Err(format!("usage: {name} <on|off>")),
    }
}

/// Small flag-stream cursor shared by telemetry and extended inject command parsers.
pub(super) struct FlagCursor<'a> {
    tokens: &'a [&'a str],
    pos: usize,
}

impl<'a> FlagCursor<'a> {
    pub(super) const fn new(tokens: &'a [&'a str]) -> Self {
        Self { tokens, pos: 0 }
    }

    pub(super) fn next_flag(&mut self) -> Option<&'a str> {
        let tok = self.tokens.get(self.pos).copied()?;
        self.pos += 1;
        Some(tok)
    }

    pub(super) fn next_value(&mut self, missing_msg: &str) -> Result<&'a str, String> {
        let val = self
            .tokens
            .get(self.pos)
            .copied()
            .ok_or_else(|| missing_msg.to_string())?;
        self.pos += 1;
        Ok(val)
    }

    pub(super) fn next_on_off(&mut self, flag: &str) -> Result<bool, String> {
        let val = self.tokens.get(self.pos).copied();
        if val.is_some() {
            self.pos += 1;
        }
        parse_on_off(val, flag)
    }

    pub(super) fn next_parsed<T: std::str::FromStr>(
        &mut self,
        flag: &str,
        expected: &str,
    ) -> Result<T, String> {
        let raw = self.next_value(&format!("{flag} requires {expected}"))?;
        raw.parse::<T>()
            .map_err(|_| format!("invalid {flag} '{raw}'"))
    }
}

#[inline]
pub(super) fn set_flag_u8(target: &mut u8, mask: u8, on: bool) {
    if on {
        *target |= mask;
    } else {
        *target &= !mask;
    }
}

#[inline]
pub(super) fn set_flag_u32(target: &mut u32, mask: u32, on: bool) {
    if on {
        *target |= mask;
    } else {
        *target &= !mask;
    }
}
