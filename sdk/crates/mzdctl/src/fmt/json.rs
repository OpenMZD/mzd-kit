// SPDX-License-Identifier: GPL-3.0-or-later
//! RFC-8259 JSON formatters for `mzdctl` status, frames, ACKs, and input events.

use super::{
    ack_status_name, active_flag_names, band_name, boot_phase_name, bt_pairing_end_reason_name,
    camera_sig_name, car_key_name, display_power_mode_name, eq_param_name, gear_name,
    ignition_name, interlock_name, json_escape, opt_json_str, opt_num, phase_name,
    power_phase_name, region_name, reverse_src_name, shutdown_reason_name, storage_name,
    stream_name, time_source_name, video_std_name, volume_origin_name, yield_reason_name,
};
use mzd_protocol::{
    AudioEqParam, BluetoothDevice, GnssFixObservation, GnssFixQuality, HalAck, HalEvent, HalFrame,
    InputKind, MzdFlags, MzdInputEvent, PowerPhase, PowertrainTelemetry, RotaryId, StateSnapshot,
    TimeObservation, UsbBundleInfo, VehicleSettingValue,
};
use std::collections::BTreeMap;
use std::fmt::Write as _;

pub(crate) fn format_status_json(s: &StateSnapshot) -> String {
    let mut out = String::with_capacity(560);
    let batt = s
        .battery_mv_opt()
        .map_or_else(|| "null".to_string(), |mv| mv.to_string());
    let flags = active_flag_names(s.flags);
    let _ = write!(
        out,
        "{{\"version\":{},\"size_bytes\":{},\"seq\":{},\"mono_ms\":{},\"boot_phase\":{},\"flags_raw\":{},\"flags\":[",
        s.version,
        s.size_bytes,
        s.seq,
        s.mono_ms,
        json_escape(boot_phase_name(s.boot_phase)),
        s.flags
    );
    for (idx, name) in flags.iter().enumerate() {
        if idx > 0 {
            out.push(',');
        }
        out.push_str(&json_escape(name));
    }
    let pphase = PowerPhase::try_from(s.power_phase)
        .map(power_phase_name)
        .unwrap_or("unknown");
    let dpm = display_power_mode_name(s.display_power_mode());
    let _ = write!(
        out,
        "],\"reverse\":{},\"acc_on\":{},\"night_mode\":{},\"screen_off\":{},\"muted\":{},\"ducked\":{},\"bose_amp\":{},\"audio_output_ready\":{},\"drm_failover\":{},\"hal_ready\":{},\"quiescing\":{},\"parking_brake\":{},\"camera_locked\":{},\"power_hold_active\":{},\"battery_fresh\":{},\"power_phase\":{},\"display_power_mode\":{},\"battery_mv\":{},\"speed_kph_x10\":{},\"steering_deg_x10\":{},\"backlight_pct\":{},\"scrim_alpha\":{},\"volume\":{},\"max_volume\":{},\"active_stream\":{},\"gear\":{},\"ignition\":{},\"camera_signal\":{}}}",
        s.is_reverse(),
        s.is_acc_on(),
        s.is_night_mode(),
        s.has_flag(MzdFlags::SCREEN_OFF),
        s.has_flag(MzdFlags::MUTED),
        s.has_flag(MzdFlags::DUCKED),
        s.has_flag(MzdFlags::BOSE_AMP),
        s.is_audio_output_ready(),
        s.is_drm_failover(),
        s.is_hal_ready(),
        s.has_flag(MzdFlags::QUIESCING),
        s.has_flag(MzdFlags::PARKING_BRAKE),
        s.has_flag(MzdFlags::CAMERA_LOCKED),
        s.is_power_hold_active(),
        s.is_battery_fresh(),
        json_escape(pphase),
        json_escape(dpm),
        batt,
        s.speed_kph_x10,
        s.steering_deg_x10,
        s.backlight_pct,
        s.scrim_alpha,
        s.volume,
        s.max_volume,
        json_escape(stream_name(s.active_stream)),
        json_escape(gear_name(s.gear)),
        json_escape(ignition_name(s.ignition)),
        json_escape(camera_sig_name(s.camera_sig_state)),
    );
    out
}

pub(crate) fn format_ack_json(id: u32, ack: &HalAck) -> String {
    format!(
        "{{\"source\":\"hal\",\"type\":\"ack\",\"id\":{id},\"status\":{},\"persisted\":{},\"detail\":{}}}",
        json_escape(ack_status_name(ack.status)),
        ack.persisted,
        json_escape(&ack.detail)
    )
}

pub(crate) fn format_input_event_json(ev: &MzdInputEvent) -> String {
    match InputKind::try_from(ev.kind) {
        Ok(InputKind::Rotary) => {
            let id = match RotaryId::try_from(ev.code) {
                Ok(RotaryId::Commander) => "commander",
                Ok(RotaryId::Volume) => "volume",
                Err(_) => "unknown",
            };
            format!(
                "{{\"source\":\"input\",\"kind\":\"rotary\",\"id\":{},\"delta\":{},\"ts_ms\":{},\"seq\":{},\"flags\":{}}}",
                json_escape(id),
                ev.x,
                ev.ts_ms,
                ev.seq,
                ev.flags
            )
        }
        Ok(InputKind::Button) => format!(
            "{{\"source\":\"input\",\"kind\":\"button\",\"key\":{},\"phase\":{},\"ts_ms\":{},\"seq\":{},\"flags\":{}}}",
            json_escape(car_key_name(ev.code)),
            json_escape(phase_name(ev.phase)),
            ev.ts_ms,
            ev.seq,
            ev.flags
        ),
        Ok(InputKind::Touch) => format!(
            "{{\"source\":\"input\",\"kind\":\"touch\",\"slot\":{},\"phase\":{},\"x\":{},\"y\":{},\"ts_ms\":{},\"seq\":{},\"flags\":{}}}",
            ev.code,
            json_escape(phase_name(ev.phase)),
            ev.x,
            ev.y,
            ev.ts_ms,
            ev.seq,
            ev.flags
        ),
        Err(k) => format!(
            "{{\"source\":\"input\",\"kind\":\"unknown\",\"kind_raw\":{},\"code\":{},\"phase\":{},\"x\":{},\"y\":{},\"ts_ms\":{},\"seq\":{},\"flags\":{}}}",
            k, ev.code, ev.phase, ev.x, ev.y, ev.ts_ms, ev.seq, ev.flags
        ),
    }
}

pub(crate) fn format_hal_frame_json(frame: &HalFrame) -> String {
    match frame {
        HalFrame::Hello(h) => format!(
            "{{\"source\":\"hal\",\"type\":\"hello\",\"board_id\":{},\"region\":{},\"display\":[{},{}],\"max_volume\":{},\"bose_amp\":{},\"has_hud\":{},\"has_backup_camera\":{},\"has_carplay\":{},\"has_tuner\":{},\"boot1_bytes\":{},\"verified_eq_mask\":{},\"verified_bcm_mask\":{},\"storage_backing\":{},\"storage_path\":{},\"storage_quota_bytes\":{}}}",
            json_escape(&h.board_id),
            json_escape(region_name(h.region)),
            h.display[0],
            h.display[1],
            h.max_volume,
            h.bose_amp,
            h.has_hud,
            h.has_backup_camera,
            h.has_carplay,
            h.has_tuner,
            h.boot1_bytes,
            h.verified_eq_mask,
            h.verified_bcm_mask,
            json_escape(storage_name(h.guest_storage.backing)),
            json_escape(&h.guest_storage.path),
            h.guest_storage.quota_bytes
        ),
        HalFrame::Ack { id, ack } => format_ack_json(*id, ack),
        HalFrame::Command { id, want_ack, cmd } => format!(
            "{{\"source\":\"hal\",\"type\":\"command\",\"id\":{id},\"want_ack\":{want_ack},\"detail\":{}}}",
            json_escape(&format!("{cmd:?}"))
        ),
        HalFrame::Event(ev) => format_hal_event_json(ev),
    }
}

fn format_eq_json(eq: &BTreeMap<AudioEqParam, i8>) -> String {
    let mut eq_json = String::from("{");
    for (idx, (k, v)) in eq.iter().enumerate() {
        if idx > 0 {
            eq_json.push(',');
        }
        let _ = write!(eq_json, "{}:{v}", json_escape(eq_param_name(*k)));
    }
    eq_json.push('}');
    eq_json
}

pub(crate) fn format_bt_devices_json(devices: &[BluetoothDevice]) -> String {
    let mut devs = String::from("[");
    for (idx, d) in devices.iter().enumerate() {
        if idx > 0 {
            devs.push(',');
        }
        let _ = write!(
            devs,
            "{{\"address\":{},\"name\":{},\"connected\":{},\"connecting\":{}}}",
            json_escape(&d.address),
            json_escape(&d.name),
            d.connected,
            d.connecting
        );
    }
    devs.push(']');
    devs
}

fn format_time_observation_json(obs: &TimeObservation) -> String {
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

fn format_usb_bundle_json(b: &UsbBundleInfo) -> String {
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

fn format_powertrain_json(pt: &PowertrainTelemetry) -> String {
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

fn format_gnss_fix_json(fix: &GnssFixObservation) -> String {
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

#[allow(clippy::too_many_lines)]
fn format_hal_event_json(ev: &HalEvent) -> String {
    match ev {
        HalEvent::Reverse { engaged, source } => format!(
            "{{\"source\":\"hal\",\"type\":\"reverse\",\"engaged\":{engaged},\"reverse_source\":{}}}",
            json_escape(reverse_src_name(*source))
        ),
        HalEvent::Camera {
            signal,
            standard,
            power_good,
        } => format!(
            "{{\"source\":\"hal\",\"type\":\"camera\",\"signal\":{},\"standard\":{},\"power_good\":{power_good}}}",
            json_escape(camera_sig_name(*signal as u8)),
            json_escape(video_std_name(*standard))
        ),
        HalEvent::Audio {
            active_stream,
            latched_stream,
            volume,
            media_volume,
            nav_volume,
            call_volume,
            max_volume,
            muted,
            ducked,
            mic_enabled,
            bose_amp,
            audio_output_ready,
            eq,
        } => format!(
            "{{\"source\":\"hal\",\"type\":\"audio\",\"active_stream\":{},\"latched_stream\":{},\"volume\":{volume},\"media_volume\":{media_volume},\"nav_volume\":{nav_volume},\"call_volume\":{call_volume},\"max_volume\":{max_volume},\"muted\":{muted},\"ducked\":{ducked},\"mic_enabled\":{mic_enabled},\"bose_amp\":{bose_amp},\"audio_output_ready\":{audio_output_ready},\"eq\":{}}}",
            json_escape(stream_name(*active_stream as u8)),
            json_escape(stream_name(*latched_stream as u8)),
            format_eq_json(eq),
        ),
        HalEvent::Display {
            backlight_pct,
            scrim_alpha,
            night_mode,
            screen_off,
            drm_failover,
            reverse_override,
            last_wake,
        } => format!(
            "{{\"source\":\"hal\",\"type\":\"display\",\"backlight_pct\":{backlight_pct},\"scrim_alpha\":{scrim_alpha},\"night_mode\":{night_mode},\"screen_off\":{screen_off},\"drm_failover\":{drm_failover},\"reverse_override\":{reverse_override},\"last_wake\":{}}}",
            opt_json_str(last_wake)
        ),
        HalEvent::Power {
            acc_on,
            ignition,
            battery_mv,
            prewake_active,
            stealth_dark,
            quiescing,
            power_hold_active,
            battery_fresh,
            power_phase,
            display_power_mode,
        } => format!(
            "{{\"source\":\"hal\",\"type\":\"power\",\"acc_on\":{acc_on},\"ignition\":{},\"battery_mv\":{},\"battery_fresh\":{battery_fresh},\"power_hold_active\":{power_hold_active},\"power_phase\":{},\"display_power_mode\":{},\"prewake_active\":{prewake_active},\"stealth_dark\":{stealth_dark},\"quiescing\":{quiescing}}}",
            json_escape(ignition_name(*ignition as u8)),
            opt_num(*battery_mv),
            json_escape(power_phase_name(*power_phase)),
            json_escape(display_power_mode_name(*display_power_mode))
        ),
        HalEvent::DoorUnlockWake => "{\"source\":\"hal\",\"type\":\"door_unlock_wake\"}".into(),
        HalEvent::ShutdownRequested {
            reason,
            deadline_ms,
        } => format!(
            "{{\"source\":\"hal\",\"type\":\"shutdown_requested\",\"reason\":{},\"deadline_ms\":{deadline_ms}}}",
            json_escape(shutdown_reason_name(*reason))
        ),
        HalEvent::WatchdogHeartbeat { seq, uptime_ms } => format!(
            "{{\"source\":\"hal\",\"type\":\"watchdog_heartbeat\",\"seq\":{seq},\"uptime_ms\":{uptime_ms}}}"
        ),
        HalEvent::Vehicle {
            speed_kph_x10,
            gear,
            parking_brake,
            steering_deg_x10,
            night_mode,
            dimmer_level,
        } => format!(
            "{{\"source\":\"hal\",\"type\":\"vehicle\",\"speed_kph_x10\":{speed_kph_x10},\"gear\":{},\"parking_brake\":{parking_brake},\"steering_deg_x10\":{steering_deg_x10},\"night_mode\":{night_mode},\"dimmer_level\":{dimmer_level}}}",
            json_escape(gear_name(*gear as u8))
        ),
        HalEvent::Tuner {
            band,
            freq_khz,
            station,
            radio_text,
            pty,
            stereo,
            signal,
            hd_subchannel,
        } => format!(
            "{{\"source\":\"hal\",\"type\":\"tuner\",\"band\":{},\"freq_khz\":{freq_khz},\"station\":{},\"radio_text\":{},\"pty\":{},\"stereo\":{stereo},\"signal\":{signal},\"hd_subchannel\":{}}}",
            json_escape(band_name(*band)),
            opt_json_str(station),
            opt_json_str(radio_text),
            opt_json_str(pty),
            opt_num(*hd_subchannel)
        ),
        HalEvent::TunerState { state, freq_khz } => format!(
            "{{\"source\":\"hal\",\"type\":\"tuner_state\",\"state\":{},\"freq_khz\":{freq_khz}}}",
            json_escape(&format!("{state:?}"))
        ),
        HalEvent::Bluetooth {
            adapter_name,
            discoverable,
            remaining_s,
            pairable,
            bt_ready,
            devices,
            fault,
        } => format!(
            "{{\"source\":\"hal\",\"type\":\"bluetooth\",\"adapter_name\":{},\"bt_ready\":{bt_ready},\"discoverable\":{discoverable},\"remaining_s\":{remaining_s},\"pairable\":{pairable},\"devices\":{},\"fault\":{}}}",
            json_escape(adapter_name),
            format_bt_devices_json(devices),
            opt_json_str(fault)
        ),
        HalEvent::BtSspRequest {
            address,
            name,
            passkey,
        } => format!(
            "{{\"source\":\"hal\",\"type\":\"bt_ssp_request\",\"address\":{},\"name\":{},\"passkey\":{passkey}}}",
            json_escape(address),
            json_escape(name)
        ),
        HalEvent::BtSspCleared => "{\"source\":\"hal\",\"type\":\"bt_ssp_cleared\"}".into(),
        HalEvent::BtDeviceBonded {
            mac,
            name,
            connected,
            repaired,
        } => format!(
            "{{\"source\":\"hal\",\"type\":\"bt_device_bonded\",\"mac\":{},\"name\":{},\"connected\":{connected},\"repaired\":{repaired}}}",
            json_escape(mac),
            json_escape(name),
        ),
        HalEvent::BtPairingEnded { reason } => format!(
            "{{\"source\":\"hal\",\"type\":\"bt_pairing_ended\",\"reason\":{}}}",
            json_escape(bt_pairing_end_reason_name(*reason)),
        ),
        HalEvent::VehicleSetting { key_id, key, value } => {
            let v = match value {
                VehicleSettingValue::Bool(b) => b.to_string(),
                VehicleSettingValue::Int(i) => i.to_string(),
            };
            format!(
                "{{\"source\":\"hal\",\"type\":\"vehicle_setting\",\"key_id\":{},\"key\":{},\"value\":{v}}}",
                *key_id as u16,
                json_escape(key)
            )
        }
        HalEvent::Lifecycle {
            storage,
            can_reboot_stock,
            can_uninstall,
            usb_update_ready,
            first_boot_notice,
            interlock_block,
        } => format!(
            "{{\"source\":\"hal\",\"type\":\"lifecycle\",\"storage\":{},\"can_reboot_stock\":{can_reboot_stock},\"can_uninstall\":{can_uninstall},\"usb_update_ready\":{usb_update_ready},\"first_boot_notice\":{first_boot_notice},\"interlock_block\":{}}}",
            json_escape(storage_name(*storage)),
            json_escape(interlock_name(*interlock_block))
        ),
        HalEvent::VolumeUi(ui) => format!(
            "{{\"source\":\"hal\",\"type\":\"volume_ui\",\"display_stream\":{},\"latched_stream\":{},\"level\":{},\"max_level\":{},\"music_muted\":{},\"user_initiated\":{},\"event_origin\":{}}}",
            json_escape(stream_name(ui.display_stream as u8)),
            json_escape(stream_name(ui.latched_stream as u8)),
            ui.level,
            ui.max_level,
            ui.music_muted,
            ui.user_initiated,
            json_escape(volume_origin_name(ui.event_origin))
        ),
        HalEvent::YieldDrmMaster {
            reason,
            deadline_ms,
        } => format!(
            "{{\"source\":\"hal\",\"type\":\"yield_drm_master\",\"reason\":{},\"deadline_ms\":{deadline_ms}}}",
            json_escape(yield_reason_name(*reason))
        ),
        HalEvent::FlightRecorder {
            chunk_index,
            total_chunks,
            total_entries,
            dropped_entries,
            text,
        } => format!(
            "{{\"source\":\"hal\",\"type\":\"flight_recorder\",\"chunk_index\":{chunk_index},\"total_chunks\":{total_chunks},\"total_entries\":{total_entries},\"dropped_entries\":{dropped_entries},\"text\":{}}}",
            json_escape(text)
        ),
        HalEvent::TimeObservation(obs) => format_time_observation_json(obs),
        HalEvent::UsbBundleReady(b) => format_usb_bundle_json(b),
        HalEvent::Powertrain(pt) => format_powertrain_json(pt),
        HalEvent::GnssFix(fix) => format_gnss_fix_json(fix),
        // Opt-in `GUEST_CAP_EXTENDED_TELEMETRY` events are never subscribed to by read-only `mzdctl watch`.
        extended => format!(
            "{{\"source\":\"hal\",\"type\":\"extended\",\"detail\":{}}}",
            json_escape(&format!("{extended:?}"))
        ),
    }
}
