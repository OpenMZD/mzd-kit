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
use std::sync::atomic::{AtomicU64, Ordering};

static TMP_SEQ: AtomicU64 = AtomicU64::new(1);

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
    pub rx_bitrate: Option<String>,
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
        } else if let Some(v) = t.strip_prefix("rx bitrate:") {
            let trimmed = v.trim();
            if !trimmed.is_empty() {
                sample.rx_bitrate = Some(trimmed.to_owned());
            }
        } else if let Some(v) = t.strip_prefix("tx bitrate:") {
            let trimmed = v.trim();
            if !trimmed.is_empty() {
                sample.tx_bitrate = Some(trimmed.to_owned());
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
        ("/usr/bin/iw", &["dev", "wlan0", "survey", "dump"]),
        ("/usr/bin/amixer", &["-D", "hw:0", "contents"]),
    ] {
        let out = if args == ["dev", "wlan0", "survey", "dump"] {
            capture_with_status(Path::new(bin), args)
        } else {
            capture(Path::new(bin), args)
        };
        if let Some(o) = out {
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
    capture_wlcore_post90_with(
        out_path,
        find_wlcore_dir().as_deref(),
        Path::new("/usr/bin/iw"),
    );
}

/// Testable post-90s `wlcore` radio snapshot including `iw dev wlan0 station dump` and
/// `iw dev wlan0 survey dump` channel busy/noise statistics.
pub fn capture_wlcore_post90_with(out_path: &Path, wlcore_dir: Option<&Path>, iw_bin: &Path) {
    let mut body = String::new();
    if let Some(phy) = wlcore_dir {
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
    if let Some(st) = capture_with_status(iw_bin, &["dev", "wlan0", "station", "dump"]) {
        body.push_str(&format!("=== station_dump ===\n{st}\n"));
    }
    if let Some(sv) = capture_with_status(iw_bin, &["dev", "wlan0", "survey", "dump"]) {
        body.push_str(&format!("=== survey_dump ===\n{sv}\n"));
    }
    if body.is_empty() {
        return;
    }
    if fs::symlink_metadata(out_path).is_ok_and(|m| m.file_type().is_symlink()) {
        return;
    }
    let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp = PathBuf::from(format!(
        "{}.tmp.{}.{seq}",
        out_path.display(),
        std::process::id()
    ));
    let written = OpenOptions::new()
        .write(true)
        .create_new(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(&tmp)
        .and_then(|mut f| f.write_all(body.as_bytes()));
    if written.is_err() || fs::rename(&tmp, out_path).is_err() {
        let _ = fs::remove_file(&tmp);
    }
}

/// Boot-sector classification for a removable `/dev/sd*` candidate.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FatBootSector {
    Fat,
    NonFat(&'static str),
    ReadError { errno: Option<i32>, detail: String },
}

/// Cheap sysfs metadata for a removable `/dev/sd*` block candidate (zero block-device reads).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SdSysfsEntry {
    pub dev: PathBuf,
    pub sectors: u64,
    pub write_protected: bool,
}

/// Parse strict SCSI/USB removable disk name (`sd[a-z]` or `sd[a-z][0-9]+`) returning the parent
/// disk name (`sd[a-z]`). Never matches `mmcblk*`, `mtd*`, `ffx*`, `loop*`, or `ram*`.
pub fn parse_sd_disk_name(base: &str) -> Option<&str> {
    let b = base.as_bytes();
    if b.len() >= 3
        && &b[..2] == b"sd"
        && b[2].is_ascii_lowercase()
        && b[3..].iter().all(u8::is_ascii_digit)
    {
        Some(&base[..3])
    } else {
        None
    }
}

/// Filter `/dev` entry names to strict `sd[a-z]`/`sd[a-z][0-9]+` targets, skipping a parent
/// whole-disk `sdX` whenever any partition `sdX[0-9]+` is present.
pub fn filter_sd_device_names(names: &[String]) -> Vec<(String, String)> {
    let mut parsed: Vec<(String, String)> = names
        .iter()
        .filter_map(|base| parse_sd_disk_name(base).map(|disk| (base.clone(), disk.to_owned())))
        .collect();
    let partitioned_disks: HashSet<String> = parsed
        .iter()
        .filter(|(base, disk)| base != disk)
        .map(|(_, disk)| disk.clone())
        .collect();
    parsed.retain(|(base, disk)| base != disk || !partitioned_disks.contains(disk));
    parsed.sort_by(|a, b| a.0.cmp(&b.0));
    parsed
}

/// Inspect `/sys/block/<disk>` metadata for a removable `/dev/sd*` candidate.
/// Returns `None` for non-removable disks or zero-sector empty card readers.
pub fn inspect_sd_sysfs_entry(
    dev: PathBuf,
    base: &str,
    disk: &str,
    sys_block: &Path,
) -> Option<SdSysfsEntry> {
    let d = sys_block.join(disk);
    if !fs::read_to_string(d.join("removable")).is_ok_and(|s| s.trim() == "1") {
        return None;
    }
    let is_part = base != disk;
    let size_path = if is_part {
        d.join(base).join("size")
    } else {
        d.join("size")
    };
    let sectors = fs::read_to_string(size_path)
        .ok()
        .and_then(|s| s.trim().parse::<u64>().ok())
        .unwrap_or(0);
    if sectors == 0 {
        return None;
    }
    let disk_ro = fs::read_to_string(d.join("ro")).is_ok_and(|s| s.trim() == "1");
    let part_ro =
        is_part && fs::read_to_string(d.join(base).join("ro")).is_ok_and(|s| s.trim() == "1");
    Some(SdSysfsEntry {
        dev,
        sectors,
        write_protected: disk_ro || part_ro,
    })
}

/// Discover all removable non-empty `/dev/sd*` block candidates from sysfs (including write-protected
/// `ro=1` cards so discovery can log them without touching block media).
pub fn list_removable_sd_entries(dev_dir: &Path, sys_block: &Path) -> Vec<SdSysfsEntry> {
    let Ok(rd) = fs::read_dir(dev_dir) else {
        return Vec::new();
    };
    let mut names = Vec::new();
    for entry in rd.flatten() {
        let p = entry.path();
        let Some(base) = p.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if parse_sd_disk_name(base).is_none() {
            continue;
        }
        if fs::symlink_metadata(&p)
            .is_ok_and(|m| !m.file_type().is_symlink() && m.file_type().is_block_device())
        {
            names.push(base.to_owned());
        }
    }
    filter_sd_device_names(&names)
        .into_iter()
        .filter_map(|(base, disk)| {
            inspect_sd_sysfs_entry(dev_dir.join(&base), &base, &disk, sys_block)
        })
        .collect()
}

/// Re-verify a single attached `/dev/sd*` block device via sysfs (`None` if unplugged or invalid).
pub fn probe_sd_dev_sysfs(dev: &Path, sys_block: &Path) -> Option<SdSysfsEntry> {
    let base = dev.file_name()?.to_str()?;
    let disk = parse_sd_disk_name(base)?;
    if !fs::symlink_metadata(dev)
        .is_ok_and(|m| !m.file_type().is_symlink() && m.file_type().is_block_device())
    {
        return None;
    }
    inspect_sd_sysfs_entry(dev.to_path_buf(), base, disk, sys_block)
}

/// Classify a block device's boot sector into FAT12/16/32, confirmed non-FAT, or transient read error.
pub fn inspect_fat_boot_sector(dev: &Path) -> FatBootSector {
    let mut f = match OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(dev)
    {
        Ok(f) => f,
        Err(e) => {
            return FatBootSector::ReadError {
                errno: e.raw_os_error(),
                detail: e.to_string(),
            };
        }
    };
    let mut sec = [0u8; 512];
    if let Err(e) = f.read_exact(&mut sec) {
        return FatBootSector::ReadError {
            errno: e.raw_os_error(),
            detail: e.to_string(),
        };
    }
    if sec[510] == 0x55 && sec[511] == 0xAA {
        if &sec[82..87] == b"FAT32" || &sec[54..58] == b"FAT1" || &sec[54..62] == b"FAT     " {
            return FatBootSector::Fat;
        }
        if &sec[3..11] == b"EXFAT   " {
            return FatBootSector::NonFat("exfat");
        }
        if &sec[3..11] == b"NTFS    " {
            return FatBootSector::NonFat("ntfs");
        }
        return FatBootSector::NonFat("unknown");
    }
    // Check ext2/3/4 superblock magic (0xEF53 LE at byte offset 1080..1082).
    let mut ext_probe = [0u8; 570];
    if f.read_exact(&mut ext_probe).is_ok() && ext_probe[568] == 0x53 && ext_probe[569] == 0xEF {
        return FatBootSector::NonFat("extfs");
    }
    FatBootSector::NonFat("unknown")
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

fn capture_with_status(bin: &Path, args: &[&str]) -> Option<String> {
    let o = match Command::new(bin).args(args).stdin(Stdio::null()).output() {
        Ok(o) => o,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return None,
        Err(e) => return Some(format!("(spawn_err: {e})\n")),
    };
    if o.status.success() {
        let out = String::from_utf8_lossy(&o.stdout).into_owned();
        if out.trim().is_empty() {
            Some("(empty)\n".to_owned())
        } else {
            Some(out)
        }
    } else {
        let code = o.status.code().unwrap_or(-1);
        let err = String::from_utf8_lossy(&o.stderr).trim().to_owned();
        if err.is_empty() {
            Some(format!("(exit={code})\n"))
        } else {
            Some(format!("(exit={code} err={err})\n"))
        }
    }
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
        let live: HashSet<(&Path, u64)> = present.iter().map(|(p, s)| (p.as_path(), *s)).collect();
        self.seen_non_diag
            .retain(|p, s| live.contains(&(p.as_path(), *s)));
    }
}
