// SPDX-License-Identifier: GPL-3.0-or-later
//! `SimInject` (`0x0F00`) binary wire encoder and decoder.

use super::codec_extended::*;
use super::codec_fixed::*;
use super::*;
use crate::dmabuf::CameraSignalState;
use crate::input::MzdInputEvent;
use crate::tlv::{push_tlv_str, tlv_as_str, TlvIter};

#[inline]
fn sim_buf(kind: u8, tail: &[u8]) -> Vec<u8> {
    let mut p = Vec::with_capacity(4 + tail.len());
    p.extend_from_slice(&[kind, 0, 0, 0]);
    p.extend_from_slice(tail);
    p
}

fn encode_sim_tuner(
    band: RadioBand,
    freq_khz: u32,
    signal: u8,
    stereo: bool,
    station: Option<&str>,
    radio_text: Option<&str>,
) -> Result<Vec<u8>, ProtocolError> {
    let mut p = Vec::with_capacity(32);
    p.extend_from_slice(&[8, 0, 0, 0]);
    p.extend_from_slice(&freq_khz.to_le_bytes());
    p.extend_from_slice(&[band as u8, signal, u8::from(stereo), 0]);
    if let Some(s) = station {
        push_tlv_str(&mut p, tlv_tags::STATION_NAME, s)?;
    }
    if let Some(s) = radio_text {
        push_tlv_str(&mut p, tlv_tags::RADIO_TEXT, s)?;
    }
    Ok(p)
}

fn encode_sim_bt_ssp(
    address: &str,
    name: &str,
    passkey: u32,
    clear: bool,
) -> Result<Vec<u8>, ProtocolError> {
    let mut p = Vec::with_capacity(40);
    p.extend_from_slice(&[17, 0, 0, 0]);
    p.extend_from_slice(&passkey.to_le_bytes());
    p.extend_from_slice(&[u8::from(clear), 0, 0, 0]);
    if !address.is_empty() {
        push_tlv_str(&mut p, tlv_tags::BT_ADDRESS, address)?;
    }
    if !name.is_empty() {
        push_tlv_str(&mut p, tlv_tags::BT_NAME, name)?;
    }
    Ok(p)
}

pub(super) fn encode_sim_inject(sim: &SimInject) -> Result<Vec<u8>, ProtocolError> {
    let out = match sim {
        SimInject::Disc(sim) => sim_buf(31, &disc::encode_sim_disc(*sim)),
        SimInject::HdRadio(state) => sim_buf(29, &hd_radio::encode_hd_radio_state(state)?),
        SimInject::Aux { connected } => sim_buf(30, &[u8::from(*connected), 0, 0, 0]),
        SimInject::Reverse { engaged, source } => {
            sim_buf(1, &[u8::from(*engaged), *source as u8, 0, 0])
        }
        SimInject::Acc { on, ignition } => sim_buf(2, &[u8::from(*on), *ignition as u8, 0, 0]),
        SimInject::DoorUnlockWake => sim_buf(3, &[]),
        SimInject::BatteryMv { mv } => {
            let b = mv.to_le_bytes();
            sim_buf(4, &[b[0], b[1], 0, 0])
        }
        SimInject::Vehicle {
            speed_kph_x10,
            steering_deg_x10,
            gear,
            parking_brake,
        } => {
            let mut p = sim_buf(5, &[]);
            p.extend_from_slice(&speed_kph_x10.to_le_bytes());
            p.extend_from_slice(&steering_deg_x10.to_le_bytes());
            p.extend_from_slice(&[*gear as u8, u8::from(*parking_brake), 0, 0]);
            p
        }
        SimInject::Illumination {
            night_mode,
            dimmer_level,
        } => sim_buf(6, &[u8::from(*night_mode), *dimmer_level, 0, 0]),
        SimInject::Input(ev) => sim_buf(7, &ev.to_le_bytes()),
        SimInject::Tuner {
            band,
            freq_khz,
            signal,
            stereo,
            station,
            radio_text,
        } => encode_sim_tuner(
            *band,
            *freq_khz,
            *signal,
            *stereo,
            station.as_deref(),
            radio_text.as_deref(),
        )?,
        SimInject::AmpProfile { bose_amp } => sim_buf(9, &[u8::from(*bose_amp), 0, 0, 0]),
        SimInject::CameraSignal {
            signal,
            standard,
            power_good,
        } => sim_buf(
            10,
            &[*signal as u8, *standard as u8, u8::from(*power_good), 0],
        ),
        SimInject::TimeObservation(obs) => sim_buf(11, &encode_time_observation(obs)),
        SimInject::UsbBundle(info) => sim_buf(12, &encode_usb_bundle_info(info)?),
        SimInject::Powertrain(pt) => sim_buf(13, &encode_powertrain_telemetry(pt)),
        SimInject::GnssFix(fix) => sim_buf(14, &encode_gnss_fix(fix)?),
        SimInject::EnergyEconomy(eem) => sim_buf(15, &encode_energy_economy(eem)),
        SimInject::Maintenance(maint) => sim_buf(16, &encode_maintenance_event(maint)),
        SimInject::BtSsp {
            address,
            name,
            passkey,
            clear,
        } => encode_sim_bt_ssp(address, name, *passkey, *clear)?,
        SimInject::BtDevices(devices) => {
            let mut p = sim_buf(18, &[]);
            for dev in devices {
                push_bt_device_tlv(&mut p, dev)?;
            }
            p
        }
        SimInject::KeylessAndDriver(k) => sim_buf(19, &encode_keyless_driver_event(k)),
        SimInject::BodyLightingWipers(b) => sim_buf(20, &encode_body_lighting_wipers_event(b)),
        SimInject::SafetyAndAdas(s) => sim_buf(21, &encode_safety_adas_event(s)),
        SimInject::VehicleClock(vc) => sim_buf(22, &encode_vehicle_clock_event(vc)),
        SimInject::VehicleCapabilities(caps) => {
            sim_buf(23, &encode_vehicle_capabilities_event(caps))
        }
        SimInject::ParkingSensors(ps) => sim_buf(24, &encode_parking_sensors_event(ps)),
        SimInject::VehicleDynamics(dyn_ev) => sim_buf(25, &encode_vehicle_dynamics_event(dyn_ev)),
        SimInject::HudStatus(hud) => sim_buf(26, &encode_hud_status_event(hud)),
        SimInject::VehicleWarnings(warn) => sim_buf(27, &encode_vehicle_warnings_event(warn)),
        SimInject::AudioOutputReady { ready } => sim_buf(28, &[u8::from(*ready), 0, 0, 0]),
    };
    Ok(out)
}

fn decode_sim_core(kind: u8, body: &[u8]) -> Result<SimInject, ProtocolError> {
    match kind {
        1 => {
            require_len(body, 4)?;
            Ok(SimInject::Reverse {
                engaged: body[0] != 0,
                source: ReverseSource::try_from(body[1])
                    .map_err(|_| ProtocolError::InvalidField("sim.reverse.source"))?,
            })
        }
        2 => {
            require_len(body, 4)?;
            Ok(SimInject::Acc {
                on: body[0] != 0,
                ignition: IgnitionState::try_from(body[1])
                    .map_err(|_| ProtocolError::InvalidField("sim.acc.ignition"))?,
            })
        }
        3 => Ok(SimInject::DoorUnlockWake),
        4 => {
            require_len(body, 4)?;
            Ok(SimInject::BatteryMv {
                mv: read_u16_le(body, 0)?,
            })
        }
        5 => {
            require_len(body, 8)?;
            Ok(SimInject::Vehicle {
                speed_kph_x10: read_u16_le(body, 0)?,
                steering_deg_x10: read_i16_le(body, 2)?,
                gear: VehicleGear::try_from(body[4])
                    .map_err(|_| ProtocolError::InvalidField("sim.vehicle.gear"))?,
                parking_brake: body[5] != 0,
            })
        }
        6 => {
            require_len(body, 4)?;
            Ok(SimInject::Illumination {
                night_mode: body[0] != 0,
                dimmer_level: body[1],
            })
        }
        7 => {
            require_len(body, MzdInputEvent::WIRE_LEN)?;
            let raw: [u8; 16] = body[..16]
                .try_into()
                .map_err(|_| ProtocolError::Truncated)?;
            Ok(SimInject::Input(MzdInputEvent::from_le_bytes(&raw)))
        }
        9 => {
            require_len(body, 4)?;
            Ok(SimInject::AmpProfile {
                bose_amp: body[0] != 0,
            })
        }
        10 => {
            require_len(body, 4)?;
            Ok(SimInject::CameraSignal {
                signal: match body[0] {
                    0 => CameraSignalState::Unknown,
                    1 => CameraSignalState::NoSignal,
                    2 => CameraSignalState::Locked,
                    _ => return Err(ProtocolError::InvalidField("sim.camera.signal")),
                },
                standard: VideoStandard::try_from(body[1])
                    .map_err(|_| ProtocolError::InvalidField("sim.camera.standard"))?,
                power_good: body[2] != 0,
            })
        }
        _ => Err(ProtocolError::InvalidField("sim.kind")),
    }
}

fn decode_sim_tuner(body: &[u8]) -> Result<SimInject, ProtocolError> {
    require_len(body, 8)?;
    let freq_khz = read_u32_le(body, 0)?;
    let band =
        RadioBand::try_from(body[4]).map_err(|_| ProtocolError::InvalidField("sim.tuner.band"))?;
    let signal = body[5];
    let stereo = body[6] != 0;
    let mut station = None;
    let mut radio_text = None;
    for item in TlvIter::new(&body[8..]) {
        let (tag, val) = item?;
        match tag {
            tlv_tags::STATION_NAME => station = Some(tlv_as_str(val)?.to_owned()),
            tlv_tags::RADIO_TEXT => radio_text = Some(tlv_as_str(val)?.to_owned()),
            _ => {}
        }
    }
    Ok(SimInject::Tuner {
        band,
        freq_khz,
        signal,
        stereo,
        station,
        radio_text,
    })
}

fn decode_sim_bt_ssp(body: &[u8]) -> Result<SimInject, ProtocolError> {
    require_len(body, 8)?;
    let passkey = read_u32_le(body, 0)?;
    let clear = body[4] != 0;
    let mut address = String::new();
    let mut name = String::new();
    for item in TlvIter::new(&body[8..]) {
        let (tag, val) = item?;
        match tag {
            tlv_tags::BT_ADDRESS => address = tlv_as_str(val)?.to_owned(),
            tlv_tags::BT_NAME => name = tlv_as_str(val)?.to_owned(),
            _ => {}
        }
    }
    Ok(SimInject::BtSsp {
        address,
        name,
        passkey,
        clear,
    })
}

pub(super) fn decode_sim_inject(payload: &[u8]) -> Result<SimInject, ProtocolError> {
    require_len(payload, 4)?;
    let body = &payload[4..];
    match payload[0] {
        k @ (1..=7 | 9..=10) => decode_sim_core(k, body),
        8 => decode_sim_tuner(body),
        11 => Ok(SimInject::TimeObservation(decode_time_observation(body)?)),
        12 => Ok(SimInject::UsbBundle(decode_usb_bundle_info(body)?)),
        13 => Ok(SimInject::Powertrain(decode_powertrain_telemetry(body)?)),
        14 => Ok(SimInject::GnssFix(decode_gnss_fix(body)?)),
        15 => Ok(SimInject::EnergyEconomy(decode_energy_economy(body)?)),
        16 => Ok(SimInject::Maintenance(decode_maintenance_event(body)?)),
        17 => decode_sim_bt_ssp(body),
        18 => {
            let mut devices = Vec::new();
            for item in TlvIter::new(body) {
                let (tag, val) = item?;
                if tag == tlv_tags::BT_DEVICE {
                    devices.push(decode_bt_device_tlv(val)?);
                }
            }
            Ok(SimInject::BtDevices(devices))
        }
        19 => Ok(SimInject::KeylessAndDriver(decode_keyless_driver_event(
            body,
        )?)),
        20 => Ok(SimInject::BodyLightingWipers(
            decode_body_lighting_wipers_event(body)?,
        )),
        21 => Ok(SimInject::SafetyAndAdas(decode_safety_adas_event(body)?)),
        22 => Ok(SimInject::VehicleClock(decode_vehicle_clock_event(body)?)),
        23 => Ok(SimInject::VehicleCapabilities(
            decode_vehicle_capabilities_event(body)?,
        )),
        24 => Ok(SimInject::ParkingSensors(decode_parking_sensors_event(
            body,
        )?)),
        25 => Ok(SimInject::VehicleDynamics(decode_vehicle_dynamics_event(
            body,
        )?)),
        26 => Ok(SimInject::HudStatus(decode_hud_status_event(body)?)),
        27 => Ok(SimInject::VehicleWarnings(decode_vehicle_warnings_event(
            body,
        )?)),
        28 => {
            require_len(body, 4)?;
            Ok(SimInject::AudioOutputReady {
                ready: body[0] != 0,
            })
        }
        31 => Ok(SimInject::Disc(disc::decode_sim_disc(body)?)),
        29 => Ok(SimInject::HdRadio(hd_radio::decode_hd_radio_state(body)?)),
        30 => {
            let connected = *body.first().ok_or(ProtocolError::Truncated)? != 0;
            Ok(SimInject::Aux { connected })
        }
        _ => Err(ProtocolError::InvalidField("sim.kind")),
    }
}
