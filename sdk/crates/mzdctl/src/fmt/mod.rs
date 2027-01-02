// SPDX-License-Identifier: GPL-3.0-or-later
//! Zero-dependency human-readable and RFC-8259 JSON formatters for `mzdctl`.
//!
//! Note: JSON formatting exists strictly inside `mzdctl` for developer/agent ergonomics —
//! `/run/mzd/*` wire sockets remain 100% pure binary C-ABI + TLV.

mod json;
mod text;

pub(crate) use json::{
    format_ack_json, format_bt_devices_json, format_hal_frame_json, format_input_event_json,
    format_status_json,
};
pub(crate) use text::{
    format_ack_text, format_hal_frame_text, format_input_event_text, format_status_text,
};

use mzd_protocol::{
    AckStatus, AudioEqParam, AudioStream, BtPairingEndReason, CarKey, DisplayPowerMode,
    DrmYieldReason, GuestStorageBacking, IgnitionState, InputPhase, InterlockBlock, MzdFlags,
    PowerPhase, RadioBand, ReverseSource, ShutdownReason, TimeSource, VehicleGear, VehicleRegion,
    VideoStandard, VolumeEventOrigin,
};
use std::fmt::Write as _;

pub(crate) fn json_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\u{08}' => out.push_str("\\b"),
            '\u{0C}' => out.push_str("\\f"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => {
                let _ = write!(out, "\\u{:04x}", c as u32);
            }
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

pub(crate) fn opt_json_str(s: &Option<String>) -> String {
    match s {
        Some(v) => json_escape(v),
        None => "null".to_string(),
    }
}

pub(super) fn opt_num<T: ToString>(v: Option<T>) -> String {
    v.map(|x| x.to_string()).unwrap_or_else(|| "null".into())
}

pub(super) fn display_power_mode_name(m: DisplayPowerMode) -> &'static str {
    match m {
        DisplayPowerMode::Awake => "awake",
        DisplayPowerMode::StealthDark => "stealth_dark",
        DisplayPowerMode::Quiescing => "quiescing",
    }
}

pub(super) fn bt_pairing_end_reason_name(r: BtPairingEndReason) -> &'static str {
    match r {
        BtPairingEndReason::Bonded => "bonded",
        BtPairingEndReason::Cancelled => "cancelled",
        BtPairingEndReason::TimedOut => "timed_out",
        BtPairingEndReason::Fault => "fault",
    }
}

pub(super) fn power_phase_name(p: PowerPhase) -> &'static str {
    match p {
        PowerPhase::Running => "running",
        PowerPhase::PreWake => "prewake",
        PowerPhase::AccOffDebounce => "acc_off_debounce",
        PowerPhase::PowerHold => "power_hold",
        PowerPhase::Quiescing => "quiescing",
        PowerPhase::PoweringDown => "powering_down",
    }
}

pub(super) fn time_source_name(src: TimeSource) -> &'static str {
    match src {
        TimeSource::Unknown => "unknown",
        TimeSource::Gnss => "gnss",
        TimeSource::Rtc => "rtc",
        TimeSource::VehicleBus => "vehicle_bus",
        TimeSource::Sim => "sim",
    }
}

pub(super) fn stream_name(v: u8) -> &'static str {
    match AudioStream::try_from(v) {
        Ok(AudioStream::Media) => "media",
        Ok(AudioStream::Nav) => "nav",
        Ok(AudioStream::Voice) => "voice",
        Ok(AudioStream::Call) => "call",
        Ok(AudioStream::Chime) => "chime",
        Err(_) => "unknown",
    }
}

pub(super) fn gear_name(v: u8) -> &'static str {
    match VehicleGear::try_from(v) {
        Ok(VehicleGear::Park) => "park",
        Ok(VehicleGear::Reverse) => "reverse",
        Ok(VehicleGear::Neutral) => "neutral",
        Ok(VehicleGear::Drive) => "drive",
        Ok(VehicleGear::Low) => "low",
        _ => "unknown",
    }
}

pub(super) fn ignition_name(v: u8) -> &'static str {
    match IgnitionState::try_from(v) {
        Ok(IgnitionState::Off) => "off",
        Ok(IgnitionState::Acc) => "acc",
        Ok(IgnitionState::Run) => "run",
        Ok(IgnitionState::Start) => "start",
        Err(_) => "unknown",
    }
}

pub(super) fn camera_sig_name(v: u8) -> &'static str {
    match v {
        1 => "no_signal",
        2 => "locked",
        _ => "unknown",
    }
}

pub(super) fn boot_phase_name(v: u8) -> &'static str {
    match v {
        0 => "early_sock",
        1 => "vip_ready",
        2 => "normal",
        _ => "unknown",
    }
}

pub(crate) fn ack_status_name(s: AckStatus) -> &'static str {
    match s {
        AckStatus::Ok => "ok",
        AckStatus::Unsupported => "unsupported",
        AckStatus::DisabledByPolicy => "disabled_by_policy",
        AckStatus::InhibitedByReverse => "inhibited_by_reverse",
        AckStatus::InhibitedByTbtOwner => "inhibited_by_tbt_owner",
        AckStatus::BlockedByInterlock => "blocked_by_interlock",
        AckStatus::InvalidValue => "invalid_value",
        AckStatus::BadRequest => "bad_request",
        AckStatus::UnknownOpcode => "unknown_opcode",
    }
}

pub(super) fn eq_param_name(p: AudioEqParam) -> &'static str {
    match p {
        AudioEqParam::Bass => "bass",
        AudioEqParam::Treble => "treble",
        AudioEqParam::Fade => "fade",
        AudioEqParam::Balance => "balance",
        AudioEqParam::SpeedVolume => "speed_volume",
        AudioEqParam::Centerpoint => "centerpoint",
        AudioEqParam::Audiopilot => "audiopilot",
    }
}

pub(super) fn reverse_src_name(s: ReverseSource) -> &'static str {
    match s {
        ReverseSource::Gpio => "gpio",
        ReverseSource::Vip => "vip",
        ReverseSource::Sim => "sim",
    }
}

pub(super) fn video_std_name(s: VideoStandard) -> &'static str {
    match s {
        VideoStandard::Unknown => "unknown",
        VideoStandard::Ntsc => "ntsc",
        VideoStandard::Pal => "pal",
    }
}

pub(super) fn shutdown_reason_name(r: ShutdownReason) -> &'static str {
    match r {
        ShutdownReason::AccOff => "acc_off",
        ShutdownReason::LowVoltage => "low_voltage",
        ShutdownReason::Thermal => "thermal",
        ShutdownReason::User => "user",
    }
}

pub(super) fn band_name(b: RadioBand) -> &'static str {
    match b {
        RadioBand::Fm => "fm",
        RadioBand::Am => "am",
    }
}

pub(super) fn storage_name(b: GuestStorageBacking) -> &'static str {
    match b {
        GuestStorageBacking::Memory => "memory",
        GuestStorageBacking::Boot1 => "boot1",
        GuestStorageBacking::Removable => "removable",
    }
}

pub(super) fn interlock_name(b: InterlockBlock) -> &'static str {
    match b {
        InterlockBlock::None => "none",
        InterlockBlock::Reverse => "reverse",
        InterlockBlock::NotParked => "not_parked",
        InterlockBlock::AccOff => "acc_off",
        InterlockBlock::LowBattery => "low_battery",
        InterlockBlock::StaleVip => "stale_vip",
        InterlockBlock::UnverifiedBackup => "unverified_backup",
    }
}

pub(super) fn car_key_name(code: u8) -> &'static str {
    match CarKey::try_from(code) {
        Ok(CarKey::Nav) => "nav",
        Ok(CarKey::Home) => "home",
        Ok(CarKey::Music) => "music",
        Ok(CarKey::Back) => "back",
        Ok(CarKey::Favorites) => "favorites",
        Ok(CarKey::CommanderPush) => "commander_push",
        Ok(CarKey::CommanderUp) => "commander_up",
        Ok(CarKey::CommanderDown) => "commander_down",
        Ok(CarKey::CommanderLeft) => "commander_left",
        Ok(CarKey::CommanderRight) => "commander_right",
        Ok(CarKey::SwcVolUp) => "swc_vol_up",
        Ok(CarKey::SwcVolDown) => "swc_vol_down",
        Ok(CarKey::SwcMute) => "swc_mute",
        Ok(CarKey::SwcTrackNext) => "swc_track_next",
        Ok(CarKey::SwcTrackPrev) => "swc_track_prev",
        Ok(CarKey::SwcVoice) => "swc_voice",
        Ok(CarKey::SwcCallAnswer) => "swc_call_answer",
        Ok(CarKey::SwcCallHangup) => "swc_call_hangup",
        Err(_) => "unknown",
    }
}

pub(super) fn phase_name(p: u8) -> &'static str {
    match InputPhase::try_from(p) {
        Ok(InputPhase::Up) => "up",
        Ok(InputPhase::Down) => "down",
        Ok(InputPhase::Move) => "move",
        Ok(InputPhase::Cancel) => "cancel",
        Err(_) => "unknown",
    }
}

pub(super) fn region_name(r: VehicleRegion) -> &'static str {
    match r {
        VehicleRegion::Unknown => "unknown",
        VehicleRegion::NorthAmerica => "na",
        VehicleRegion::Europe => "eu",
        VehicleRegion::Japan => "jp",
    }
}

pub(super) fn yield_reason_name(r: DrmYieldReason) -> &'static str {
    match r {
        DrmYieldReason::Reverse => "reverse",
        DrmYieldReason::Recovery => "recovery",
        DrmYieldReason::BootPrompt => "boot_prompt",
    }
}

pub(super) fn volume_origin_name(o: VolumeEventOrigin) -> &'static str {
    match o {
        VolumeEventOrigin::UserKnob => "user_knob",
        VolumeEventOrigin::UserSwc => "user_swc",
        VolumeEventOrigin::UserMute => "user_mute",
        VolumeEventOrigin::HardwareSync => "hardware_sync",
    }
}

pub(super) fn active_flag_names(flags: u32) -> Vec<&'static str> {
    const TABLE: &[(u32, &str)] = &[
        (MzdFlags::REVERSE_GPIO, "reverse_gpio"),
        (MzdFlags::REVERSE_VIP, "reverse_vip"),
        (MzdFlags::REVERSE_ACTIVE, "reverse_active"),
        (MzdFlags::ACC_ON, "acc_on"),
        (MzdFlags::STEALTH_DARK, "stealth_dark"),
        (MzdFlags::NIGHT_MODE, "night_mode"),
        (MzdFlags::SCREEN_OFF, "screen_off"),
        (MzdFlags::MUTED, "muted"),
        (MzdFlags::BOSE_AMP, "bose_amp"),
        (MzdFlags::DRM_FAILOVER, "drm_failover"),
        (MzdFlags::PREWAKE_ACTIVE, "prewake_active"),
        (MzdFlags::QUIESCING, "quiescing"),
        (MzdFlags::HAL_READY, "hal_ready"),
        (MzdFlags::PARKING_BRAKE, "parking_brake"),
        (MzdFlags::DUCKED, "ducked"),
        (MzdFlags::CAMERA_LOCKED, "camera_locked"),
        (MzdFlags::GUEST_READY, "guest_ready"),
        (MzdFlags::BT_PAIRING_ACTIVE, "bt_pairing_active"),
        (MzdFlags::CRASH_RECOVERY, "crash_recovery"),
        (MzdFlags::POWER_HOLD_ACTIVE, "power_hold_active"),
        (MzdFlags::BATTERY_FRESH, "battery_fresh"),
        (MzdFlags::LIVE_USB, "live_usb"),
        (MzdFlags::HAS_DISPLAY_POWER_MODE, "has_display_power_mode"),
        (MzdFlags::HAS_AUDIO_OUTPUT_READY, "has_audio_output_ready"),
        (MzdFlags::AUDIO_OUTPUT_READY, "audio_output_ready"),
    ];
    TABLE
        .iter()
        .filter_map(|&(bit, name)| ((flags & bit) != 0).then_some(name))
        .collect()
}
