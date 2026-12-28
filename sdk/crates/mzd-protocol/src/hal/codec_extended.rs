// SPDX-License-Identifier: GPL-3.0-or-later
//! Little-endian wire codecs for keyless, body, safety, clock, HUD, warnings, maintenance, GNSS, and settings.

use super::codec_fixed::{read_i32_le, read_i64_le, read_u16_le, read_u32_le, read_u64_le};
use super::*;
use crate::tlv::{push_tlv_str, tlv_as_str, TlvIter};

pub(super) fn encode_keyless_driver_event(k: &KeylessDriverEvent) -> [u8; 20] {
    let mut p = [0u8; 20];
    p[0..4].copy_from_slice(&k.valid_mask.to_le_bytes());
    p[4..6].copy_from_slice(&k.engine_start_key.to_le_bytes());
    p[6] = k.transmitter_no;
    p[7] = k.door_lock_state;
    p[8] = k.key_flags;
    p[9] = k.lamp_key_red;
    p[10] = k.escl_display;
    p
}

pub(super) fn decode_keyless_driver_event(
    payload: &[u8],
) -> Result<KeylessDriverEvent, ProtocolError> {
    if payload.len() < 20 {
        return Err(ProtocolError::Truncated);
    }
    Ok(KeylessDriverEvent {
        valid_mask: read_u32_le(payload, 0)?,
        engine_start_key: read_u16_le(payload, 4)?,
        transmitter_no: payload[6],
        door_lock_state: payload[7],
        key_flags: payload[8],
        lamp_key_red: payload[9],
        escl_display: payload[10],
    })
}

pub(super) fn encode_body_lighting_wipers_event(b: &BodyLightingWipersEvent) -> [u8; 24] {
    let mut p = [0u8; 24];
    p[0..4].copy_from_slice(&b.valid_mask.to_le_bytes());
    p[4] = b.doors_ajar_mask;
    p[5] = b.turn_hazard_mask;
    p[6] = b.exterior_lamp_mask;
    p[7] = b.headlight_mode;
    p[8] = b.rls_headlight_req;
    p[9] = b.front_wiper_state;
    p[10] = b.rls_wiper_req;
    p[11] = b.rear_wiper_active;
    p[12] = b.washer_fluid_level;
    p[13] = b.brake_fluid_level;
    p[14] = b.oil_pressure_warn;
    p
}

pub(super) fn decode_body_lighting_wipers_event(
    payload: &[u8],
) -> Result<BodyLightingWipersEvent, ProtocolError> {
    if payload.len() < 24 {
        return Err(ProtocolError::Truncated);
    }
    Ok(BodyLightingWipersEvent {
        valid_mask: read_u32_le(payload, 0)?,
        doors_ajar_mask: payload[4],
        turn_hazard_mask: payload[5],
        exterior_lamp_mask: payload[6],
        headlight_mode: payload[7],
        rls_headlight_req: payload[8],
        front_wiper_state: payload[9],
        rls_wiper_req: payload[10],
        rear_wiper_active: payload[11],
        washer_fluid_level: payload[12],
        brake_fluid_level: payload[13],
        oil_pressure_warn: payload[14],
    })
}

pub(super) fn encode_safety_adas_event(s: &SafetyAdasEvent) -> [u8; 32] {
    let mut p = [0u8; 32];
    p[0..4].copy_from_slice(&s.valid_mask.to_le_bytes());
    p[4] = s.occupant_flags;
    p[5] = s.rcm_ril_req;
    p[6] = s.ocs_status;
    p[7] = s.pad_ind;
    p[8] = s.bsm_warn_left;
    p[9] = s.bsm_warn_right;
    p[10] = s.bsm_status;
    p[11] = s.rcta_status;
    p[12] = s.bsm_rcta_flags;
    p[13] = s.tpms_lamp;
    p[14] = s.tpms_display;
    p[15] = s.tpms_buzzer;
    p[16] = s.dsc_active_flags;
    p[17] = s.abs_lamp;
    p[18] = s.slip_lamp;
    p[19] = s.scbs_status;
    p[20..23].copy_from_slice(&s.adas_lamps_acc_ldw_hbc);
    p[23] = s.adas_fault_flags;
    p
}

pub(super) fn decode_safety_adas_event(payload: &[u8]) -> Result<SafetyAdasEvent, ProtocolError> {
    if payload.len() < 32 {
        return Err(ProtocolError::Truncated);
    }
    Ok(SafetyAdasEvent {
        valid_mask: read_u32_le(payload, 0)?,
        occupant_flags: payload[4],
        rcm_ril_req: payload[5],
        ocs_status: payload[6],
        pad_ind: payload[7],
        bsm_warn_left: payload[8],
        bsm_warn_right: payload[9],
        bsm_status: payload[10],
        rcta_status: payload[11],
        bsm_rcta_flags: payload[12],
        tpms_lamp: payload[13],
        tpms_display: payload[14],
        tpms_buzzer: payload[15],
        dsc_active_flags: payload[16],
        abs_lamp: payload[17],
        slip_lamp: payload[18],
        scbs_status: payload[19],
        adas_lamps_acc_ldw_hbc: [payload[20], payload[21], payload[22]],
        adas_fault_flags: payload[23],
    })
}

pub(super) fn encode_vehicle_clock_event(vc: &VehicleClockEvent) -> [u8; 16] {
    let mut p = [0u8; 16];
    p[0..8].copy_from_slice(&vc.observed_mono_ms.to_le_bytes());
    p[8..12].copy_from_slice(&vc.global_real_time_ds.to_le_bytes());
    p[12..14].copy_from_slice(&vc.ig_on_timer_s.to_le_bytes());
    p[14] = vc.flags;
    p[15] = vc.power_mode_raw;
    p
}

pub(super) fn decode_vehicle_clock_event(
    payload: &[u8],
) -> Result<VehicleClockEvent, ProtocolError> {
    if payload.len() < 16 {
        return Err(ProtocolError::Truncated);
    }
    Ok(VehicleClockEvent {
        observed_mono_ms: read_u64_le(payload, 0)?,
        global_real_time_ds: read_u32_le(payload, 8)?,
        ig_on_timer_s: read_u16_le(payload, 12)?,
        flags: payload[14],
        power_mode_raw: payload[15],
    })
}

pub(super) fn encode_hud_status_event(h: &HudStatusEvent) -> [u8; 12] {
    let mut p = [0u8; 12];
    p[0..4].copy_from_slice(&h.valid_mask.to_le_bytes());
    p[4] = h.equipped;
    p[5] = h.active;
    p[6] = h.hud_type;
    p[7] = h.owner;
    p[8] = h.tsr_status;
    p[9] = h.tsr_mode;
    p
}

pub(super) fn decode_hud_status_event(payload: &[u8]) -> Result<HudStatusEvent, ProtocolError> {
    if payload.len() < 12 {
        return Err(ProtocolError::Truncated);
    }
    Ok(HudStatusEvent {
        valid_mask: read_u32_le(payload, 0)?,
        equipped: payload[4],
        active: payload[5],
        hud_type: payload[6],
        owner: payload[7],
        tsr_status: payload[8],
        tsr_mode: payload[9],
    })
}

pub(super) fn encode_vehicle_warnings_event(w: &VehicleWarningsEvent) -> [u8; 24] {
    let mut p = [0u8; 24];
    p[0..8].copy_from_slice(&w.warning_bits_lo.to_le_bytes());
    p[8..12].copy_from_slice(&w.valid_mask.to_le_bytes());
    p[12] = w.tpms_state_raw;
    p[13] = w.coolant_warn_raw;
    p[14] = w.epb_disp_raw;
    p
}

pub(super) fn decode_vehicle_warnings_event(
    payload: &[u8],
) -> Result<VehicleWarningsEvent, ProtocolError> {
    if payload.len() < 24 {
        return Err(ProtocolError::Truncated);
    }
    Ok(VehicleWarningsEvent {
        warning_bits_lo: read_u64_le(payload, 0)?,
        valid_mask: read_u32_le(payload, 8)?,
        tpms_state_raw: payload[12],
        coolant_warn_raw: payload[13],
        epb_disp_raw: payload[14],
    })
}

pub(super) fn encode_maintenance_event(m: &MaintenanceEvent) -> [u8; 24] {
    let mut p = [0u8; 24];
    p[0..4].copy_from_slice(&m.valid_mask.to_le_bytes());
    p[4] = m.oil_deterioration_pct;
    p[5] = m.oil_deterioration_warn;
    p[6] = m.oil_deterioration_active;
    p[7] = m.oil_deterioration_reset_echo;
    p[8] = m.oil_level_monitor;
    p[9] = m.oil_level_sens_warn;
    p[10] = m.maint_wrench_active;
    p[11] = m.fuel_type;
    p[12] = m.ols_variant;
    p
}

pub(super) fn decode_maintenance_event(payload: &[u8]) -> Result<MaintenanceEvent, ProtocolError> {
    if payload.len() < 24 {
        return Err(ProtocolError::Truncated);
    }
    Ok(MaintenanceEvent {
        valid_mask: read_u32_le(payload, 0)?,
        oil_deterioration_pct: payload[4],
        oil_deterioration_warn: payload[5],
        oil_deterioration_active: payload[6],
        oil_deterioration_reset_echo: payload[7],
        oil_level_monitor: payload[8],
        oil_level_sens_warn: payload[9],
        maint_wrench_active: payload[10],
        fuel_type: payload[11],
        ols_variant: payload[12],
    })
}

pub(super) fn encode_maintenance_action(act: &MaintenanceAction) -> [u8; 8] {
    let mut p = [0u8; 8];
    p[0] = act.action;
    p[1] = act.value_u8;
    p[4..8].copy_from_slice(&act.distance_u32.to_le_bytes());
    p
}

pub(super) fn decode_maintenance_action(
    payload: &[u8],
) -> Result<MaintenanceAction, ProtocolError> {
    if payload.len() < 8 {
        return Err(ProtocolError::Truncated);
    }
    Ok(MaintenanceAction {
        action: payload[0],
        value_u8: payload[1],
        distance_u32: read_u32_le(payload, 4)?,
    })
}

pub(super) fn encode_gnss_fix(fix: &GnssFixObservation) -> Result<Vec<u8>, ProtocolError> {
    if fix.nmea_sentences.len() > MAX_GNSS_NMEA_SENTENCES {
        return Err(ProtocolError::InvalidField("gnss.nmea_sentences"));
    }
    if let (Some(lat), Some(lon)) = (fix.lat_e7, fix.lon_e7) {
        if !(-900_000_000..=900_000_000).contains(&lat) {
            return Err(ProtocolError::InvalidField("gnss.lat_e7"));
        }
        if !(-1_800_000_000..=1_800_000_000).contains(&lon) {
            return Err(ProtocolError::InvalidField("gnss.lon_e7"));
        }
    }
    if let Some(hdg) = fix.heading_mdeg {
        if hdg > 360_000 {
            return Err(ProtocolError::InvalidField("gnss.heading_mdeg"));
        }
    }
    let mut p = Vec::with_capacity(48 + fix.nmea_sentences.len() * 88);
    let mut fixed = [0u8; 48];
    fixed[0..8].copy_from_slice(&fix.observed_mono_ms.to_le_bytes());
    if let Some(utc) = fix.utc_ms {
        fixed[8..16].copy_from_slice(&utc.to_le_bytes());
    }
    fixed[16..20].copy_from_slice(&fix.valid_mask().to_le_bytes());
    if let (Some(lat), Some(lon)) = (fix.lat_e7, fix.lon_e7) {
        fixed[20..24].copy_from_slice(&lat.to_le_bytes());
        fixed[24..28].copy_from_slice(&lon.to_le_bytes());
    }
    if let Some(alt) = fix.alt_mm {
        fixed[28..32].copy_from_slice(&alt.to_le_bytes());
    }
    if let Some(geoid) = fix.geoid_sep_mm {
        fixed[32..36].copy_from_slice(&geoid.to_le_bytes());
    }
    if let Some(spd) = fix.speed_cm_s {
        fixed[36..40].copy_from_slice(&spd.to_le_bytes());
    }
    if let Some(hdg) = fix.heading_mdeg {
        fixed[40..44].copy_from_slice(&hdg.to_le_bytes());
    }
    if let Some(hdop) = fix.hdop_e2 {
        fixed[44..46].copy_from_slice(&hdop.to_le_bytes());
    }
    fixed[46] = fix.fix_quality as u8;
    fixed[47] = fix.satellites;
    p.extend_from_slice(&fixed);

    for sentence in &fix.nmea_sentences {
        if !is_valid_gnss_nmea_sentence(sentence) {
            return Err(ProtocolError::InvalidField("gnss.nmea_sentence"));
        }
        push_tlv_str(&mut p, tlv_tags::NMEA_SENTENCE, sentence)?;
    }
    Ok(p)
}

pub(super) fn decode_gnss_fix(payload: &[u8]) -> Result<GnssFixObservation, ProtocolError> {
    if payload.len() < 48 {
        return Err(ProtocolError::Truncated);
    }
    let observed_mono_ms = read_u64_le(payload, 0)?;
    let mask = read_u32_le(payload, 16)?;
    let utc_ms = ((mask & GNSS_VALID_UTC) != 0)
        .then(|| read_i64_le(payload, 8))
        .transpose()?;
    let (lat_e7, lon_e7) = if (mask & GNSS_VALID_POS) != 0 {
        let lat = read_i32_le(payload, 20)?;
        let lon = read_i32_le(payload, 24)?;
        if !(-900_000_000..=900_000_000).contains(&lat) {
            return Err(ProtocolError::InvalidField("gnss.lat_e7"));
        }
        if !(-1_800_000_000..=1_800_000_000).contains(&lon) {
            return Err(ProtocolError::InvalidField("gnss.lon_e7"));
        }
        (Some(lat), Some(lon))
    } else {
        (None, None)
    };
    let alt_mm = ((mask & GNSS_VALID_ALT) != 0)
        .then(|| read_i32_le(payload, 28))
        .transpose()?;
    let geoid_sep_mm = ((mask & GNSS_VALID_GEOID) != 0)
        .then(|| read_i32_le(payload, 32))
        .transpose()?;
    let speed_cm_s = ((mask & GNSS_VALID_SPEED) != 0)
        .then(|| read_u32_le(payload, 36))
        .transpose()?;
    let heading_mdeg = if (mask & GNSS_VALID_HEADING) != 0 {
        let hdg = read_u32_le(payload, 40)?;
        if hdg > 360_000 {
            return Err(ProtocolError::InvalidField("gnss.heading_mdeg"));
        }
        Some(hdg)
    } else {
        None
    };
    let hdop_e2 = ((mask & GNSS_VALID_HDOP) != 0)
        .then(|| read_u16_le(payload, 44))
        .transpose()?;
    let fix_quality = GnssFixQuality::try_from(payload[46])
        .map_err(|_| ProtocolError::InvalidField("gnss.fix_quality"))?;
    let satellites = payload[47];

    let mut nmea_sentences = Vec::new();
    for item in TlvIter::new(&payload[48..]) {
        let (tag, val) = item?;
        if tag == tlv_tags::NMEA_SENTENCE {
            if nmea_sentences.len() >= MAX_GNSS_NMEA_SENTENCES {
                return Err(ProtocolError::InvalidField("gnss.nmea_sentences"));
            }
            let s = tlv_as_str(val)?;
            if !is_valid_gnss_nmea_sentence(s) {
                return Err(ProtocolError::InvalidField("gnss.nmea_sentence"));
            }
            nmea_sentences.push(s.to_owned());
        }
    }

    Ok(GnssFixObservation {
        observed_mono_ms,
        utc_ms,
        fix_quality,
        satellites,
        lat_e7,
        lon_e7,
        alt_mm,
        geoid_sep_mm,
        speed_cm_s,
        heading_mdeg,
        hdop_e2,
        nmea_sentences,
    })
}

pub(super) fn encode_setting_payload(
    key_id: VehicleSettingKey,
    key: &str,
    value: VehicleSettingValue,
) -> Result<Vec<u8>, ProtocolError> {
    let resolved_id = if key_id != VehicleSettingKey::Custom {
        key_id
    } else {
        VehicleSettingKey::from_key_str(key)
    };
    let resolved_key = if !key.is_empty() {
        key
    } else {
        resolved_id.as_str()
    };
    let mut p = Vec::with_capacity(16 + resolved_key.len());
    let (kind, raw_val) = match value {
        VehicleSettingValue::Bool(b) => (0u8, i32::from(b)),
        VehicleSettingValue::Int(i) => (1u8, i),
    };
    let id_bytes = (resolved_id as u16).to_le_bytes();
    p.extend_from_slice(&[kind, 0, id_bytes[0], id_bytes[1]]);
    p.extend_from_slice(&raw_val.to_le_bytes());
    if !resolved_key.is_empty() {
        push_tlv_str(&mut p, tlv_tags::SETTING_KEY, resolved_key)?;
    }
    Ok(p)
}

pub(super) fn decode_setting_payload(
    payload: &[u8],
    allow_unknown_key_id: bool,
) -> Result<(VehicleSettingKey, String, VehicleSettingValue), ProtocolError> {
    if payload.len() < 8 {
        return Err(ProtocolError::Truncated);
    }
    let kind = payload[0];
    let raw_key_id = read_u16_le(payload, 2)?;
    let raw_val = read_i32_le(payload, 4)?;
    let value = match kind {
        0 => VehicleSettingValue::Bool(raw_val != 0),
        1 => VehicleSettingValue::Int(raw_val),
        _ => return Err(ProtocolError::InvalidField("setting_value_kind")),
    };
    let mut key = None;
    for item in TlvIter::new(&payload[8..]) {
        let (tag, val) = item?;
        if tag == tlv_tags::SETTING_KEY {
            key = Some(tlv_as_str(val)?.to_owned());
        }
    }
    let (key_id, key) = match VehicleSettingKey::try_from(raw_key_id) {
        Ok(VehicleSettingKey::Custom) => match key {
            Some(k) => (VehicleSettingKey::from_key_str(&k), k),
            None => return Err(ProtocolError::InvalidField("setting_key")),
        },
        Ok(known) => {
            let k = match key {
                Some(k) if !k.is_empty() => k,
                _ => known.as_str().to_owned(),
            };
            (known, k)
        }
        Err(_) if allow_unknown_key_id => match key {
            Some(k) if !k.is_empty() => (VehicleSettingKey::Custom, k),
            _ => return Err(ProtocolError::InvalidField("setting_key_id")),
        },
        Err(_) => return Err(ProtocolError::InvalidField("setting_key_id")),
    };
    Ok((key_id, key, value))
}
