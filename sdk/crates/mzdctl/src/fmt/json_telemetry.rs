// SPDX-License-Identifier: GPL-3.0-or-later
//! RFC-8259 JSON formatters for extended telemetry & vehicle HAL event payloads.

use super::{json_escape, opt_num, time_source_name};
use mzd_protocol::{
    BodyLightingWipersEvent, EnergyEconomyEvent, GnssFixObservation, GnssFixQuality,
    HudStatusEvent, KeylessDriverEvent, MaintenanceEvent, ParkingSensorsEvent, PowertrainTelemetry,
    SafetyAdasEvent, TimeObservation, UsbBundleInfo, VehicleCapabilitiesEvent, VehicleClockEvent,
    VehicleDynamicsEvent, VehicleWarningsEvent, HUD_VALID_OWNER,
};

pub(super) fn format_time_observation_json(obs: &TimeObservation) -> String {
    format!(
        "{{\"source\":\"hal\",\"type\":\"time_observation\",\"time_source\":{},\"valid\":{},\"observed_mono_ms\":{},\"utc_ms\":{},\"utc_offset_min\":{},\"dst_offset_min\":{},\"uncertainty_ms\":{}}}",
        json_escape(time_source_name(obs.source)),
        obs.valid,
        obs.observed_mono_ms,
        opt_num(obs.utc_ms),
        opt_num(obs.utc_offset_min),
        opt_num(obs.dst_offset_min),
        opt_num(obs.uncertainty_ms),
    )
}

pub(super) fn format_usb_bundle_json(b: &UsbBundleInfo) -> String {
    format!(
        "{{\"source\":\"hal\",\"type\":\"usb_bundle_ready\",\"present\":{},\"can_install\":{},\"has_initramfs\":{},\"schema\":{},\"kernel_bytes\":{},\"initramfs_bytes\":{},\"total_bytes\":{},\"name\":{},\"version\":{},\"board\":{},\"sha256\":{},\"bundle_dir\":{}}}",
        b.present,
        b.can_install,
        b.has_initramfs,
        b.schema,
        b.kernel_bytes,
        b.initramfs_bytes,
        b.total_bytes,
        json_escape(&b.name),
        json_escape(&b.version),
        json_escape(&b.board),
        json_escape(&b.sha256),
        json_escape(&b.bundle_dir),
    )
}

pub(super) fn format_powertrain_json(pt: &PowertrainTelemetry) -> String {
    format!(
        "{{\"source\":\"hal\",\"type\":\"powertrain\",\"valid_mask\":{},\"engine_rpm\":{},\"pcm_speed_kph_x100\":{},\"accel_pedal_raw\":{},\"coolant_temp_c\":{},\"baro_kpa\":{},\"odometer_km\":{},\"ambient_temp_c\":{},\"can_battery_mv\":{},\"fuel_level_raw\":{},\"steering_torque\":{},\"epas_assist_power\":{}}}",
        pt.valid_mask(),
        opt_num(pt.engine_rpm),
        opt_num(pt.pcm_speed_kph_x100),
        opt_num(pt.accel_pedal_raw),
        opt_num(pt.coolant_temp_c),
        opt_num(pt.baro_kpa),
        opt_num(pt.odometer_km),
        opt_num(pt.ambient_temp_c),
        opt_num(pt.can_battery_mv),
        opt_num(pt.fuel_level_raw),
        opt_num(pt.steering_torque),
        opt_num(pt.epas_assist_power),
    )
}

pub(super) fn format_gnss_fix_json(fix: &GnssFixObservation) -> String {
    let q = match fix.fix_quality {
        GnssFixQuality::Invalid => "invalid",
        GnssFixQuality::Gps => "gps",
        GnssFixQuality::Dgps => "dgps",
        GnssFixQuality::DeadReckoning => "dead_reckoning",
    };
    let nmea_json: Vec<String> = fix.nmea_sentences.iter().map(|s| json_escape(s)).collect();
    format!(
        "{{\"source\":\"hal\",\"type\":\"gnss_fix\",\"observed_mono_ms\":{},\"utc_ms\":{},\"valid_mask\":{},\"fix_quality\":{},\"satellites\":{},\"lat_e7\":{},\"lon_e7\":{},\"alt_mm\":{},\"geoid_sep_mm\":{},\"speed_cm_s\":{},\"heading_mdeg\":{},\"hdop_e2\":{},\"nmea_sentences\":[{}]}}",
        fix.observed_mono_ms,
        opt_num(fix.utc_ms),
        fix.valid_mask(),
        json_escape(q),
        fix.satellites,
        opt_num(fix.lat_e7),
        opt_num(fix.lon_e7),
        opt_num(fix.alt_mm),
        opt_num(fix.geoid_sep_mm),
        opt_num(fix.speed_cm_s),
        opt_num(fix.heading_mdeg),
        opt_num(fix.hdop_e2),
        nmea_json.join(","),
    )
}

pub(super) fn format_energy_economy_json(eem: &EnergyEconomyEvent) -> String {
    format!(
        "{{\"source\":\"hal\",\"type\":\"energy_economy\",\"valid_mask\":{},\"odo_pulse_total\":{},\"fuel_pulse_total\":{},\"cluster_avg_fuel_raw\":{},\"svd_fuel_rate_raw\":{},\"svd_fuel_ieloop_raw\":{},\"regen_power_iel_raw\":{},\"elec_load_iel_raw\":{},\"istop_flags\":{},\"regen_bar_lvl\":{},\"cap_charge_bar_lvl\":{},\"cap_to_elec_active\":{},\"energy_flow_state\":{},\"cap_soc_level\":{},\"cap_soc_pct_warn\":{},\"siss_status\":{},\"siss_engine_state\":{},\"cyl_state\":{},\"dist_unit_cfg\":{},\"fuel_unit_cfg\":{},\"regen_type\":{},\"bisg_type\":{},\"fuel_type\":{},\"oil_deteriorate_lvl\":{},\"trip_reset_sync_mode\":{},\"dcdc_flags\":{},\"dcdc_out_u_rq\":{},\"dcdc_soc_chrg_over_u_rq\":{},\"regen_ctl_stat\":{}}}",
        eem.valid_mask,
        eem.odo_pulse_total,
        eem.fuel_pulse_total,
        eem.cluster_avg_fuel_raw,
        eem.svd_fuel_rate_raw,
        eem.svd_fuel_ieloop_raw,
        eem.regen_power_iel_raw,
        eem.elec_load_iel_raw,
        eem.istop_flags,
        eem.regen_bar_lvl,
        eem.cap_charge_bar_lvl,
        eem.cap_to_elec_active,
        eem.energy_flow_state,
        eem.cap_soc_level,
        eem.cap_soc_pct_warn,
        eem.siss_status,
        eem.siss_engine_state,
        eem.cyl_state,
        eem.dist_unit_cfg,
        eem.fuel_unit_cfg,
        eem.regen_type,
        eem.bisg_type,
        eem.fuel_type,
        eem.oil_deteriorate_lvl,
        eem.trip_reset_sync_mode,
        eem.dcdc_flags,
        eem.dcdc_out_u_rq,
        eem.dcdc_soc_chrg_over_u_rq,
        eem.regen_ctl_stat,
    )
}

pub(super) fn format_maintenance_json(m: &MaintenanceEvent) -> String {
    format!(
        "{{\"source\":\"hal\",\"type\":\"maintenance\",\"valid_mask\":{},\"oil_deterioration_pct\":{},\"oil_deterioration_warn\":{},\"oil_deterioration_active\":{},\"oil_deterioration_reset_echo\":{},\"oil_level_monitor\":{},\"oil_level_sens_warn\":{},\"maint_wrench_active\":{},\"fuel_type\":{},\"ols_variant\":{}}}",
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

pub(super) fn format_keyless_driver_json(k: &KeylessDriverEvent) -> String {
    format!(
        "{{\"source\":\"hal\",\"type\":\"keyless_driver\",\"valid_mask\":{},\"engine_start_key\":{},\"transmitter_no\":{},\"door_lock_state\":{},\"key_flags\":{},\"lamp_key_red\":{},\"escl_display\":{}}}",
        k.valid_mask,
        k.engine_start_key,
        k.transmitter_no,
        k.door_lock_state,
        k.key_flags,
        k.lamp_key_red,
        k.escl_display,
    )
}

pub(super) fn format_body_lighting_json(b: &BodyLightingWipersEvent) -> String {
    format!(
        "{{\"source\":\"hal\",\"type\":\"body_lighting_wipers\",\"valid_mask\":{},\"doors_ajar_mask\":{},\"turn_hazard_mask\":{},\"exterior_lamp_mask\":{},\"headlight_mode\":{},\"rls_headlight_req\":{},\"front_wiper_state\":{},\"rls_wiper_req\":{},\"rear_wiper_active\":{},\"washer_fluid_level\":{},\"brake_fluid_level\":{},\"oil_pressure_warn\":{}}}",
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

pub(super) fn format_safety_adas_json(s: &SafetyAdasEvent) -> String {
    format!(
        "{{\"source\":\"hal\",\"type\":\"safety_adas\",\"valid_mask\":{},\"occupant_flags\":{},\"rcm_ril_req\":{},\"ocs_status\":{},\"pad_ind\":{},\"bsm_warn_left\":{},\"bsm_warn_right\":{},\"bsm_status\":{},\"rcta_status\":{},\"bsm_rcta_flags\":{},\"tpms_lamp\":{},\"tpms_display\":{},\"tpms_buzzer\":{},\"dsc_active_flags\":{},\"abs_lamp\":{},\"slip_lamp\":{},\"scbs_status\":{},\"adas_lamps_acc_ldw_hbc\":[{},{},{}],\"adas_fault_flags\":{}}}",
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
        s.adas_lamps_acc_ldw_hbc[0],
        s.adas_lamps_acc_ldw_hbc[1],
        s.adas_lamps_acc_ldw_hbc[2],
        s.adas_fault_flags,
    )
}

pub(super) fn format_vehicle_clock_json(vc: &VehicleClockEvent) -> String {
    format!(
        "{{\"source\":\"hal\",\"type\":\"vehicle_clock\",\"observed_mono_ms\":{},\"flags\":{},\"global_real_time_ds\":{},\"ig_on_timer_s\":{},\"power_mode_raw\":{}}}",
        vc.observed_mono_ms,
        vc.flags,
        opt_num(vc.global_real_time_ds()),
        opt_num(vc.ig_on_timer_s()),
        opt_num(vc.power_mode_raw()),
    )
}

pub(super) fn format_vehicle_capabilities_json(c: &VehicleCapabilitiesEvent) -> String {
    format!(
        "{{\"source\":\"hal\",\"type\":\"vehicle_capabilities\",\"observed_blocks_mask\":{},\"feature_flags\":{},\"vehicle_type\":{},\"tire_circumference_mm\":{},\"brand\":{},\"body_style\":{},\"fuel_capability\":{},\"gearbox_type\":{},\"amp_type\":{},\"bsm_type\":{},\"regen_type\":{},\"pcs_mrcc_type\":{},\"psm_type\":{},\"hud_type\":{},\"destination_region\":{},\"drive_type\":{}}}",
        c.observed_blocks_mask,
        c.feature_flags,
        c.vehicle_type,
        opt_num(c.tire_circumference_mm()),
        c.brand,
        c.body_style,
        c.fuel_capability,
        c.gearbox_type,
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

pub(super) fn format_parking_sensors_json(p: &ParkingSensorsEvent) -> String {
    format!(
        "{{\"source\":\"hal\",\"type\":\"parking_sensors\",\"valid_mask\":{},\"status_flags\":{},\"sys_variation\":{},\"zones\":[{},{},{},{},{},{}],\"camera_view_status\":{},\"view_system_status\":{}}}",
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

pub(super) fn format_vehicle_dynamics_json(d: &VehicleDynamicsEvent) -> String {
    format!(
        "{{\"source\":\"hal\",\"type\":\"vehicle_dynamics\",\"valid_mask\":{},\"yaw_rate_sum_raw\":{},\"yaw_sample_count\":{},\"yaw_rate_deg_s_x10\":{},\"long_accel_raw\":{},\"long_accel_qf\":{},\"long_accel_cm_s2\":{},\"brake_pressure_raw\":{},\"brake_pressure_qf\":{},\"brake_pressure_kpa\":{},\"lat_accel_raw\":{},\"lat_accel_qf\":{},\"lat_accel_cm_s2\":{}}}",
        d.valid_mask,
        d.yaw_rate_sum_raw,
        d.yaw_sample_count,
        opt_num(d.yaw_rate_deg_s_x10()),
        d.long_accel_raw,
        d.long_accel_qf,
        opt_num(d.long_accel_cm_s2()),
        d.brake_pressure_raw,
        d.brake_pressure_qf,
        opt_num(d.brake_pressure_kpa()),
        d.lat_accel_raw,
        d.lat_accel_qf,
        opt_num(d.lat_accel_cm_s2()),
    )
}

pub(super) fn format_hud_status_json(h: &HudStatusEvent) -> String {
    format!(
        "{{\"source\":\"hal\",\"type\":\"hud_status\",\"valid_mask\":{},\"equipped\":{},\"active\":{},\"hud_type\":{},\"owner\":{},\"tsr_mode\":{},\"tsr_status\":{}}}",
        h.valid_mask,
        opt_num(h.is_equipped()),
        opt_num(h.is_active()),
        opt_num(h.hud_type()),
        if h.has_valid(HUD_VALID_OWNER) {
            h.owner.to_string()
        } else {
            "null".to_string()
        },
        opt_num(h.tsr().map(|(m, _)| m)),
        opt_num(h.tsr().map(|(_, s)| s)),
    )
}

pub(super) fn format_vehicle_warnings_json(w: &VehicleWarningsEvent) -> String {
    format!(
        "{{\"source\":\"hal\",\"type\":\"vehicle_warnings\",\"valid_mask\":{},\"warning_bits_lo\":{},\"active_warning_bits\":{},\"active_warning_count\":{},\"coolant_warn_raw\":{},\"tpms_state_raw\":{},\"epb_disp_raw\":{}}}",
        w.valid_mask,
        w.warning_bits_lo,
        w.active_warning_bits(),
        w.active_warning_count(),
        w.coolant_warn_raw,
        w.tpms_state_raw,
        w.epb_disp_raw,
    )
}
