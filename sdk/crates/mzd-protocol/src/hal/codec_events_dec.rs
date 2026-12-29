// SPDX-License-Identifier: GPL-3.0-or-later
//! `HalEvent` binary wire decoder.

use super::codec_extended::*;
use super::codec_fixed::*;
use super::*;
use crate::dmabuf::CameraSignalState;
use crate::layer1_ext::{
    decode_bt_device_bonded, decode_bt_pairing_ended, DisplayPowerMode,
    AUDIO_FLAG_HAS_OUTPUT_READY, AUDIO_FLAG_OUTPUT_READY, POWER_FLAG_HAS_DISPLAY_MODE,
};
use crate::tlv::{tlv_as_str, TlvIter};
use std::collections::BTreeMap;

fn decode_audio_event(payload: &[u8]) -> Result<HalEvent, ProtocolError> {
    require_len(payload, 12)?;
    let flags = payload[7];
    let mut eq = BTreeMap::new();
    for item in TlvIter::new(&payload[12..]) {
        let (tag, val) = item?;
        if tag == tlv_tags::EQ_ENTRY {
            require_len(val, 2)?;
            let param = AudioEqParam::try_from(val[0])
                .map_err(|_| ProtocolError::InvalidField("audio.eq.param"))?;
            eq.insert(param, val[1] as i8);
        }
    }
    Ok(HalEvent::Audio {
        active_stream: AudioStream::try_from(payload[0])
            .map_err(|_| ProtocolError::InvalidField("audio.active_stream"))?,
        latched_stream: AudioStream::try_from(payload[1])
            .map_err(|_| ProtocolError::InvalidField("audio.latched_stream"))?,
        volume: payload[2],
        media_volume: payload[3],
        nav_volume: payload[4],
        call_volume: payload[5],
        max_volume: payload[6],
        muted: (flags & (1 << 0)) != 0,
        ducked: (flags & (1 << 1)) != 0,
        mic_enabled: (flags & (1 << 2)) != 0,
        bose_amp: (flags & (1 << 3)) != 0,
        // Pre-0.4.9 v1 daemons omit AUDIO_FLAG_HAS_OUTPUT_READY (bit 4 == 0) and EvtAudio has
        // no display_power_mode field, so legacy frames decode as `true`. Guests needing Stealth
        // Pre-Wake / Quiescing parity against older daemons should gate with
        // `display_power_mode.is_awake() && audio_output_ready` or read
        // `MzdStateShm::is_audio_output_ready()` (matching C11 `mzd_evt_audio_output_ready()`).
        audio_output_ready: if (flags & AUDIO_FLAG_HAS_OUTPUT_READY) != 0 {
            (flags & AUDIO_FLAG_OUTPUT_READY) != 0
        } else {
            true
        },
        eq,
    })
}

fn decode_display_event(payload: &[u8]) -> Result<HalEvent, ProtocolError> {
    require_len(payload, 8)?;
    let flags = payload[2];
    let mut last_wake = None;
    for item in TlvIter::new(&payload[8..]) {
        let (tag, val) = item?;
        if tag == tlv_tags::LAST_WAKE {
            last_wake = Some(tlv_as_str(val)?.to_owned());
        }
    }
    Ok(HalEvent::Display {
        backlight_pct: payload[0],
        scrim_alpha: payload[1],
        night_mode: (flags & (1 << 0)) != 0,
        screen_off: (flags & (1 << 1)) != 0,
        drm_failover: (flags & (1 << 2)) != 0,
        reverse_override: (flags & (1 << 3)) != 0,
        last_wake,
    })
}

fn decode_power_event(payload: &[u8]) -> Result<HalEvent, ProtocolError> {
    require_len(payload, 8)?;
    let flags = payload[1];
    let batt_raw = read_u16_le(payload, 2)?;
    let battery_mv =
        (batt_raw > 0 && batt_raw <= crate::MAX_PLAUSIBLE_BATTERY_MV).then_some(batt_raw);
    let power_phase = PowerPhase::try_from(payload[4])
        .map_err(|_| ProtocolError::InvalidField("power.power_phase"))?;
    let acc_on = (flags & (1 << 0)) != 0;
    let stealth_dark = (flags & (1 << 2)) != 0;
    let quiescing = (flags & (1 << 3)) != 0;
    let display_power_mode = if (flags & POWER_FLAG_HAS_DISPLAY_MODE) != 0 {
        DisplayPowerMode::try_from(payload[5])
            .map_err(|_| ProtocolError::InvalidField("power.display_power_mode"))?
    } else {
        DisplayPowerMode::derive_from_power_fields(stealth_dark, quiescing, power_phase)
    };
    Ok(HalEvent::Power {
        ignition: IgnitionState::try_from(payload[0])
            .map_err(|_| ProtocolError::InvalidField("power.ignition"))?,
        acc_on,
        prewake_active: (flags & (1 << 1)) != 0,
        stealth_dark,
        quiescing,
        power_hold_active: (flags & (1 << 4)) != 0,
        battery_fresh: (flags & (1 << 5)) != 0,
        power_phase,
        display_power_mode,
        battery_mv,
    })
}

fn decode_tuner_event(payload: &[u8]) -> Result<HalEvent, ProtocolError> {
    require_len(payload, 12)?;
    let freq_khz = read_u32_le(payload, 0)?;
    let band =
        RadioBand::try_from(payload[4]).map_err(|_| ProtocolError::InvalidField("tuner.band"))?;
    let signal = payload[5];
    let hd_subchannel = (payload[6] != 0xFF).then_some(payload[6]);
    let stereo = (payload[7] & 1) != 0;

    let mut station = None;
    let mut radio_text = None;
    let mut pty = None;
    for item in TlvIter::new(&payload[12..]) {
        let (tag, val) = item?;
        match tag {
            tlv_tags::STATION_NAME => station = Some(tlv_as_str(val)?.to_owned()),
            tlv_tags::RADIO_TEXT => radio_text = Some(tlv_as_str(val)?.to_owned()),
            tlv_tags::PTY_TEXT => pty = Some(tlv_as_str(val)?.to_owned()),
            _ => {}
        }
    }
    Ok(HalEvent::Tuner {
        band,
        freq_khz,
        station,
        radio_text,
        pty,
        stereo,
        signal,
        hd_subchannel,
    })
}

fn decode_bluetooth_event(payload: &[u8]) -> Result<HalEvent, ProtocolError> {
    require_len(payload, 8)?;
    let remaining_s = read_u16_le(payload, 0)?;
    let flags = payload[2];
    let mut adapter_name = String::new();
    let mut devices = Vec::new();
    let mut fault = None;
    for item in TlvIter::new(&payload[8..]) {
        let (tag, val) = item?;
        match tag {
            tlv_tags::BT_ADAPTER_NAME => adapter_name = tlv_as_str(val)?.to_owned(),
            tlv_tags::BT_DEVICE => devices.push(decode_bt_device_tlv(val)?),
            tlv_tags::BT_FAULT => fault = Some(tlv_as_str(val)?.to_owned()),
            _ => {}
        }
    }
    Ok(HalEvent::Bluetooth {
        adapter_name,
        discoverable: (flags & BT_FLAG_DISCOVERABLE) != 0,
        remaining_s,
        pairable: (flags & BT_FLAG_PAIRABLE) != 0,
        bt_ready: (flags & BT_FLAG_READY) != 0,
        devices,
        fault,
    })
}

fn decode_bt_ssp_request(payload: &[u8]) -> Result<HalEvent, ProtocolError> {
    require_len(payload, 4)?;
    let passkey = read_u32_le(payload, 0)?;
    let mut address = String::new();
    let mut name = String::new();
    for item in TlvIter::new(&payload[4..]) {
        let (tag, val) = item?;
        match tag {
            tlv_tags::BT_ADDRESS => address = tlv_as_str(val)?.to_owned(),
            tlv_tags::BT_NAME => name = tlv_as_str(val)?.to_owned(),
            _ => {}
        }
    }
    Ok(HalEvent::BtSspRequest {
        address,
        name,
        passkey,
    })
}

fn decode_flight_recorder_event(payload: &[u8]) -> Result<HalEvent, ProtocolError> {
    require_len(payload, 12)?;
    let chunk_index = read_u16_le(payload, 0)?;
    let total_chunks = read_u16_le(payload, 2)?;
    let total_entries = read_u32_le(payload, 4)?;
    let dropped_entries = read_u32_le(payload, 8)?;
    let mut text = String::new();
    for item in TlvIter::new(&payload[12..]) {
        let (tag, val) = item?;
        if tag == tlv_tags::FLIGHT_LOG {
            text = tlv_as_str(val)?.to_owned();
        }
    }
    Ok(HalEvent::FlightRecorder {
        chunk_index,
        total_chunks,
        total_entries,
        dropped_entries,
        text,
    })
}

fn decode_core_simple_event(op: HalOpcode, payload: &[u8]) -> Result<HalEvent, ProtocolError> {
    match op {
        HalOpcode::EvtReverse => {
            require_len(payload, 4)?;
            Ok(HalEvent::Reverse {
                engaged: payload[0] != 0,
                source: ReverseSource::try_from(payload[1])
                    .map_err(|_| ProtocolError::InvalidField("reverse.source"))?,
            })
        }
        HalOpcode::EvtCamera => {
            require_len(payload, 4)?;
            Ok(HalEvent::Camera {
                signal: match payload[0] {
                    0 => CameraSignalState::Unknown,
                    1 => CameraSignalState::NoSignal,
                    2 => CameraSignalState::Locked,
                    _ => return Err(ProtocolError::InvalidField("camera.signal")),
                },
                standard: VideoStandard::try_from(payload[1])
                    .map_err(|_| ProtocolError::InvalidField("camera.standard"))?,
                power_good: payload[2] != 0,
            })
        }
        HalOpcode::EvtShutdownRequested => {
            require_len(payload, 8)?;
            Ok(HalEvent::ShutdownRequested {
                reason: ShutdownReason::try_from(payload[0])
                    .map_err(|_| ProtocolError::InvalidField("shutdown.reason"))?,
                deadline_ms: read_u32_le(payload, 4)?,
            })
        }
        HalOpcode::EvtWatchdogHeartbeat => {
            require_len(payload, 16)?;
            Ok(HalEvent::WatchdogHeartbeat {
                seq: read_u32_le(payload, 0)?,
                uptime_ms: read_u64_le(payload, 8)?,
            })
        }
        HalOpcode::EvtVehicle => {
            require_len(payload, 12)?;
            let flags = payload[6];
            Ok(HalEvent::Vehicle {
                speed_kph_x10: read_u16_le(payload, 0)?,
                steering_deg_x10: read_i16_le(payload, 2)?,
                gear: VehicleGear::try_from(payload[4])
                    .map_err(|_| ProtocolError::InvalidField("vehicle.gear"))?,
                dimmer_level: payload[5],
                parking_brake: (flags & (1 << 0)) != 0,
                night_mode: (flags & (1 << 1)) != 0,
            })
        }
        HalOpcode::EvtLifecycle => {
            require_len(payload, 8)?;
            let flags = payload[2];
            Ok(HalEvent::Lifecycle {
                storage: GuestStorageBacking::try_from(payload[0])
                    .map_err(|_| ProtocolError::InvalidField("lifecycle.storage"))?,
                interlock_block: InterlockBlock::try_from(payload[1])
                    .map_err(|_| ProtocolError::InvalidField("lifecycle.interlock_block"))?,
                can_reboot_stock: (flags & (1 << 0)) != 0,
                can_uninstall: (flags & (1 << 1)) != 0,
                usb_update_ready: (flags & (1 << 2)) != 0,
                first_boot_notice: (flags & (1 << 3)) != 0,
            })
        }
        HalOpcode::EvtVolumeUi => {
            require_len(payload, 8)?;
            Ok(HalEvent::VolumeUi(VolumeUiEvent {
                display_stream: AudioStream::try_from(payload[0])
                    .map_err(|_| ProtocolError::InvalidField("volume_ui.display_stream"))?,
                latched_stream: AudioStream::try_from(payload[1])
                    .map_err(|_| ProtocolError::InvalidField("volume_ui.latched_stream"))?,
                level: payload[2],
                max_level: payload[3],
                music_muted: payload[4] != 0,
                user_initiated: payload[5] != 0,
                event_origin: VolumeEventOrigin::try_from(payload[6])
                    .map_err(|_| ProtocolError::InvalidField("volume_ui.event_origin"))?,
            }))
        }
        HalOpcode::EvtYieldDrmMaster => {
            require_len(payload, 4)?;
            Ok(HalEvent::YieldDrmMaster {
                reason: DrmYieldReason::try_from(payload[0])
                    .map_err(|_| ProtocolError::InvalidField("yield_drm.reason"))?,
                deadline_ms: read_u16_le(payload, 2)?,
            })
        }
        other => Err(ProtocolError::UnknownOpcode(other as u16)),
    }
}

pub(super) fn decode_event(op: HalOpcode, payload: &[u8]) -> Result<HalEvent, ProtocolError> {
    match op {
        HalOpcode::EvtReverse
        | HalOpcode::EvtCamera
        | HalOpcode::EvtShutdownRequested
        | HalOpcode::EvtWatchdogHeartbeat
        | HalOpcode::EvtVehicle
        | HalOpcode::EvtLifecycle
        | HalOpcode::EvtVolumeUi
        | HalOpcode::EvtYieldDrmMaster => decode_core_simple_event(op, payload),
        HalOpcode::EvtCameraMode => {
            let [boot, actual, next, access] = *payload else {
                return Err(ProtocolError::InvalidField("camera_mode.len"));
            };
            let actual = match actual {
                0 => None,
                1 | 2 => Some(CameraMode::try_from(actual)?),
                _ => return Err(ProtocolError::InvalidField("camera_mode.actual")),
            };
            Ok(HalEvent::CameraMode(CameraModeStatus {
                boot: CameraMode::try_from(boot)?,
                actual,
                next: CameraMode::try_from(next)?,
                access: CameraModeAccess::try_from(access)?,
            }))
        }
        HalOpcode::EvtAudio => decode_audio_event(payload),
        HalOpcode::EvtDisplay => decode_display_event(payload),
        HalOpcode::EvtPower => decode_power_event(payload),
        HalOpcode::EvtDoorUnlockWake => Ok(HalEvent::DoorUnlockWake),
        HalOpcode::EvtTunerState => {
            require_len(payload, 8)?;
            let freq_khz = read_u32_le(payload, 0)?;
            let state = TunerState::try_from(payload[4])
                .map_err(|_| ProtocolError::InvalidField("tuner_state.state"))?;
            if (state == TunerState::Tuned) != (freq_khz != 0) {
                return Err(ProtocolError::InvalidField("tuner_state.freq_khz"));
            }
            Ok(HalEvent::TunerState { state, freq_khz })
        }
        HalOpcode::EvtTuner => decode_tuner_event(payload),
        HalOpcode::EvtBluetooth => decode_bluetooth_event(payload),
        HalOpcode::EvtBtSspRequest => decode_bt_ssp_request(payload),
        HalOpcode::EvtBtSspCleared => Ok(HalEvent::BtSspCleared),
        HalOpcode::EvtBtDeviceBonded => {
            let (mac, name, connected, repaired) = decode_bt_device_bonded(payload)?;
            Ok(HalEvent::BtDeviceBonded {
                mac,
                name,
                connected,
                repaired,
            })
        }
        HalOpcode::EvtBtPairingEnded => Ok(HalEvent::BtPairingEnded {
            reason: decode_bt_pairing_ended(payload)?,
        }),
        HalOpcode::EvtVehicleSetting => {
            let (key_id, key, value) = decode_setting_payload(payload, true)?;
            Ok(HalEvent::VehicleSetting { key_id, key, value })
        }
        HalOpcode::EvtFlightRecorder => decode_flight_recorder_event(payload),
        HalOpcode::EvtTimeObservation => {
            Ok(HalEvent::TimeObservation(decode_time_observation(payload)?))
        }
        HalOpcode::EvtUsbBundleReady => {
            Ok(HalEvent::UsbBundleReady(decode_usb_bundle_info(payload)?))
        }
        HalOpcode::EvtPowertrain => Ok(HalEvent::Powertrain(decode_powertrain_telemetry(payload)?)),
        HalOpcode::EvtGnssFix => Ok(HalEvent::GnssFix(decode_gnss_fix(payload)?)),
        HalOpcode::EvtVehicleCapabilities => Ok(HalEvent::VehicleCapabilities(
            decode_vehicle_capabilities_event(payload)?,
        )),
        HalOpcode::EvtKeylessAndDriver => Ok(HalEvent::KeylessAndDriver(
            decode_keyless_driver_event(payload)?,
        )),
        HalOpcode::EvtBodyLightingWipers => Ok(HalEvent::BodyLightingWipers(
            decode_body_lighting_wipers_event(payload)?,
        )),
        HalOpcode::EvtSafetyAndAdas => {
            Ok(HalEvent::SafetyAndAdas(decode_safety_adas_event(payload)?))
        }
        HalOpcode::EvtParkingSensors => Ok(HalEvent::ParkingSensors(decode_parking_sensors_event(
            payload,
        )?)),
        HalOpcode::EvtVehicleDynamics => Ok(HalEvent::VehicleDynamics(
            decode_vehicle_dynamics_event(payload)?,
        )),
        HalOpcode::EvtEnergyEconomy => Ok(HalEvent::EnergyEconomy(decode_energy_economy(payload)?)),
        HalOpcode::EvtHudStatus => Ok(HalEvent::HudStatus(decode_hud_status_event(payload)?)),
        HalOpcode::EvtMaintenance => Ok(HalEvent::Maintenance(decode_maintenance_event(payload)?)),
        HalOpcode::EvtVehicleWarnings => Ok(HalEvent::VehicleWarnings(
            decode_vehicle_warnings_event(payload)?,
        )),
        HalOpcode::EvtVehicleClock => {
            Ok(HalEvent::VehicleClock(decode_vehicle_clock_event(payload)?))
        }
        other => Err(ProtocolError::UnknownOpcode(other as u16)),
    }
}
