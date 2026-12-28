// SPDX-License-Identifier: GPL-3.0-or-later
//! Little-endian wire readers and fixed/TLV codecs for time, USB, powertrain, eco, caps, and chassis.

use super::*;
use crate::tlv::{push_tlv, push_tlv_str, tlv_as_str, TlvIter};

// ── Binary Codec (pure safe Rust, little-endian C-ABI + 4-byte-aligned TLVs) ─

#[inline]
pub(super) fn require_len(payload: &[u8], min_len: usize) -> Result<(), ProtocolError> {
    if payload.len() < min_len {
        Err(ProtocolError::Truncated)
    } else {
        Ok(())
    }
}

pub(super) fn read_u16_le(slice: &[u8], off: usize) -> Result<u16, ProtocolError> {
    let b = slice.get(off..off + 2).ok_or(ProtocolError::Truncated)?;
    Ok(u16::from_le_bytes([b[0], b[1]]))
}

pub(super) fn read_i16_le(slice: &[u8], off: usize) -> Result<i16, ProtocolError> {
    let b = slice.get(off..off + 2).ok_or(ProtocolError::Truncated)?;
    Ok(i16::from_le_bytes([b[0], b[1]]))
}

pub(super) fn read_u32_le(slice: &[u8], off: usize) -> Result<u32, ProtocolError> {
    let b = slice.get(off..off + 4).ok_or(ProtocolError::Truncated)?;
    Ok(u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
}

pub(super) fn read_i32_le(slice: &[u8], off: usize) -> Result<i32, ProtocolError> {
    let b = slice.get(off..off + 4).ok_or(ProtocolError::Truncated)?;
    Ok(i32::from_le_bytes([b[0], b[1], b[2], b[3]]))
}

pub(super) fn read_u64_le(slice: &[u8], off: usize) -> Result<u64, ProtocolError> {
    let b = slice.get(off..off + 8).ok_or(ProtocolError::Truncated)?;
    Ok(u64::from_le_bytes([
        b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7],
    ]))
}

pub(super) fn read_i64_le(slice: &[u8], off: usize) -> Result<i64, ProtocolError> {
    let b = slice.get(off..off + 8).ok_or(ProtocolError::Truncated)?;
    Ok(i64::from_le_bytes([
        b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7],
    ]))
}

pub(super) fn encode_time_observation(obs: &TimeObservation) -> [u8; 32] {
    let mut p = [0u8; 32];
    let mut flags = 0u8;
    let valid = obs.valid && obs.utc_ms.is_some();
    if valid {
        flags |= TIME_FLAG_VALID;
        p[0..8].copy_from_slice(&obs.utc_ms.unwrap_or(0).to_le_bytes());
        if let Some(u) = obs.uncertainty_ms {
            flags |= TIME_FLAG_HAS_UNCERTAINTY;
            p[16..20].copy_from_slice(&u.to_le_bytes());
        }
        if let Some(off) = obs.utc_offset_min {
            flags |= TIME_FLAG_HAS_UTC_OFFSET;
            p[20..22].copy_from_slice(&off.to_le_bytes());
        }
        if let Some(dst) = obs.dst_offset_min {
            flags |= TIME_FLAG_HAS_DST_OFFSET;
            p[22..24].copy_from_slice(&dst.to_le_bytes());
        }
    }
    p[8..16].copy_from_slice(&obs.observed_mono_ms.to_le_bytes());
    p[24] = obs.source as u8;
    p[25] = flags;
    p
}

pub(super) fn decode_time_observation(payload: &[u8]) -> Result<TimeObservation, ProtocolError> {
    if payload.len() < 32 {
        return Err(ProtocolError::Truncated);
    }
    let source = TimeSource::try_from(payload[24])
        .map_err(|_| ProtocolError::InvalidField("time_observation.source"))?;
    let flags = payload[25];
    let observed_mono_ms = read_u64_le(payload, 8)?;
    let valid = (flags & TIME_FLAG_VALID) != 0;
    if !valid {
        return Ok(TimeObservation::invalid(source, observed_mono_ms));
    }
    let utc_ms = Some(read_i64_le(payload, 0)?);
    let uncertainty_ms = ((flags & TIME_FLAG_HAS_UNCERTAINTY) != 0)
        .then(|| read_u32_le(payload, 16))
        .transpose()?;
    let utc_offset_min = ((flags & TIME_FLAG_HAS_UTC_OFFSET) != 0)
        .then(|| read_i16_le(payload, 20))
        .transpose()?;
    let dst_offset_min = ((flags & TIME_FLAG_HAS_DST_OFFSET) != 0)
        .then(|| read_i16_le(payload, 22))
        .transpose()?;
    Ok(TimeObservation {
        source,
        valid: true,
        observed_mono_ms,
        utc_ms,
        utc_offset_min,
        dst_offset_min,
        uncertainty_ms,
    })
}

pub(super) fn encode_usb_bundle_info(info: &UsbBundleInfo) -> Result<Vec<u8>, ProtocolError> {
    if !info.present {
        return Ok(vec![0u8; 16]);
    }
    let mut flags = USB_BUNDLE_FLAG_PRESENT;
    if info.can_install {
        flags |= USB_BUNDLE_FLAG_CAN_INSTALL;
    }
    if info.has_initramfs {
        flags |= USB_BUNDLE_FLAG_HAS_INITRAMFS;
    }
    let mut p = Vec::with_capacity(
        16 + info.name.len()
            + info.version.len()
            + info.board.len()
            + info.sha256.len()
            + info.bundle_dir.len()
            + 40,
    );
    p.push(flags);
    p.push(info.schema);
    p.extend_from_slice(&[0u8; 2]);
    p.extend_from_slice(&info.kernel_bytes.to_le_bytes());
    p.extend_from_slice(&info.initramfs_bytes.to_le_bytes());
    p.extend_from_slice(&info.total_bytes.to_le_bytes());
    if !info.name.is_empty() {
        push_tlv_str(&mut p, tlv_tags::BUNDLE_NAME, &info.name)?;
    }
    if !info.version.is_empty() {
        push_tlv_str(&mut p, tlv_tags::BUNDLE_VERSION, &info.version)?;
    }
    if !info.board.is_empty() {
        push_tlv_str(&mut p, tlv_tags::BUNDLE_BOARD, &info.board)?;
    }
    if !info.sha256.is_empty() {
        push_tlv_str(&mut p, tlv_tags::BUNDLE_SHA256, &info.sha256)?;
    }
    if !info.bundle_dir.is_empty() {
        push_tlv_str(&mut p, tlv_tags::BUNDLE_PATH, &info.bundle_dir)?;
    }
    Ok(p)
}

pub(super) fn decode_usb_bundle_info(payload: &[u8]) -> Result<UsbBundleInfo, ProtocolError> {
    if payload.len() < 16 {
        return Err(ProtocolError::Truncated);
    }
    let flags = payload[0];
    let present = (flags & USB_BUNDLE_FLAG_PRESENT) != 0;
    if !present {
        return Ok(UsbBundleInfo::absent());
    }
    let schema = payload[1];
    let kernel_bytes = read_u32_le(payload, 4)?;
    let initramfs_bytes = read_u32_le(payload, 8)?;
    let total_bytes = read_u32_le(payload, 12)?;
    let mut name = String::new();
    let mut version = String::new();
    let mut board = String::new();
    let mut sha256 = String::new();
    let mut bundle_dir = String::new();
    for item in TlvIter::new(&payload[16..]) {
        let (tag, val) = item?;
        match tag {
            tlv_tags::BUNDLE_NAME => name = tlv_as_str(val)?.to_owned(),
            tlv_tags::BUNDLE_VERSION => version = tlv_as_str(val)?.to_owned(),
            tlv_tags::BUNDLE_BOARD => board = tlv_as_str(val)?.to_owned(),
            tlv_tags::BUNDLE_SHA256 => sha256 = tlv_as_str(val)?.to_owned(),
            tlv_tags::BUNDLE_PATH => bundle_dir = tlv_as_str(val)?.to_owned(),
            _ => {}
        }
    }
    Ok(UsbBundleInfo {
        present: true,
        can_install: (flags & USB_BUNDLE_FLAG_CAN_INSTALL) != 0,
        has_initramfs: (flags & USB_BUNDLE_FLAG_HAS_INITRAMFS) != 0,
        schema,
        kernel_bytes,
        initramfs_bytes,
        total_bytes,
        name,
        version,
        board,
        sha256,
        bundle_dir,
    })
}

pub(super) fn encode_powertrain_telemetry(pt: &PowertrainTelemetry) -> [u8; 32] {
    let mut p = [0u8; 32];
    p[0..4].copy_from_slice(&pt.valid_mask().to_le_bytes());
    if let Some(v) = pt.odometer_km {
        p[4..8].copy_from_slice(&v.to_le_bytes());
    }
    if let Some(v) = pt.engine_rpm {
        p[8..10].copy_from_slice(&v.to_le_bytes());
    }
    if let Some(v) = pt.pcm_speed_kph_x100 {
        p[10..12].copy_from_slice(&v.to_le_bytes());
    }
    if let Some(v) = pt.accel_pedal_raw {
        p[12..14].copy_from_slice(&v.to_le_bytes());
    }
    if let Some(v) = pt.baro_kpa {
        p[14..16].copy_from_slice(&v.to_le_bytes());
    }
    if let Some(v) = pt.can_battery_mv {
        p[16..18].copy_from_slice(&v.to_le_bytes());
    }
    if let Some(v) = pt.coolant_temp_c {
        p[18..20].copy_from_slice(&v.to_le_bytes());
    }
    if let Some(v) = pt.ambient_temp_c {
        p[20..22].copy_from_slice(&v.to_le_bytes());
    }
    if let Some(v) = pt.fuel_level_raw {
        p[22] = v;
    }
    if let Some(v) = pt.steering_torque {
        p[23] = v as u8;
    }
    if let Some(v) = pt.epas_assist_power {
        p[24] = v;
    }
    p
}

pub(super) fn decode_powertrain_telemetry(
    payload: &[u8],
) -> Result<PowertrainTelemetry, ProtocolError> {
    if payload.len() < 32 {
        return Err(ProtocolError::Truncated);
    }
    let mask = read_u32_le(payload, 0)?;
    Ok(PowertrainTelemetry {
        engine_rpm: ((mask & PT_VALID_RPM) != 0)
            .then(|| read_u16_le(payload, 8))
            .transpose()?,
        pcm_speed_kph_x100: ((mask & PT_VALID_PCM_SPEED) != 0)
            .then(|| read_u16_le(payload, 10))
            .transpose()?,
        accel_pedal_raw: ((mask & PT_VALID_ACCEL_PEDAL) != 0)
            .then(|| read_u16_le(payload, 12))
            .transpose()?,
        coolant_temp_c: ((mask & PT_VALID_COOLANT_TEMP) != 0)
            .then(|| read_i16_le(payload, 18))
            .transpose()?,
        baro_kpa: ((mask & PT_VALID_BARO_KPA) != 0)
            .then(|| read_u16_le(payload, 14))
            .transpose()?,
        odometer_km: ((mask & PT_VALID_ODOMETER_KM) != 0)
            .then(|| read_u32_le(payload, 4))
            .transpose()?,
        ambient_temp_c: ((mask & PT_VALID_AMBIENT_TEMP) != 0)
            .then(|| read_i16_le(payload, 20))
            .transpose()?,
        can_battery_mv: ((mask & PT_VALID_CAN_BATTERY_MV) != 0)
            .then(|| read_u16_le(payload, 16))
            .transpose()?,
        fuel_level_raw: ((mask & PT_VALID_FUEL_LEVEL) != 0).then_some(payload[22]),
        steering_torque: ((mask & PT_VALID_STEERING_TORQUE) != 0).then_some(payload[23] as i8),
        epas_assist_power: ((mask & PT_VALID_EPAS_POWER) != 0).then_some(payload[24]),
    })
}

pub(super) fn encode_energy_economy(eem: &EnergyEconomyEvent) -> [u8; 48] {
    let mut p = [0u8; 48];
    p[0..4].copy_from_slice(&eem.valid_mask.to_le_bytes());
    p[4..8].copy_from_slice(&eem.odo_pulse_total.to_le_bytes());
    p[8..12].copy_from_slice(&eem.fuel_pulse_total.to_le_bytes());
    p[12..14].copy_from_slice(&eem.cluster_avg_fuel_raw.to_le_bytes());
    p[14..16].copy_from_slice(&eem.svd_fuel_rate_raw.to_le_bytes());
    p[16..18].copy_from_slice(&eem.svd_fuel_ieloop_raw.to_le_bytes());
    p[18..20].copy_from_slice(&eem.regen_power_iel_raw.to_le_bytes());
    p[20..22].copy_from_slice(&eem.elec_load_iel_raw.to_le_bytes());
    p[22..24].copy_from_slice(&eem.istop_flags.to_le_bytes());
    p[24] = eem.regen_bar_lvl;
    p[25] = eem.cap_charge_bar_lvl;
    p[26] = eem.cap_to_elec_active;
    p[27] = eem.energy_flow_state;
    p[28] = eem.cap_soc_level;
    p[29] = eem.cap_soc_pct_warn;
    p[30] = eem.siss_status;
    p[31] = eem.siss_engine_state;
    p[32] = eem.cyl_state;
    p[33] = eem.dist_unit_cfg;
    p[34] = eem.fuel_unit_cfg;
    p[35] = eem.regen_type;
    p[36] = eem.bisg_type;
    p[37] = eem.fuel_type;
    p[38] = eem.oil_deteriorate_lvl;
    p[39] = eem.trip_reset_sync_mode;
    p[40] = eem.dcdc_flags;
    p[41] = eem.dcdc_out_u_rq;
    p[42] = eem.dcdc_soc_chrg_over_u_rq;
    p[43] = eem.regen_ctl_stat;
    p
}

pub(super) fn decode_energy_economy(payload: &[u8]) -> Result<EnergyEconomyEvent, ProtocolError> {
    if payload.len() < 48 {
        return Err(ProtocolError::Truncated);
    }
    Ok(EnergyEconomyEvent {
        valid_mask: read_u32_le(payload, 0)?,
        odo_pulse_total: read_u32_le(payload, 4)?,
        fuel_pulse_total: read_u32_le(payload, 8)?,
        cluster_avg_fuel_raw: read_u16_le(payload, 12)?,
        svd_fuel_rate_raw: read_u16_le(payload, 14)?,
        svd_fuel_ieloop_raw: read_u16_le(payload, 16)?,
        regen_power_iel_raw: read_u16_le(payload, 18)?,
        elec_load_iel_raw: read_u16_le(payload, 20)?,
        istop_flags: read_u16_le(payload, 22)?,
        regen_bar_lvl: payload[24],
        cap_charge_bar_lvl: payload[25],
        cap_to_elec_active: payload[26],
        energy_flow_state: payload[27],
        cap_soc_level: payload[28],
        cap_soc_pct_warn: payload[29],
        siss_status: payload[30],
        siss_engine_state: payload[31],
        cyl_state: payload[32],
        dist_unit_cfg: payload[33],
        fuel_unit_cfg: payload[34],
        regen_type: payload[35],
        bisg_type: payload[36],
        fuel_type: payload[37],
        oil_deteriorate_lvl: payload[38],
        trip_reset_sync_mode: payload[39],
        dcdc_flags: payload[40],
        dcdc_out_u_rq: payload[41],
        dcdc_soc_chrg_over_u_rq: payload[42],
        regen_ctl_stat: payload[43],
    })
}

pub(super) fn push_bt_device_tlv(
    p: &mut Vec<u8>,
    dev: &BluetoothDevice,
) -> Result<(), ProtocolError> {
    let addr_len = u8::try_from(dev.address.len())
        .map_err(|_| ProtocolError::InvalidField("bt_device.address"))?;
    let name_len =
        u16::try_from(dev.name.len()).map_err(|_| ProtocolError::InvalidField("bt_device.name"))?;
    let mut dflags = 0u8;
    if dev.connected {
        dflags |= 1 << 0;
    }
    if dev.connecting {
        dflags |= 1 << 1;
    }
    let mut item = Vec::with_capacity(4 + dev.address.len() + dev.name.len());
    item.push(dflags);
    item.push(addr_len);
    item.extend_from_slice(&name_len.to_le_bytes());
    item.extend_from_slice(dev.address.as_bytes());
    item.extend_from_slice(dev.name.as_bytes());
    push_tlv(p, tlv_tags::BT_DEVICE, &item)?;
    Ok(())
}

pub(super) fn decode_bt_device_tlv(val: &[u8]) -> Result<BluetoothDevice, ProtocolError> {
    if val.len() < 4 {
        return Err(ProtocolError::Truncated);
    }
    let dflags = val[0];
    let addr_len = usize::from(val[1]);
    let name_len = usize::from(u16::from_le_bytes([val[2], val[3]]));
    let end_addr = 4usize.saturating_add(addr_len);
    let end_name = end_addr.saturating_add(name_len);
    if val.len() < end_name {
        return Err(ProtocolError::Truncated);
    }
    Ok(BluetoothDevice {
        address: tlv_as_str(&val[4..end_addr])?.to_owned(),
        name: tlv_as_str(&val[end_addr..end_name])?.to_owned(),
        connected: (dflags & (1 << 0)) != 0,
        connecting: (dflags & (1 << 1)) != 0,
    })
}

pub(super) fn encode_vehicle_capabilities_event(c: &VehicleCapabilitiesEvent) -> [u8; 32] {
    let mut p = [0u8; 32];
    p[0..4].copy_from_slice(&c.observed_blocks_mask.to_le_bytes());
    p[4..8].copy_from_slice(&c.feature_flags.to_le_bytes());
    p[8..10].copy_from_slice(&c.vehicle_type.to_le_bytes());
    p[10..12].copy_from_slice(&c.tire_circumference_mm.to_le_bytes());
    p[12] = c.brand;
    p[13] = c.body_style;
    p[14] = c.fuel_capability;
    p[15] = c.gearbox_type;
    p[16] = c.amp_type;
    p[17] = c.bsm_type;
    p[18] = c.regen_type;
    p[19] = c.pcs_mrcc_type;
    p[20] = c.psm_type;
    p[21] = c.hud_type;
    p[22] = c.destination_region;
    p[23] = c.drive_type;
    p
}

pub(super) fn decode_vehicle_capabilities_event(
    payload: &[u8],
) -> Result<VehicleCapabilitiesEvent, ProtocolError> {
    if payload.len() < 32 {
        return Err(ProtocolError::Truncated);
    }
    Ok(VehicleCapabilitiesEvent {
        observed_blocks_mask: read_u32_le(payload, 0)?,
        feature_flags: read_u32_le(payload, 4)?,
        vehicle_type: read_u16_le(payload, 8)?,
        tire_circumference_mm: read_u16_le(payload, 10)?,
        brand: payload[12],
        body_style: payload[13],
        fuel_capability: payload[14],
        gearbox_type: payload[15],
        amp_type: payload[16],
        bsm_type: payload[17],
        regen_type: payload[18],
        pcs_mrcc_type: payload[19],
        psm_type: payload[20],
        hud_type: payload[21],
        destination_region: payload[22],
        drive_type: payload[23],
    })
}

pub(super) fn encode_parking_sensors_event(ps: &ParkingSensorsEvent) -> [u8; 16] {
    let mut p = [0u8; 16];
    p[0] = ps.valid_mask;
    p[1] = ps.status_flags;
    p[2] = ps.sys_variation;
    p[3..9].copy_from_slice(&ps.zones);
    p[9] = ps.camera_view_status;
    p[10] = ps.view_system_status;
    p
}

pub(super) fn decode_parking_sensors_event(
    payload: &[u8],
) -> Result<ParkingSensorsEvent, ProtocolError> {
    if payload.len() < 16 {
        return Err(ProtocolError::Truncated);
    }
    Ok(ParkingSensorsEvent {
        valid_mask: payload[0],
        status_flags: payload[1],
        sys_variation: payload[2],
        zones: [
            payload[3], payload[4], payload[5], payload[6], payload[7], payload[8],
        ],
        camera_view_status: payload[9],
        view_system_status: payload[10],
    })
}

pub(super) fn encode_vehicle_dynamics_event(d: &VehicleDynamicsEvent) -> [u8; 24] {
    let mut p = [0u8; 24];
    p[0..4].copy_from_slice(&d.valid_mask.to_le_bytes());
    p[4..6].copy_from_slice(&d.yaw_rate_sum_raw.to_le_bytes());
    p[6..8].copy_from_slice(&d.long_accel_raw.to_le_bytes());
    p[8..10].copy_from_slice(&d.brake_pressure_raw.to_le_bytes());
    p[10..12].copy_from_slice(&d.lat_accel_raw.to_le_bytes());
    p[12..14].copy_from_slice(&d.yaw_rate_deg_s_x10.to_le_bytes());
    p[14..16].copy_from_slice(&d.lat_accel_cm_s2.to_le_bytes());
    p[16..18].copy_from_slice(&d.long_accel_cm_s2.to_le_bytes());
    p[18..20].copy_from_slice(&d.brake_pressure_kpa.to_le_bytes());
    p[20] = d.yaw_sample_count;
    p[21] = d.long_accel_qf;
    p[22] = d.brake_pressure_qf;
    p[23] = d.lat_accel_qf;
    p
}

pub(super) fn decode_vehicle_dynamics_event(
    payload: &[u8],
) -> Result<VehicleDynamicsEvent, ProtocolError> {
    if payload.len() < 24 {
        return Err(ProtocolError::Truncated);
    }
    Ok(VehicleDynamicsEvent {
        valid_mask: read_u32_le(payload, 0)?,
        yaw_rate_sum_raw: read_u16_le(payload, 4)?,
        long_accel_raw: read_u16_le(payload, 6)?,
        brake_pressure_raw: read_u16_le(payload, 8)?,
        lat_accel_raw: read_u16_le(payload, 10)?,
        yaw_rate_deg_s_x10: read_i16_le(payload, 12)?,
        lat_accel_cm_s2: read_i16_le(payload, 14)?,
        long_accel_cm_s2: read_i16_le(payload, 16)?,
        brake_pressure_kpa: read_i16_le(payload, 18)?,
        yaw_sample_count: payload[20],
        long_accel_qf: payload[21],
        brake_pressure_qf: payload[22],
        lat_accel_qf: payload[23],
    })
}
