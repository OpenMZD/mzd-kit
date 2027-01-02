// SPDX-License-Identifier: GPL-3.0-or-later
//! `HalCommand` binary wire encoder.

use super::codec_extended::*;
use super::codec_frame::finish_frame;
use super::codec_sim::encode_sim_inject;
use super::*;
use crate::tlv::push_tlv_str;

#[inline]
fn cmd_frame(op: HalOpcode, flags: u16, id: u32, payload: &[u8]) -> Result<Vec<u8>, ProtocolError> {
    finish_frame(op, flags, 0, id, payload)
}

#[inline]
fn cmd_byte(op: HalOpcode, flags: u16, id: u32, b0: u8) -> Result<Vec<u8>, ProtocolError> {
    cmd_frame(op, flags, id, &[b0, 0, 0, 0])
}

fn encode_bt_address_cmd(
    op: HalOpcode,
    flags: u16,
    id: u32,
    address: &str,
) -> Result<Vec<u8>, ProtocolError> {
    let mut p = Vec::with_capacity(28);
    push_tlv_str(&mut p, tlv_tags::BT_ADDRESS, address)?;
    cmd_frame(op, flags, id, &p)
}

fn encode_bt_respond_ssp_cmd(
    flags: u16,
    id: u32,
    address: &str,
    accepted: bool,
) -> Result<Vec<u8>, ProtocolError> {
    let mut p = Vec::with_capacity(32);
    p.extend_from_slice(&[u8::from(accepted), 0, 0, 0]);
    push_tlv_str(&mut p, tlv_tags::BT_ADDRESS, address)?;
    cmd_frame(HalOpcode::CmdBtRespondSsp, flags, id, &p)
}

fn encode_hud_nav_cmd(
    flags: u16,
    id: u32,
    source: HudGuidanceSource,
    maneuver: &str,
    distance_m: u32,
    road: Option<&str>,
    speed_limit_kph: Option<u16>,
) -> Result<Vec<u8>, ProtocolError> {
    let mut p = Vec::with_capacity(48);
    p.extend_from_slice(&distance_m.to_le_bytes());
    p.extend_from_slice(&speed_limit_kph.unwrap_or(0).to_le_bytes());
    p.push(source as u8);
    p.push(0);
    push_tlv_str(&mut p, tlv_tags::HUD_MANEUVER, maneuver)?;
    if let Some(r) = road {
        push_tlv_str(&mut p, tlv_tags::HUD_ROAD, r)?;
    }
    cmd_frame(HalOpcode::CmdSetHudNav, flags, id, &p)
}

fn encode_screen_off_timeout_cmd(
    flags: u16,
    id: u32,
    seconds: u16,
    wake_for_nav: Option<bool>,
) -> Result<Vec<u8>, ProtocolError> {
    let s = seconds.to_le_bytes();
    let w = match wake_for_nav {
        None => 0xFF,
        Some(false) => 0,
        Some(true) => 1,
    };
    cmd_frame(
        HalOpcode::CmdSetScreenOffTimeout,
        flags,
        id,
        &[s[0], s[1], w, 0],
    )
}

fn encode_backlight_scale_cmd(
    flags: u16,
    id: u32,
    scale_pct: u8,
    ramp_ms: u16,
) -> Result<Vec<u8>, ProtocolError> {
    let mut p = [0u8; 4];
    p[0] = scale_pct.min(100);
    p[2..4].copy_from_slice(&ramp_ms.min(BACKLIGHT_SCALE_MAX_RAMP_MS).to_le_bytes());
    cmd_frame(HalOpcode::CmdSetBacklightScale, flags, id, &p)
}

fn encode_tune_radio_cmd(
    flags: u16,
    id: u32,
    band: RadioBand,
    freq_khz: u32,
) -> Result<Vec<u8>, ProtocolError> {
    let mut p = [0u8; 8];
    p[0..4].copy_from_slice(&freq_khz.to_le_bytes());
    p[4] = band as u8;
    cmd_frame(HalOpcode::CmdTuneRadio, flags, id, &p)
}

fn encode_bt_cmd(flags: u16, id: u32, cmd: &HalCommand) -> Result<Vec<u8>, ProtocolError> {
    match cmd {
        HalCommand::BtStartPairing => cmd_frame(HalOpcode::CmdBtStartPairing, flags, id, &[]),
        HalCommand::BtCancelPairing => cmd_frame(HalOpcode::CmdBtCancelPairing, flags, id, &[]),
        HalCommand::BtRespondSsp { address, accepted } => {
            encode_bt_respond_ssp_cmd(flags, id, address, *accepted)
        }
        HalCommand::BtConnect { address } => {
            encode_bt_address_cmd(HalOpcode::CmdBtConnect, flags, id, address)
        }
        HalCommand::BtDisconnect { address } => {
            encode_bt_address_cmd(HalOpcode::CmdBtDisconnect, flags, id, address)
        }
        HalCommand::BtForget { address } => {
            encode_bt_address_cmd(HalOpcode::CmdBtForget, flags, id, address)
        }
        HalCommand::BtClearAll => cmd_frame(HalOpcode::CmdBtClearAll, flags, id, &[]),
        _ => unreachable!("non-BT command passed to encode_bt_cmd"),
    }
}

fn encode_audio_cmd(f: u16, id: u32, cmd: &HalCommand) -> Result<Vec<u8>, ProtocolError> {
    match cmd {
        HalCommand::SetVolume { level, stream } => cmd_frame(
            HalOpcode::CmdSetVolume,
            f,
            id,
            &[*level, stream.map_or(0xFF, |v| v as u8), 0, 0],
        ),
        HalCommand::AdjustVolume { delta } => {
            cmd_frame(HalOpcode::CmdAdjustVolume, f, id, &delta.to_le_bytes())
        }
        HalCommand::SetMute { muted } => cmd_byte(HalOpcode::CmdSetMute, f, id, u8::from(*muted)),
        HalCommand::SetAudioFocus { stream, active } => cmd_frame(
            HalOpcode::CmdSetAudioFocus,
            f,
            id,
            &[*stream as u8, u8::from(*active), 0, 0],
        ),
        HalCommand::SetVolumeHudHold { active } => {
            cmd_byte(HalOpcode::CmdSetVolumeHudHold, f, id, u8::from(*active))
        }
        HalCommand::SetEq { param, value } => cmd_frame(
            HalOpcode::CmdSetEq,
            f,
            id,
            &[*param as u8, *value as u8, 0, 0],
        ),
        HalCommand::Disc(cmd) => finish_frame(
            HalOpcode::CmdDisc,
            f,
            0,
            id,
            &disc::encode_disc_command(*cmd),
        ),
        HalCommand::HdRadio(cmd) => finish_frame(
            HalOpcode::CmdHdRadio,
            f,
            0,
            id,
            &hd_radio::encode_hd_radio_command(*cmd),
        ),
        HalCommand::RadioSearch(cmd) => finish_frame(
            HalOpcode::CmdRadioSearch,
            f,
            0,
            id,
            &radio_search::encode_radio_search_command(*cmd),
        ),
        HalCommand::SetMediaSource { source } => finish_frame(
            HalOpcode::CmdSetMediaSource,
            f,
            0,
            id,
            &[*source as u8, 0, 0, 0],
        ),
        _ => unreachable!("non-audio command passed to encode_audio_cmd"),
    }
}

pub(super) fn encode_command(
    id: u32,
    want_ack: bool,
    cmd: &HalCommand,
) -> Result<Vec<u8>, ProtocolError> {
    let f = HalFlags::CMD | if want_ack { HalFlags::WANT_ACK } else { 0 };
    match cmd {
        HalCommand::SetVolume { .. }
        | HalCommand::AdjustVolume { .. }
        | HalCommand::SetMute { .. }
        | HalCommand::SetAudioFocus { .. }
        | HalCommand::SetVolumeHudHold { .. }
        | HalCommand::SetEq { .. }
        | HalCommand::Disc(_)
        | HalCommand::HdRadio(_)
        | HalCommand::RadioSearch(_)
        | HalCommand::SetMediaSource { .. } => encode_audio_cmd(f, id, cmd),
        HalCommand::SetBrightness { percent } => {
            cmd_byte(HalOpcode::CmdSetBrightness, f, id, *percent)
        }
        HalCommand::SetBrightnessStep { step } => {
            cmd_byte(HalOpcode::CmdSetBrightnessStep, f, id, *step as u8)
        }
        HalCommand::SetNightMode { mode } => {
            cmd_byte(HalOpcode::CmdSetNightMode, f, id, *mode as u8)
        }
        HalCommand::SetScreenOff { off } => {
            cmd_byte(HalOpcode::CmdSetScreenOff, f, id, u8::from(*off))
        }
        HalCommand::SetScreenOffTimeout {
            seconds,
            wake_for_nav,
        } => encode_screen_off_timeout_cmd(f, id, *seconds, *wake_for_nav),
        HalCommand::ClaimDrmMaster => cmd_frame(HalOpcode::CmdClaimDrmMaster, f, id, &[]),
        HalCommand::SetNightTrimStep { step } => {
            cmd_byte(HalOpcode::CmdSetNightTrimStep, f, id, *step as u8)
        }
        HalCommand::DrmYielded => cmd_frame(HalOpcode::CmdDrmYielded, f, id, &[]),
        HalCommand::SetBacklightScale { scale_pct, ramp_ms } => {
            encode_backlight_scale_cmd(f, id, *scale_pct, *ramp_ms)
        }
        HalCommand::TuneRadio { band, freq_khz } => encode_tune_radio_cmd(f, id, *band, *freq_khz),
        HalCommand::ReleaseTuner => cmd_frame(HalOpcode::CmdReleaseTuner, f, id, &[]),
        HalCommand::SeekRadio { up } => cmd_byte(HalOpcode::CmdSeekRadio, f, id, u8::from(*up)),
        HalCommand::SetHudNav {
            source,
            maneuver,
            distance_m,
            road,
            speed_limit_kph,
        } => encode_hud_nav_cmd(
            f,
            id,
            *source,
            maneuver,
            *distance_m,
            road.as_deref(),
            *speed_limit_kph,
        ),
        HalCommand::SetHudBrightness { percent } => {
            cmd_byte(HalOpcode::CmdSetHudBrightness, f, id, *percent)
        }
        HalCommand::ClearHud { source } => cmd_byte(HalOpcode::CmdClearHud, f, id, *source as u8),
        HalCommand::SetVehicleSetting { key_id, key, value } => cmd_frame(
            HalOpcode::CmdSetVehicleSetting,
            f,
            id,
            &encode_setting_payload(*key_id, key, *value)?,
        ),
        HalCommand::MaintenanceAction(act) => cmd_frame(
            HalOpcode::CmdMaintenanceAction,
            f,
            id,
            &encode_maintenance_action(act),
        ),
        HalCommand::BtStartPairing
        | HalCommand::BtCancelPairing
        | HalCommand::BtRespondSsp { .. }
        | HalCommand::BtConnect { .. }
        | HalCommand::BtDisconnect { .. }
        | HalCommand::BtForget { .. }
        | HalCommand::BtClearAll => encode_bt_cmd(f, id, cmd),
        HalCommand::SetRadioCoex { wifi_priority } => {
            cmd_byte(HalOpcode::CmdSetRadioCoex, f, id, u8::from(*wifi_priority))
        }
        HalCommand::EvictWifiSta { ipv4 } => cmd_frame(HalOpcode::CmdEvictWifiSta, f, id, ipv4),
        HalCommand::PowerHold { hold } => cmd_byte(HalOpcode::CmdPowerHold, f, id, u8::from(*hold)),
        HalCommand::GuestReady { caps } => {
            cmd_frame(HalOpcode::CmdGuestReady, f, id, &caps.to_le_bytes())
        }
        HalCommand::PowerdownReady => cmd_frame(HalOpcode::CmdPowerdownReady, f, id, &[]),
        HalCommand::GuestHeartbeat { seq } => {
            cmd_frame(HalOpcode::CmdGuestHeartbeat, f, id, &seq.to_le_bytes())
        }
        HalCommand::SyncGuestStorage => cmd_frame(HalOpcode::CmdSyncGuestStorage, f, id, &[]),
        HalCommand::RebootStock => cmd_frame(HalOpcode::CmdRebootStock, f, id, &[]),
        HalCommand::Uninstall => cmd_frame(HalOpcode::CmdUninstall, f, id, &[]),
        HalCommand::UsbUpdate { mode } => cmd_frame(HalOpcode::CmdUsbUpdate, f, id, &[*mode as u8]),
        HalCommand::DumpFlightRecorder => cmd_frame(HalOpcode::CmdDumpFlightRecorder, f, id, &[]),
        HalCommand::EnterBootMenu => cmd_frame(HalOpcode::CmdEnterBootMenu, f, id, &[]),
        HalCommand::Ping => cmd_frame(HalOpcode::CmdPing, f, id, &[]),
        HalCommand::CameraTestPattern { enabled } => {
            cmd_byte(HalOpcode::CmdCameraTestPattern, f, id, u8::from(*enabled))
        }
        HalCommand::SimInject(sim) => {
            cmd_frame(HalOpcode::CmdSimInject, f, id, &encode_sim_inject(sim)?)
        }
    }
}
