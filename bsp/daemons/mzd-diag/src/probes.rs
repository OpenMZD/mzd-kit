// SPDX-License-Identifier: GPL-3.0-or-later
//! Hardware probe captures, `serde_json` telemetry/Wi-Fi samples, allowlisted
//! `hw-prefs.cfg` sanitization, declarative sidecar log discovery, and removable FAT discovery.

use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::fs::{self, OpenOptions};
use std::io::{Read, Seek, SeekFrom};
use std::os::unix::fs::{FileTypeExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

pub const DEFAULT_STAGE_DIR: &str = "/tmp";
pub const MAX_READ_BYTES: usize = 4 * 1024 * 1024;

pub const RAM_STAGE_FILES: &[&str] = &[
    "telemetry.jsonl",
    "wifi-1hz.jsonl",
    "drive-diag-adv7180.log",
    "drive-diag-heavy-cam.txt",
    "drive-diag-heavy-hw.txt",
    "drive-diag-wlcore-post90.txt",
    "drive-diag-mzdctl.txt",
    "drive-diag-hw-prefs.cfg",
];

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
    pub tx_retries: u64,
    pub tx_failed: u64,
    pub signal_dbm: Option<i32>,
    pub tx_bitrate: Option<String>,
    pub rx_bitrate: Option<String>,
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

/// Open `path` with `O_NOFOLLOW | O_CLOEXEC`, verify it is a regular file, seek to `offset`,
/// and read at most `max_bytes`. Returns `(bytes, total_file_len)`.
pub fn read_file_bounded_nofollow(
    path: &Path,
    offset: u64,
    max_bytes: usize,
) -> std::io::Result<(Vec<u8>, u64)> {
    let mut f = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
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

/// Capture heavy snapshots using the canonical filenames consumed by RAM log bundlers and USB export.
pub fn capture_heavy_snapshot(out_dir: &Path, reason: &str) {
    let _ = fs::create_dir_all(out_dir);
    let mut pipe = format!("# reason={reason}\n");
    if let Ok(m) = fs::read_to_string("/run/mzd-init/camera-pipeline-mode") {
        pipe.push_str(&format!("mode={}\n", m.trim()));
    }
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
    if let Some(sv) = capture(
        Path::new("/usr/bin/iw"),
        &["dev", "wlan0", "survey", "dump"],
    ) {
        body.push_str(&format!("=== survey_dump ===\n{sv}\n"));
    }
    if !body.is_empty() {
        let _ = fs::write(out_path, body);
    }
}

/// Reason a removable `/dev/sd*` node was skipped during diagnostic target discovery.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DevSkipReason {
    WriteProtected,
    NonFat,
}

impl DevSkipReason {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::WriteProtected => "write_protected",
            Self::NonFat => "non_fat",
        }
    }
}

/// Result of scanning removable `/dev/sd*` nodes: writable FAT candidates plus skipped reasons.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct RemovableSdScan {
    pub candidates: Vec<(PathBuf, u64)>,
    pub skipped: Vec<(PathBuf, DevSkipReason)>,
}

fn read_sysfs_u64(path: &Path) -> u64 {
    fs::read_to_string(path)
        .ok()
        .and_then(|s| s.trim().parse::<u64>().ok())
        .unwrap_or(0)
}

fn is_sd_node_name(base: &str) -> bool {
    let b = base.as_bytes();
    b.len() >= 3
        && &b[..2] == b"sd"
        && b[2].is_ascii_lowercase()
        && b[3..].iter().all(u8::is_ascii_digit)
}

/// Scan `dev_dir` + `sys_block` with a caller-supplied metadata predicate (strictly non-symlink
/// block device in production; regular fixture files in host unit tests).
pub fn scan_removable_sd_devs_with(
    dev_dir: &Path,
    sys_block: &Path,
    node_allowed: fn(&fs::Metadata) -> bool,
) -> RemovableSdScan {
    let Ok(rd) = fs::read_dir(dev_dir) else {
        return RemovableSdScan::default();
    };
    let mut nodes: Vec<(PathBuf, String)> = rd
        .flatten()
        .filter_map(|e| {
            let p = e.path();
            let base = p.file_name()?.to_str()?.to_owned();
            if !is_sd_node_name(&base) {
                return None;
            }
            if !fs::symlink_metadata(&p).is_ok_and(|m| node_allowed(&m)) {
                return None;
            }
            Some((p, base))
        })
        .collect();
    nodes.sort_by(|a, b| a.0.cmp(&b.0));

    let disks_with_parts: HashSet<&str> = nodes
        .iter()
        .filter(|(_, base)| base.len() > 3)
        .map(|(_, base)| &base[..3])
        .collect();

    let mut scan = RemovableSdScan::default();
    let mut ro_disks_reported: HashSet<String> = HashSet::new();
    for (p, base) in &nodes {
        let disk = &base[..3];
        let d = sys_block.join(disk);
        if !fs::read_to_string(d.join("removable")).is_ok_and(|s| s.trim() == "1") {
            continue;
        }
        let disk_sectors = read_sysfs_u64(&d.join("size"));
        if fs::read_to_string(d.join("ro")).is_ok_and(|s| s.trim() == "1") {
            if disk_sectors > 0 && ro_disks_reported.insert(disk.to_owned()) {
                scan.skipped
                    .push((dev_dir.join(disk), DevSkipReason::WriteProtected));
            }
            continue;
        }
        if base.as_str() == disk && disks_with_parts.contains(disk) {
            continue;
        }
        let is_part = base.as_str() != disk;
        if is_part && fs::read_to_string(d.join(base).join("ro")).is_ok_and(|s| s.trim() == "1") {
            if read_sysfs_u64(&d.join(base).join("size")) > 0 {
                scan.skipped
                    .push((p.clone(), DevSkipReason::WriteProtected));
            }
            continue;
        }
        let sectors = if is_part {
            read_sysfs_u64(&d.join(base).join("size"))
        } else {
            disk_sectors
        };
        if sectors == 0 {
            continue;
        }
        if has_fat_boot_sector(p) {
            scan.candidates.push((p.clone(), sectors));
        } else {
            scan.skipped.push((p.clone(), DevSkipReason::NonFat));
        }
    }
    scan
}

/// Strictly removable `/dev/sd[a-z][0-9]*` scan separating writable FAT candidates from skips.
pub fn scan_removable_sd_devs(dev_dir: &Path, sys_block: &Path) -> RemovableSdScan {
    scan_removable_sd_devs_with(dev_dir, sys_block, |m| {
        !m.file_type().is_symlink() && m.file_type().is_block_device()
    })
}

/// Strictly removable writable `/dev/sd[a-z][0-9]*` FAT partition candidates with sysfs sector counts.
pub fn list_removable_fat_sd_devs(dev_dir: &Path, sys_block: &Path) -> Vec<(PathBuf, u64)> {
    scan_removable_sd_devs(dev_dir, sys_block).candidates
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
