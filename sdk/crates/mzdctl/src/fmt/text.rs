// SPDX-License-Identifier: GPL-3.0-or-later
//! Human-readable text formatters for `mzdctl` status, frames, ACKs, and input events.

use super::{
    ack_status_name, active_flag_names, band_name, boot_phase_name, bt_pairing_end_reason_name,
    camera_sig_name, car_key_name, display_power_mode_name, eq_param_name, gear_name,
    ignition_name, interlock_name, phase_name, power_phase_name, region_name, reverse_src_name,
    shutdown_reason_name, storage_name, stream_name, time_source_name, video_std_name,
    volume_origin_name, yield_reason_name,
};
use mzd_protocol::{
    AudioEqParam, GnssFixObservation, GnssFixQuality, HalAck, HalEvent, HalFrame, HalHello,
    InputKind, MzdFlags, MzdInputEvent, PowerPhase, PowertrainTelemetry, RotaryId, StateSnapshot,
    TimeObservation, UsbBundleInfo, VehicleSettingValue, INPUT_FLAG_REPEAT,
    INPUT_FLAG_REVERSE_ACTIVE, INPUT_FLAG_SIM, INPUT_FLAG_STEALTH_DARK, INPUT_FLAG_WAKE_CONSUMED,
};
use std::collections::BTreeMap;
use std::fmt::Write as _;

pub(crate) fn format_status_text(s: &StateSnapshot) -> String {
    let mut out = String::with_capacity(416);
    let batt = match s.battery_mv_opt() {
        Some(mv) => format!("{}.{:03} V ({mv} mV)", mv / 1000, mv % 1000),
        None => "unknown".to_string(),
    };
    let flags = active_flag_names(s.flags);
    let flags_str = if flags.is_empty() {
        "none".to_string()
    } else {
        flags.join(", ")
    };
    let pphase = PowerPhase::try_from(s.power_phase)
        .map(power_phase_name)
        .unwrap_or("unknown");
    let dpm = display_power_mode_name(s.display_power_mode());

    let _ = writeln!(
        out,
        "state.shm    MZDS v{} ({} B)  seq={}  mono_ms={}  phase={}",
        s.version,
        s.size_bytes,
        s.seq,
        s.mono_ms,
        boot_phase_name(s.boot_phase)
    );
    let _ = writeln!(
        out,
        "vehicle      gear={}  speed={:.1} km/h  steer={:+.1} deg  reverse={}  park_brake={}",
        gear_name(s.gear),
        s.speed_kph(),
        s.steering_deg(),
        s.is_reverse(),
        s.has_flag(MzdFlags::PARKING_BRAKE)
    );
    let _ = writeln!(
        out,
        "power        acc={}  ignition={}  phase={}  display_mode={}  hold={}  battery={}  fresh={}  quiescing={}",
        s.is_acc_on(),
        ignition_name(s.ignition),
        pphase,
        dpm,
        s.is_power_hold_active(),
        batt,
        s.is_battery_fresh(),
        s.has_flag(MzdFlags::QUIESCING)
    );
    let _ = writeln!(
        out,
        "display      backlight={}%  scrim={}  night={}  screen_off={}  drm_failover={}",
        s.backlight_pct,
        s.scrim_alpha,
        s.is_night_mode(),
        s.has_flag(MzdFlags::SCREEN_OFF),
        s.is_drm_failover()
    );
    let _ = writeln!(
        out,
        "audio        volume={}/{}  stream={}  muted={}  ducked={}  bose={}  output_ready={}",
        s.volume,
        s.max_volume,
        stream_name(s.active_stream),
        s.has_flag(MzdFlags::MUTED),
        s.has_flag(MzdFlags::DUCKED),
        s.has_flag(MzdFlags::BOSE_AMP),
        s.is_audio_output_ready()
    );
    let _ = writeln!(
        out,
        "camera       signal={}  locked={}",
        camera_sig_name(s.camera_sig_state),
        s.has_flag(MzdFlags::CAMERA_LOCKED)
    );
    let _ = writeln!(out, "flags        0x{:08X} [{}]", s.flags, flags_str);
    out
}

pub(crate) fn format_ack_text(id: u32, ack: &HalAck) -> String {
    let status = ack_status_name(ack.status);
    let persisted = if ack.persisted { " persisted" } else { "" };
    if ack.detail.is_empty() {
        format!("ack id={id} status={status}{persisted}")
    } else {
        format!(
            "ack id={id} status={status}{persisted} detail={}",
            ack.detail
        )
    }
}

pub(crate) fn format_input_event_text(ev: &MzdInputEvent) -> String {
    let flag_table = [
        (INPUT_FLAG_SIM, "sim"),
        (INPUT_FLAG_REPEAT, "repeat"),
        (INPUT_FLAG_WAKE_CONSUMED, "wake"),
        (INPUT_FLAG_REVERSE_ACTIVE, "rev"),
        (INPUT_FLAG_STEALTH_DARK, "stealth"),
    ];
    let flags: Vec<&str> = flag_table
        .iter()
        .filter_map(|&(bit, name)| ((ev.flags & bit) != 0).then_some(name))
        .collect();
    let fstr = if flags.is_empty() {
        String::new()
    } else {
        format!(" flags=[{}]", flags.join(","))
    };

    match InputKind::try_from(ev.kind) {
        Ok(InputKind::Rotary) => {
            let id = match RotaryId::try_from(ev.code) {
                Ok(RotaryId::Commander) => "commander",
                Ok(RotaryId::Volume) => "volume",
                Err(_) => "unknown",
            };
            format!(
                "[input] seq={} ts={}ms rotary id={} delta={:+}{}",
                ev.seq, ev.ts_ms, id, ev.x, fstr
            )
        }
        Ok(InputKind::Button) => format!(
            "[input] seq={} ts={}ms button key={} phase={}{}",
            ev.seq,
            ev.ts_ms,
            car_key_name(ev.code),
            phase_name(ev.phase),
            fstr
        ),
        Ok(InputKind::Touch) => format!(
            "[input] seq={} ts={}ms touch slot={} phase={} x={} y={}{}",
            ev.seq,
            ev.ts_ms,
            ev.code,
            phase_name(ev.phase),
            ev.x,
            ev.y,
            fstr
        ),
        Err(k) => format!(
            "[input] seq={} ts={}ms unknown kind={} code={} phase={} x={} y={}{}",
            ev.seq, ev.ts_ms, k, ev.code, ev.phase, ev.x, ev.y, fstr
        ),
    }
}

pub(crate) fn format_hal_frame_text(frame: &HalFrame) -> String {
    match frame {
        HalFrame::Hello(h) => format_hello_text(h),
        HalFrame::Ack { id, ack } => format!("[hal]   {}", format_ack_text(*id, ack)),
        HalFrame::Event(ev) => format_hal_event_text(ev),
        HalFrame::Command { id, want_ack, cmd } => {
            format!("[hal]   cmd id={id} want_ack={want_ack} {cmd:?}")
        }
    }
}

fn format_hello_text(h: &HalHello) -> String {
    format!(
        "[hal]   hello board={} region={} display={}x{} max_vol={} bose={} hud={} cam={} carplay={} tuner={} boot1={}B eq_mask=0x{:X} bcm_mask=0x{:X} storage={}:{} ({}B)",
        h.board_id,
        region_name(h.region),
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
        storage_name(h.guest_storage.backing),
        h.guest_storage.path,
        h.guest_storage.quota_bytes
    )
}

fn append_eq_text(out: &mut String, eq: &BTreeMap<AudioEqParam, i8>) {
    if eq.is_empty() {
        return;
    }
    out.push_str(" eq={");
    for (i, (k, v)) in eq.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        let _ = write!(out, "{}={v}", eq_param_name(*k));
    }
    out.push('}');
}

fn format_time_observation_text(obs: &TimeObservation) -> String {
    let opt = |v: Option<i64>| v.map_or_else(|| "none".into(), |x| x.to_string());
    format!(
        "[hal]   time_observation source={} valid={} mono_ms={} utc_ms={} utc_offset_min={} dst_offset_min={} uncertainty_ms={}",
        time_source_name(obs.source),
        obs.valid,
        obs.observed_mono_ms,
        opt(obs.utc_ms),
        opt(obs.utc_offset_min.map(i64::from)),
        opt(obs.dst_offset_min.map(i64::from)),
        opt(obs.uncertainty_ms.map(i64::from)),
    )
}

fn or_default<'a>(s: &'a str, empty: &'a str) -> &'a str {
    if s.is_empty() {
        empty
    } else {
        s
    }
}

fn format_usb_bundle_text(b: &UsbBundleInfo) -> String {
    if !b.present {
        return "[hal]   usb_bundle_ready present=false".to_string();
    }
    format!(
        "[hal]   usb_bundle_ready present=true name={} version={} board={} schema={} can_install={} kernel={}B initramfs={}B total={}B dir={}",
        or_default(&b.name, "<unnamed>"),
        or_default(&b.version, "-"),
        or_default(&b.board, "-"),
        b.schema,
        b.can_install,
        b.kernel_bytes,
        b.initramfs_bytes,
        b.total_bytes,
        or_default(&b.bundle_dir, "-"),
    )
}

fn format_powertrain_text(pt: &PowertrainTelemetry) -> String {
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

fn format_gnss_fix_text(fix: &GnssFixObservation) -> String {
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

#[allow(clippy::too_many_lines)]
fn format_hal_event_text(ev: &HalEvent) -> String {
    match ev {
        HalEvent::Reverse { engaged, source } => format!(
            "[hal]   reverse engaged={engaged} source={}",
            reverse_src_name(*source)
        ),
        HalEvent::Camera {
            signal,
            standard,
            power_good,
        } => format!(
            "[hal]   camera signal={} std={} power_good={power_good}",
            camera_sig_name(*signal as u8),
            video_std_name(*standard),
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
        } => {
            let mut s = format!(
                "[hal]   audio vol={volume}/{max_volume} active={} latched={} media={media_volume} nav={nav_volume} call={call_volume} muted={muted} ducked={ducked} mic={mic_enabled} bose={bose_amp} output_ready={audio_output_ready}",
                stream_name(*active_stream as u8),
                stream_name(*latched_stream as u8),
            );
            append_eq_text(&mut s, eq);
            s
        }
        HalEvent::Display {
            backlight_pct,
            scrim_alpha,
            night_mode,
            screen_off,
            drm_failover,
            reverse_override,
            last_wake,
        } => format!(
            "[hal]   display backlight={backlight_pct}% scrim={scrim_alpha} night={night_mode} screen_off={screen_off} drm_failover={drm_failover} rev_override={reverse_override} wake={}",
            last_wake.as_deref().unwrap_or("-")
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
            "[hal]   power acc={acc_on} ign={} batt_mv={} fresh={battery_fresh} hold={power_hold_active} phase={} display_mode={} prewake={prewake_active} stealth={stealth_dark} quiescing={quiescing}",
            ignition_name(*ignition as u8),
            battery_mv.map_or_else(|| "unknown".into(), |m| m.to_string()),
            power_phase_name(*power_phase),
            display_power_mode_name(*display_power_mode),
        ),
        HalEvent::DoorUnlockWake => "[hal]   door_unlock_wake".to_string(),
        HalEvent::ShutdownRequested {
            reason,
            deadline_ms,
        } => format!(
            "[hal]   shutdown_requested reason={} deadline_ms={deadline_ms}",
            shutdown_reason_name(*reason),
        ),
        HalEvent::WatchdogHeartbeat { seq, uptime_ms } => {
            format!("[hal]   watchdog_heartbeat seq={seq} uptime_ms={uptime_ms}")
        }
        HalEvent::Vehicle {
            speed_kph_x10,
            gear,
            parking_brake,
            steering_deg_x10,
            night_mode,
            dimmer_level,
        } => format!(
            "[hal]   vehicle speed={:.1}kph gear={} brake={parking_brake} steer={:+.1}deg night={night_mode} dimmer={dimmer_level}",
            f32::from(*speed_kph_x10) * 0.1,
            gear_name(*gear as u8),
            f32::from(*steering_deg_x10) * 0.1,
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
            "[hal]   tuner band={} freq={freq_khz}kHz sig={signal} stereo={stereo} hd={} station={} text={} pty={}",
            band_name(*band),
            hd_subchannel.map_or_else(|| "-".into(), |h| h.to_string()),
            station.as_deref().unwrap_or("-"),
            radio_text.as_deref().unwrap_or("-"),
            pty.as_deref().unwrap_or("-")
        ),
        HalEvent::TunerState { state, freq_khz } => {
            format!("[hal]   tuner_state state={state:?} freq_khz={freq_khz}")
        }
        HalEvent::Bluetooth {
            adapter_name,
            discoverable,
            remaining_s,
            pairable,
            bt_ready,
            devices,
            fault,
        } => format!(
            "[hal]   bluetooth adapter={adapter_name} ready={bt_ready} disc={discoverable}({remaining_s}s) pair={pairable} devices={} fault={}",
            devices.len(),
            fault.as_deref().unwrap_or("-")
        ),
        HalEvent::BtSspRequest {
            address,
            name,
            passkey,
        } => format!("[hal]   bt_ssp_request addr={address} name={name} passkey={passkey:06}"),
        HalEvent::BtSspCleared => "[hal]   bt_ssp_cleared".to_string(),
        HalEvent::BtDeviceBonded {
            mac,
            name,
            connected,
            repaired,
        } => format!(
            "[hal]   bt_device_bonded mac={mac} name={name:?} connected={connected} repaired={repaired}"
        ),
        HalEvent::BtPairingEnded { reason } => format!(
            "[hal]   bt_pairing_ended reason={}",
            bt_pairing_end_reason_name(*reason)
        ),
        HalEvent::VehicleSetting { key_id, key, value } => match value {
            VehicleSettingValue::Bool(b) => {
                format!("[hal]   vehicle_setting id={} {key}={b}", *key_id as u16)
            }
            VehicleSettingValue::Int(v) => {
                format!("[hal]   vehicle_setting id={} {key}={v}", *key_id as u16)
            }
        },
        HalEvent::Lifecycle {
            storage,
            can_reboot_stock,
            can_uninstall,
            usb_update_ready,
            first_boot_notice,
            interlock_block,
        } => format!(
            "[hal]   lifecycle storage={} reboot_stock={can_reboot_stock} uninstall={can_uninstall} usb_upd={usb_update_ready} first_boot={first_boot_notice} interlock={}",
            storage_name(*storage),
            interlock_name(*interlock_block)
        ),
        HalEvent::VolumeUi(ui) => format!(
            "[hal]   volume_ui display={} latched={} level={}/{} muted={} user_initiated={} origin={}",
            stream_name(ui.display_stream as u8),
            stream_name(ui.latched_stream as u8),
            ui.level,
            ui.max_level,
            ui.music_muted,
            ui.user_initiated,
            volume_origin_name(ui.event_origin)
        ),
        HalEvent::YieldDrmMaster {
            reason,
            deadline_ms,
        } => format!(
            "[hal]   yield_drm_master reason={} deadline_ms={deadline_ms}",
            yield_reason_name(*reason)
        ),
        HalEvent::FlightRecorder {
            chunk_index,
            total_chunks,
            total_entries,
            dropped_entries,
            text,
        } => format!(
            "[hal]   flight_recorder chunk={}/{total_chunks} entries={total_entries} dropped={dropped_entries} bytes={}",
            chunk_index + 1,
            text.len()
        ),
        HalEvent::TimeObservation(obs) => format_time_observation_text(obs),
        HalEvent::UsbBundleReady(b) => format_usb_bundle_text(b),
        HalEvent::Powertrain(pt) => format_powertrain_text(pt),
        HalEvent::GnssFix(fix) => format_gnss_fix_text(fix),
        // Opt-in `GUEST_CAP_EXTENDED_TELEMETRY` events are never subscribed to by read-only `mzdctl watch`.
        extended => format!("[hal]   {extended:?}"),
    }
}
