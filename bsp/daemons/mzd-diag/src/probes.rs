// SPDX-License-Identifier: GPL-3.0-or-later
//! Hardware probe captures, `serde_json` telemetry/Wi-Fi samples, allowlisted
//! `hw-prefs.cfg` sanitization, declarative sidecar log discovery, and removable FAT discovery.

use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::fs::{self, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::os::unix::fs::{FileTypeExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

pub const DEFAULT_STAGE_DIR: &str = "/tmp";
pub const MAX_READ_BYTES: usize = 4 * 1024 * 1024;
pub const DMESG_CAPTURE_MAX_BYTES: usize = 512 * 1024;
pub const ANOMALY_DMESG_TAIL_BYTES: usize = 64 * 1024;
pub const WIFI_ANOMALY_MAX_BYTES: usize = 512 * 1024;
pub const WIFI_ANOMALY_COOLDOWN_S: u64 = 60;
pub const FW_TX_BUSY_STALL_TICKS: u32 = 3;
pub const TX_FROZEN_RX_ADVANCING_TICKS: u32 = 5;

/// Linux `wlcore` (`drivers/net/wireless/ti/wlcore/wlcore_i.h` `enum wl12xx_flags`) bit positions.
pub const WL1271_FLAG_TX_QUEUE_STOPPED: u64 = 1 << 1;
pub const WL1271_FLAG_FW_TX_BUSY: u64 = 1 << 5;

pub const RAM_STAGE_FILES: &[&str] = &[
    "telemetry.jsonl",
    "wifi-1hz.jsonl",
    "dmesg.txt",
    "cmdline.txt",
    "interrupts.txt",
    "drive-diag-adv7180.log",
    "drive-diag-heavy-cam.txt",
    "drive-diag-heavy-hw.txt",
    "drive-diag-wlcore-post90.txt",
    "drive-diag-wifi-anomaly.txt",
    "drive-diag-mzdctl.txt",
    "drive-diag-hw-prefs.cfg",
];

/// Allowlisted non-PII hardware preference keys written by `mzdd-core::prefs::HwPrefs::encode()`.
const HW_PREFS_ALLOWLIST: &[&str] = &[
    "version",
    "night_mode",
    "day_pct",
    "night_pct",
    "night_trim",
    "screen_off_timeout",
    "wake_for_nav",
    "media_vol",
    "nav_vol",
    "call_vol",
    "music_muted",
    "camera_ever_detected",
    "hud_equipped",
    "ieloop_equipped",
    "hud_active",
    "hud_auto_brightness",
    "hud_brightness",
    "hud_calibration",
    "hud_height",
    "eq_bass",
    "eq_treble",
    "eq_fade",
    "eq_balance",
    "eq_speed_volume",
    "eq_centerpoint",
    "eq_audiopilot",
];

#[derive(Deserialize)]
struct ServiceLogDoc {
    service: ServiceLogSection,
}

#[derive(Deserialize)]
struct ServiceLogSection {
    #[serde(default)]
    log_file: Option<String>,
}

#[derive(Debug, Default, Serialize)]
pub struct WifiSample {
    pub ts_s: u64,
    pub stations: u32,
    pub tx_packets: u64,
    pub rx_packets: u64,
    pub rx_drop: u64,
    pub inactive_ms: Option<u64>,
    pub tx_retries: u64,
    pub tx_failed: u64,
    pub signal_dbm: Option<i32>,
    pub tx_bitrate: Option<String>,
    pub rx_bitrate: Option<String>,
    pub flags: Option<String>,
    pub tx_queue_stopped: bool,
    pub fw_tx_busy: bool,
    pub tx_frames_cnt: Option<i64>,
    pub tx_blocks_available: Option<u64>,
    pub tx_allocated_blocks: Option<u64>,
    pub tx_queue_count: [Option<u64>; 4],
    pub tx_packets_count: Option<u64>,
    pub tx_results_count: Option<u64>,
    pub ap_ps_map: Option<String>,
    pub ap_fw_ps_map: Option<String>,
    pub wlcore_recovery: u64,
    pub wlcore_retry_count: Option<u64>,
    pub wlcore_excessive_retries: Option<u64>,
    pub wlcore_sleep_auth: Option<String>,
    pub event: &'static str,
}

/// Rate-limited Wi-Fi TX stall detector for automatic anomaly snapshots.
#[derive(Debug, Clone)]
pub struct WifiStallDetector {
    cooldown_s: u64,
    fw_tx_busy_streak: u32,
    tx_frozen_rx_adv_streak: u32,
    prev_tx_packets: Option<u64>,
    prev_rx_packets: Option<u64>,
    last_capture_ts_s: Option<u64>,
}

impl Default for WifiStallDetector {
    fn default() -> Self {
        Self::new(WIFI_ANOMALY_COOLDOWN_S)
    }
}

impl WifiStallDetector {
    pub fn new(cooldown_s: u64) -> Self {
        Self {
            cooldown_s,
            fw_tx_busy_streak: 0,
            tx_frozen_rx_adv_streak: 0,
            prev_tx_packets: None,
            prev_rx_packets: None,
            last_capture_ts_s: None,
        }
    }

    /// Clear consecutive stall streaks and baseline counters (e.g. on Reverse pause or 0 stations)
    /// while preserving the rate-limit cooldown across brief flaps.
    pub fn reset_streaks(&mut self) {
        self.fw_tx_busy_streak = 0;
        self.tx_frozen_rx_adv_streak = 0;
        self.prev_tx_packets = None;
        self.prev_rx_packets = None;
    }

    /// Observe one 1 Hz sample. Returns `Some(reason)` when a TX stall condition is active with
    /// `stations > 0` and the cooldown window has elapsed.
    pub fn observe(&mut self, sample: &WifiSample) -> Option<&'static str> {
        if sample.stations == 0 {
            self.reset_streaks();
            return None;
        }
        if sample.fw_tx_busy {
            self.fw_tx_busy_streak = self.fw_tx_busy_streak.saturating_add(1);
        } else {
            self.fw_tx_busy_streak = 0;
        }
        if let (Some(prev_tx), Some(prev_rx)) = (self.prev_tx_packets, self.prev_rx_packets)
            && sample.tx_packets == prev_tx
            && sample.rx_packets > prev_rx
        {
            self.tx_frozen_rx_adv_streak = self.tx_frozen_rx_adv_streak.saturating_add(1);
        } else {
            self.tx_frozen_rx_adv_streak = 0;
        }
        self.prev_tx_packets = Some(sample.tx_packets);
        self.prev_rx_packets = Some(sample.rx_packets);

        let reason = if sample.tx_queue_stopped {
            "tx_queue_stopped"
        } else if self.fw_tx_busy_streak >= FW_TX_BUSY_STALL_TICKS {
            "fw_tx_busy_streak"
        } else if self.tx_frozen_rx_adv_streak >= TX_FROZEN_RX_ADVANCING_TICKS {
            "tx_frozen_rx_advancing"
        } else {
            return None;
        };
        if let Some(last) = self.last_capture_ts_s
            && sample.ts_s.saturating_sub(last) < self.cooldown_s
        {
            return None;
        }
        self.last_capture_ts_s = Some(sample.ts_s);
        Some(reason)
    }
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

/// Open `path` with `O_NOFOLLOW | O_NONBLOCK | O_CLOEXEC`, verify it is a regular file,
/// seek to `offset`, and read at most `max_bytes`. Returns `(bytes, total_file_len)`.
pub fn read_file_bounded_nofollow(
    path: &Path,
    offset: u64,
    max_bytes: usize,
) -> std::io::Result<(Vec<u8>, u64)> {
    let mut f = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC)
        .open(path)?;
    let meta = f.metadata()?;
    if !meta.file_type().is_file() {
        return Err(std::io::Error::from(std::io::ErrorKind::InvalidInput));
    }
    let len = meta.len();
    let start = if offset <= len { offset } else { 0 };
    if start > 0 {
        f.seek(SeekFrom::Start(start))?;
    }
    let mut buf = Vec::new();
    f.take(max_bytes as u64).read_to_end(&mut buf)?;
    Ok((buf, len))
}

/// Open `path` with `O_NOFOLLOW | O_NONBLOCK | O_CLOEXEC`, verify it is a regular file,
/// and return at most `max_bytes` from the newest tail (line-aligned when truncated).
pub fn read_file_tail_bounded_nofollow(
    path: &Path,
    max_bytes: usize,
) -> std::io::Result<(Vec<u8>, u64)> {
    let mut f = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC)
        .open(path)?;
    let meta = f.metadata()?;
    if !meta.file_type().is_file() {
        return Err(std::io::Error::from(std::io::ErrorKind::InvalidInput));
    }
    let len = meta.len();
    if len == 0 || max_bytes == 0 {
        return Ok((Vec::new(), len));
    }
    let mtime = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map_or(0, |d| d.as_secs());
    let cap = max_bytes as u64;
    if len <= cap {
        let mut buf = Vec::with_capacity(len as usize);
        f.take(cap).read_to_end(&mut buf)?;
        return Ok((buf, mtime));
    }
    // Read 1 extra leading byte so `tail_bytes_line_aligned` knows if the cut fell cleanly on `\n`.
    let read_start = len - cap - 1;
    f.seek(SeekFrom::Start(read_start))?;
    let mut buf = Vec::with_capacity(max_bytes + 1);
    f.take(cap + 1).read_to_end(&mut buf)?;
    Ok((tail_bytes_line_aligned(&buf, max_bytes).to_vec(), mtime))
}

/// Discover safe sidecar log files declaratively from `/etc/mzd/services.d/*.toml`
/// (strictly under `/tmp/` with no traversal), avoiding hardcoded Layer-2 service names.
pub fn discover_sidecar_log_files(services_dir: &Path) -> Vec<(PathBuf, String)> {
    let Ok(rd) = fs::read_dir(services_dir) else {
        return Vec::new();
    };
    let mut files: Vec<PathBuf> = rd
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().and_then(|e| e.to_str()) == Some("toml"))
        .collect();
    files.sort();
    let mut out = Vec::new();
    for p in files {
        let Ok((bytes, _)) = read_file_bounded_nofollow(&p, 0, 64 * 1024) else {
            continue;
        };
        let Ok(text) = std::str::from_utf8(&bytes) else {
            continue;
        };
        let Ok(doc) = toml::from_str::<ServiceLogDoc>(text) else {
            continue;
        };
        if let Some(log) = doc.service.log_file
            && log.starts_with("/tmp/")
            && !log.contains("..")
            && let Some(name) = Path::new(&log).file_name().and_then(|n| n.to_str())
            && !name.is_empty()
        {
            out.push((PathBuf::from(&log), name.to_owned()));
        }
    }
    out
}

/// Filter `hw-prefs.cfg` strictly to allowlisted non-PII hardware preference keys.
pub fn sanitize_hw_prefs(raw: &str) -> String {
    let mut out = String::new();
    for line in raw.lines() {
        let Some((k, v)) = line.trim().split_once('=') else {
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
            .strip_prefix("inactive time:")
            .and_then(|s| s.split_ascii_whitespace().next())
            .and_then(|n| n.parse::<u64>().ok())
        {
            sample.inactive_ms = Some(sample.inactive_ms.map_or(v, |cur| cur.max(v)));
        } else if let Some(v) = t
            .strip_prefix("tx packets:")
            .and_then(|s| s.trim().parse::<u64>().ok())
        {
            sample.tx_packets = sample.tx_packets.saturating_add(v);
        } else if let Some(v) = t
            .strip_prefix("rx packets:")
            .and_then(|s| s.trim().parse::<u64>().ok())
        {
            sample.rx_packets = sample.rx_packets.saturating_add(v);
        } else if let Some(v) = t
            .strip_prefix("rx drop misc:")
            .and_then(|s| s.trim().parse::<u64>().ok())
        {
            sample.rx_drop = sample.rx_drop.saturating_add(v);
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
            .filter(|&v| v < 0)
        {
            sample.signal_dbm = Some(v);
        } else if sample.signal_dbm.is_none()
            && let Some(v) = t
                .strip_prefix("signal avg:")
                .and_then(|s| s.split_ascii_whitespace().next())
                .and_then(|n| n.parse::<i32>().ok())
                .filter(|&v| v < 0)
        {
            sample.signal_dbm = Some(v);
        } else if let Some(v) = t.strip_prefix("tx bitrate:") {
            let v = v.trim();
            if !v.is_empty() {
                sample.tx_bitrate = Some(v.to_owned());
            }
        } else if let Some(v) = t.strip_prefix("rx bitrate:") {
            let v = v.trim();
            if !v.is_empty() {
                sample.rx_bitrate = Some(v.to_owned());
            }
        }
    }
}

fn parse_wlcore_hex(raw: &str) -> Option<(String, u64)> {
    let trimmed = raw.trim();
    let hex = trimmed
        .strip_prefix("0x")
        .or_else(|| trimmed.strip_prefix("0X"))?;
    if hex.is_empty() {
        return None;
    }
    let val = u64::from_str_radix(hex, 16).ok()?;
    Some((format!("0x{val:x}"), val))
}

pub fn parse_wlcore_driver_state(raw: &str, sample: &mut WifiSample) {
    for line in raw.lines() {
        let Some((k, v)) = line.split_once('=') else {
            continue;
        };
        let (k, v) = (k.trim(), v.trim());
        match k {
            "flags" => {
                if let Some((hex, bits)) = parse_wlcore_hex(v) {
                    sample.flags = Some(hex);
                    sample.tx_queue_stopped = (bits & WL1271_FLAG_TX_QUEUE_STOPPED) != 0;
                    sample.fw_tx_busy = (bits & WL1271_FLAG_FW_TX_BUSY) != 0;
                }
            }
            "tx_frames_cnt" => {
                if let Ok(n) = v.parse::<i64>() {
                    sample.tx_frames_cnt = Some(n);
                }
            }
            "tx_blocks_available" => {
                if let Ok(n) = v.parse::<u64>() {
                    sample.tx_blocks_available = Some(n);
                }
            }
            "tx_allocated_blocks" => {
                if let Ok(n) = v.parse::<u64>() {
                    sample.tx_allocated_blocks = Some(n);
                }
            }
            "tx_queue_count[0]" => {
                if let Ok(n) = v.parse::<u64>() {
                    sample.tx_queue_count[0] = Some(n);
                }
            }
            "tx_queue_count[1]" => {
                if let Ok(n) = v.parse::<u64>() {
                    sample.tx_queue_count[1] = Some(n);
                }
            }
            "tx_queue_count[2]" => {
                if let Ok(n) = v.parse::<u64>() {
                    sample.tx_queue_count[2] = Some(n);
                }
            }
            "tx_queue_count[3]" => {
                if let Ok(n) = v.parse::<u64>() {
                    sample.tx_queue_count[3] = Some(n);
                }
            }
            "tx_packets_count" => {
                if let Ok(n) = v.parse::<u64>() {
                    sample.tx_packets_count = Some(n);
                }
            }
            "tx_results_count" => {
                if let Ok(n) = v.parse::<u64>() {
                    sample.tx_results_count = Some(n);
                }
            }
            "ap_ps_map" => {
                if let Some((hex, _)) = parse_wlcore_hex(v) {
                    sample.ap_ps_map = Some(hex);
                }
            }
            "ap_fw_ps_map" => {
                if let Some((hex, _)) = parse_wlcore_hex(v) {
                    sample.ap_fw_ps_map = Some(hex);
                }
            }
            "recovery_count" => {
                if let Ok(n) = v.parse::<u64>() {
                    sample.wlcore_recovery = n;
                }
            }
            _ => {}
        }
    }
}

/// Populate `wlcore` debugfs telemetry (`driver_state`, `retry_count`, `excessive_retries`,
/// `sleep_auth`) from a `phy*/wlcore` directory using bounded `O_NOFOLLOW` reads.
pub fn read_wlcore_dir_fields(wlcore_dir: &Path, sample: &mut WifiSample) {
    if let Ok((bytes, _)) =
        read_file_bounded_nofollow(&wlcore_dir.join("driver_state"), 0, 64 * 1024)
    {
        parse_wlcore_driver_state(&String::from_utf8_lossy(&bytes), sample);
    }
    if let Ok((bytes, _)) = read_file_bounded_nofollow(&wlcore_dir.join("retry_count"), 0, 1024)
        && let Ok(n) = String::from_utf8_lossy(&bytes).trim().parse::<u64>()
    {
        sample.wlcore_retry_count = Some(n);
    }
    if let Ok((bytes, _)) =
        read_file_bounded_nofollow(&wlcore_dir.join("excessive_retries"), 0, 1024)
        && let Ok(n) = String::from_utf8_lossy(&bytes).trim().parse::<u64>()
    {
        sample.wlcore_excessive_retries = Some(n);
    }
    if let Ok((bytes, _)) = read_file_bounded_nofollow(&wlcore_dir.join("sleep_auth"), 0, 1024) {
        let trimmed = String::from_utf8_lossy(&bytes).trim().to_owned();
        if !trimmed.is_empty() {
            sample.wlcore_sleep_auth = Some(trimmed);
        }
    }
}

pub fn sample_wifi_1hz_with_raw(ts_s: u64, event: &'static str) -> (WifiSample, Option<String>) {
    let mut s = WifiSample {
        ts_s,
        event,
        ..WifiSample::default()
    };
    let raw_iw = capture(
        Path::new("/usr/bin/iw"),
        &["dev", "wlan0", "station", "dump"],
    );
    if let Some(ref out) = raw_iw {
        parse_iw_station_dump(out, &mut s);
    }
    if let Some(phy) = find_wlcore_dir() {
        read_wlcore_dir_fields(&phy, &mut s);
    }
    (s, raw_iw)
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

/// Capture heavy snapshots using the canonical filenames consumed by RAM log bundlers and USB export.
pub fn capture_heavy_snapshot(out_dir: &Path, reason: &str) {
    let _ = fs::create_dir_all(out_dir);
    let mut pipe = format!("# reason={reason}\n");
    if let Some(t) = capture(Path::new("/usr/bin/media-ctl"), &["-p"]) {
        pipe.push_str(&t);
    }
    let _ = fs::write(out_dir.join("drive-diag-heavy-cam.txt"), pipe);

    if let Some(i2c) = capture(Path::new("/bin/i2cdump"), &["-f", "-y", "1", "0x20", "b"]) {
        let _ = fs::write(out_dir.join("drive-diag-adv7180.log"), i2c);
    }
    let mut net = format!("# reason={reason}\n");
    for (bin, args) in [
        ("ip", &["-4", "addr"][..]),
        ("/usr/bin/iw", &["dev", "wlan0", "info"]),
        ("/usr/bin/iw", &["dev", "wlan0", "station", "dump"]),
        ("/usr/bin/iw", &["dev", "wlan0", "survey", "dump"]),
        ("/usr/bin/amixer", &["-D", "hw:0", "contents"]),
    ] {
        if let Some(o) = capture(Path::new(bin), args) {
            net.push_str(&format!("=== {bin} {} ===\n{o}\n", args.join(" ")));
        }
    }
    let _ = fs::write(out_dir.join("drive-diag-heavy-hw.txt"), net);

    if let Some(d) = capture(Path::new("/usr/bin/mzdctl"), &["diag"]) {
        let _ = fs::write(out_dir.join("drive-diag-mzdctl.txt"), d);
    }
    if let Ok((bytes, _)) =
        read_file_bounded_nofollow(Path::new("/var/lib/mzd/system/hw-prefs.cfg"), 0, 64 * 1024)
    {
        let _ = fs::write(
            out_dir.join("drive-diag-hw-prefs.cfg"),
            sanitize_hw_prefs(&String::from_utf8_lossy(&bytes)),
        );
    }
}

/// Return at most `cap` trailing bytes, advancing to the next newline boundary near the head
/// of the window when truncated so logs remain cleanly line-aligned.
pub fn tail_bytes_line_aligned(bytes: &[u8], cap: usize) -> &[u8] {
    if bytes.len() <= cap {
        return bytes;
    }
    let start = bytes.len() - cap;
    let slice = &bytes[start..];
    if start > 0 && bytes[start - 1] == b'\n' {
        return slice;
    }
    if let Some(nl) = slice.iter().take(256).position(|&b| b == b'\n')
        && nl + 1 < slice.len()
    {
        return &slice[nl + 1..];
    }
    slice
}

/// Write a staging file without following symlinks or overwriting directories.
pub fn write_stage_file_nofollow(path: &Path, data: &[u8]) -> std::io::Result<()> {
    if fs::symlink_metadata(path)
        .is_ok_and(|m| m.file_type().is_symlink() || m.file_type().is_dir())
    {
        return Err(std::io::Error::from(std::io::ErrorKind::InvalidInput));
    }
    let mut f = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(path)?;
    f.write_all(data)
}

/// Append text to a staging file, capping the resulting file at `max_bytes` (keeping the newest
/// line-aligned tail) without following symlinks.
pub fn append_capped_stage_text(path: &Path, chunk: &str, max_bytes: usize) -> std::io::Result<()> {
    if chunk.is_empty() || max_bytes == 0 {
        return Ok(());
    }
    let mut combined = match read_file_bounded_nofollow(path, 0, max_bytes) {
        Ok((existing, _)) => existing,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Vec::new(),
        Err(e) => return Err(e),
    };
    combined.extend_from_slice(chunk.as_bytes());
    let keep = tail_bytes_line_aligned(&combined, max_bytes);
    write_stage_file_nofollow(path, keep)
}

/// Copy a bounded virtual or regular file (such as `/proc/cmdline` or `/proc/interrupts`) into
/// `dst` using `O_NOFOLLOW` on both read and write.
pub fn capture_proc_snapshot(src: &Path, dst: &Path, max_bytes: usize) -> bool {
    let Ok((bytes, _)) = read_file_bounded_nofollow(src, 0, max_bytes) else {
        return false;
    };
    if bytes.is_empty() {
        return false;
    }
    write_stage_file_nofollow(dst, &bytes).is_ok()
}

/// Zero-fork Linux kernel printk ring-buffer tail reader (`SYSLOG_ACTION_READ_ALL`), bounded to
/// `max_bytes`.
pub fn read_kernel_dmesg_tail(max_bytes: usize) -> Option<Vec<u8>> {
    #[cfg(target_os = "linux")]
    {
        if max_bytes == 0 {
            return None;
        }
        const SYSLOG_ACTION_READ_ALL: libc::c_int = 3;
        const SYSLOG_ACTION_SIZE_BUFFER: libc::c_int = 10;
        let zero: libc::c_int = 0;
        // SAFETY: Query kernel printk ring buffer size without buffer pointers.
        let ring_size = unsafe {
            libc::syscall(
                libc::SYS_syslog,
                SYSLOG_ACTION_SIZE_BUFFER,
                std::ptr::null_mut::<libc::c_char>(),
                zero,
            )
        };
        let max_cap = max_bytes.min(libc::c_int::MAX as usize);
        let min_cap = max_cap.min(64 * 1024);
        let cap = if ring_size > 0 {
            (ring_size as usize)
                .saturating_mul(2)
                .clamp(min_cap, max_cap)
        } else {
            max_cap
        };
        let mut buf = vec![0u8; cap];
        // SAFETY: Valid writable buffer of length `cap` passed to Linux syslog(2).
        let n = unsafe {
            libc::syscall(
                libc::SYS_syslog,
                SYSLOG_ACTION_READ_ALL,
                buf.as_mut_ptr(),
                buf.len() as libc::c_int,
            )
        };
        if n <= 0 {
            return None;
        }
        buf.truncate((n as usize).min(cap));
        let trimmed = tail_bytes_line_aligned(&buf, max_bytes);
        (!trimmed.is_empty()).then(|| trimmed.to_vec())
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = max_bytes;
        None
    }
}

/// Capture the bounded kernel dmesg ring-buffer tail directly into `dst`.
pub fn capture_dmesg_to_file(dst: &Path, max_bytes: usize) -> bool {
    let Some(bytes) = read_kernel_dmesg_tail(max_bytes) else {
        return false;
    };
    write_stage_file_nofollow(dst, &bytes).is_ok()
}

/// Format full `wlcore` debugfs diagnostics (`driver_state`, `vifs_state`, `tx_queue_len`,
/// `sleep_auth`, `retry_count`, `excessive_retries`, and `fw_stats` across both flat and Linux
/// 7.3.7 `wl12xx/fw_stats/*` directory layouts, skipping symlinks and binary `fw_stats_raw`).
pub fn format_wlcore_full_dump(wlcore_dir: &Path) -> String {
    let mut body = String::new();
    for f in [
        "driver_state",
        "vifs_state",
        "tx_queue_len",
        "sleep_auth",
        "retry_count",
        "excessive_retries",
    ] {
        if let Ok((bytes, _)) = read_file_bounded_nofollow(&wlcore_dir.join(f), 0, 128 * 1024) {
            body.push_str(&format!(
                "=== {f} ===\n{}\n",
                String::from_utf8_lossy(&bytes)
            ));
        }
    }
    if let Ok((bytes, _)) = read_file_bounded_nofollow(&wlcore_dir.join("fw_stats"), 0, 128 * 1024)
    {
        body.push_str(&format!(
            "=== fw_stats ===\n{}\n",
            String::from_utf8_lossy(&bytes)
        ));
    }
    for sub in ["fw_stats", "wl12xx/fw_stats"] {
        let dir = wlcore_dir.join(sub);
        let Ok(meta) = fs::symlink_metadata(&dir) else {
            continue;
        };
        if meta.file_type().is_symlink() || !meta.file_type().is_dir() {
            continue;
        }
        let Ok(rd) = fs::read_dir(&dir) else {
            continue;
        };
        let mut entries: Vec<PathBuf> = rd.flatten().map(|e| e.path()).collect();
        entries.sort();
        let mut section = String::new();
        for entry in entries {
            let Some(name) = entry.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            if name == "fw_stats_raw" {
                continue;
            }
            if let Ok((bytes, _)) = read_file_bounded_nofollow(&entry, 0, 4 * 1024) {
                let val = String::from_utf8_lossy(&bytes).trim().to_owned();
                if !val.is_empty() {
                    section.push_str(&format!("{name} = {val}\n"));
                }
            }
        }
        if !section.is_empty() {
            body.push_str(&format!("=== {sub} ===\n{section}\n"));
        }
    }
    body
}

/// Format a timestamped Wi-Fi TX stall anomaly snapshot section combining full `wlcore` state,
/// `iw dev wlan0 station dump`, and a bounded kernel dmesg tail.
pub fn format_wifi_anomaly_snapshot(
    ts_s: u64,
    reason: &str,
    wlcore_dir: Option<&Path>,
    iw_station_dump: Option<&str>,
    dmesg_tail: Option<&[u8]>,
) -> String {
    let mut out = format!("=== wifi_anomaly ts_s={ts_s} reason={reason} ===\n");
    if let Some(phy) = wlcore_dir {
        let wl = format_wlcore_full_dump(phy);
        if !wl.is_empty() {
            out.push_str(&wl);
        }
    }
    if let Some(iw) = iw_station_dump
        && !iw.trim().is_empty()
    {
        out.push_str(&format!("=== iw dev wlan0 station dump ===\n{iw}\n"));
    }
    if let Some(dmesg) = dmesg_tail
        && !dmesg.is_empty()
    {
        let trimmed = tail_bytes_line_aligned(dmesg, ANOMALY_DMESG_TAIL_BYTES);
        out.push_str(&format!(
            "=== dmesg tail ===\n{}\n",
            String::from_utf8_lossy(trimmed)
        ));
    }
    out
}

pub fn capture_wifi_anomaly_snapshot(
    out_path: &Path,
    ts_s: u64,
    reason: &str,
    cached_iw: Option<&str>,
) -> bool {
    let phy = find_wlcore_dir();
    let fresh_iw;
    let iw = match cached_iw {
        Some(s) if !s.trim().is_empty() => Some(s),
        _ => {
            fresh_iw = capture(
                Path::new("/usr/bin/iw"),
                &["dev", "wlan0", "station", "dump"],
            );
            fresh_iw.as_deref()
        }
    };
    let dmesg = read_kernel_dmesg_tail(ANOMALY_DMESG_TAIL_BYTES);
    let body = format_wifi_anomaly_snapshot(ts_s, reason, phy.as_deref(), iw, dmesg.as_deref());
    append_capped_stage_text(out_path, &body, WIFI_ANOMALY_MAX_BYTES).is_ok()
}

pub fn capture_wlcore_post90(out_path: &Path) {
    let mut body = String::new();
    if let Some(phy) = find_wlcore_dir() {
        body.push_str(&format_wlcore_full_dump(&phy));
    }
    if let Some(st) = capture(
        Path::new("/usr/bin/iw"),
        &["dev", "wlan0", "station", "dump"],
    ) {
        body.push_str(&format!("=== station_dump ===\n{st}\n"));
    }
    if let Some(sv) = capture(
        Path::new("/usr/bin/iw"),
        &["dev", "wlan0", "survey", "dump"],
    ) {
        body.push_str(&format!("=== survey_dump ===\n{sv}\n"));
    }
    if !body.is_empty() {
        let _ = write_stage_file_nofollow(out_path, body.as_bytes());
    }
}

/// Classification of a removable `/dev/sd*` block candidate discovered under `/sys/block`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SdDevScan {
    FatCandidate {
        dev: PathBuf,
        sectors: u64,
    },
    WriteProtected {
        dev: PathBuf,
        sectors: u64,
    },
    NotFat {
        dev: PathBuf,
        sectors: u64,
    },
    ReadError {
        dev: PathBuf,
        sectors: u64,
        errno: Option<i32>,
        detail: String,
    },
}

impl SdDevScan {
    pub fn dev(&self) -> &Path {
        match self {
            Self::FatCandidate { dev, .. }
            | Self::WriteProtected { dev, .. }
            | Self::NotFat { dev, .. }
            | Self::ReadError { dev, .. } => dev,
        }
    }
}

/// Returns `true` iff `name` is a strict SCSI/USB disk name (`sd[a-z]+`).
pub fn is_sd_disk_name(name: &str) -> bool {
    name.strip_prefix("sd")
        .is_some_and(|s| !s.is_empty() && s.bytes().all(|b| b.is_ascii_lowercase()))
}

/// Returns `true` iff `part` is a partition of `disk` (e.g. `"sda1"` for `"sda"`).
pub fn is_sd_partition_of(disk: &str, part: &str) -> bool {
    part.strip_prefix(disk)
        .is_some_and(|s| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()))
}

/// Inspect removable `/dev/sd*` block candidates under `sys_block`, preserving `ro=1`
/// write-protected cards, non-FAT partitions, and boot-sector read errors for logging.
pub fn scan_removable_sd_devs(dev_dir: &Path, sys_block: &Path) -> Vec<SdDevScan> {
    let Ok(rd) = fs::read_dir(sys_block) else {
        return Vec::new();
    };
    let mut disks: Vec<String> = rd
        .flatten()
        .filter_map(|e| e.file_name().into_string().ok())
        .filter(|name| is_sd_disk_name(name))
        .collect();
    disks.sort();

    let mut out = Vec::new();
    for disk in disks {
        let disk_dir = sys_block.join(&disk);
        if !fs::read_to_string(disk_dir.join("removable")).is_ok_and(|s| s.trim() == "1") {
            continue;
        }
        let disk_sectors = fs::read_to_string(disk_dir.join("size"))
            .ok()
            .and_then(|s| s.trim().parse::<u64>().ok())
            .unwrap_or(0);
        if disk_sectors == 0 {
            continue;
        }
        let disk_ro = fs::read_to_string(disk_dir.join("ro")).is_ok_and(|s| s.trim() == "1");

        let mut parts: Vec<String> = fs::read_dir(&disk_dir)
            .ok()
            .into_iter()
            .flatten()
            .flatten()
            .filter_map(|e| e.file_name().into_string().ok())
            .filter(|name| is_sd_partition_of(&disk, name))
            .collect();
        parts.sort();

        let targets: Vec<(String, PathBuf, u64)> = if parts.is_empty() {
            vec![(disk.clone(), disk_dir.clone(), disk_sectors)]
        } else {
            parts
                .into_iter()
                .filter_map(|part| {
                    let pdir = disk_dir.join(&part);
                    let sectors = fs::read_to_string(pdir.join("size"))
                        .ok()
                        .and_then(|s| s.trim().parse::<u64>().ok())
                        .unwrap_or(0);
                    (sectors > 0).then_some((part, pdir, sectors))
                })
                .collect()
        };

        for (name, sys_dir, sectors) in targets {
            let dev = dev_dir.join(&name);
            if !fs::symlink_metadata(&dev)
                .is_ok_and(|m| !m.file_type().is_symlink() && m.file_type().is_block_device())
            {
                continue;
            }
            let part_ro =
                disk_ro || fs::read_to_string(sys_dir.join("ro")).is_ok_and(|s| s.trim() == "1");
            if part_ro {
                out.push(SdDevScan::WriteProtected { dev, sectors });
                continue;
            }
            match probe_fat_boot_sector(&dev) {
                Ok(true) => out.push(SdDevScan::FatCandidate { dev, sectors }),
                Ok(false) => out.push(SdDevScan::NotFat { dev, sectors }),
                Err(err) => out.push(SdDevScan::ReadError {
                    dev,
                    sectors,
                    errno: err.raw_os_error(),
                    detail: err.to_string(),
                }),
            }
        }
    }
    out
}

pub fn is_fat_boot_sector(sec: &[u8; 512]) -> bool {
    sec[510] == 0x55 && sec[511] == 0xAA && (&sec[82..87] == b"FAT32" || &sec[54..58] == b"FAT1")
}

pub fn probe_fat_boot_sector(dev: &Path) -> std::io::Result<bool> {
    let mut f = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(dev)?;
    let mut sec = [0u8; 512];
    match f.read_exact(&mut sec) {
        Ok(()) => Ok(is_fat_boot_sector(&sec)),
        Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => Ok(false),
        Err(e) => Err(e),
    }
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

/// Edge-deduplicated state tracker so periodic scans emit each discovery, skip, or error
/// transition once until the state changes or the device is unplugged.
#[derive(Default)]
pub struct EdgeLogCache {
    last: HashMap<String, String>,
}

impl EdgeLogCache {
    /// Returns `true` and records `state` iff `state` differs from the last emitted state for `key`.
    pub fn should_emit(&mut self, key: &str, state: &str) -> bool {
        if self.last.get(key).map(String::as_str) == Some(state) {
            return false;
        }
        self.last.insert(key.to_owned(), state.to_owned());
        true
    }

    /// Evict keys starting with `prefix` that are no longer in `present`.
    pub fn retain_prefixed(&mut self, prefix: &str, present: &HashSet<String>) {
        self.last
            .retain(|k, _| !k.starts_with(prefix) || present.contains(k));
    }

    pub fn clear(&mut self, key: &str) {
        self.last.remove(key);
    }
}

/// Cache of already-probed non-diagnostic FAT partitions so dormant scans never re-mount every 5 s.
#[derive(Default)]
pub struct UsbProbeCache {
    seen_non_diag: HashMap<PathBuf, u64>,
}

impl UsbProbeCache {
    pub fn should_probe(&self, dev: &Path, sectors: u64) -> bool {
        self.seen_non_diag.get(dev).copied() != Some(sectors)
    }

    pub fn mark_non_diag(&mut self, dev: PathBuf, sectors: u64) {
        self.seen_non_diag.insert(dev, sectors);
    }

    pub fn forget(&mut self, dev: &Path) {
        self.seen_non_diag.remove(dev);
    }

    pub fn retain_present(&mut self, present: &[(PathBuf, u64)]) {
        let set: HashSet<&Path> = present.iter().map(|(p, _)| p.as_path()).collect();
        self.seen_non_diag.retain(|p, _| set.contains(p.as_path()));
    }
}
