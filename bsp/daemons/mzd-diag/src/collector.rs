// SPDX-License-Identifier: GPL-3.0-or-later
//! Incremental `mzd-drive-logs/boot-NNN` allocator, SHA-256 unchanged-snapshot skip,
//! bounded `O_NOFOLLOW` delta append, cached USB hotplug scanning, and `< 5 ms` signal wakeup.

pub use crate::probes::UsbProbeCache;
use crate::probes::{
    DEFAULT_STAGE_DIR, MAX_READ_BYTES, RAM_STAGE_FILES, capture_heavy_snapshot,
    capture_wlcore_post90, discover_sidecar_log_files, file_exists_regular, is_alsa_running,
    is_reverse_active, list_removable_fat_sd_devs, read_file_bounded_nofollow, read_uptime_secs,
    sample_telemetry, sample_wifi_1hz,
};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::ffi::CString;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::os::unix::io::{AsRawFd, RawFd};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};
use std::time::{Duration, Instant};

pub const PID_FILE: &str = "/run/mzd-init/drive-diag.pid";
pub const FLUSHED_FILE: &str = "/run/mzd-init/drive-diag-flushed";
pub const LOCK_FILE: &str = "/run/mzd-init/usb-fat32.lock";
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
            );
        }
        for (src, dst_name) in &sidecar_logs {
            self.append_delta(src, &boot_dir.join(dst_name), &latest.join(dst_name));
        }
        for &name in RAM_STAGE_FILES {
            let p = stage_dir.join(name);
            if !file_exists_regular(&p) {
                continue;
            }
            if name.ends_with(".jsonl") {
                self.append_delta(&p, &boot_dir.join(name), &latest.join(name));
            } else {
                self.copy_if_changed(&p, &boot_dir.join(name), &latest.join(name));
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
                    self.copy_if_changed(&p, &boot_dir.join(name), &latest.join(name));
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
        // SAFETY: Flush buffered FAT32 writes before returning/unmounting.
        unsafe { libc::sync() };
        Ok(boot_dir)
    }

    fn append_delta(&mut self, src: &Path, dst: &Path, latest: &Path) {
        let key = src.to_string_lossy().into_owned();
        let prev = self.offsets.get(&key).copied().unwrap_or(0);
        let Ok((buf, len)) = read_file_bounded_nofollow(src, prev, MAX_READ_BYTES) else {
            return;
        };
        let start = if prev <= len { prev } else { 0 };
        if buf.is_empty() {
            return;
        }
        let write_target = |t: &Path| {
            let mut opts = OpenOptions::new();
            opts.create(true).write(true);
            if start == 0 {
                opts.truncate(true);
            } else {
                opts.append(true);
            }
            if let Ok(mut out) = opts.open(t) {
                let _ = out.write_all(&buf);
            }
        };
        write_target(dst);
        write_target(latest);
        self.offsets
            .insert(key, start.saturating_add(buf.len() as u64));
    }

    fn copy_if_changed(&mut self, src: &Path, dst: &Path, latest: &Path) {
        let Ok((data, _)) = read_file_bounded_nofollow(src, 0, MAX_READ_BYTES) else {
            return;
        };
        let digest: [u8; 32] = Sha256::digest(&data).into();
        let key = src.to_string_lossy().into_owned();
        if self.hashes.get(&key) == Some(&digest) {
            return;
        }
        let _ = fs::write(dst, &data);
        let _ = fs::write(latest, &data);
        self.hashes.insert(key, digest);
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
    // SAFETY: Ensure destination copies reach media before removing persisted tail files.
    unsafe { libc::sync() };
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

pub fn run_collector(
    initial_target: Option<PathBuf>,
    auto_scan: bool,
    once: bool,
    wake_rd: RawFd,
) -> Result<(), String> {
    let stage = PathBuf::from(DEFAULT_STAGE_DIR);
    let mut cache = UsbProbeCache::default();
    let mut target = initial_target.map(DiagTarget::ExplicitDir);
    if auto_scan {
        let _ = fs::create_dir_all("/run/mzd-init");
        let _ = fs::write(PID_FILE, format!("{}\n", std::process::id()));
    }

    let mut state = FlushState::default();
    let mut cadence = SampleCadence::new();
    let mut last_flush = Instant::now();
    let mut last_rescan = Instant::now();

    loop {
        if target.is_none() && auto_scan {
            if STOP_REQ.load(Ordering::Relaxed) {
                break;
            }
            target = detect_diag_target(&mut cache);
            if target.is_none() {
                if FLUSH_REQ.swap(false, Ordering::Relaxed) {
                    let _ = fs::write(FLUSHED_FILE, format!("{}\n", read_uptime_secs()));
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

        if once || sig_flush || stopping || last_flush.elapsed() >= Duration::from_secs(30) {
            let flush_res = flush_target(cur, &mut state, &stage);
            if sig_flush || stopping {
                let _ = fs::write(FLUSHED_FILE, format!("{up}\n"));
            }
            last_flush = Instant::now();
            if once || stopping {
                break;
            }
            if flush_res.is_err()
                && auto_scan
                && let DiagTarget::UsbDev(ref dev) = *cur
            {
                cache.forget(dev);
                state = FlushState::default();
                target = None;
                continue;
            }
        }

        // Re-scan hotplug / dev-diag-ram toggle every 5 s while in RamOnly without re-mounting cached drives.
        if auto_scan
            && matches!(cur, DiagTarget::RamOnly)
            && last_rescan.elapsed() >= Duration::from_secs(5)
        {
            last_rescan = Instant::now();
            if let Some(usb) = detect_usb_diag_target(&mut cache) {
                target = Some(usb);
            } else if !dev_diag_ram_active() {
                target = None;
                continue;
            }
        }
        sleep_interruptible(wake_rd, 500);
    }
    if auto_scan {
        let _ = fs::remove_file(PID_FILE);
    }
    Ok(())
}

fn detect_usb_diag_target(cache: &mut UsbProbeCache) -> Option<DiagTarget> {
    let devs = list_removable_fat_sd_devs(Path::new("/dev"), Path::new("/sys/block"));
    cache.retain_present(&devs);
    let mnt = Path::new("/tmp/mzd-diag-probe");
    for (dev, sectors) in devs {
        if !cache.should_probe(&dev, sectors) {
            continue;
        }
        let found = with_usb_mount(&dev, mnt, false, || {
            Ok(file_exists_regular(&mnt.join("MZD_DRIVE_DIAG")))
        })
        .unwrap_or(false);
        if found {
            return Some(DiagTarget::UsbDev(dev));
        }
        cache.mark_non_diag(dev, sectors);
    }
    None
}

fn detect_diag_target(cache: &mut UsbProbeCache) -> Option<DiagTarget> {
    detect_usb_diag_target(cache).or_else(|| dev_diag_ram_active().then_some(DiagTarget::RamOnly))
}

fn flush_target(target: &DiagTarget, state: &mut FlushState, stage: &Path) -> Result<(), String> {
    let prev_src = Path::new("/mnt/p3-persist/diag-tail/last-shutdown");
    let svcs = Path::new("/etc/mzd/services.d");
    let live_usb = file_exists_regular(Path::new("/run/mzd-init/live-usb-zero-write"));
    match target {
        DiagTarget::ExplicitDir(dir) => state
            .flush_to_root(dir, stage, prev_src, svcs, live_usb)
            .map(|_| ()),
        DiagTarget::RamOnly => Ok(()),
        DiagTarget::UsbDev(dev) => {
            let mnt = Path::new("/tmp/mzd-diag-usb");
            with_usb_mount(dev, mnt, true, || {
                state
                    .flush_to_root(mnt, stage, prev_src, svcs, live_usb)
                    .map(|_| ())
            })
        }
    }
}

fn with_usb_mount<T>(
    dev: &Path,
    mnt: &Path,
    rw: bool,
    f: impl FnOnce() -> Result<T, String>,
) -> Result<T, String> {
    let _ = fs::create_dir_all(Path::new(LOCK_FILE).parent().unwrap_or(Path::new("/run")));
    let lk = OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(LOCK_FILE)
        .map_err(|e| e.to_string())?;
    // SAFETY: Exclusive flock on open lock descriptor.
    if unsafe { libc::flock(lk.as_raw_fd(), libc::LOCK_EX) } != 0 {
        return Err("flock failed".into());
    }
    let _ = fs::create_dir_all(mnt);
    #[cfg(target_os = "linux")]
    let mounted = {
        let flags: libc::c_ulong = libc::MS_NOATIME
            | libc::MS_NOSUID
            | libc::MS_NODEV
            | libc::MS_NOEXEC
            | if rw { 0 } else { libc::MS_RDONLY };
        let cd = CString::new(dev.to_string_lossy().as_bytes()).map_err(|e| e.to_string())?;
        let cm = CString::new(mnt.to_string_lossy().as_bytes()).map_err(|e| e.to_string())?;
        let cf = CString::new("vfat").map_err(|e| e.to_string())?;
        // SAFETY: Valid NUL-terminated strings passed to mount(2).
        unsafe {
            libc::mount(
                cd.as_ptr(),
                cm.as_ptr(),
                cf.as_ptr(),
                flags,
                std::ptr::null(),
            ) == 0
        }
    };
    #[cfg(not(target_os = "linux"))]
    let mounted = {
        let _ = (dev, rw, CString::new(""));
        false
    };
    let res = if mounted {
        f()
    } else {
        Err("mount failed".into())
    };
    #[cfg(target_os = "linux")]
    if mounted && let Ok(cm) = CString::new(mnt.to_string_lossy().as_bytes()) {
        // SAFETY: Try synchronous umount2(0) first so FAT32 completes flush cleanly; fall back to MNT_DETACH.
        unsafe {
            if libc::umount2(cm.as_ptr(), 0) != 0 {
                libc::umount2(cm.as_ptr(), libc::MNT_DETACH);
            }
        }
    }
    // SAFETY: Unlock descriptor before drop.
    unsafe { libc::flock(lk.as_raw_fd(), libc::LOCK_UN) };
    res
}
