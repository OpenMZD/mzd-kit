// SPDX-License-Identifier: GPL-3.0-or-later
//! State summaries, HAL flight recorder retrieval, and `mzd-vm-diag-*.log` diagnostic dumps.

use crate::guest::GuestProcessState;
use crate::render::FrameSource;
use mzd_protocol::{
    AckStatus, HAL_SOCK_FILE, HalClient, HalCommand, HalEvent, HalFrame, MzdFlags, MzdStateShm,
    StateShmReader, endpoint_path,
};
use std::fmt::Write as FmtWrite;
use std::fs;
use std::path::{Path, PathBuf};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// Read `run_dir/state.shm` and format a concise single-line summary.
pub fn read_state_summary(run_dir: &Path) -> Result<String, String> {
    let shm_path = run_dir.join("state.shm");
    let reader =
        StateShmReader::open(&shm_path).map_err(|e| format!("open {}: {e}", shm_path.display()))?;
    let snap = reader.read();
    let healthy = fs::symlink_metadata(run_dir.join("healthy"))
        .map(|m| !m.file_type().is_symlink() && m.is_file())
        .unwrap_or(false);
    Ok(format_state_summary(&snap, healthy))
}

pub fn format_state_summary(s: &MzdStateShm, healthy: bool) -> String {
    let gear = match s.gear {
        1 => "P",
        2 => "R",
        3 => "N",
        4 => "D",
        5 => "L",
        _ => "?",
    };
    let on = |mask: u32| if (s.flags & mask) != 0 { "ON" } else { "OFF" };
    format!(
        "seq={} ACC={} REV={} GEAR={} SPD={:.1}kph BAT={:.2}V VOL={}/{} BL={}% NIGHT={} BOSE={} CAM={} PHASE={} HEALTHY={}",
        s.seq,
        on(MzdFlags::ACC_ON),
        on(MzdFlags::REVERSE_ACTIVE),
        gear,
        f64::from(s.speed_kph_x10) / 10.0,
        f64::from(s.battery_mv) / 1000.0,
        s.volume,
        s.max_volume,
        s.backlight_pct,
        on(MzdFlags::NIGHT_MODE),
        on(MzdFlags::BOSE_AMP),
        s.camera_sig_state,
        s.boot_phase,
        if healthy { "yes" } else { "no" },
    )
}

/// Snapshot of runtime & GUI metadata included in `mzd-vm-diag-*.log` dumps.
pub struct DiagnosticLogContext<'a> {
    pub run_dir: &'a Path,
    pub guest_id: &'a str,
    pub guest_state: GuestProcessState,
    pub healthy: bool,
    pub frame_source: FrameSource,
    pub display_seq: u32,
    pub measured_fps: u32,
    pub snap: &'a MzdStateShm,
    pub ui_events: &'a [String],
}

/// Fetch the chronological HAL flight recorder over `<run_dir>/hal.sock` (`DumpFlightRecorder`).
pub fn fetch_flight_recorder(
    run_dir: &Path,
    timeout: Duration,
) -> Result<(u32, u32, String), String> {
    let hal_path = endpoint_path(run_dir, HAL_SOCK_FILE);
    let mut cli = HalClient::connect(&hal_path)
        .map_err(|e| format!("connect {}: {e}", hal_path.display()))?;
    cli.set_nonblocking(true)
        .map_err(|e| format!("set_nonblocking: {e}"))?;
    let cmd_id: u32 = 9_001;
    cli.send_cmd(cmd_id, true, HalCommand::DumpFlightRecorder)
        .map_err(|e| format!("send DumpFlightRecorder: {e:?}"))?;

    let deadline = Instant::now() + timeout;
    let mut text = String::new();
    let mut total_entries = 0u32;
    let mut dropped_entries = 0u32;
    let mut got_chunk = false;

    while Instant::now() < deadline {
        match cli.try_recv() {
            Ok(Some(HalFrame::Event(HalEvent::FlightRecorder {
                total_entries: te,
                dropped_entries: de,
                text: chunk,
                ..
            }))) => {
                total_entries = te;
                dropped_entries = de;
                text.push_str(&chunk);
                got_chunk = true;
            }
            Ok(Some(HalFrame::Ack { id, ack })) if id == cmd_id => {
                if got_chunk || ack.status == AckStatus::Ok {
                    return Ok((total_entries, dropped_entries, text));
                }
                return Err(format!(
                    "DumpFlightRecorder rejected: {:?} ({})",
                    ack.status, ack.detail
                ));
            }
            Ok(Some(_)) => {}
            Ok(None) => thread::sleep(Duration::from_millis(5)),
            Err(e) => return Err(format!("hal.sock recv failed: {e:?}")),
        }
    }
    if got_chunk {
        Ok((total_entries, dropped_entries, text))
    } else {
        Err("timed out waiting for HAL flight recorder".to_string())
    }
}

fn utc_timestamp_parts(unix_secs: u64) -> (i64, u32, u32, u32, u32, u32) {
    let days = (unix_secs / 86_400) as i64;
    let secs_of_day = (unix_secs % 86_400) as u32;
    let hour = secs_of_day / 3_600;
    let min = (secs_of_day % 3_600) / 60;
    let sec = secs_of_day % 60;
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let month = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    let year = if month <= 2 { y + 1 } else { y };
    (year, month, day, hour, min, sec)
}

fn decode_state_flags(flags: u32) -> String {
    const NAMES: &[(u32, &str)] = &[
        (MzdFlags::REVERSE_GPIO, "REVERSE_GPIO"),
        (MzdFlags::REVERSE_VIP, "REVERSE_VIP"),
        (MzdFlags::REVERSE_ACTIVE, "REVERSE_ACTIVE"),
        (MzdFlags::ACC_ON, "ACC_ON"),
        (MzdFlags::STEALTH_DARK, "STEALTH_DARK"),
        (MzdFlags::NIGHT_MODE, "NIGHT_MODE"),
        (MzdFlags::SCREEN_OFF, "SCREEN_OFF"),
        (MzdFlags::MUTED, "MUTED"),
        (MzdFlags::BOSE_AMP, "BOSE_AMP"),
        (MzdFlags::DRM_FAILOVER, "DRM_FAILOVER"),
        (MzdFlags::PREWAKE_ACTIVE, "PREWAKE_ACTIVE"),
        (MzdFlags::QUIESCING, "QUIESCING"),
        (MzdFlags::HAL_READY, "HAL_READY"),
        (MzdFlags::PARKING_BRAKE, "PARKING_BRAKE"),
        (MzdFlags::DUCKED, "DUCKED"),
        (MzdFlags::CAMERA_LOCKED, "CAMERA_LOCKED"),
        (MzdFlags::GUEST_READY, "GUEST_READY"),
        (MzdFlags::BT_PAIRING_ACTIVE, "BT_PAIRING_ACTIVE"),
        (MzdFlags::CRASH_RECOVERY, "CRASH_RECOVERY"),
        (MzdFlags::POWER_HOLD_ACTIVE, "POWER_HOLD_ACTIVE"),
        (MzdFlags::BATTERY_FRESH, "BATTERY_FRESH"),
        (MzdFlags::LIVE_USB, "LIVE_USB"),
        (MzdFlags::HAS_DISPLAY_POWER_MODE, "HAS_DISPLAY_POWER_MODE"),
    ];
    let active: Vec<&str> = NAMES
        .iter()
        .filter_map(|&(mask, name)| ((flags & mask) != 0).then_some(name))
        .collect();
    if active.is_empty() {
        "NONE".to_string()
    } else {
        active.join(" | ")
    }
}

/// Dump current `MzdStateShm` flags/counters, Guest lifecycle status, GUI event ring, and
/// `hal.sock` flight recorder to `<run_dir>/mzd-vm-diag-<YYYYMMDD-HHMMSS>-<seq>.log`.
pub fn dump_diagnostic_log(
    ctx: &DiagnosticLogContext<'_>,
    seq_num: u32,
) -> Result<PathBuf, String> {
    let unix_secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    let (yr, mo, dy, hh, mm, ss) = utc_timestamp_parts(unix_secs);
    let stamp = format!("{yr:04}{mo:02}{dy:02}-{hh:02}{mm:02}{ss:02}");
    let out_path = ctx
        .run_dir
        .join(format!("mzd-vm-diag-{stamp}-{seq_num:02}.log"));

    let flight = fetch_flight_recorder(ctx.run_dir, Duration::from_millis(500));
    let mut out = String::with_capacity(4096);
    let _ = writeln!(out, "=== mzd-vm Diagnostic Report ===");
    let _ = writeln!(
        out,
        "timestamp_utc : {yr:04}-{mo:02}-{dy:02}T{hh:02}:{mm:02}:{ss:02}Z"
    );
    let _ = writeln!(
        out,
        "platform      : {}-{}",
        std::env::consts::OS,
        std::env::consts::ARCH
    );
    let _ = writeln!(out, "guest_id      : {}", ctx.guest_id);
    let _ = writeln!(out, "run_dir       : {}", ctx.run_dir.display());
    let _ = writeln!(out, "guest_process : {}", ctx.guest_state.describe());
    let _ = writeln!(out, "healthy       : {}", ctx.healthy);
    let _ = writeln!(out, "frame_source  : {}", ctx.frame_source.label());
    let _ = writeln!(
        out,
        "display_shm   : seq={} (frame #{}) | measured_fps={}",
        ctx.display_seq,
        ctx.display_seq / 2,
        ctx.measured_fps
    );

    let s = ctx.snap;
    let _ = writeln!(out, "\n=== MzdStateShm Snapshot ===");
    let _ = writeln!(
        out,
        "summary       : {}",
        format_state_summary(s, ctx.healthy)
    );
    let _ = writeln!(
        out,
        "flags         : 0x{:08x} ({})",
        s.flags,
        decode_state_flags(s.flags)
    );
    let _ = writeln!(
        out,
        "counters      : seq={} mono_ms={} boot_phase={} power_phase={} ignition={}",
        s.seq, s.mono_ms, s.boot_phase, s.power_phase, s.ignition
    );
    let _ = writeln!(
        out,
        "vehicle       : gear={} speed={:.1} kph steering={:+.1} deg battery={:.2} V",
        s.gear,
        f64::from(s.speed_kph_x10) / 10.0,
        f64::from(s.steering_deg_x10) / 10.0,
        f64::from(s.battery_mv) / 1000.0
    );
    let _ = writeln!(
        out,
        "media_display : vol={}/{} active_stream={} backlight={}% scrim_alpha={} camera_sig={}",
        s.volume, s.max_volume, s.active_stream, s.backlight_pct, s.scrim_alpha, s.camera_sig_state
    );

    let _ = writeln!(
        out,
        "\n=== GUI Lifecycle & Event Log ({} entries) ===",
        ctx.ui_events.len()
    );
    if ctx.ui_events.is_empty() {
        let _ = writeln!(out, "(none)");
    } else {
        for line in ctx.ui_events {
            let _ = writeln!(out, "{line}");
        }
    }

    let _ = writeln!(out, "\n=== HAL Flight Recorder (hal.sock) ===");
    match flight {
        Ok((total, dropped, text)) => {
            let _ = writeln!(out, "entries={total} dropped={dropped}");
            if text.trim().is_empty() {
                let _ = writeln!(out, "(empty)");
            } else {
                out.push_str(&text);
                if !text.ends_with('\n') {
                    out.push('\n');
                }
            }
        }
        Err(err) => {
            let _ = writeln!(out, "(unavailable: {err})");
        }
    }

    fs::write(&out_path, out).map_err(|e| format!("write {}: {e}", out_path.display()))?;
    Ok(out_path)
}
