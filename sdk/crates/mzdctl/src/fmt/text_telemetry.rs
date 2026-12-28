// SPDX-License-Identifier: GPL-3.0-or-later
//! Human-readable text formatters for extended telemetry & vehicle HAL event payloads.

use super::time_source_name;
use mzd_protocol::{
    BodyLightingWipersEvent, EnergyEconomyEvent, GnssFixObservation, GnssFixQuality,
    HudGuidanceSource, HudStatusEvent, KeylessDriverEvent, MaintenanceEvent, ParkingSensorsEvent,
    PowertrainTelemetry, SafetyAdasEvent, TimeObservation, UsbBundleInfo, VehicleCapabilitiesEvent,
    VehicleClockEvent, VehicleDynamicsEvent, VehicleWarningsEvent, HUD_VALID_OWNER,
};

pub(super) fn format_time_observation_text(obs: &TimeObservation) -> String {
    format!(
        "[hal]   time_observation source={} valid={} mono_ms={} utc_ms={} utc_offset_min={} dst_offset_min={} uncertainty_ms={}",
        time_source_name(obs.source),
        obs.valid,
        obs.observed_mono_ms,
        obs.utc_ms
            .map(|v| v.to_string())
            .unwrap_or_else(|| "none".into()),
        obs.utc_offset_min
            .map(|v| v.to_string())
            .unwrap_or_else(|| "none".into()),
        obs.dst_offset_min
            .map(|v| v.to_string())
            .unwrap_or_else(|| "none".into()),
        obs.uncertainty_ms
            .map(|v| v.to_string())
            .unwrap_or_else(|| "none".into()),
    )
}

pub(super) fn format_usb_bundle_text(b: &UsbBundleInfo) -> String {
    if b.present {
        format!(
            "[hal]   usb_bundle_ready present=true name={} version={} board={} schema={} can_install={} kernel={}B initramfs={}B total={}B dir={}",
            if b.name.is_empty() {
                "<unnamed>"
            } else {
                &b.name
            },
            if b.version.is_empty() {
                "-"
            } else {
                &b.version
            },
            if b.board.is_empty() { "-" } else { &b.board },
            b.schema,
            b.can_install,
            b.kernel_bytes,
            b.initramfs_bytes,
            b.total_bytes,
            if b.bundle_dir.is_empty() {
                "-"
            } else {
                &b.bundle_dir
            },
        )
    } else {
        "[hal]   usb_bundle_ready present=false".to_string()
    }
}

pub(super) fn format_powertrain_text(pt: &PowertrainTelemetry) -> String {
    let mut parts = Vec::new();
    if let Some(rpm) = pt.engine_rpm {
        parts.push(format!("rpm={rpm}"));
    }
    if let Some(spd) = pt.pcm_speed_kph_x100 {
        parts.push(format!("pcm_speed={:.2}km/h", f64::from(spd) / 100.0));
    }
    if let Some(ped) = pt.accel_pedal_raw {
        parts.push(format!("pedal={ped}"));
    }
    if let Some(cool) = pt.coolant_temp_c {
        parts.push(format!("coolant={cool}C"));
    }
    if let Some(baro) = pt.baro_kpa {
        parts.push(format!("baro={baro}kPa"));
    }
    if let Some(odo) = pt.odometer_km {
        parts.push(format!("odo={odo}km"));
    }
    if let Some(amb) = pt.ambient_temp_c {
        parts.push(format!("ambient={amb}C"));
    }
    if let Some(mv) = pt.can_battery_mv {
        parts.push(format!("can_batt={mv}mV"));
    }
    if let Some(fuel) = pt.fuel_level_raw {
        parts.push(format!("fuel_raw={fuel}"));
    }
    if let Some(trq) = pt.steering_torque {
        parts.push(format!("steer_trq={trq:+}"));
    }
    if let Some(pwr) = pt.epas_assist_power {
        parts.push(format!("epas_pwr={pwr}"));
    }
    if parts.is_empty() {
        "[hal]   powertrain empty".to_string()
    } else {
        format!("[hal]   powertrain {}", parts.join(" "))
    }
}

pub(super) fn format_gnss_fix_text(fix: &GnssFixObservation) -> String {
    let q = match fix.fix_quality {
        GnssFixQuality::Invalid => "invalid",
        GnssFixQuality::Gps => "gps",
        GnssFixQuality::Dgps => "dgps",
        GnssFixQuality::DeadReckoning => "dr",
    };
    let mut parts = vec![format!("quality={q}"), format!("sats={}", fix.satellites)];
    if let (Some(lat), Some(lon)) = (fix.lat_e7, fix.lon_e7) {
        parts.push(format!(
            "pos={:.6},{:.6}",
            f64::from(lat) / 1e7,
            f64::from(lon) / 1e7
        ));
    }
    if let Some(alt) = fix.alt_mm {
        parts.push(format!("alt={:.2}m", f64::from(alt) / 1000.0));
    }
    if let Some(spd) = fix.speed_cm_s {
        parts.push(format!("spd={:.2}m/s", f64::from(spd) / 100.0));
    }
    if let Some(hdg) = fix.heading_mdeg {
        parts.push(format!("hdg={:.1}deg", f64::from(hdg) / 1000.0));
    }
    if let Some(hdop) = fix.hdop_e2 {
        parts.push(format!("hdop={:.2}", f64::from(hdop) / 100.0));
    }
    if let Some(utc) = fix.utc_ms {
        parts.push(format!("utc_ms={utc}"));
    }
    if !fix.nmea_sentences.is_empty() {
        parts.push(format!("nmea={}", fix.nmea_sentences.len()));
    }
    format!("[hal]   gnss_fix {}", parts.join(" "))
}

pub(super) fn format_energy_economy_text(eem: &EnergyEconomyEvent) -> String {
    format!(
        "[hal]   energy_economy mask=0x{:04x} odo_p={} fuel_p={} avg={} regen={}W load={}W soc={}% ctl={} dcdc=0x{:02x}/u{}/o{} bars={}/{} flow={} istop=0x{:04x} cyl={} ieloop={:?} istop_eq={:?}",
        eem.valid_mask,
        eem.odo_pulse_total,
        eem.fuel_pulse_total,
        eem.cluster_avg_fuel_raw,
        eem.regen_power_iel_raw,
        eem.elec_load_iel_raw,
        eem.cap_soc_pct_warn,
        eem.regen_ctl_stat,
        eem.dcdc_flags,
        eem.dcdc_out_u_rq,
        eem.dcdc_soc_chrg_over_u_rq,
        eem.regen_bar_lvl,
        eem.cap_charge_bar_lvl,
        eem.energy_flow_state,
        eem.istop_flags,
        eem.cyl_state,
        eem.ieloop_equipped(),
        eem.istop_equipped(),
    )
}

pub(super) fn format_maintenance_text(m: &MaintenanceEvent) -> String {
    format!(
        "[hal]   maintenance mask=0x{:04x} oil_pct={} warn={} active={} reset_echo={} oil_lvl={} sens_warn={} wrench={} fuel_type={} ols={}",
        m.valid_mask,
        m.oil_deterioration_pct,
        m.oil_deterioration_warn,
        m.oil_deterioration_active,
        m.oil_deterioration_reset_echo,
        m.oil_level_monitor,
        m.oil_level_sens_warn,
        m.maint_wrench_active,
        m.fuel_type,
        m.ols_variant,
    )
}

pub(super) fn format_keyless_driver_text(k: &KeylessDriverEvent) -> String {
    format!(
        "[hal]   keyless_driver mask=0x{:04x} start_key={} driver={:?} tx_no={} door_lock={} flags=0x{:02x} key_red={} escl={}",
        k.valid_mask,
        k.engine_start_key,
        k.driver_id(),
        k.transmitter_no,
        k.door_lock_state,
        k.key_flags,
        k.lamp_key_red,
        k.escl_display,
    )
}

pub(super) fn format_body_lighting_text(b: &BodyLightingWipersEvent) -> String {
    format!(
        "[hal]   body_lighting_wipers mask=0x{:04x} doors=0x{:02x} turn_haz=0x{:02x} lamps=0x{:02x} hl={} rls_hl={} wiper={} rls_w={} rear_w={} wash={} brk_fl={} oil_p={}",
        b.valid_mask,
        b.doors_ajar_mask,
        b.turn_hazard_mask,
        b.exterior_lamp_mask,
        b.headlight_mode,
        b.rls_headlight_req,
        b.front_wiper_state,
        b.rls_wiper_req,
        b.rear_wiper_active,
        b.washer_fluid_level,
        b.brake_fluid_level,
        b.oil_pressure_warn,
    )
}

pub(super) fn format_safety_adas_text(s: &SafetyAdasEvent) -> String {
    format!(
        "[hal]   safety_adas mask=0x{:04x} occ=0x{:02x} ril={} ocs={} pad={} bsm=({},{},st={}) rcta_st={} bsm_flags=0x{:02x} tpms=({},{},{}) dsc=0x{:02x} abs={} slip={} scbs={} lamps={:?} faults=0x{:02x}",
        s.valid_mask,
        s.occupant_flags,
        s.rcm_ril_req,
        s.ocs_status,
        s.pad_ind,
        s.bsm_warn_left,
        s.bsm_warn_right,
        s.bsm_status,
        s.rcta_status,
        s.bsm_rcta_flags,
        s.tpms_lamp,
        s.tpms_display,
        s.tpms_buzzer,
        s.dsc_active_flags,
        s.abs_lamp,
        s.slip_lamp,
        s.scbs_status,
        s.adas_lamps_acc_ldw_hbc,
        s.adas_fault_flags,
    )
}

pub(super) fn format_vehicle_clock_text(vc: &VehicleClockEvent) -> String {
    format!(
        "[hal]   vehicle_clock mono={}ms flags=0x{:02x} grt_ds={} ig_timer={}s power_mode={}",
        vc.observed_mono_ms,
        vc.flags,
        vc.global_real_time_ds()
            .map_or_else(|| "-".to_string(), |v| v.to_string()),
        vc.ig_on_timer_s()
            .map_or_else(|| "-".to_string(), |v| v.to_string()),
        vc.power_mode_raw()
            .map_or_else(|| "-".to_string(), |v| v.to_string()),
    )
}

pub(super) fn format_vehicle_capabilities_text(c: &VehicleCapabilitiesEvent) -> String {
    format!(
        "[hal]   vehicle_capabilities blocks=0x{:04x} feat=0x{:04x} brand=0x{:02x} vtype=0x{:04x} body=0x{:02x} fuel={} gbx={} tire_mm={} amp={} bsm={} regen={} mrcc={} psm={} hud={} dest={} drv={}",
        c.observed_blocks_mask,
        c.feature_flags,
        c.brand,
        c.vehicle_type,
        c.body_style,
        c.fuel_capability,
        c.gearbox_type,
        c.tire_circumference_mm()
            .map_or_else(|| "-".to_string(), |v| v.to_string()),
        c.amp_type,
        c.bsm_type,
        c.regen_type,
        c.pcs_mrcc_type,
        c.psm_type,
        c.hud_type,
        c.destination_region,
        c.drive_type,
    )
}

pub(super) fn format_parking_sensors_text(p: &ParkingSensorsEvent) -> String {
    format!(
        "[hal]   parking_sensors mask=0x{:02x} status=0x{:02x} sys_var={} zones=[{},{},{},{},{},{}] cam_view={} view_sys={}",
        p.valid_mask,
        p.status_flags,
        p.sys_variation,
        p.zones[0],
        p.zones[1],
        p.zones[2],
        p.zones[3],
        p.zones[4],
        p.zones[5],
        p.camera_view_status,
        p.view_system_status,
    )
}

pub(super) fn format_vehicle_dynamics_text(d: &VehicleDynamicsEvent) -> String {
    format!(
        "[hal]   vehicle_dynamics mask=0x{:02x} yaw={} long={} lat={} brake={}",
        d.valid_mask,
        d.yaw_rate_deg_s_x10().map_or_else(
            || "SNA".to_string(),
            |v| format!("{:+.1}deg/s", f64::from(v) * 0.1)
        ),
        d.long_accel_cm_s2().map_or_else(
            || "SNA".to_string(),
            |v| format!("{:+.2}m/s2", f64::from(v) * 0.01)
        ),
        d.lat_accel_cm_s2().map_or_else(
            || "SNA".to_string(),
            |v| format!("{:+.2}m/s2", f64::from(v) * 0.01)
        ),
        d.brake_pressure_kpa()
            .map_or_else(|| "SNA".to_string(), |v| format!("{v}kPa")),
    )
}

pub(super) fn format_hud_status_text(h: &HudStatusEvent) -> String {
    let owner = if h.has_valid(HUD_VALID_OWNER) {
        match h.guidance_owner() {
            Some(HudGuidanceSource::NativeMaps) => "native",
            Some(HudGuidanceSource::Carplay) => "carplay",
            Some(HudGuidanceSource::Guest) => "guest",
            None => "none",
        }
    } else {
        "-"
    };
    format!(
        "[hal]   hud_status mask=0x{:02x} equipped={} active={} type={} owner={} tsr={}",
        h.valid_mask,
        h.is_equipped().map_or_else(
            || "-".to_string(),
            |v| if v { "1" } else { "0" }.to_string()
        ),
        h.is_active().map_or_else(
            || "-".to_string(),
            |v| if v { "1" } else { "0" }.to_string()
        ),
        h.hud_type()
            .map_or_else(|| "-".to_string(), |v| v.to_string()),
        owner,
        h.tsr()
            .map_or_else(|| "-".to_string(), |(m, s)| format!("{m}/{s}")),
    )
}

pub(super) fn format_vehicle_warnings_text(w: &VehicleWarningsEvent) -> String {
    format!(
        "[hal]   vehicle_warnings src=0x{:02x} bits=0x{:08x} count={} coolant_raw={} tpms_raw={} epb_raw={}",
        w.valid_mask,
        w.active_warning_bits(),
        w.active_warning_count(),
        w.coolant_warn_raw,
        w.tpms_state_raw,
        w.epb_disp_raw,
    )
}
