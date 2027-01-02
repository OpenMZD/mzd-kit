// SPDX-License-Identifier: GPL-3.0-or-later
//! Incremental `mzd-drive-logs/boot-NNN` allocator, SHA-256 unchanged-snapshot skip,
//! bounded `O_NOFOLLOW` delta append, cached USB hotplug scanning, and `< 5 ms` signal wakeup.

use crate::probes::{
    DEFAULT_STAGE_DIR, DMESG_CAPTURE_MAX_BYTES, MAX_READ_BYTES, RAM_STAGE_FILES, SdDevScan,
    WifiStallDetector, capture_dmesg_to_file, capture_heavy_snapshot, capture_proc_snapshot,
    capture_wifi_anomaly_snapshot, capture_wlcore_post90, discover_sidecar_log_files,
    file_exists_regular, is_alsa_running, is_reverse_active, read_file_bounded_nofollow,
    read_uptime_secs, sample_telemetry, sample_wifi_1hz_with_raw, scan_removable_sd_devs,
};
pub use crate::probes::{EdgeLogCache, UsbProbeCache};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};
#[cfg(target_os = "linux")]
use std::ffi::CString;
use std::fmt;
use std::fs::{self, OpenOptions};
use std::io::Write;
#[cfg(target_os = "linux")]
use std::os::unix::fs::OpenOptionsExt;
#[cfg(target_os = "linux")]
use std::os::unix::io::AsRawFd;
use std::os::unix::io::RawFd;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};
use std::time::{Duration, Instant};

pub const PID_FILE: &str = "/run/mzd-init/drive-diag.pid";
pub const FLUSHED_FILE: &str = "/run/mzd-init/drive-diag-flushed";
pub const LOCK_FILE: &str = "/run/mzd-init/usb-fat32.lock";
pub const DIAG_MOUNT_POINT: &str = "/tmp/mzd-diag-usb";
pub const URGENT_LOCK_TIMEOUT: Duration = Duration::from_millis(250);
pub const PERIODIC_FLUSH_INTERVAL: Duration = Duration::from_secs(5);
const NORMAL_LOCK_TIMEOUT: Duration = Duration::from_millis(1_500);
const PROBE_LOCK_TIMEOUT: Duration = Duration::from_millis(250);
pub const MAX_BOOT_DIRS: usize = 50;
const WIFI_JSONL_CAP: u64 = 4 * 1024 * 1024;
const TELEM_JSONL_CAP: u64 = 16 * 1024 * 1024;

pub const ALLOWLIST_LOGS: &[(&str, &str)] = &[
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

pub const SHUTDOWN_TAIL_BASE_ALLOWLIST: &[&str] = &[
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
        sync_root: bool,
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

        let sidecar_logs = discover_sidecar_log_files(services_dir);
        for &(src, dst_name) in ALLOWLIST_LOGS {
            self.append_delta(
                Path::new(src),
                &boot_dir.join(dst_name),
                &latest.join(dst_name),
            )?;
        }
        for (src, dst_name) in &sidecar_logs {
            self.append_delta(src, &boot_dir.join(dst_name), &latest.join(dst_name))?;
        }
        for &name in RAM_STAGE_FILES {
            let p = stage_dir.join(name);
            if !file_exists_regular(&p) {
                continue;
            }
            if name.ends_with(".jsonl") {
                self.append_delta(&p, &boot_dir.join(name), &latest.join(name))?;
            } else {
                self.copy_if_changed(&p, &boot_dir.join(name), &latest.join(name))?;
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
                    self.copy_if_changed(&p, &boot_dir.join(name), &latest.join(name))?;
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
        if sync_root {
            syncfs_dir(root_dir).map_err(|e| format!("syncfs {}: {e}", root_dir.display()))?;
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
        let write_target = |t: &Path| -> std::io::Result<()> {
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
/// `sync(2)`, and unlink ONLY those verified regular source files (never `remove_dir_all`).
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
    if syncfs_dir(dst_dir).is_err() {
        return false;
    }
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
    UsbDev(PathBuf),
    RamOnly,
}

fn dev_diag_ram_active() -> bool {
    file_exists_regular(Path::new("/var/lib/mzd/system/dev-diag-ram"))
        || file_exists_regular(Path::new("/run/mzd-init/dev-diag-ram"))
}

fn capture_startup_proc_files(stage: &Path) {
    let cmdline_dst = stage.join("cmdline.txt");
    if !file_exists_regular(&cmdline_dst) {
        capture_proc_snapshot(Path::new("/proc/cmdline"), &cmdline_dst, 64 * 1024);
    }
    capture_proc_snapshot(
        Path::new("/proc/interrupts"),
        &stage.join("interrupts.txt"),
        256 * 1024,
    );
}

fn refresh_kernel_snapshots_for_flush(stage: &Path) {
    capture_startup_proc_files(stage);
    capture_dmesg_to_file(&stage.join("dmesg.txt"), DMESG_CAPTURE_MAX_BYTES);
}

struct SampleCadence {
    last_wifi: Instant,
    last_telem: Instant,
    stall_detector: WifiStallDetector,
    flags: u8,
}

impl SampleCadence {
    const HEAVY: u8 = 1 << 0;
    const POST90: u8 = 1 << 1;
    const ALSA: u8 = 1 << 2;
    const REV_EXIT: u8 = 1 << 3;
    const PREV_REV: u8 = 1 << 4;
    const STARTUP_KERNEL: u8 = 1 << 5;

    fn new() -> Self {
        let now = Instant::now();
        Self {
            last_wifi: now.checked_sub(Duration::from_secs(2)).unwrap_or(now),
            last_telem: now.checked_sub(Duration::from_secs(12)).unwrap_or(now),
            stall_detector: WifiStallDetector::default(),
            flags: 0,
        }
    }

    fn tick(&mut self, stage: &Path, up: u64, once: bool, wake_rd: RawFd) -> bool {
        if is_reverse_active(Path::new("/sys/class/gpio/gpio43/value")) {
            self.stall_detector.reset_streaks();
            self.flags |= Self::PREV_REV;
            return false;
        }
        let mut captured_event = false;
        if (self.flags & Self::PREV_REV) != 0 && (self.flags & Self::REV_EXIT) == 0 {
            sleep_interruptible(wake_rd, 2_000);
            if !FLUSH_REQ.load(Ordering::Relaxed) && !STOP_REQ.load(Ordering::Relaxed) {
                capture_heavy_snapshot(stage, "reverse_exit");
                self.flags |= Self::REV_EXIT;
                captured_event = true;
            }
        }
        self.flags &= !Self::PREV_REV;
        if (self.flags & Self::STARTUP_KERNEL) == 0 {
            refresh_kernel_snapshots_for_flush(stage);
            self.flags |= Self::STARTUP_KERNEL;
        }
        if (self.flags & Self::HEAVY) == 0 && (up >= 15 || once) {
            capture_heavy_snapshot(stage, "startup");
            self.flags |= Self::HEAVY;
            captured_event = true;
        }
        if (self.flags & Self::POST90) == 0 && up >= 90 {
            capture_wlcore_post90(&stage.join("drive-diag-wlcore-post90.txt"));
            self.flags |= Self::POST90;
            captured_event = true;
        }
        if (self.flags & Self::ALSA) == 0
            && is_alsa_running(Path::new("/proc/asound/card0/pcm0p/sub0/status"))
        {
            capture_heavy_snapshot(stage, "alsa_running");
            self.flags |= Self::ALSA;
            captured_event = true;
        }
        if self.last_wifi.elapsed() >= Duration::from_secs(1) {
            let (mut sample, raw_iw) = sample_wifi_1hz_with_raw(up, "tick");
            if let Some(reason) = self.stall_detector.observe(&sample) {
                sample.event = reason;
                if capture_wifi_anomaly_snapshot(
                    &stage.join("drive-diag-wifi-anomaly.txt"),
                    up,
                    reason,
                    raw_iw.as_deref(),
                ) {
                    log_diag(&format!("wifi anomaly snapshot captured ({reason})"));
                    captured_event = true;
                }
            }
            if let Ok(line) = serde_json::to_string(&sample) {
                append_jsonl_capped(&stage.join("wifi-1hz.jsonl"), &line, WIFI_JSONL_CAP);
            }
            self.last_wifi = Instant::now();
        }
        if self.last_telem.elapsed() >= Duration::from_secs(10) {
            if let Ok(line) = serde_json::to_string(&sample_telemetry(up)) {
                append_jsonl_capped(&stage.join("telemetry.jsonl"), &line, TELEM_JSONL_CAP);
            }
            refresh_kernel_snapshots_for_flush(stage);
            self.last_telem = Instant::now();
        }
        captured_event
    }
}

/// Pure flush-cadence decision for `run_collector()`: flush immediately on first target
/// detection (`last_flush == None`), on urgent/shutdown signals, right after high-value
/// lifecycle snapshots (e.g. `reverse_exit`), and periodically every `PERIODIC_FLUSH_INTERVAL`.
pub fn should_flush_now(
    once: bool,
    urgent: bool,
    event_flush: bool,
    last_flush: Option<Instant>,
    now: Instant,
) -> bool {
    once || urgent
        || event_flush
        || last_flush
            .is_none_or(|prev| now.saturating_duration_since(prev) >= PERIODIC_FLUSH_INTERVAL)
}

fn ack_flushed(up: u64) {
    let _ = fs::write(FLUSHED_FILE, format!("{up}\n"));
}

fn log_flush_result(
    target: &DiagTarget,
    urgent: bool,
    flush_res: &Result<Option<String>, UsbMountErr>,
    log_cache: &mut EdgeLogCache,
) {
    match target {
        DiagTarget::UsbDev(dev) => {
            let key = format!("flush:{}", dev.display());
            match flush_res {
                Ok(Some(boot_name)) => {
                    if log_cache.should_emit(&key, &format!("flush_ok:{boot_name}")) {
                        log_diag(&format!(
                            "flush {} ok -> mzd-drive-logs/{boot_name}",
                            dev.display()
                        ));
                    }
                }
                Ok(None) | Err(UsbMountErr::SignalPreempted) => {}
                Err(err) => {
                    let kind = if urgent { "urgent" } else { "periodic" };
                    if log_cache.should_emit(&key, &format!("flush_err:{kind}:{err}")) {
                        log_diag(&format!("flush {} ({kind}) failed: {err}", dev.display()));
                    }
                }
            }
        }
        DiagTarget::ExplicitDir(dir) => {
            if let Err(err) = flush_res {
                log_diag(&format!("flush {} failed: {err}", dir.display()));
            }
        }
        DiagTarget::RamOnly => {}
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
    let mut log_cache = EdgeLogCache::default();
    let mut target = initial_target.map(DiagTarget::ExplicitDir);
    if auto_scan {
        let _ = fs::create_dir_all("/run/mzd-init");
        let _ = fs::write(PID_FILE, format!("{}\n", std::process::id()));
        log_diag(&format!("auto-scan started (pid={})", std::process::id()));
    }

    let mut state = FlushState::default();
    let mut cadence = SampleCadence::new();
    let mut last_flush: Option<Instant> = None;
    let mut last_rescan = Instant::now();
    let mut exit_err: Option<String> = None;

    loop {
        if target.is_none() && auto_scan {
            if STOP_REQ.load(Ordering::Relaxed) {
                ack_flushed(read_uptime_secs());
                break;
            }
            if FLUSH_REQ.swap(false, Ordering::Relaxed) {
                // Dormant: acknowledge SIGUSR1 immediately with zero USB scan/lock/mount delay.
                ack_flushed(read_uptime_secs());
                if once {
                    break;
                }
                sleep_interruptible(wake_rd, 5_000);
                continue;
            }
            target = detect_diag_target(&mut cache, &mut log_cache);
            if target.is_none() {
                let stop_now = STOP_REQ.load(Ordering::Relaxed);
                if stop_now || FLUSH_REQ.swap(false, Ordering::Relaxed) {
                    ack_flushed(read_uptime_secs());
                }
                if stop_now || once {
                    break;
                }
                sleep_interruptible(wake_rd, 5_000);
                continue;
            }
        }
        let Some(ref cur) = target else { break };

        let up = read_uptime_secs();
        let mut sig_flush = FLUSH_REQ.swap(false, Ordering::Relaxed);
        let mut stopping = STOP_REQ.load(Ordering::Relaxed);
        let mut event_flush = false;
        if once || (!sig_flush && !stopping) {
            event_flush = cadence.tick(&stage, up, once, wake_rd);
            sig_flush |= FLUSH_REQ.swap(false, Ordering::Relaxed);
            stopping |= STOP_REQ.load(Ordering::Relaxed);
        }

        let urgent = sig_flush || stopping;
        if should_flush_now(once, urgent, event_flush, last_flush, Instant::now()) {
            // Fast in-kernel RAM reads (klogctl + /proc/{cmdline,interrupts}, zero forks) so
            // periodic and urgent ACC-OFF USB flushes always carry fresh kernel diagnostics.
            refresh_kernel_snapshots_for_flush(&stage);
            let lock_timeout = if urgent {
                URGENT_LOCK_TIMEOUT
            } else {
                NORMAL_LOCK_TIMEOUT
            };
            let flush_res = flush_target(cur, &mut state, &stage, lock_timeout, urgent);
            log_flush_result(cur, urgent, &flush_res, &mut log_cache);
            if urgent {
                ack_flushed(up);
            }
            if !matches!(flush_res, Err(UsbMountErr::SignalPreempted)) {
                last_flush = Some(Instant::now());
            }
            if once || stopping {
                if let (DiagTarget::ExplicitDir(dir), Err(err)) = (cur, &flush_res) {
                    exit_err = Some(format!("flush {}: {err}", dir.display()));
                }
                break;
            }
            if let Err(err) = flush_res
                && auto_scan
                && let DiagTarget::UsbDev(ref dev) = *cur
                && err.resets_usb_target(dev)
            {
                cache.forget(dev);
                state = FlushState::default();
                target = None;
                last_flush = None;
                // Stay quiescent after ack_flushed (e.g. ACC-OFF SIGUSR1) rather than immediately
                // re-probing/mounting USB; still wakes in < 1 ms on SIGTERM/SIGUSR1.
                sleep_interruptible(wake_rd, 5_000);
                continue;
            }
        }

        // Re-scan hotplug / dev-diag-ram toggle every 5 s while in RamOnly without re-mounting cached drives.
        if auto_scan
            && matches!(cur, DiagTarget::RamOnly)
            && last_rescan.elapsed() >= Duration::from_secs(5)
        {
            last_rescan = Instant::now();
            if let Some(usb) = detect_usb_diag_target(&mut cache, &mut log_cache) {
                log_cache.clear("target");
                target = Some(usb);
                last_flush = None;
                continue;
            } else if !dev_diag_ram_active() {
                log_cache.clear("target");
                target = None;
                last_flush = None;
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

fn log_diag(msg: &str) {
    eprintln!("mzd-diag: [up={}s] {msg}", read_uptime_secs());
}

fn detect_usb_diag_target(
    cache: &mut UsbProbeCache,
    log_cache: &mut EdgeLogCache,
) -> Option<DiagTarget> {
    if FLUSH_REQ.load(Ordering::Relaxed) || STOP_REQ.load(Ordering::Relaxed) {
        return None;
    }
    let scanned = scan_removable_sd_devs(Path::new("/dev"), Path::new("/sys/block"));
    let mut present_keys = HashSet::with_capacity(scanned.len() * 2);
    for s in &scanned {
        let d = s.dev().display();
        present_keys.insert(format!("probe:{d}"));
        present_keys.insert(format!("flush:{d}"));
    }
    log_cache.retain_prefixed("probe:", &present_keys);
    log_cache.retain_prefixed("flush:", &present_keys);

    let fat_devs: Vec<(PathBuf, u64)> = scanned
        .iter()
        .filter_map(|s| match s {
            SdDevScan::FatCandidate { dev, sectors } => Some((dev.clone(), *sectors)),
            _ => None,
        })
        .collect();
    cache.retain_present(&fat_devs);

    let mnt = Path::new(DIAG_MOUNT_POINT);
    for entry in scanned {
        if FLUSH_REQ.load(Ordering::Relaxed) || STOP_REQ.load(Ordering::Relaxed) {
            return None;
        }
        match entry {
            SdDevScan::WriteProtected { dev, sectors } => {
                let key = format!("probe:{}", dev.display());
                let st = format!("skip:ro=1:{sectors}");
                if log_cache.should_emit(&key, &st) {
                    log_diag(&format!("skip {}: ro=1 (write-protected)", dev.display()));
                }
            }
            SdDevScan::NotFat { dev, sectors } => {
                let key = format!("probe:{}", dev.display());
                let st = format!("skip:non_fat:{sectors}");
                if log_cache.should_emit(&key, &st) {
                    log_diag(&format!("skip {}: non-FAT partition", dev.display()));
                }
            }
            SdDevScan::ReadError {
                dev,
                sectors,
                errno,
                detail,
            } => {
                let key = format!("probe:{}", dev.display());
                let st = format!("read_err:{sectors}:{errno:?}:{detail}");
                if log_cache.should_emit(&key, &st) {
                    log_diag(&format!(
                        "probe {} failed: boot-sector read (errno={errno:?}: {detail})",
                        dev.display()
                    ));
                }
            }
            SdDevScan::FatCandidate { dev, sectors } => {
                if !cache.should_probe(&dev, sectors) {
                    continue;
                }
                let key = format!("probe:{}", dev.display());
                match probe_usb_diag_marker(&dev, mnt, PROBE_LOCK_TIMEOUT) {
                    Ok(true) => {
                        let st = format!("discovered:{sectors}");
                        if log_cache.should_emit(&key, &st) {
                            log_diag(&format!("discovered {}: MZD_DRIVE_DIAG", dev.display()));
                        }
                        return Some(DiagTarget::UsbDev(dev));
                    }
                    Ok(false) => {
                        // RO mount succeeded and confirmed MZD_DRIVE_DIAG is absent.
                        cache.mark_non_diag(dev.clone(), sectors);
                        let st = format!("skip:no_marker:{sectors}");
                        if log_cache.should_emit(&key, &st) {
                            log_diag(&format!("skip {}: no MZD_DRIVE_DIAG", dev.display()));
                        }
                    }
                    Err(UsbMountErr::SignalPreempted) => return None,
                    Err(err) => {
                        // Transient mount/lock error: NEVER permanently negative-cache.
                        let st = format!("probe_err:{err}");
                        if log_cache.should_emit(&key, &st) {
                            log_diag(&format!("probe {} failed: {err}", dev.display()));
                        }
                    }
                }
            }
        }
    }
    None
}

fn detect_diag_target(
    cache: &mut UsbProbeCache,
    log_cache: &mut EdgeLogCache,
) -> Option<DiagTarget> {
    if let Some(usb) = detect_usb_diag_target(cache, log_cache) {
        log_cache.clear("target");
        return Some(usb);
    }
    if dev_diag_ram_active() {
        if log_cache.should_emit("target", "ram_only") {
            log_diag("active target: ram-only (dev-diag-ram)");
        }
        return Some(DiagTarget::RamOnly);
    }
    log_cache.clear("target");
    None
}

fn flush_target(
    target: &DiagTarget,
    state: &mut FlushState,
    stage: &Path,
    lock_timeout: Duration,
    urgent: bool,
) -> Result<Option<String>, UsbMountErr> {
    let prev_src = Path::new("/mnt/p3-persist/diag-tail/last-shutdown");
    let svcs = Path::new("/etc/mzd/services.d");
    let live_usb = file_exists_regular(Path::new("/run/mzd-init/live-usb-zero-write"));
    match target {
        DiagTarget::ExplicitDir(dir) => state
            .flush_to_root(dir, stage, prev_src, svcs, live_usb)
            .map(|p| p.file_name().and_then(|n| n.to_str()).map(str::to_owned))
            .map_err(UsbMountErr::Other),
        DiagTarget::RamOnly => Ok(None),
        DiagTarget::UsbDev(dev) => {
            let mnt = Path::new(DIAG_MOUNT_POINT);
            flush_usb_diag_dev(dev, mnt, lock_timeout, urgent, || {
                // `flush_usb_diag_dev` runs `guard.syncfs()?` once immediately after this closure.
                state
                    .flush_to_root_inner(mnt, stage, prev_src, svcs, live_usb, false)
                    .map(|p| p.file_name().and_then(|n| n.to_str()).map(str::to_owned))
                    .map_err(UsbMountErr::Other)
            })
        }
    }
}

#[derive(Debug)]
enum UsbMountErr {
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    LockBusy(Duration),
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    SignalPreempted,
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    MarkerMissing,
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    MountOs {
        op: &'static str,
        err: std::io::Error,
    },
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    FlushOs {
        op: &'static str,
        err: std::io::Error,
    },
    Other(String),
}

impl UsbMountErr {
    /// Returns `true` only when the error indicates missing/unmounted/swapped media rather than
    /// lock contention or a remount/write/syncfs failure on a confirmed `MZD_DRIVE_DIAG` card.
    fn resets_usb_target(&self, dev: &Path) -> bool {
        match self {
            Self::MarkerMissing | Self::MountOs { .. } => true,
            Self::LockBusy(_) | Self::SignalPreempted => false,
            Self::FlushOs { .. } | Self::Other(_) => !dev.exists(),
        }
    }
}

impl fmt::Display for UsbMountErr {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::LockBusy(d) => write!(f, "usb-fat32.lock busy (timeout {}ms)", d.as_millis()),
            Self::SignalPreempted => write!(f, "preempted by signal"),
            Self::MarkerMissing => write!(f, "MZD_DRIVE_DIAG missing"),
            Self::MountOs { op, err } | Self::FlushOs { op, err } => match err.raw_os_error() {
                Some(code) => write!(f, "{op} failed (errno={code}: {err})"),
                None => write!(f, "{op} failed ({err})"),
            },
            Self::Other(s) => f.write_str(s),
        }
    }
}

#[cfg(target_os = "linux")]
fn syncfs_dir(dir: &Path) -> std::io::Result<()> {
    let f = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(dir)?;
    // SAFETY: Valid open directory descriptor passed to Linux syncfs(2).
    if unsafe { libc::syncfs(f.as_raw_fd()) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

#[cfg(not(target_os = "linux"))]
fn syncfs_dir(_dir: &Path) -> std::io::Result<()> {
    Ok(())
}

#[cfg(target_os = "linux")]
const VFAT_BASE_FLAGS: libc::c_ulong =
    libc::MS_NOATIME | libc::MS_NOSUID | libc::MS_NODEV | libc::MS_NOEXEC;

#[cfg(target_os = "linux")]
struct UsbFat32Lock {
    file: fs::File,
}

#[cfg(target_os = "linux")]
impl UsbFat32Lock {
    fn acquire(
        lock_path: &Path,
        timeout: Duration,
        abort_on_signal: bool,
    ) -> Result<Self, UsbMountErr> {
        if abort_on_signal
            && (FLUSH_REQ.load(Ordering::Relaxed) || STOP_REQ.load(Ordering::Relaxed))
        {
            return Err(UsbMountErr::SignalPreempted);
        }
        if let Some(parent) = lock_path.parent()
            && !parent.as_os_str().is_empty()
        {
            match fs::symlink_metadata(parent) {
                Ok(meta) if meta.file_type().is_symlink() || !meta.file_type().is_dir() => {
                    return Err(UsbMountErr::Other(format!(
                        "refusing non-directory or symlink lock parent {}",
                        parent.display()
                    )));
                }
                Ok(_) => {}
                Err(_) => {
                    fs::create_dir_all(parent).map_err(|err| UsbMountErr::FlushOs {
                        op: "mkdir lock",
                        err,
                    })?;
                }
            }
        }
        let file = OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
            .open(lock_path)
            .map_err(|err| UsbMountErr::FlushOs {
                op: "open lock",
                err,
            })?;
        let meta = file.metadata().map_err(|err| UsbMountErr::FlushOs {
            op: "stat lock",
            err,
        })?;
        if !meta.file_type().is_file() {
            return Err(UsbMountErr::Other(format!(
                "lock path {} is not a regular file",
                lock_path.display()
            )));
        }

        let fd = file.as_raw_fd();
        let deadline = Instant::now() + timeout;
        loop {
            if abort_on_signal
                && (FLUSH_REQ.load(Ordering::Relaxed) || STOP_REQ.load(Ordering::Relaxed))
            {
                return Err(UsbMountErr::SignalPreempted);
            }
            // SAFETY: Valid open file descriptor owned by `file`.
            if unsafe { libc::flock(fd, libc::LOCK_EX | libc::LOCK_NB) } == 0 {
                return Ok(Self { file });
            }
            let err = std::io::Error::last_os_error();
            match err.raw_os_error() {
                Some(code) if code == libc::EINTR => continue,
                Some(code) if code == libc::EWOULDBLOCK || code == libc::EAGAIN => {
                    let now = Instant::now();
                    if now >= deadline {
                        return Err(UsbMountErr::LockBusy(timeout));
                    }
                    let rem = deadline.saturating_duration_since(now);
                    std::thread::sleep(rem.min(Duration::from_millis(10)));
                }
                _ => return Err(UsbMountErr::FlushOs { op: "flock", err }),
            }
        }
    }
}

#[cfg(target_os = "linux")]
impl Drop for UsbFat32Lock {
    fn drop(&mut self) {
        // SAFETY: Release advisory flock on owned open descriptor before close.
        unsafe { libc::flock(self.file.as_raw_fd(), libc::LOCK_UN) };
    }
}

#[cfg(target_os = "linux")]
fn ensure_clean_mountpoint(mnt: &Path) -> Result<CString, UsbMountErr> {
    match fs::symlink_metadata(mnt) {
        Ok(meta) => {
            if meta.file_type().is_symlink() || !meta.file_type().is_dir() {
                return Err(UsbMountErr::Other(format!(
                    "refusing non-directory or symlink mountpoint {}",
                    mnt.display()
                )));
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            fs::create_dir_all(mnt).map_err(|err| UsbMountErr::MountOs {
                op: "mkdir mnt",
                err,
            })?;
        }
        Err(err) => {
            return Err(UsbMountErr::MountOs {
                op: "lstat mnt",
                err,
            });
        }
    }
    let c_mnt = CString::new(mnt.to_string_lossy().as_bytes())
        .map_err(|e| UsbMountErr::Other(e.to_string()))?;
    // Clear any stale mount left at the single diag mountpoint by a prior crash.
    for _ in 0..4 {
        // SAFETY: Valid NUL-terminated mountpoint path.
        if unsafe { libc::umount2(c_mnt.as_ptr(), 0) } == 0 {
            continue;
        }
        let err = std::io::Error::last_os_error();
        if matches!(err.raw_os_error(), Some(libc::EINVAL | libc::ENOENT)) {
            break;
        }
        // SAFETY: Detach busy stale mount so fresh mount does not stack on it.
        unsafe { libc::umount2(c_mnt.as_ptr(), libc::MNT_DETACH) };
        break;
    }
    Ok(c_mnt)
}

#[cfg(target_os = "linux")]
struct UsbMountGuard {
    mnt: PathBuf,
    c_mnt: CString,
    remounted_rw: bool,
    writable: bool,
    synced: bool,
    // Declared last so Drop::drop() completes syncfs -> remount,ro -> umount2 before unlocking.
    _lock: UsbFat32Lock,
}

#[cfg(target_os = "linux")]
impl UsbMountGuard {
    fn mount_ro(dev: &Path, mnt: &Path, lock: UsbFat32Lock) -> Result<Self, UsbMountErr> {
        let c_mnt = ensure_clean_mountpoint(mnt)?;
        let c_dev = CString::new(dev.to_string_lossy().as_bytes())
            .map_err(|e| UsbMountErr::Other(e.to_string()))?;
        let c_fs = CString::new("vfat").expect("static vfat");

        // Mount RO first: works for both unmounted cards and OS bundle cards already mounted RO
        // by `mzdd` at `/run/mzd/usb-bundle/sdXN`.
        // SAFETY: Valid NUL-terminated CStrings passed to mount(2).
        if unsafe {
            libc::mount(
                c_dev.as_ptr(),
                c_mnt.as_ptr(),
                c_fs.as_ptr(),
                VFAT_BASE_FLAGS | libc::MS_RDONLY,
                std::ptr::null(),
            )
        } == 0
        {
            return Ok(Self {
                mnt: mnt.to_path_buf(),
                c_mnt,
                remounted_rw: false,
                writable: false,
                synced: true,
                _lock: lock,
            });
        }
        let ro_err = std::io::Error::last_os_error();
        if ro_err.raw_os_error() != Some(libc::EBUSY) {
            return Err(UsbMountErr::MountOs {
                op: "mount ro",
                err: ro_err,
            });
        }

        // EBUSY fallback: Linux rejects mounting RO when the block device's superblock is already
        // mounted RW elsewhere ("Can't mount, would change RO state"). Attach RW without
        // MS_SYNCHRONOUS, and do not force remount,ro on drop since it was already RW.
        // SAFETY: Valid NUL-terminated CStrings passed to mount(2).
        if unsafe {
            libc::mount(
                c_dev.as_ptr(),
                c_mnt.as_ptr(),
                c_fs.as_ptr(),
                VFAT_BASE_FLAGS,
                std::ptr::null(),
            )
        } == 0
        {
            return Ok(Self {
                mnt: mnt.to_path_buf(),
                c_mnt,
                remounted_rw: false,
                writable: true,
                synced: true,
                _lock: lock,
            });
        }
        Err(UsbMountErr::MountOs {
            op: "mount ro/rw-fallback",
            err: std::io::Error::last_os_error(),
        })
    }

    fn remount_rw(&mut self) -> Result<(), UsbMountErr> {
        if self.writable {
            self.synced = false;
            return Ok(());
        }
        // Explicitly omit MS_SYNCHRONOUS so FAT32 writes stay fast inside ACC-OFF budgets.
        // SAFETY: Valid NUL-terminated mountpoint path with MS_REMOUNT.
        if unsafe {
            libc::mount(
                std::ptr::null(),
                self.c_mnt.as_ptr(),
                std::ptr::null(),
                libc::MS_REMOUNT | VFAT_BASE_FLAGS,
                std::ptr::null(),
            )
        } != 0
        {
            return Err(UsbMountErr::FlushOs {
                op: "remount rw",
                err: std::io::Error::last_os_error(),
            });
        }
        self.remounted_rw = true;
        self.writable = true;
        self.synced = false;
        Ok(())
    }

    fn syncfs(&mut self) -> Result<(), UsbMountErr> {
        if !self.writable {
            return Ok(());
        }
        syncfs_dir(&self.mnt).map_err(|err| UsbMountErr::FlushOs { op: "syncfs", err })?;
        self.synced = true;
        Ok(())
    }
}

#[cfg(target_os = "linux")]
impl Drop for UsbMountGuard {
    fn drop(&mut self) {
        if self.writable
            && !self.synced
            && let Err(e) = syncfs_dir(&self.mnt)
        {
            log_diag(&format!(
                "warning: syncfs {} on unmount failed: {e}",
                self.mnt.display()
            ));
        }
        if self.remounted_rw {
            // SAFETY: Valid NUL-terminated mountpoint path; restore superblock RO state.
            if unsafe {
                libc::mount(
                    std::ptr::null(),
                    self.c_mnt.as_ptr(),
                    std::ptr::null(),
                    libc::MS_REMOUNT | libc::MS_RDONLY | VFAT_BASE_FLAGS,
                    std::ptr::null(),
                )
            } != 0
            {
                let err = std::io::Error::last_os_error();
                log_diag(&format!(
                    "warning: remount ro {} failed (errno={:?}: {err})",
                    self.mnt.display(),
                    err.raw_os_error()
                ));
            }
        }
        // SAFETY: Prefer synchronous umount2(0) so FAT32 completes cleanly; fall back to MNT_DETACH.
        unsafe {
            if libc::umount2(self.c_mnt.as_ptr(), 0) != 0 {
                let err = std::io::Error::last_os_error();
                if libc::umount2(self.c_mnt.as_ptr(), libc::MNT_DETACH) != 0 {
                    let err2 = std::io::Error::last_os_error();
                    log_diag(&format!(
                        "warning: umount {} failed (sync={err}, detach={err2})",
                        self.mnt.display()
                    ));
                }
            }
        }
    }
}

fn probe_usb_diag_marker(
    dev: &Path,
    mnt: &Path,
    lock_timeout: Duration,
) -> Result<bool, UsbMountErr> {
    #[cfg(target_os = "linux")]
    {
        let lock = UsbFat32Lock::acquire(Path::new(LOCK_FILE), lock_timeout, true)?;
        let _guard = UsbMountGuard::mount_ro(dev, mnt, lock)?;
        Ok(file_exists_regular(&mnt.join("MZD_DRIVE_DIAG")))
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (dev, mnt, lock_timeout);
        Err(UsbMountErr::Other("USB mount requires Linux".into()))
    }
}

fn flush_usb_diag_dev<T>(
    dev: &Path,
    mnt: &Path,
    lock_timeout: Duration,
    urgent: bool,
    f: impl FnOnce() -> Result<T, UsbMountErr>,
) -> Result<T, UsbMountErr> {
    #[cfg(target_os = "linux")]
    {
        let lock = UsbFat32Lock::acquire(Path::new(LOCK_FILE), lock_timeout, !urgent)?;
        let mut guard = UsbMountGuard::mount_ro(dev, mnt, lock)?;
        if !file_exists_regular(&mnt.join("MZD_DRIVE_DIAG")) {
            return Err(UsbMountErr::MarkerMissing);
        }
        guard.remount_rw()?;
        let out = f()?;
        guard.syncfs()?;
        Ok(out)
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (dev, mnt, lock_timeout, urgent, f);
        Err(UsbMountErr::Other("USB mount requires Linux".into()))
    }
}
