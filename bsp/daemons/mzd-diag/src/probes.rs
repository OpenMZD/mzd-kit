// SPDX-License-Identifier: GPL-3.0-or-later
//! Hardware probe captures, `serde_json` telemetry/Wi-Fi samples, allowlisted
//! `hw-prefs.cfg` sanitization, and removable FAT `/dev/sd*` trigger discovery.

use serde::Serialize;
use std::fs::{self, File, OpenOptions};
use std::io::Read;
use std::os::unix::fs::{FileTypeExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

const HW_PREFS_ALLOWLIST: &[&str] = &[
    "display_brightness",
    "display_brightness_day",
    "display_brightness_night",
    "night_mode_policy",
    "camera_vdic_enabled",
    "camera_guide_lines",
    "boot_splash_enabled",
    "audio_balance",
    "audio_fade",
    "audio_bass",
    "audio_treble",
    "audio_alc",
    "audio_centerpoint",
    "audio_audiopilot",
    "beep_enabled",
    "clock_24h",
    "speed_unit_kmh",
    "temp_unit_celsius",
    "steering_track_inverted",
    "nav_volume_offset",
    "phone_volume_offset",
    "tts_volume_offset",
];

#[derive(Debug, Default, Serialize)]
pub struct WifiSample {
    pub ts_s: u64,
    pub stations: u32,
    pub tx_retries: u64,
    pub tx_failed: u64,
    pub signal_dbm: Option<i32>,
    pub tx_bitrate: Option<String>,
    pub wlcore_recovery: u64,
    pub wlcore_sleep_auth: Option<String>,
    pub tx_queue_stopped: bool,
    pub event: &'static str,
}

#[derive(Debug, Serialize)]
pub struct TelemetrySample {
    pub ts_s: u64,
    pub load1: String,
    pub mem_avail_kb: u64,
    pub temp_mc: Option<i64>,
    pub reverse: bool,
    pub alsa_running: bool,
}

/// Filter `hw-prefs.cfg` strictly to allowlisted non-PII hardware preference keys.
pub fn sanitize_hw_prefs(raw: &str) -> String {
    let mut out = String::new();
    for line in raw.lines() {
        let trimmed = line.trim();
        let Some((k, v)) = trimmed.split_once('=') else {
            continue;
        };
        let (k, v) = (k.trim(), v.trim());
        if HW_PREFS_ALLOWLIST.contains(&k)
            && !v.is_empty()
            && v.len() <= 32
            && v.bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
        {
            out.push_str(&format!("{k}={v}\n"));
        }
    }
    out
}

pub fn parse_iw_station_dump(raw: &str, sample: &mut WifiSample) {
    for line in raw.lines() {
        let t = line.trim();
        if t.starts_with("Station ") {
            sample.stations += 1;
        } else if let Some(v) = t
            .strip_prefix("tx retries:")
            .and_then(|s| s.trim().parse::<u64>().ok())
        {
            sample.tx_retries = sample.tx_retries.saturating_add(v);
        } else if let Some(v) = t
            .strip_prefix("tx failed:")
            .and_then(|s| s.trim().parse::<u64>().ok())
        {
            sample.tx_failed = sample.tx_failed.saturating_add(v);
        } else if let Some(v) = t
            .strip_prefix("signal:")
            .and_then(|s| s.split_ascii_whitespace().next())
            .and_then(|n| n.parse::<i32>().ok())
        {
            sample.signal_dbm = Some(v);
        } else if let Some(v) = t.strip_prefix("tx bitrate:") {
            sample.tx_bitrate = Some(v.trim().to_owned());
        }
    }
}

pub fn parse_wlcore_driver_state(raw: &str, sample: &mut WifiSample) {
    for line in raw.lines() {
        let t = line.trim();
        if let Some(v) = t
            .strip_prefix("recovery_count = ")
            .and_then(|s| s.trim().parse::<u64>().ok())
        {
            sample.wlcore_recovery = v;
        } else if let Some(v) = t.strip_prefix("tx_queue_stopped = ") {
            sample.tx_queue_stopped = v.trim() != "0";
        }
    }
}

pub fn sample_wifi_1hz(ts_s: u64, event: &'static str) -> WifiSample {
    let mut s = WifiSample {
        ts_s,
        event,
        ..WifiSample::default()
    };
    if let Some(out) = capture(
        Path::new("/usr/bin/iw"),
        &["dev", "wlan0", "station", "dump"],
    ) {
        parse_iw_station_dump(&out, &mut s);
    }
    if let Some(phy) = find_wlcore_dir() {
        if let Ok(st) = fs::read_to_string(phy.join("driver_state")) {
            parse_wlcore_driver_state(&st, &mut s);
        }
        s.wlcore_sleep_auth = fs::read_to_string(phy.join("sleep_auth"))
            .ok()
            .map(|v| v.trim().to_owned());
    }
    s
}

pub fn sample_telemetry(ts_s: u64) -> TelemetrySample {
    let load1 = fs::read_to_string("/proc/loadavg")
        .ok()
        .and_then(|s| s.split_ascii_whitespace().next().map(str::to_owned))
        .unwrap_or_else(|| "0".into());
    let mem_avail_kb = fs::read_to_string("/proc/meminfo")
        .ok()
        .and_then(|s| {
            s.lines()
                .find_map(|l| l.strip_prefix("MemAvailable:"))
                .and_then(|r| r.split_ascii_whitespace().next())
                .and_then(|n| n.parse::<u64>().ok())
        })
        .unwrap_or(0);
    let temp_mc = fs::read_to_string("/sys/class/thermal/thermal_zone0/temp")
        .ok()
        .and_then(|s| s.trim().parse::<i64>().ok());
    TelemetrySample {
        ts_s,
        load1,
        mem_avail_kb,
        temp_mc,
        reverse: is_reverse_active(Path::new("/sys/class/gpio/gpio43/value")),
        alsa_running: is_alsa_running(Path::new("/proc/asound/card0/pcm0p/sub0/status")),
    }
}

pub fn is_reverse_active(gpio43: &Path) -> bool {
    fs::read_to_string(gpio43).is_ok_and(|s| s.trim() == "1")
}

pub fn is_alsa_running(status: &Path) -> bool {
    fs::read_to_string(status).is_ok_and(|s| s.contains("state: RUNNING"))
}

pub fn capture_heavy_snapshot(out_dir: &Path, reason: &str) {
    let _ = fs::create_dir_all(out_dir);
    let mut pipe = format!("# reason={reason}\n");
    if let Ok(m) = fs::read_to_string("/run/mzd-init/camera-pipeline-mode") {
        pipe.push_str(&format!("mode={}\n", m.trim()));
    }
    if let Some(t) = capture(Path::new("/usr/bin/media-ctl"), &["-p"]) {
        pipe.push_str(&t);
    }
    let _ = fs::write(out_dir.join("camera-pipe.txt"), pipe);

    if let Some(i2c) = capture(
        Path::new("/usr/sbin/i2cdump"),
        &["-f", "-y", "1", "0x20", "b"],
    ) {
        let _ = fs::write(out_dir.join("adv7180-regs.txt"), i2c);
    }
    let mut net = format!("# reason={reason}\n");
    for (bin, args) in [
        ("ip", &["-4", "addr"][..]),
        ("/usr/bin/iw", &["dev", "wlan0", "info"]),
        ("/usr/bin/iw", &["dev", "wlan0", "station", "dump"]),
        ("/usr/bin/amixer", &["-D", "hw:0", "contents"]),
    ] {
        if let Some(o) = capture(Path::new(bin), args) {
            net.push_str(&format!("=== {bin} {} ===\n{o}\n", args.join(" ")));
        }
    }
    let _ = fs::write(out_dir.join("bt-wifi-alsa.txt"), net);

    if let Some(d) = capture(Path::new("/bin/mzdctl"), &["diag"]) {
        let _ = fs::write(out_dir.join("mzdctl-diag.txt"), d);
    }
    if let Ok(raw) = fs::read_to_string("/var/lib/mzd/system/hw-prefs.cfg") {
        let _ = fs::write(out_dir.join("hw-prefs.cfg"), sanitize_hw_prefs(&raw));
    }
}

pub fn capture_wlcore_post90(out_path: &Path) {
    let mut body = String::new();
    if let Some(phy) = find_wlcore_dir() {
        for f in [
            "driver_state",
            "tx_queue_len",
            "tx_queue_status",
            "fw_stats",
            "sleep_auth",
        ] {
            if let Ok(c) = fs::read_to_string(phy.join(f)) {
                body.push_str(&format!("=== {f} ===\n{c}\n"));
            }
        }
    }
    if let Some(st) = capture(
        Path::new("/usr/bin/iw"),
        &["dev", "wlan0", "station", "dump"],
    ) {
        body.push_str(&format!("=== station_dump ===\n{st}\n"));
    }
    if !body.is_empty() {
        let _ = fs::write(out_path, body);
    }
}

/// Strictly removable writable `/dev/sd[a-z][0-9]*` FAT partition candidates (never eMMC/MTD).
pub fn list_removable_fat_sd_devs(dev_dir: &Path, sys_block: &Path) -> Vec<PathBuf> {
    let Ok(rd) = fs::read_dir(dev_dir) else {
        return Vec::new();
    };
    let mut out: Vec<PathBuf> = rd
        .flatten()
        .map(|e| e.path())
        .filter(|p| {
            let Some(base) = p.file_name().and_then(|n| n.to_str()) else {
                return false;
            };
            let b = base.as_bytes();
            if b.len() < 3
                || &b[..2] != b"sd"
                || !b[2].is_ascii_lowercase()
                || !b[3..].iter().all(u8::is_ascii_digit)
            {
                return false;
            }
            if !fs::symlink_metadata(p)
                .is_ok_and(|m| !m.file_type().is_symlink() && m.file_type().is_block_device())
            {
                return false;
            }
            let disk = &base[..3];
            let d = sys_block.join(disk);
            fs::read_to_string(d.join("removable")).is_ok_and(|s| s.trim() == "1")
                && !fs::read_to_string(d.join("ro")).is_ok_and(|s| s.trim() == "1")
                && has_fat_boot_sector(p)
        })
        .collect();
    out.sort();
    out
}

pub fn has_fat_boot_sector(dev: &Path) -> bool {
    let Ok(mut f) = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(dev)
    else {
        return false;
    };
    let mut sec = [0u8; 512];
    f.read_exact(&mut sec).is_ok()
        && sec[510] == 0x55
        && sec[511] == 0xAA
        && (&sec[82..87] == b"FAT32" || &sec[54..58] == b"FAT1")
}

fn find_wlcore_dir() -> Option<PathBuf> {
    fs::read_dir("/sys/kernel/debug/ieee80211")
        .ok()?
        .flatten()
        .map(|e| e.path().join("wlcore"))
        .find(|p| p.is_dir())
}

fn capture(bin: &Path, args: &[&str]) -> Option<String> {
    let o = Command::new(bin)
        .args(args)
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    o.status
        .success()
        .then(|| String::from_utf8_lossy(&o.stdout).into_owned())
}

pub fn read_uptime_secs() -> u64 {
    fs::read_to_string("/proc/uptime")
        .ok()
        .and_then(|s| {
            s.split_ascii_whitespace()
                .next()
                .and_then(|t| t.split('.').next())
                .and_then(|n| n.parse().ok())
        })
        .unwrap_or(0)
}

pub fn file_exists_regular(p: &Path) -> bool {
    fs::symlink_metadata(p).is_ok_and(|m| !m.file_type().is_symlink() && m.file_type().is_file())
}

pub fn read_bounded(p: &Path, max: usize) -> Option<Vec<u8>> {
    let f = File::open(p).ok()?;
    if !file_exists_regular(p) {
        return None;
    }
    let mut buf = Vec::new();
    f.take(max as u64).read_to_end(&mut buf).ok()?;
    Some(buf)
}
