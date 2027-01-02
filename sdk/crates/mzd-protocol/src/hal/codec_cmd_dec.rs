// SPDX-License-Identifier: GPL-3.0-or-later
//! `HalCommand` binary wire decoder.

use super::codec_extended::*;
use super::codec_fixed::{read_i32_le, read_u16_le, read_u32_le, require_len};
use super::codec_sim::decode_sim_inject;
use super::*;
use crate::tlv::{tlv_as_str, TlvIter};

pub(super) fn extract_bt_address(tlvs: &[u8]) -> Result<String, ProtocolError> {
    for item in TlvIter::new(tlvs) {
        let (tag, val) = item?;
        if tag == tlv_tags::BT_ADDRESS {
            return Ok(tlv_as_str(val)?.to_owned());
        }
    }
    Err(ProtocolError::InvalidField("bt_address"))
}

fn decode_audio_display_cmd(op: HalOpcode, payload: &[u8]) -> Result<HalCommand, ProtocolError> {
    match op {
        HalOpcode::CmdSetVolume => {
            require_len(payload, 4)?;
            let stream = match payload[1] {
                0xFF => None,
                other => Some(
                    AudioStream::try_from(other)
                        .map_err(|_| ProtocolError::InvalidField("set_volume.stream"))?,
                ),
            };
            Ok(HalCommand::SetVolume {
                level: payload[0],
                stream,
            })
        }
        HalOpcode::CmdAdjustVolume => Ok(HalCommand::AdjustVolume {
            delta: read_i32_le(payload, 0)?,
        }),
        HalOpcode::CmdSetMute => {
            require_len(payload, 4)?;
            Ok(HalCommand::SetMute {
                muted: payload[0] != 0,
            })
        }
        HalOpcode::CmdSetAudioFocus => {
            require_len(payload, 4)?;
            Ok(HalCommand::SetAudioFocus {
                stream: AudioStream::try_from(payload[0])
                    .map_err(|_| ProtocolError::InvalidField("audio_focus.stream"))?,
                active: payload[1] != 0,
            })
        }
        HalOpcode::CmdSetVolumeHudHold => {
            require_len(payload, 4)?;
            Ok(HalCommand::SetVolumeHudHold {
                active: payload[0] != 0,
            })
        }
        HalOpcode::CmdSetEq => {
            require_len(payload, 4)?;
            Ok(HalCommand::SetEq {
                param: AudioEqParam::try_from(payload[0])
                    .map_err(|_| ProtocolError::InvalidField("set_eq.param"))?,
                value: payload[1] as i8,
            })
        }
        HalOpcode::CmdSetMediaSource => {
            if payload.len() < 4 {
                return Err(ProtocolError::Truncated);
            }
            Ok(HalCommand::SetMediaSource {
                source: MediaSource::try_from(payload[0])
                    .map_err(|_| ProtocolError::InvalidField("media_source"))?,
            })
        }
        HalOpcode::CmdSetBrightness => {
            require_len(payload, 4)?;
            Ok(HalCommand::SetBrightness {
                percent: payload[0],
            })
        }
        HalOpcode::CmdSetBrightnessStep => {
            require_len(payload, 4)?;
            Ok(HalCommand::SetBrightnessStep {
                step: payload[0] as i8,
            })
        }
        HalOpcode::CmdSetNightMode => {
            require_len(payload, 4)?;
            Ok(HalCommand::SetNightMode {
                mode: NightModePolicy::try_from(payload[0])
                    .map_err(|_| ProtocolError::InvalidField("night_mode"))?,
            })
        }
        HalOpcode::CmdSetScreenOff => {
            require_len(payload, 4)?;
            Ok(HalCommand::SetScreenOff {
                off: payload[0] != 0,
            })
        }
        HalOpcode::CmdSetScreenOffTimeout => {
            require_len(payload, 4)?;
            let seconds = read_u16_le(payload, 0)?;
            let wake_for_nav = match payload[2] {
                0xFF => None,
                0 => Some(false),
                1 => Some(true),
                _ => return Err(ProtocolError::InvalidField("wake_for_nav")),
            };
            Ok(HalCommand::SetScreenOffTimeout {
                seconds,
                wake_for_nav,
            })
        }
        HalOpcode::CmdClaimDrmMaster => Ok(HalCommand::ClaimDrmMaster),
        HalOpcode::CmdSetNightTrimStep => {
            require_len(payload, 4)?;
            Ok(HalCommand::SetNightTrimStep {
                step: payload[0] as i8,
            })
        }
        HalOpcode::CmdDrmYielded => Ok(HalCommand::DrmYielded),
        HalOpcode::CmdSetBacklightScale => {
            require_len(payload, 4)?;
            Ok(HalCommand::SetBacklightScale {
                scale_pct: payload[0].min(100),
                ramp_ms: read_u16_le(payload, 2)?.min(BACKLIGHT_SCALE_MAX_RAMP_MS),
            })
        }
        other => Err(ProtocolError::UnknownOpcode(other as u16)),
    }
}

fn decode_hud_nav_cmd(payload: &[u8]) -> Result<HalCommand, ProtocolError> {
    require_len(payload, 8)?;
    let distance_m = read_u32_le(payload, 0)?;
    let limit_raw = read_u16_le(payload, 4)?;
    let source = HudGuidanceSource::try_from(payload[6])
        .map_err(|_| ProtocolError::InvalidField("hud_nav.source"))?;
    let mut maneuver = String::new();
    let mut road = None;
    for item in TlvIter::new(&payload[8..]) {
        let (tag, val) = item?;
        match tag {
            tlv_tags::HUD_MANEUVER => maneuver = tlv_as_str(val)?.to_owned(),
            tlv_tags::HUD_ROAD => road = Some(tlv_as_str(val)?.to_owned()),
            _ => {}
        }
    }
    Ok(HalCommand::SetHudNav {
        source,
        maneuver,
        distance_m,
        road,
        speed_limit_kph: (limit_raw != 0).then_some(limit_raw),
    })
}

fn decode_vehicle_bt_cmd(op: HalOpcode, payload: &[u8]) -> Result<HalCommand, ProtocolError> {
    match op {
        HalOpcode::CmdTuneRadio => {
            require_len(payload, 8)?;
            Ok(HalCommand::TuneRadio {
                freq_khz: read_u32_le(payload, 0)?,
                band: RadioBand::try_from(payload[4])
                    .map_err(|_| ProtocolError::InvalidField("tune_radio.band"))?,
            })
        }
        HalOpcode::CmdReleaseTuner if payload.is_empty() => Ok(HalCommand::ReleaseTuner),
        HalOpcode::CmdReleaseTuner => Err(ProtocolError::InvalidField("release_tuner.payload")),
        HalOpcode::CmdSeekRadio => {
            require_len(payload, 4)?;
            Ok(HalCommand::SeekRadio {
                up: payload[0] != 0,
            })
        }
        HalOpcode::CmdSetHudNav => decode_hud_nav_cmd(payload),
        HalOpcode::CmdSetHudBrightness => {
            require_len(payload, 4)?;
            Ok(HalCommand::SetHudBrightness {
                percent: payload[0],
            })
        }
        HalOpcode::CmdClearHud => {
            require_len(payload, 4)?;
            Ok(HalCommand::ClearHud {
                source: HudGuidanceSource::try_from(payload[0])
                    .map_err(|_| ProtocolError::InvalidField("clear_hud.source"))?,
            })
        }
        HalOpcode::CmdSetVehicleSetting => {
            let (key_id, key, value) = decode_setting_payload(payload, false)?;
            Ok(HalCommand::SetVehicleSetting { key_id, key, value })
        }
        HalOpcode::CmdMaintenanceAction => Ok(HalCommand::MaintenanceAction(
            decode_maintenance_action(payload)?,
        )),
        HalOpcode::CmdBtStartPairing => Ok(HalCommand::BtStartPairing),
        HalOpcode::CmdBtCancelPairing => Ok(HalCommand::BtCancelPairing),
        HalOpcode::CmdBtRespondSsp => {
            require_len(payload, 4)?;
            Ok(HalCommand::BtRespondSsp {
                accepted: payload[0] != 0,
                address: extract_bt_address(&payload[4..])?,
            })
        }
        HalOpcode::CmdBtConnect => Ok(HalCommand::BtConnect {
            address: extract_bt_address(payload)?,
        }),
        HalOpcode::CmdBtDisconnect => Ok(HalCommand::BtDisconnect {
            address: extract_bt_address(payload)?,
        }),
        HalOpcode::CmdBtForget => Ok(HalCommand::BtForget {
            address: extract_bt_address(payload)?,
        }),
        HalOpcode::CmdBtClearAll => Ok(HalCommand::BtClearAll),
        other => Err(ProtocolError::UnknownOpcode(other as u16)),
    }
}

pub(super) fn decode_command(op: HalOpcode, payload: &[u8]) -> Result<HalCommand, ProtocolError> {
    match op {
        HalOpcode::CmdSetVolume
        | HalOpcode::CmdSetMediaSource
        | HalOpcode::CmdAdjustVolume
        | HalOpcode::CmdSetMute
        | HalOpcode::CmdSetAudioFocus
        | HalOpcode::CmdSetVolumeHudHold
        | HalOpcode::CmdSetEq
        | HalOpcode::CmdSetBrightness
        | HalOpcode::CmdSetBrightnessStep
        | HalOpcode::CmdSetNightMode
        | HalOpcode::CmdSetScreenOff
        | HalOpcode::CmdSetScreenOffTimeout
        | HalOpcode::CmdClaimDrmMaster
        | HalOpcode::CmdSetNightTrimStep
        | HalOpcode::CmdDrmYielded
        | HalOpcode::CmdSetBacklightScale => decode_audio_display_cmd(op, payload),
        HalOpcode::CmdTuneRadio
        | HalOpcode::CmdReleaseTuner
        | HalOpcode::CmdSeekRadio
        | HalOpcode::CmdSetHudNav
        | HalOpcode::CmdSetHudBrightness
        | HalOpcode::CmdClearHud
        | HalOpcode::CmdSetVehicleSetting
        | HalOpcode::CmdMaintenanceAction
        | HalOpcode::CmdBtStartPairing
        | HalOpcode::CmdBtCancelPairing
        | HalOpcode::CmdBtRespondSsp
        | HalOpcode::CmdBtConnect
        | HalOpcode::CmdBtDisconnect
        | HalOpcode::CmdBtForget
        | HalOpcode::CmdBtClearAll => decode_vehicle_bt_cmd(op, payload),
        HalOpcode::CmdSetRadioCoex => {
            require_len(payload, 4)?;
            Ok(HalCommand::SetRadioCoex {
                wifi_priority: payload[0] != 0,
            })
        }
        HalOpcode::CmdEvictWifiSta => {
            require_len(payload, 4)?;
            Ok(HalCommand::EvictWifiSta {
                ipv4: [payload[0], payload[1], payload[2], payload[3]],
            })
        }
        HalOpcode::CmdPowerHold => {
            require_len(payload, 4)?;
            Ok(HalCommand::PowerHold {
                hold: payload[0] != 0,
            })
        }
        HalOpcode::CmdGuestReady => Ok(HalCommand::GuestReady {
            caps: read_u32_le(payload, 0)?,
        }),
        HalOpcode::CmdPowerdownReady => Ok(HalCommand::PowerdownReady),
        HalOpcode::CmdGuestHeartbeat => Ok(HalCommand::GuestHeartbeat {
            seq: read_u32_le(payload, 0)?,
        }),
        HalOpcode::CmdSyncGuestStorage => Ok(HalCommand::SyncGuestStorage),
        HalOpcode::CmdRebootStock => Ok(HalCommand::RebootStock),
        HalOpcode::CmdUninstall => Ok(HalCommand::Uninstall),
        HalOpcode::CmdUsbUpdate => match payload.len() {
            0 => Ok(HalCommand::UsbUpdate {
                mode: UsbUpdateMode::Install,
            }),
            1 => Ok(HalCommand::UsbUpdate {
                mode: UsbUpdateMode::try_from(payload[0])
                    .map_err(|_| ProtocolError::InvalidField("usb_update.mode"))?,
            }),
            _ => Err(ProtocolError::InvalidField("usb_update.len")),
        },
        HalOpcode::CmdDumpFlightRecorder => Ok(HalCommand::DumpFlightRecorder),
        HalOpcode::CmdEnterBootMenu => Ok(HalCommand::EnterBootMenu),
        HalOpcode::CmdPing => Ok(HalCommand::Ping),
        HalOpcode::CmdCameraTestPattern => {
            require_len(payload, 4)?;
            Ok(HalCommand::CameraTestPattern {
                enabled: payload[0] != 0,
            })
        }
        HalOpcode::CmdDisc => Ok(HalCommand::Disc(disc::decode_disc_command(payload)?)),
        HalOpcode::CmdHdRadio => Ok(HalCommand::HdRadio(hd_radio::decode_hd_radio_command(
            payload,
        )?)),
        HalOpcode::CmdRadioSearch => Ok(HalCommand::RadioSearch(
            radio_search::decode_radio_search_command(payload)?,
        )),
        HalOpcode::CmdSimInject => Ok(HalCommand::SimInject(decode_sim_inject(payload)?)),
        other => Err(ProtocolError::UnknownOpcode(other as u16)),
    }
}
