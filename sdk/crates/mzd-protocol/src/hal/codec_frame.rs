// SPDX-License-Identifier: GPL-3.0-or-later
//! `HalFrame::encode`/`decode` dispatch and `HalHello`/`HalAck` codecs.

use super::codec_cmd_dec::decode_command;
use super::codec_cmd_enc::encode_command;
use super::codec_events_dec::decode_event;
use super::codec_events_enc::encode_event;
use super::codec_fixed::{read_u16_le, read_u32_le, read_u64_le};
use super::*;
use crate::layer1_ext::{decode_veh_setting_desc, encode_veh_setting_desc};
use crate::tlv::{push_tlv, push_tlv_str, tlv_as_str, TlvIter};
use crate::MAX_HAL_PAYLOAD_BYTES;

pub(super) fn finish_frame(
    op: HalOpcode,
    flags: u16,
    status: u16,
    id: u32,
    payload: &[u8],
) -> Result<Vec<u8>, ProtocolError> {
    if payload.len() > MAX_HAL_PAYLOAD_BYTES {
        return Err(ProtocolError::PayloadTooLarge {
            max: MAX_HAL_PAYLOAD_BYTES,
            actual: payload.len(),
        });
    }
    let hdr = MzdHalHdr::new(op as u16, flags, status, id, payload.len() as u32);
    let mut out = Vec::with_capacity(MZD_HAL_HDR_SIZE + payload.len());
    out.extend_from_slice(&hdr.to_le_bytes());
    out.extend_from_slice(payload);
    Ok(out)
}

impl HalFrame {
    /// Encode this frame into exact wire bytes: `[MzdHalHdr (16 B) || payload]`.
    pub fn encode(&self) -> Result<Vec<u8>, ProtocolError> {
        match self {
            Self::Hello(h) => encode_hello(h),
            Self::Event(ev) => encode_event(ev),
            Self::Command { id, want_ack, cmd } => encode_command(*id, *want_ack, cmd),
            Self::Ack { id, ack } => encode_ack(*id, ack),
        }
    }

    /// Decode a complete binary wire frame (`[MzdHalHdr (16 B) || payload]`).
    pub fn decode(bytes: &[u8]) -> Result<Self, ProtocolError> {
        if bytes.len() < MZD_HAL_HDR_SIZE {
            return Err(ProtocolError::Truncated);
        }
        let raw_hdr: [u8; MZD_HAL_HDR_SIZE] = bytes[..MZD_HAL_HDR_SIZE]
            .try_into()
            .map_err(|_| ProtocolError::Truncated)?;
        let hdr = MzdHalHdr::from_le_bytes(&raw_hdr);
        if hdr.magic_ver != MZD_HAL_MAGIC_VER {
            return Err(ProtocolError::BadMagic {
                expected: MZD_HAL_MAGIC_VER,
                actual: hdr.magic_ver,
            });
        }
        let plen = hdr.payload_len as usize;
        if plen > MAX_HAL_PAYLOAD_BYTES {
            return Err(ProtocolError::PayloadTooLarge {
                max: MAX_HAL_PAYLOAD_BYTES,
                actual: plen,
            });
        }
        if bytes.len() != MZD_HAL_HDR_SIZE + plen {
            return Err(ProtocolError::Truncated);
        }
        Self::decode_parts(hdr, &bytes[MZD_HAL_HDR_SIZE..])
    }

    /// Decode using an already-validated header and exact payload slice.
    pub fn decode_parts(hdr: MzdHalHdr, payload: &[u8]) -> Result<Self, ProtocolError> {
        if hdr.magic_ver != MZD_HAL_MAGIC_VER {
            return Err(ProtocolError::BadMagic {
                expected: MZD_HAL_MAGIC_VER,
                actual: hdr.magic_ver,
            });
        }
        if payload.len() != hdr.payload_len as usize {
            return Err(ProtocolError::Truncated);
        }
        if payload.len() > MAX_HAL_PAYLOAD_BYTES {
            return Err(ProtocolError::PayloadTooLarge {
                max: MAX_HAL_PAYLOAD_BYTES,
                actual: payload.len(),
            });
        }
        let op = HalOpcode::try_from(hdr.op).map_err(ProtocolError::UnknownOpcode)?;
        match op {
            HalOpcode::EvtHello => Ok(Self::Hello(Box::new(decode_hello(payload)?))),
            HalOpcode::Ack => Ok(Self::Ack {
                id: hdr.id,
                ack: decode_ack(hdr, payload)?,
            }),
            HalOpcode::EvtReverse
            | HalOpcode::EvtCamera
            | HalOpcode::EvtAudio
            | HalOpcode::EvtDisplay
            | HalOpcode::EvtPower
            | HalOpcode::EvtDoorUnlockWake
            | HalOpcode::EvtShutdownRequested
            | HalOpcode::EvtWatchdogHeartbeat
            | HalOpcode::EvtVehicle
            | HalOpcode::EvtTunerState
            | HalOpcode::EvtTuner
            | HalOpcode::EvtBluetooth
            | HalOpcode::EvtBtSspRequest
            | HalOpcode::EvtBtSspCleared
            | HalOpcode::EvtVehicleSetting
            | HalOpcode::EvtLifecycle
            | HalOpcode::EvtVolumeUi
            | HalOpcode::EvtYieldDrmMaster
            | HalOpcode::EvtFlightRecorder
            | HalOpcode::EvtTimeObservation
            | HalOpcode::EvtUsbBundleReady
            | HalOpcode::EvtPowertrain
            | HalOpcode::EvtGnssFix
            | HalOpcode::EvtVehicleCapabilities
            | HalOpcode::EvtKeylessAndDriver
            | HalOpcode::EvtBodyLightingWipers
            | HalOpcode::EvtSafetyAndAdas
            | HalOpcode::EvtParkingSensors
            | HalOpcode::EvtVehicleDynamics
            | HalOpcode::EvtEnergyEconomy
            | HalOpcode::EvtHudStatus
            | HalOpcode::EvtMaintenance
            | HalOpcode::EvtVehicleWarnings
            | HalOpcode::EvtBtDeviceBonded
            | HalOpcode::EvtBtPairingEnded
            | HalOpcode::EvtVehicleClock
            | HalOpcode::EvtDisc
            | HalOpcode::EvtDiscNames
            | HalOpcode::EvtDiscList
            | HalOpcode::EvtHdRadio
            | HalOpcode::EvtRadioSearch => Ok(Self::Event(decode_event(op, payload)?)),
            _ => Ok(Self::Command {
                id: hdr.id,
                want_ack: (hdr.flags & HalFlags::WANT_ACK) != 0,
                cmd: decode_command(op, payload)?,
            }),
        }
    }
}

pub(super) fn encode_hello(h: &HalHello) -> Result<Vec<u8>, ProtocolError> {
    let mut p = Vec::with_capacity(160);
    p.extend_from_slice(&h.display[0].to_le_bytes());
    p.extend_from_slice(&h.display[1].to_le_bytes());
    let mut caps = 0u32;
    if h.has_backup_camera {
        caps |= 1 << 0;
    }
    if h.has_carplay {
        caps |= 1 << 1;
    }
    if h.has_tuner {
        caps |= 1 << 2;
    }
    if h.hud_live_tx_enabled {
        caps |= 1 << 3;
    }
    if h.bose_amp {
        caps |= 1 << 4;
    }
    if h.has_hud {
        caps |= 1 << 5;
    }
    if h.has_aux {
        caps |= 1 << 6;
    }
    p.extend_from_slice(&caps.to_le_bytes());
    p.push(h.hud_support as u8);
    p.push(h.max_volume);
    p.push(h.guest_storage.backing as u8);
    p.push(h.region as u8);
    p.extend_from_slice(&h.verified_eq_mask.to_le_bytes());
    p.extend_from_slice(&h.guest_storage.quota_bytes.to_le_bytes());
    p.extend_from_slice(&h.boot1_bytes.to_le_bytes());
    p.extend_from_slice(&h.verified_bcm_mask.to_le_bytes());
    p.extend_from_slice(&0u32.to_le_bytes()); // _reserved (aligns fixed header to 40 bytes)

    push_tlv_str(&mut p, tlv_tags::BOARD_ID, &h.board_id)?;
    push_tlv_str(&mut p, tlv_tags::GUEST_STORAGE_PATH, &h.guest_storage.path)?;

    for eq in &h.audio_eq {
        let entry = [
            eq.param as u8,
            eq.support as u8,
            eq.min as u8,
            eq.max as u8,
            eq.default as u8,
            u8::from(eq.live_tx),
            0,
            0,
        ];
        push_tlv(&mut p, tlv_tags::AUDIO_EQ_DESC, &entry)?;
    }

    for vs in &h.vehicle_settings {
        encode_veh_setting_desc(&mut p, vs)?;
    }

    finish_frame(HalOpcode::EvtHello, HalFlags::EVENT, 0, 0, &p)
}

pub(super) fn decode_hello(payload: &[u8]) -> Result<HalHello, ProtocolError> {
    if payload.len() < 40 {
        return Err(ProtocolError::Truncated);
    }
    let display = [read_u16_le(payload, 0)?, read_u16_le(payload, 2)?];
    let caps = read_u32_le(payload, 4)?;
    let hud_support = CapabilitySupport::try_from(payload[8])
        .map_err(|_| ProtocolError::InvalidField("hud_support"))?;
    let max_volume = payload[9];
    let backing = GuestStorageBacking::try_from(payload[10])
        .map_err(|_| ProtocolError::InvalidField("storage_backing"))?;
    let region =
        VehicleRegion::try_from(payload[11]).map_err(|_| ProtocolError::InvalidField("region"))?;
    let verified_eq_mask = read_u32_le(payload, 12)?;
    let quota_bytes = read_u64_le(payload, 16)?;
    let boot1_bytes = read_u64_le(payload, 24)?;
    let verified_bcm_mask = read_u32_le(payload, 32)?;

    let mut board_id = String::new();
    let mut storage_path = String::new();
    let mut audio_eq = Vec::new();
    let mut vehicle_settings = Vec::new();

    for item in TlvIter::new(&payload[40..]) {
        let (tag, val) = item?;
        match tag {
            tlv_tags::BOARD_ID => board_id = tlv_as_str(val)?.to_owned(),
            tlv_tags::GUEST_STORAGE_PATH => storage_path = tlv_as_str(val)?.to_owned(),
            tlv_tags::AUDIO_EQ_DESC => {
                if val.len() < 6 {
                    return Err(ProtocolError::Truncated);
                }
                audio_eq.push(AudioEqDescriptor {
                    param: AudioEqParam::try_from(val[0])
                        .map_err(|_| ProtocolError::InvalidField("audio_eq.param"))?,
                    support: CapabilitySupport::try_from(val[1])
                        .map_err(|_| ProtocolError::InvalidField("audio_eq.support"))?,
                    min: val[2] as i8,
                    max: val[3] as i8,
                    default: val[4] as i8,
                    live_tx: val[5] != 0,
                });
            }
            tlv_tags::VEH_SETTING_DESC => {
                vehicle_settings.push(decode_veh_setting_desc(val)?);
            }
            _ => {} // Unknown v1 additive TLV tag skipped cleanly.
        }
    }

    Ok(HalHello {
        board_id,
        display,
        has_backup_camera: (caps & (1 << 0)) != 0,
        has_carplay: (caps & (1 << 1)) != 0,
        has_tuner: (caps & (1 << 2)) != 0,
        has_aux: (caps & (1 << 6)) != 0,
        has_hud: (caps & (1 << 5)) != 0,
        hud_support,
        hud_live_tx_enabled: (caps & (1 << 3)) != 0,
        bose_amp: (caps & (1 << 4)) != 0,
        max_volume,
        region,
        boot1_bytes,
        verified_eq_mask,
        verified_bcm_mask,
        audio_eq,
        vehicle_settings,
        guest_storage: GuestStorageInfo {
            path: storage_path,
            backing,
            quota_bytes,
        },
    })
}

pub(super) fn encode_ack(id: u32, ack: &HalAck) -> Result<Vec<u8>, ProtocolError> {
    let mut flags = HalFlags::ACK;
    if ack.persisted {
        flags |= HalFlags::PERSISTED;
    }
    let mut p = Vec::new();
    if !ack.detail.is_empty() {
        push_tlv_str(&mut p, tlv_tags::DETAIL_TEXT, &ack.detail)?;
    }
    finish_frame(HalOpcode::Ack, flags, ack.status as u16, id, &p)
}

pub(super) fn decode_ack(hdr: MzdHalHdr, payload: &[u8]) -> Result<HalAck, ProtocolError> {
    let status =
        AckStatus::try_from(hdr.status).map_err(|_| ProtocolError::InvalidField("ack.status"))?;
    let mut detail = String::new();
    for item in TlvIter::new(payload) {
        let (tag, val) = item?;
        if tag == tlv_tags::DETAIL_TEXT {
            detail = tlv_as_str(val)?.to_owned();
        }
    }
    Ok(HalAck {
        status,
        detail,
        persisted: (hdr.flags & HalFlags::PERSISTED) != 0,
    })
}
