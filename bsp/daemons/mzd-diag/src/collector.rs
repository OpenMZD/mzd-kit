// SPDX-License-Identifier: GPL-3.0-or-later
//! Incremental `mzd-drive-logs/boot-NNN` allocator, SHA-256 unchanged-snapshot skip,
//! bounded `O_NOFOLLOW` delta append, cached USB hotplug scanning, edge-deduplicated
//! `/tmp/drive-diag.log` diagnostics, and `< 5 ms` signal wakeup.

pub use crate::mount::LOCK_FILE;
use crate::mount::{
    DEFAULT_LOCK_TIMEOUT, MountFailure, SHUTDOWN_LOCK_TIMEOUT, USB_MOUNT_DIR, sync_dir_or_global,
    with_usb_mount,
};
pub use crate::probes::UsbProbeCache;
use crate::probes::{
    DEFAULT_STAGE_DIR, FatBootSector, MAX_READ_BYTES, RAM_STAGE_FILES, SdSysfsEntry,
    capture_heavy_snapshot, capture_wlcore_post90, discover_sidecar_log_files, file_exists_regular,
    inspect_fat_boot_sector, is_alsa_running, is_reverse_active, list_removable_sd_entries,
    probe_sd_dev_sysfs, read_file_bounded_nofollow, read_uptime_secs, sample_telemetry,
    sample_wifi_1hz,
};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};
use std::fmt;
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::os::unix::io::RawFd;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};
use std::time::{Duration, Instant};

pub const PID_FILE: &str = "/run/mzd-init/drive-diag.pid";
pub const FLUSHED_FILE: &str = "/run/mzd-init/drive-diag-flushed";
pub const MAX_BOOT_DIRS: usize = 50;
const WIFI_JSONL_CAP: u64 = 4 * 1024 * 1024;
const TELEM_JSONL_CAP: u64 = 16 * 1024 * 1024;

const ALLOWLIST_LOGS: &[(&str, &str)] = &[
    ("/tmp/init.log", "init.log"),
    ("/tmp/boot-stages.log", "boot-stages.log"),
    ("/tmp/mzdd.log", "mzdd.log"),
    ("/tmp/mzd-guest.log", "mzd-guest.log"),
    ("/tmp/v4l2_cam.log", "v4l2_cam.log"),
    ("/tmp/vpu-daemon.log", "vpu-daemon.log"),
    ("/tmp/mzd-net.log", "mzd-net.log"),
    ("/tmp/dbus.log", "dbus.log"),
    ("/tmp/bluetoothd.log", "bluetoothd.log"),
    ("/tmp/hostapd.log", "hostapd.log"),
    ("/tmp/udhcpd.log", "udhcpd.log"),
    ("/tmp/boot-settle.log", "boot-settle.log"),
    ("/tmp/drive-diag.log", "drive-diag.log"),
    ("/tmp/mzdd-flight-recorder.txt", "mzdd-flight-recorder.txt"),
];

const SHUTDOWN_TAIL_BASE_ALLOWLIST: &[&str] = &[
    "meta.txt",
    "mzdd-flight-recorder.txt",
    "mzdd.log",
    "mzd-guest.log",
    "dmesg.txt",
];

pub static FLUSH_REQ: AtomicBool = AtomicBool::new(false);
pub static STOP_REQ: AtomicBool = AtomicBool::new(false);
pub static WAKE_WR_FD: AtomicI32 = AtomicI32::new(-1);

pub fn notify_signal_wake() {
    let fd = WAKE_WR_FD.load(Ordering::Relaxed);
    if fd >= 0 {
        let byte = 1u8;
        // SAFETY: Async-signal-safe 1-byte write to non-blocking self-pipe.
        unsafe {
            libc::write(fd, (&raw const byte).cast(), 1);
        }
    }
}

pub fn create_signal_pipe() -> (RawFd, RawFd) {
    let mut fds = [-1i32; 2];
    // SAFETY: Standard POSIX non-blocking CLOEXEC self-pipe.
    unsafe {
        if libc::pipe(fds.as_mut_ptr()) == 0 {
            for fd in fds {
                libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC);
                let fl = libc::fcntl(fd, libc::F_GETFL);
                if fl >= 0 {
                    libc::fcntl(fd, libc::F_SETFL, fl | libc::O_NONBLOCK);
                }
            }
        }
    }
    (fds[0], fds[1])
}

/// Interruptible sleep via `poll(2)` on the signal self-pipe (`< 1 ms` wake on `SIGUSR1`/`SIGTERM`).
pub fn sleep_interruptible(wake_rd: RawFd, timeout_ms: libc::c_int) {
    if FLUSH_REQ.load(Ordering::Relaxed) || STOP_REQ.load(Ordering::Relaxed) {
        return;
    }
    if wake_rd < 0 {
        std::thread::sleep(Duration::from_millis(timeout_ms.max(0) as u64));
        return;
    }
    let mut pfd = libc::pollfd {
        fd: wake_rd,
        events: libc::POLLIN,
        revents: 0,
    };
    // SAFETY: Valid pollfd pointing to open non-blocking signal pipe read end.
    unsafe {
        libc::poll(&raw mut pfd, 1, timeout_ms);
        let mut drain = [0u8; 64];
        while libc::read(wake_rd, drain.as_mut_ptr().cast(), drain.len()) > 0 {}
    }
}

/// Edge-deduplicated diagnostic logger writing concise single-line events to `/tmp/drive-diag.log`
/// (via stderr, which `mzd-init` redirects to `/tmp/drive-diag.log`) or an in-memory buffer in tests.
pub struct EdgeLogger {
    dev_edges: HashMap<PathBuf, String>,
    flush_err_edge: Option<String>,
    first_flush_logged: bool,
    buffered: Option<Vec<String>>,
}

impl EdgeLogger {
    pub fn stderr() -> Self {
        Self {
            dev_edges: HashMap::new(),
            flush_err_edge: None,
            first_flush_logged: false,
            buffered: None,
        }
    }

    pub fn buffered() -> Self {
        Self {
            dev_edges: HashMap::new(),
            flush_err_edge: None,
            first_flush_logged: false,
            buffered: Some(Vec::new()),
        }
    }

    pub fn lines(&self) -> &[String] {
        self.buffered.as_deref().unwrap_or(&[])
    }

    pub fn emit(&mut self, line: String) {
        if let Some(ref mut buf) = self.buffered {
            buf.push(line);
        } else {
            eprintln!("{line}");
        }
    }

    pub fn emit_dev_edge(&mut self, dev: &Path, edge_key: String, line: impl FnOnce() -> String) {
        if self.dev_edges.get(dev).map(String::as_str) != Some(edge_key.as_str()) {
            self.dev_edges.insert(dev.to_path_buf(), edge_key);
            self.emit(line());
        }
    }

    pub fn retain_present(&mut self, present: &[(PathBuf, u64)]) {
        let live: HashSet<&Path> = present.iter().map(|(p, _)| p.as_path()).collect();
        self.dev_edges.retain(|p, _| live.contains(p.as_path()));
    }

    pub fn forget_dev(&mut self, dev: &Path) {
        self.dev_edges.remove(dev);
    }

    pub fn note_flush_err(&mut self, target: &str, up: u64, edge_key: String, err: &str) {
        if self.flush_err_edge.as_deref() != Some(edge_key.as_str()) {
            self.flush_err_edge = Some(edge_key);
            self.emit(format!(
                "DRIVE_DIAG_ERR: t={up}s target={target} step=flush err={err}"
            ));
        }
    }

    pub fn note_flush_ok(&mut self, target: &str, up: u64, boot_dir: &str, ro_remount: bool) {
        if self.flush_err_edge.take().is_some() {
            self.first_flush_logged = true;
            self.emit(format!(
                "DRIVE_DIAG_FLUSH_OK: t={up}s target={target} dir={boot_dir} ro_remount={ro_remount} recovered=true"
            ));
        } else if !self.first_flush_logged {
            self.first_flush_logged = true;
            self.emit(format!(
                "DRIVE_DIAG_FLUSH_OK: t={up}s target={target} dir={boot_dir} ro_remount={ro_remount}"
            ));
        }
    }

    pub fn reset_flush_state(&mut self) {
        self.flush_err_edge = None;
        self.first_flush_logged = false;
    }
}

/// Result of checking `<mount_root>/MZD_DRIVE_DIAG` on a successfully mounted FAT partition.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MarkerCheck {
    Present,
    Absent,
    NotRegular,
}

/// Check `<root>/MZD_DRIVE_DIAG` without following symlinks, propagating real I/O errors
/// separately from confirmed `NotFound` so transient I/O errors are never negative-cached.
pub fn check_diag_marker(root: &Path) -> Result<MarkerCheck, MountFailure> {
    let p = root.join("MZD_DRIVE_DIAG");
    match fs::symlink_metadata(&p) {
        Ok(m) if !m.file_type().is_symlink() && m.file_type().is_file() => Ok(MarkerCheck::Present),
        Ok(_) => Ok(MarkerCheck::NotRegular),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(MarkerCheck::Absent),
        Err(e) => Err(MountFailure::from_io("stat_marker", &e)),
    }
}

/// Allocate next monotonic `boot-NNN` folder under `<logs_root>` and prune oldest `> max_boots`.
pub fn allocate_boot_dir(logs_root: &Path, max_boots: usize) -> Result<PathBuf, String> {
    fs::create_dir_all(logs_root).map_err(|e| e.to_string())?;
    let mut existing: Vec<(u32, PathBuf)> = fs::read_dir(logs_root)
        .map_err(|e| e.to_string())?
        .flatten()
        .filter_map(|e| {
            let n = e
                .file_name()
                .to_str()?
                .strip_prefix("boot-")?
                .parse::<u32>()
                .ok()?;
            Some((n, e.path()))
        })
        .collect();
    existing.sort_by_key(|(n, _)| *n);
    while existing.len() >= max_boots && max_boots > 0 {
        let (_, old) = existing.remove(0);
        let _ = fs::remove_dir_all(old);
    }
    let next = existing.last().map_or(1, |(n, _)| n.saturating_add(1));
    let dir = logs_root.join(format!("boot-{next:03}"));
    fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    Ok(dir)
}

/// Incremental log/snapshot syncer with bounded `O_NOFOLLOW` delta append and SHA-256 skip.
#[derive(Default)]
pub struct FlushState {
    offsets: HashMap<String, u64>,
    hashes: HashMap<String, [u8; 32]>,
    boot_dir_name: Option<String>,
    prev_shutdown_exported: bool,
}

impl FlushState {
    pub fn flush_to_root(
        &mut self,
        root_dir: &Path,
        stage_dir: &Path,
        prev_shutdown_src: &Path,
        services_dir: &Path,
        live_usb: bool,
    ) -> Result<PathBuf, String> {
        self.flush_to_root_inner(
            root_dir,
            stage_dir,
            prev_shutdown_src,
            services_dir,
            live_usb,
            true,
        )
    }

    fn flush_to_root_inner(
        &mut self,
        root_dir: &Path,
        stage_dir: &Path,
        prev_shutdown_src: &Path,
        services_dir: &Path,
        live_usb: bool,
        sync_after: bool,
    ) -> Result<PathBuf, String> {
        let logs_root = root_dir.join("mzd-drive-logs");
        let boot_dir = match self.boot_dir_name {
            Some(ref name) => {
                let d = logs_root.join(name);
                fs::create_dir_all(&d).map_err(|e| e.to_string())?;
                d
            }
            None => {
                let d = allocate_boot_dir(&logs_root, MAX_BOOT_DIRS)?;
                self.boot_dir_name = d.file_name().and_then(|n| n.to_str()).map(str::to_owned);
                d
            }
        };
        let latest = logs_root.join("latest");
        let _ = fs::create_dir_all(&latest);

        let mut first_err: Option<String> = None;
        let mut record_err = |res: Result<(), String>| {
            if let Err(e) = res
                && first_err.is_none()
            {
                first_err = Some(e);
            }
        };

        let sidecar_logs = discover_sidecar_log_files(services_dir);
        for &(src, dst_name) in ALLOWLIST_LOGS {
            record_err(self.append_delta(
                Path::new(src),
                &boot_dir.join(dst_name),
                &latest.join(dst_name),
            ));
        }
        for (src, dst_name) in &sidecar_logs {
            record_err(self.append_delta(src, &boot_dir.join(dst_name), &latest.join(dst_name)));
        }
        for &name in RAM_STAGE_FILES {
            let p = stage_dir.join(name);
            if !file_exists_regular(&p) {
                continue;
            }
            if name.ends_with(".jsonl") {
                record_err(self.append_delta(&p, &boot_dir.join(name), &latest.join(name)));
            } else {
                record_err(self.copy_if_changed(&p, &boot_dir.join(name), &latest.join(name)));
            }
        }
        if let Ok(rd) = fs::read_dir("/tmp") {
            for e in rd.flatten() {
                let p = e.path();
                if let Some(name) = p.file_name().and_then(|n| n.to_str())
                    && name.starts_with("crash-")
                    && name.ends_with(".txt")
                    && file_exists_regular(&p)
                {
                    record_err(self.copy_if_changed(&p, &boot_dir.join(name), &latest.join(name)));
                }
            }
        }
        if !self.prev_shutdown_exported {
            let mut allow: Vec<String> = SHUTDOWN_TAIL_BASE_ALLOWLIST
                .iter()
                .map(|s| (*s).to_owned())
                .collect();
            allow.extend(sidecar_logs.into_iter().map(|(_, n)| n));
            if export_prev_shutdown(
                prev_shutdown_src,
                &boot_dir.join("prev-shutdown"),
                &allow,
                live_usb,
            ) {
                self.prev_shutdown_exported = true;
            }
        }
        if sync_after {
            sync_dir_or_global(&boot_dir);
        }
        if let Some(err) = first_err {
            return Err(err);
        }
        Ok(boot_dir)
    }

    fn append_delta(&mut self, src: &Path, dst: &Path, latest: &Path) -> Result<(), String> {
        let key = src.to_string_lossy().into_owned();
        let prev = self.offsets.get(&key).copied().unwrap_or(0);
        let Ok((buf, len)) = read_file_bounded_nofollow(src, prev, MAX_READ_BYTES) else {
            return Ok(());
        };
        let start = if prev <= len { prev } else { 0 };
        if buf.is_empty() {
            return Ok(());
        }
        let write_target = |t: &Path| -> io::Result<()> {
            let mut opts = OpenOptions::new();
            opts.create(true).write(true);
            if start == 0 {
                opts.truncate(true);
            } else {
                opts.append(true);
            }
            let mut out = opts.open(t)?;
            out.write_all(&buf)
        };
        write_target(dst).map_err(|e| format!("write {}: {e}", dst.display()))?;
        let _ = write_target(latest);
        self.offsets
            .insert(key, start.saturating_add(buf.len() as u64));
        Ok(())
    }

    fn copy_if_changed(&mut self, src: &Path, dst: &Path, latest: &Path) -> Result<(), String> {
        let Ok((data, _)) = read_file_bounded_nofollow(src, 0, MAX_READ_BYTES) else {
            return Ok(());
        };
        let digest: [u8; 32] = Sha256::digest(&data).into();
        let key = src.to_string_lossy().into_owned();
        if self.hashes.get(&key) == Some(&digest) {
            return Ok(());
        }
        fs::write(dst, &data).map_err(|e| format!("write {}: {e}", dst.display()))?;
        let _ = fs::write(latest, &data);
        self.hashes.insert(key, digest);
        Ok(())
    }
}

/// Export strictly allowlisted regular files from `prev_shutdown_src`, verify written sizes after
/// syncing the destination filesystem, and unlink ONLY those verified regular source files.
fn export_prev_shutdown(
    src_dir: &Path,
    dst_dir: &Path,
    allowlist: &[String],
    live_usb: bool,
) -> bool {
    let Ok(m) = fs::symlink_metadata(src_dir) else {
        return false;
    };
    if m.file_type().is_symlink() || !m.file_type().is_dir() {
        return false;
    }
    let mut copied: Vec<(PathBuf, PathBuf, usize)> = Vec::new();
    for name in allowlist {
        if name.contains('/') || name.contains("..") {
            continue;
        }
        let sp = src_dir.join(name);
        let Ok((data, _)) = read_file_bounded_nofollow(&sp, 0, MAX_READ_BYTES) else {
            continue;
        };
        let _ = fs::create_dir_all(dst_dir);
        let dp = dst_dir.join(name);
        if fs::write(&dp, &data).is_ok() {
            copied.push((sp, dp, data.len()));
        }
    }
    if copied.is_empty() {
        return false;
    }
    sync_dir_or_global(dst_dir);
    let all_verified = copied.iter().all(|(_, dp, sz)| {
        file_exists_regular(dp) && fs::metadata(dp).is_ok_and(|dm| dm.len() == *sz as u64)
    });
    if all_verified && !live_usb {
        for (sp, _, _) in &copied {
            if file_exists_regular(sp) {
                let _ = fs::remove_file(sp);
            }
        }
        let _ = fs::remove_dir(src_dir);
    }
    all_verified
}

fn append_jsonl_capped(path: &Path, line: &str, cap: u64) {
    if fs::metadata(path).is_ok_and(|m| m.len() > cap)
        && let Ok((raw, _)) = read_file_bounded_nofollow(path, 0, cap as usize + 65_536)
    {
        let keep_from = raw.len() / 4;
        let cut = raw[keep_from..]
            .iter()
            .position(|&b| b == b'\n')
            .map_or(keep_from, |i| keep_from + i + 1);
        let _ = fs::write(path, &raw[cut..]);
    }
    if let Ok(mut f) = OpenOptions::new().create(true).append(true).open(path) {
        let _ = writeln!(f, "{line}");
    }
}

pub enum DiagTarget {
    ExplicitDir(PathBuf),
    UsbDev { dev: PathBuf, sectors: u64 },
    RamOnly,
}

impl DiagTarget {
    fn label(&self) -> String {
        match self {
            Self::ExplicitDir(dir) => dir.display().to_string(),
            Self::UsbDev { dev, .. } => dev.display().to_string(),
            Self::RamOnly => "ram".to_owned(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FlushError {
    Mount(MountFailure),
    MarkerMissing,
    DeviceGone(&'static str),
    Write(String),
}

impl FlushError {
    pub fn edge_key(&self) -> String {
        match self {
            Self::Mount(m) => format!("mount:{}", m.edge_key()),
            Self::MarkerMissing => "marker_missing".to_owned(),
            Self::DeviceGone(reason) => format!("device_gone:{reason}"),
            Self::Write(e) => format!("write:{e}"),
        }
    }
}

impl From<MountFailure> for FlushError {
    fn from(value: MountFailure) -> Self {
        Self::Mount(value)
    }
}

impl fmt::Display for FlushError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Mount(m) => write!(f, "{m}"),
            Self::MarkerMissing => write!(f, "MZD_DRIVE_DIAG marker absent or non-regular"),
            Self::DeviceGone(reason) => write!(f, "target unavailable ({reason})"),
            Self::Write(e) => write!(f, "{e}"),
        }
    }
}

struct FlushSuccess {
    boot_dir_name: String,
    used_ro_remount: bool,
}

fn dev_diag_ram_active() -> bool {
    file_exists_regular(Path::new("/var/lib/mzd/system/dev-diag-ram"))
        || file_exists_regular(Path::new("/run/mzd-init/dev-diag-ram"))
}

struct SampleCadence {
    last_wifi: Instant,
    last_telem: Instant,
    flags: u8,
}

impl SampleCadence {
    const HEAVY: u8 = 1 << 0;
    const POST90: u8 = 1 << 1;
    const ALSA: u8 = 1 << 2;
    const REV_EXIT: u8 = 1 << 3;
    const PREV_REV: u8 = 1 << 4;

    fn new() -> Self {
        let now = Instant::now();
        Self {
            last_wifi: now.checked_sub(Duration::from_secs(2)).unwrap_or(now),
            last_telem: now.checked_sub(Duration::from_secs(12)).unwrap_or(now),
            flags: 0,
        }
    }

    fn tick(&mut self, stage: &Path, up: u64, once: bool, wake_rd: RawFd) {
        if is_reverse_active(Path::new("/sys/class/gpio/gpio43/value")) {
            self.flags |= Self::PREV_REV;
            return;
        }
        if (self.flags & Self::PREV_REV) != 0 && (self.flags & Self::REV_EXIT) == 0 {
            sleep_interruptible(wake_rd, 2_000);
            if !FLUSH_REQ.load(Ordering::Relaxed) && !STOP_REQ.load(Ordering::Relaxed) {
                capture_heavy_snapshot(stage, "reverse_exit");
                self.flags |= Self::REV_EXIT;
            }
        }
        self.flags &= !Self::PREV_REV;
        if (self.flags & Self::HEAVY) == 0 && (up >= 15 || once) {
            capture_heavy_snapshot(stage, "startup");
            self.flags |= Self::HEAVY;
        }
        if (self.flags & Self::POST90) == 0 && up >= 90 {
            capture_wlcore_post90(&stage.join("drive-diag-wlcore-post90.txt"));
            self.flags |= Self::POST90;
        }
        if (self.flags & Self::ALSA) == 0
            && is_alsa_running(Path::new("/proc/asound/card0/pcm0p/sub0/status"))
        {
            capture_heavy_snapshot(stage, "alsa_running");
            self.flags |= Self::ALSA;
        }
        if self.last_wifi.elapsed() >= Duration::from_secs(1) {
            if let Ok(line) = serde_json::to_string(&sample_wifi_1hz(up, "tick")) {
                append_jsonl_capped(&stage.join("wifi-1hz.jsonl"), &line, WIFI_JSONL_CAP);
            }
            self.last_wifi = Instant::now();
        }
        if self.last_telem.elapsed() >= Duration::from_secs(10) {
            if let Ok(line) = serde_json::to_string(&sample_telemetry(up)) {
                append_jsonl_capped(&stage.join("telemetry.jsonl"), &line, TELEM_JSONL_CAP);
            }
            self.last_telem = Instant::now();
        }
    }
}

/// Pure, testable USB discovery/caching/edge-logging coordinator.
///
/// Only confirmed non-FAT partitions and confirmed `MZD_DRIVE_DIAG`-absent/non-regular partitions
/// are negative-cached in `cache`. Transient boot-sector read errors and mount/lock errors are
/// logged once per edge and left uncached so subsequent scans retry cleanly.
pub fn probe_usb_entries_with<FB, FP>(
    entries: &[SdSysfsEntry],
    cache: &mut UsbProbeCache,
    log: &mut EdgeLogger,
    up: u64,
    mode: &str,
    mut inspect_fat: FB,
    mut probe_mount: FP,
) -> Option<(PathBuf, u64)>
where
    FB: FnMut(&Path) -> FatBootSector,
    FP: FnMut(&Path) -> Result<MarkerCheck, MountFailure>,
{
    let present: Vec<(PathBuf, u64)> = entries.iter().map(|e| (e.dev.clone(), e.sectors)).collect();
    cache.retain_present(&present);
    log.retain_present(&present);

    for entry in entries {
        if entry.write_protected {
            log.emit_dev_edge(&entry.dev, format!("skip:ro=1:{}", entry.sectors), || {
                format!(
                    "DRIVE_DIAG_SKIP: t={up}s dev={} reason=write_protected ro=1 sectors={}",
                    entry.dev.display(),
                    entry.sectors
                )
            });
            continue;
        }
        if !cache.should_probe(&entry.dev, entry.sectors) {
            continue;
        }
        match inspect_fat(&entry.dev) {
            FatBootSector::Fat => {}
            FatBootSector::NonFat(fs_hint) => {
                log.emit_dev_edge(
                    &entry.dev,
                    format!("skip:non_fat:{fs_hint}:{}", entry.sectors),
                    || {
                        format!(
                            "DRIVE_DIAG_SKIP: t={up}s dev={} reason=non_fat fs={fs_hint} sectors={}",
                            entry.dev.display(),
                            entry.sectors
                        )
                    },
                );
                cache.mark_non_diag(entry.dev.clone(), entry.sectors);
                continue;
            }
            FatBootSector::ReadError { errno, detail } => {
                log.emit_dev_edge(&entry.dev, format!("err:boot_sector:{errno:?}"), || {
                    format!(
                        "DRIVE_DIAG_ERR: t={up}s dev={} step=boot_sector err={detail}",
                        entry.dev.display()
                    )
                });
                continue;
            }
        }
        match probe_mount(&entry.dev) {
            Ok(MarkerCheck::Present) => {
                log.emit_dev_edge(&entry.dev, format!("armed:{}", entry.sectors), || {
                    format!(
                        "DRIVE_DIAG_ARMED: t={up}s target={} mode={mode} sectors={}",
                        entry.dev.display(),
                        entry.sectors
                    )
                });
                return Some((entry.dev.clone(), entry.sectors));
            }
            Ok(MarkerCheck::Absent) => {
                log.emit_dev_edge(
                    &entry.dev,
                    format!("skip:no_marker:{}", entry.sectors),
                    || {
                        format!(
                            "DRIVE_DIAG_SKIP: t={up}s dev={} reason=no_marker sectors={}",
                            entry.dev.display(),
                            entry.sectors
                        )
                    },
                );
                cache.mark_non_diag(entry.dev.clone(), entry.sectors);
            }
            Ok(MarkerCheck::NotRegular) => {
                log.emit_dev_edge(
                    &entry.dev,
                    format!("skip:marker_not_regular:{}", entry.sectors),
                    || {
                        format!(
                            "DRIVE_DIAG_SKIP: t={up}s dev={} reason=marker_not_regular sectors={}",
                            entry.dev.display(),
                            entry.sectors
                        )
                    },
                );
                cache.mark_non_diag(entry.dev.clone(), entry.sectors);
            }
            Err(err) => {
                log.emit_dev_edge(&entry.dev, format!("err:probe:{}", err.edge_key()), || {
                    format!(
                        "DRIVE_DIAG_ERR: t={up}s dev={} step=probe err={err}",
                        entry.dev.display()
                    )
                });
            }
        }
    }
    None
}

fn detect_usb_diag_target(
    cache: &mut UsbProbeCache,
    log: &mut EdgeLogger,
    up: u64,
    mode: &str,
) -> Option<DiagTarget> {
    let entries = list_removable_sd_entries(Path::new("/dev"), Path::new("/sys/block"));
    let mnt = Path::new(USB_MOUNT_DIR);
    let mut warnings = Vec::new();
    let found = probe_usb_entries_with(
        &entries,
        cache,
        log,
        up,
        mode,
        inspect_fat_boot_sector,
        |dev| {
            let mut warn = |msg: &str| {
                warnings.push(format!("dev={} {msg}", dev.display()));
            };
            with_usb_mount(dev, mnt, DEFAULT_LOCK_TIMEOUT, &mut warn, |_| {
                check_diag_marker(mnt)
            })
        },
    );
    for w in warnings {
        log.emit(format!("DRIVE_DIAG_WARN: t={up}s {w}"));
    }
    found.map(|(dev, sectors)| DiagTarget::UsbDev { dev, sectors })
}

fn detect_diag_target(
    cache: &mut UsbProbeCache,
    log: &mut EdgeLogger,
    up: u64,
) -> Option<DiagTarget> {
    if let Some(usb) = detect_usb_diag_target(cache, log, up, "usb") {
        return Some(usb);
    }
    if dev_diag_ram_active() {
        log.emit(format!(
            "DRIVE_DIAG_ARMED: t={up}s target=ram mode=dev-diag-ram"
        ));
        return Some(DiagTarget::RamOnly);
    }
    None
}

/// Select bounded lock timeout for USB flushes: enforce `SHUTDOWN_LOCK_TIMEOUT` (250 ms) on
/// both ACC-OFF `SIGUSR1` quiesce and pre-reboot `SIGTERM` so `mzd-diag` never exceeds `mzdd`'s
/// powerdown window.
pub fn flush_lock_timeout(sig_flush: bool, stopping: bool) -> Duration {
    if sig_flush || stopping {
        SHUTDOWN_LOCK_TIMEOUT
    } else {
        DEFAULT_LOCK_TIMEOUT
    }
}

fn flush_target(
    target: &DiagTarget,
    state: &mut FlushState,
    stage: &Path,
    fast_quiesce: bool,
    warnings: &mut Vec<String>,
) -> Result<Option<FlushSuccess>, FlushError> {
    let prev_src = Path::new("/mnt/p3-persist/diag-tail/last-shutdown");
    let svcs = Path::new("/etc/mzd/services.d");
    let live_usb = file_exists_regular(Path::new("/run/mzd-init/live-usb-zero-write"));
    match target {
        DiagTarget::ExplicitDir(dir) => {
            let boot_dir = state
                .flush_to_root(dir, stage, prev_src, svcs, live_usb)
                .map_err(FlushError::Write)?;
            let name = boot_dir
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("boot")
                .to_owned();
            Ok(Some(FlushSuccess {
                boot_dir_name: name,
                used_ro_remount: false,
            }))
        }
        DiagTarget::RamOnly => Ok(None),
        DiagTarget::UsbDev { dev, sectors } => {
            if let Some(reason) = usb_sysfs_gone_reason(dev, *sectors) {
                return Err(FlushError::DeviceGone(reason));
            }
            let mnt = Path::new(USB_MOUNT_DIR);
            let lock_timeout = flush_lock_timeout(fast_quiesce, fast_quiesce);
            let mut warn = |msg: &str| {
                warnings.push(format!("dev={} {msg}", dev.display()));
            };
            with_usb_mount(dev, mnt, lock_timeout, &mut warn, |session| {
                // Verify regular MZD_DRIVE_DIAG marker while still strictly RO so a swapped
                // unarmed card experiences zero writes and zero FAT32 dirty-bit changes.
                if !matches!(check_diag_marker(mnt)?, MarkerCheck::Present) {
                    return Err(FlushError::MarkerMissing);
                }
                let shared_ro = session.shared_ro_mount();
                session.promote_rw()?;
                // MountSession::Drop runs syncfs + remount_ro + umount once; skip redundant syncfs.
                let boot_dir = state
                    .flush_to_root_inner(mnt, stage, prev_src, svcs, live_usb, false)
                    .map_err(FlushError::Write)?;
                let name = boot_dir
                    .file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or("boot")
                    .to_owned();
                Ok(Some(FlushSuccess {
                    boot_dir_name: name,
                    used_ro_remount: shared_ro,
                }))
            })
        }
    }
}

fn usb_sysfs_gone_reason(dev: &Path, sectors: u64) -> Option<&'static str> {
    match probe_sd_dev_sysfs(dev, Path::new("/sys/block")) {
        None => Some("unplugged"),
        Some(entry) if entry.write_protected => Some("write_protected"),
        Some(entry) if entry.sectors != sectors => Some("device_changed"),
        Some(_) => None,
    }
}

fn usb_detach_reason(dev: &Path, sectors: u64, err: &FlushError) -> Option<&'static str> {
    match err {
        FlushError::MarkerMissing => Some("marker_missing"),
        FlushError::DeviceGone(reason) => Some(reason),
        _ => usb_sysfs_gone_reason(dev, sectors),
    }
}

enum FlushAction {
    Continue,
    DetachUsb,
    Break(Option<String>),
}

struct FlushContext {
    up: u64,
    auto_scan: bool,
    once: bool,
    sig_flush: bool,
    stopping: bool,
}

fn run_flush_step(
    cur: &DiagTarget,
    state: &mut FlushState,
    stage: &Path,
    log: &mut EdgeLogger,
    ctx: FlushContext,
) -> FlushAction {
    let mut warnings = Vec::new();
    let fast_quiesce = ctx.sig_flush || ctx.stopping;
    let flush_res = flush_target(cur, state, stage, fast_quiesce, &mut warnings);
    for w in warnings {
        log.emit(format!("DRIVE_DIAG_WARN: t={}s {w}", ctx.up));
    }
    if ctx.sig_flush || ctx.stopping {
        let _ = fs::write(FLUSHED_FILE, format!("{}\n", ctx.up));
    }
    match flush_res {
        Ok(Some(ok)) => {
            log.note_flush_ok(&cur.label(), ctx.up, &ok.boot_dir_name, ok.used_ro_remount);
            if ctx.once || ctx.stopping {
                FlushAction::Break(None)
            } else {
                FlushAction::Continue
            }
        }
        Ok(None) => {
            if ctx.once || ctx.stopping {
                FlushAction::Break(None)
            } else {
                FlushAction::Continue
            }
        }
        Err(err) => {
            log.note_flush_err(&cur.label(), ctx.up, err.edge_key(), &err.to_string());
            if ctx.once {
                return FlushAction::Break(Some(err.to_string()));
            }
            if ctx.stopping {
                return FlushAction::Break(None);
            }
            if ctx.auto_scan
                && let DiagTarget::UsbDev { ref dev, sectors } = *cur
                && let Some(reason) = usb_detach_reason(dev, sectors, &err)
            {
                log.emit(format!(
                    "DRIVE_DIAG_DETACHED: t={}s target={} reason={reason}",
                    ctx.up,
                    dev.display()
                ));
                return FlushAction::DetachUsb;
            }
            FlushAction::Continue
        }
    }
}

fn start_mode_label(auto_scan: bool, has_initial_dir: bool, once: bool) -> &'static str {
    match (auto_scan, has_initial_dir, once) {
        (true, _, true) => "auto-scan-once",
        (true, _, false) => "auto-scan",
        (false, true, true) => "dir-once",
        (false, true, false) => "dir",
        (false, false, _) => "idle",
    }
}

fn rescan_from_ram_only(
    cache: &mut UsbProbeCache,
    log: &mut EdgeLogger,
    up: u64,
    target: &mut Option<DiagTarget>,
    attach_flush_due: &mut bool,
) -> bool {
    if let Some(usb) = detect_usb_diag_target(cache, log, up, "hotplug") {
        *target = Some(usb);
        *attach_flush_due = true;
        log.reset_flush_state();
        false
    } else if !dev_diag_ram_active() {
        log.emit(format!(
            "DRIVE_DIAG_DETACHED: t={up}s target=ram reason=marker_removed"
        ));
        *target = None;
        true
    } else {
        false
    }
}

pub fn run_collector(
    initial_target: Option<PathBuf>,
    auto_scan: bool,
    once: bool,
    wake_rd: RawFd,
) -> Result<(), String> {
    let stage = PathBuf::from(DEFAULT_STAGE_DIR);
    let mut cache = UsbProbeCache::default();
    let mut log = EdgeLogger::stderr();
    let up0 = read_uptime_secs();
    log.emit(format!(
        "DRIVE_DIAG_START: t={up0}s mode={}",
        start_mode_label(auto_scan, initial_target.is_some(), once)
    ));

    let mut target = initial_target.map(|dir| {
        log.emit(format!(
            "DRIVE_DIAG_ARMED: t={up0}s target={} mode=dir",
            dir.display()
        ));
        DiagTarget::ExplicitDir(dir)
    });
    if auto_scan {
        let _ = fs::create_dir_all("/run/mzd-init");
        let _ = fs::write(PID_FILE, format!("{}\n", std::process::id()));
    }

    let mut state = FlushState::default();
    let mut cadence = SampleCadence::new();
    let mut last_flush = Instant::now();
    let mut last_rescan = Instant::now();
    let mut attach_flush_due = false;
    let mut exit_err: Option<String> = None;

    loop {
        if target.is_none() && auto_scan {
            let up = read_uptime_secs();
            if STOP_REQ.load(Ordering::Relaxed) {
                let _ = fs::write(FLUSHED_FILE, format!("{up}\n"));
                break;
            }
            if !once && FLUSH_REQ.swap(false, Ordering::Relaxed) {
                // Acknowledge ACC-OFF SIGUSR1 in < 1 ms without probing USB or starting a flush
                // while dormant.
                let _ = fs::write(FLUSHED_FILE, format!("{up}\n"));
                sleep_interruptible(wake_rd, 5_000);
                continue;
            }
            target = detect_diag_target(&mut cache, &mut log, up);
            if matches!(target, Some(DiagTarget::UsbDev { .. })) {
                attach_flush_due = true;
                log.reset_flush_state();
            }
            if target.is_none() {
                if FLUSH_REQ.swap(false, Ordering::Relaxed) {
                    let _ = fs::write(FLUSHED_FILE, format!("{up}\n"));
                }
                if once {
                    break;
                }
                sleep_interruptible(wake_rd, 5_000);
                continue;
            }
        }
        let Some(ref cur) = target else { break };

        let up = read_uptime_secs();
        let sig_flush = FLUSH_REQ.swap(false, Ordering::Relaxed);
        let stopping = STOP_REQ.load(Ordering::Relaxed);
        if once || (!sig_flush && !stopping) {
            cadence.tick(&stage, up, once, wake_rd);
        }

        if once
            || sig_flush
            || stopping
            || attach_flush_due
            || last_flush.elapsed() >= Duration::from_secs(30)
        {
            attach_flush_due = false;
            let action = run_flush_step(
                cur,
                &mut state,
                &stage,
                &mut log,
                FlushContext {
                    up,
                    auto_scan,
                    once,
                    sig_flush,
                    stopping,
                },
            );
            last_flush = Instant::now();
            match action {
                FlushAction::Continue => {}
                FlushAction::Break(err) => {
                    exit_err = err;
                    break;
                }
                FlushAction::DetachUsb => {
                    if let DiagTarget::UsbDev { ref dev, .. } = *cur {
                        cache.forget(dev);
                        log.forget_dev(dev);
                    }
                    log.reset_flush_state();
                    state = FlushState::default();
                    target = None;
                    continue;
                }
            }
        }

        if auto_scan
            && matches!(cur, DiagTarget::RamOnly)
            && last_rescan.elapsed() >= Duration::from_secs(5)
        {
            last_rescan = Instant::now();
            if rescan_from_ram_only(&mut cache, &mut log, up, &mut target, &mut attach_flush_due) {
                continue;
            }
        }
        sleep_interruptible(wake_rd, 500);
    }
    if auto_scan {
        let _ = fs::remove_file(PID_FILE);
    }
    match exit_err {
        Some(e) => Err(e),
        None => Ok(()),
    }
}
