// SPDX-License-Identifier: GPL-3.0-or-later
//! Formatting helpers for `DisplayPowerMode`, `MzdStateShm` status output, and explicit
//! Bluetooth pairing edge events (`EvtBtDeviceBonded` `0x0023` / `EvtBtPairingEnded` `0x0024`).

use crate::fmt::{
    active_flag_names, boot_phase_name, camera_sig_name, gear_name, ignition_name, json_escape,
    power_phase_name, stream_name,
};
use mzd_protocol::{BtPairingEndReason, DisplayPowerMode, MzdFlags, PowerPhase, StateSnapshot};
use std::fmt::Write as _;

pub fn display_power_mode_name(m: DisplayPowerMode) -> &'static str {
    match m {
        DisplayPowerMode::Awake => "awake",
        DisplayPowerMode::StealthDark => "stealth_dark",
        DisplayPowerMode::Quiescing => "quiescing",
    }
}

pub fn bt_pairing_end_reason_name(r: BtPairingEndReason) -> &'static str {
    match r {
        BtPairingEndReason::Bonded => "bonded",
        BtPairingEndReason::Cancelled => "cancelled",
        BtPairingEndReason::TimedOut => "timed_out",
        BtPairingEndReason::Fault => "fault",
    }
}

pub fn format_bt_bonded_text(mac: &str, name: &str, connected: bool, repaired: bool) -> String {
    format!(
        "[hal]   bt_device_bonded mac={mac} name={name:?} connected={connected} repaired={repaired}"
    )
}

pub fn format_bt_bonded_json(mac: &str, name: &str, connected: bool, repaired: bool) -> String {
    format!(
        "{{\"source\":\"hal\",\"type\":\"bt_device_bonded\",\"mac\":{},\"name\":{},\"connected\":{connected},\"repaired\":{repaired}}}",
        json_escape(mac),
        json_escape(name),
    )
}

pub fn format_bt_pairing_ended_text(reason: BtPairingEndReason) -> String {
    format!(
        "[hal]   bt_pairing_ended reason={}",
        bt_pairing_end_reason_name(reason)
    )
}

pub fn format_bt_pairing_ended_json(reason: BtPairingEndReason) -> String {
    format!(
        "{{\"source\":\"hal\",\"type\":\"bt_pairing_ended\",\"reason\":{}}}",
        json_escape(bt_pairing_end_reason_name(reason)),
    )
}

pub fn format_status_text(s: &StateSnapshot) -> String {
    let mut out = String::with_capacity(416);
    let batt = match s.battery_mv_opt() {
        Some(mv) => format!("{}.{:03} V ({mv} mV)", mv / 1000, mv % 1000),
        None => "unknown".to_string(),
    };
    let flags = active_flag_names(s.flags);
    let flags_str = if flags.is_empty() {
        "none".to_string()
    } else {
        flags.join(", ")
    };

    let _ = writeln!(
        out,
        "state.shm    MZDS v{} ({} B)  seq={}  mono_ms={}  phase={}",
        s.version,
        s.size_bytes,
        s.seq,
        s.mono_ms,
        boot_phase_name(s.boot_phase)
    );
    let _ = writeln!(
        out,
        "vehicle      gear={}  speed={:.1} km/h  steer={:+.1} deg  reverse={}  park_brake={}",
        gear_name(s.gear),
        s.speed_kph(),
        s.steering_deg(),
        s.is_reverse(),
        s.has_flag(MzdFlags::PARKING_BRAKE)
    );
    let pphase = PowerPhase::try_from(s.power_phase)
        .map(power_phase_name)
        .unwrap_or("unknown");
    let dpm = display_power_mode_name(s.display_power_mode());
    let _ = writeln!(
        out,
        "power        acc={}  ignition={}  phase={}  display_mode={}  hold={}  battery={}  fresh={}  quiescing={}",
        s.is_acc_on(),
        ignition_name(s.ignition),
        pphase,
        dpm,
        s.is_power_hold_active(),
        batt,
        s.is_battery_fresh(),
        s.has_flag(MzdFlags::QUIESCING)
    );
    let _ = writeln!(
        out,
        "display      backlight={}%  scrim={}  night={}  screen_off={}  drm_failover={}",
        s.backlight_pct,
        s.scrim_alpha,
        s.is_night_mode(),
        s.has_flag(MzdFlags::SCREEN_OFF),
        s.is_drm_failover()
    );
    let _ = writeln!(
        out,
        "audio        volume={}/{}  stream={}  muted={}  ducked={}  bose={}",
        s.volume,
        s.max_volume,
        stream_name(s.active_stream),
        s.has_flag(MzdFlags::MUTED),
        s.has_flag(MzdFlags::DUCKED),
        s.has_flag(MzdFlags::BOSE_AMP)
    );
    let _ = writeln!(
        out,
        "camera       signal={}  locked={}",
        camera_sig_name(s.camera_sig_state),
        s.has_flag(MzdFlags::CAMERA_LOCKED)
    );
    let _ = writeln!(out, "flags        0x{:08X} [{}]", s.flags, flags_str);
    out
}

pub fn format_status_json(s: &StateSnapshot) -> String {
    let mut out = String::with_capacity(560);
    let batt = match s.battery_mv_opt() {
        Some(mv) => mv.to_string(),
        None => "null".to_string(),
    };
    let flags = active_flag_names(s.flags);
    let _ = write!(
        out,
        "{{\"version\":{},\"size_bytes\":{},\"seq\":{},\"mono_ms\":{},\"boot_phase\":{},\"flags_raw\":{},\"flags\":[",
        s.version,
        s.size_bytes,
        s.seq,
        s.mono_ms,
        json_escape(boot_phase_name(s.boot_phase)),
        s.flags
    );
    for (idx, name) in flags.iter().enumerate() {
        if idx > 0 {
            out.push(',');
        }
        out.push_str(&json_escape(name));
    }
    let pphase = PowerPhase::try_from(s.power_phase)
        .map(power_phase_name)
        .unwrap_or("unknown");
    let dpm = display_power_mode_name(s.display_power_mode());
    let _ = write!(
        out,
        "],\"reverse\":{},\"acc_on\":{},\"night_mode\":{},\"screen_off\":{},\"muted\":{},\"ducked\":{},\"bose_amp\":{},\"drm_failover\":{},\"hal_ready\":{},\"quiescing\":{},\"parking_brake\":{},\"camera_locked\":{},\"power_hold_active\":{},\"battery_fresh\":{},\"power_phase\":{},\"display_power_mode\":{},\"battery_mv\":{},\"speed_kph_x10\":{},\"steering_deg_x10\":{},\"backlight_pct\":{},\"scrim_alpha\":{},\"volume\":{},\"max_volume\":{},\"active_stream\":{},\"gear\":{},\"ignition\":{},\"camera_signal\":{}}}",
        s.is_reverse(),
        s.is_acc_on(),
        s.is_night_mode(),
        s.has_flag(MzdFlags::SCREEN_OFF),
        s.has_flag(MzdFlags::MUTED),
        s.has_flag(MzdFlags::DUCKED),
        s.has_flag(MzdFlags::BOSE_AMP),
        s.is_drm_failover(),
        s.is_hal_ready(),
        s.has_flag(MzdFlags::QUIESCING),
        s.has_flag(MzdFlags::PARKING_BRAKE),
        s.has_flag(MzdFlags::CAMERA_LOCKED),
        s.is_power_hold_active(),
        s.is_battery_fresh(),
        json_escape(pphase),
        json_escape(dpm),
        batt,
        s.speed_kph_x10,
        s.steering_deg_x10,
        s.backlight_pct,
        s.scrim_alpha,
        s.volume,
        s.max_volume,
        json_escape(stream_name(s.active_stream)),
        json_escape(gear_name(s.gear)),
        json_escape(ignition_name(s.ignition)),
        json_escape(camera_sig_name(s.camera_sig_state)),
    );
    out
}
