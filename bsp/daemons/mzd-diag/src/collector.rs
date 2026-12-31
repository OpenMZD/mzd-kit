// SPDX-License-Identifier: GPL-3.0-or-later
//! Incremental `mzd-drive-logs/boot-NNN` allocator, SHA-256 unchanged-snapshot skip,
//! log byte-offset delta append, `prev-shutdown/` export, and `flock(2)` USB flush.

use crate::probes::{
    capture_heavy_snapshot, capture_wlcore_post90, file_exists_regular, is_alsa_running,
    is_reverse_active, list_removable_fat_sd_devs, read_uptime_secs, sample_telemetry,
    sample_wifi_1hz,
};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::ffi::CString;
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::os::unix::io::AsRawFd;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant};

pub const PID_FILE: &str = "/run/mzd-init/drive-diag.pid";
pub const FLUSHED_FILE: &str = "/run/mzd-init/drive-diag-flushed";
pub const LOCK_FILE: &str = "/run/mzd-init/usb-fat32.lock";
pub const MAX_BOOT_DIRS: usize = 50;
const WIFI_JSONL_CAP: u64 = 4 * 1024 * 1024;
const TELEM_JSONL_CAP: u64 = 16 * 1024 * 1024;

const ALLOWLIST_LOGS: &[(&str, &str)] = &[
    ("/tmp/init.log", "init.log"),
    ("/tmp/mzdd.log", "mzdd.log"),
    ("/tmp/mzd-guest.log", "mzd-guest.log"),
    ("/tmp/mzd-cam.log", "mzd-cam.log"),
    ("/tmp/mzd-vpu.log", "mzd-vpu.log"),
    ("/tmp/mzd-net.log", "mzd-net.log"),
    ("/tmp/cprxd.log", "cprxd.log"),
    ("/tmp/bluetoothd.log", "bluetoothd.log"),
    ("/tmp/hostapd.log", "hostapd.log"),
    ("/tmp/udhcpd.log", "udhcpd.log"),
    ("/tmp/mzdd-flight-recorder.txt", "mzdd-flight-recorder.txt"),
];

pub static FLUSH_REQ: AtomicBool = AtomicBool::new(false);
pub static STOP_REQ: AtomicBool = AtomicBool::new(false);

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

/// Incremental log/snapshot syncer with byte-offset delta append and SHA-256 skip.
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

        for &(src, dst_name) in ALLOWLIST_LOGS {
            self.append_delta(
                Path::new(src),
                &boot_dir.join(dst_name),
                &latest.join(dst_name),
            );
        }
        if let Ok(rd) = fs::read_dir(stage_dir) {
            for e in rd.flatten() {
                let p = e.path();
                let Some(name) = p.file_name().and_then(|n| n.to_str()) else {
                    continue;
                };
                if !file_exists_regular(&p) {
                    continue;
                }
                if name.ends_with(".jsonl") {
                    self.append_delta(&p, &boot_dir.join(name), &latest.join(name));
                } else {
                    self.copy_if_changed(&p, &boot_dir.join(name), &latest.join(name));
                }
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
        if !self.prev_shutdown_exported && prev_shutdown_src.is_dir() {
            let dst_prev = boot_dir.join("prev-shutdown");
            if copy_dir_regular(prev_shutdown_src, &dst_prev) > 0 {
                // SAFETY: Ensure USB writes hit media before unlinking p4 shutdown tail.
                unsafe { libc::sync() };
                if !live_usb {
                    let _ = fs::remove_dir_all(prev_shutdown_src);
                }
                self.prev_shutdown_exported = true;
            }
        }
        // SAFETY: Flush buffered FAT32 writes before returning/unmounting.
        unsafe { libc::sync() };
        Ok(boot_dir)
    }

    fn append_delta(&mut self, src: &Path, dst: &Path, latest: &Path) {
        if !file_exists_regular(src) {
            return;
        }
        let Ok(mut f) = File::open(src) else { return };
        let len = f.metadata().map_or(0, |m| m.len());
        let key = src.to_string_lossy().into_owned();
        let prev = self.offsets.get(&key).copied().unwrap_or(0);
        let start = if len < prev { 0 } else { prev };
        if len == start {
            return;
        }
        if f.seek(SeekFrom::Start(start)).is_err() {
            return;
        }
        let mut buf = Vec::new();
        if f.read_to_end(&mut buf).is_err() {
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
        let Ok(data) = fs::read(src) else { return };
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

fn copy_dir_regular(src: &Path, dst: &Path) -> usize {
    let Ok(rd) = fs::read_dir(src) else { return 0 };
    let mut n = 0;
    for e in rd.flatten() {
        let p = e.path();
        if file_exists_regular(&p)
            && let Some(name) = p.file_name()
        {
            let _ = fs::create_dir_all(dst);
            if fs::copy(&p, dst.join(name)).is_ok() {
                n += 1;
            }
        }
    }
    n
}

fn append_jsonl_capped(path: &Path, line: &str, cap: u64) {
    if fs::metadata(path).is_ok_and(|m| m.len() > cap)
        && let Ok(raw) = fs::read(path)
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

pub fn run_collector(
    initial_target: Option<PathBuf>,
    auto_scan: bool,
    once: bool,
) -> Result<(), String> {
    let stage = PathBuf::from("/tmp/mzd-diag-stage");
    let _ = fs::create_dir_all(&stage);
    let mut target = initial_target.map(DiagTarget::ExplicitDir);

    if auto_scan {
        let _ = fs::create_dir_all("/run/mzd-init");
        let _ = fs::write(PID_FILE, format!("{}\n", std::process::id()));
        while target.is_none() && !STOP_REQ.load(Ordering::Relaxed) {
            target = detect_diag_target();
            if target.is_none() {
                if once {
                    return Ok(());
                }
                thread::sleep(Duration::from_secs(5));
            }
        }
    }
    let Some(target) = target else { return Ok(()) };

    let mut state = FlushState::default();
    let mut last_wifi = Instant::now()
        .checked_sub(Duration::from_secs(2))
        .unwrap_or_else(Instant::now);
    let mut last_telem = Instant::now()
        .checked_sub(Duration::from_secs(12))
        .unwrap_or_else(Instant::now);
    let mut last_flush = Instant::now();
    let (mut heavy_done, mut post90_done, mut alsa_done, mut rev_exit_done, mut prev_rev) =
        (false, false, false, false, false);

    loop {
        let up = read_uptime_secs();
        let rev = is_reverse_active(Path::new("/sys/class/gpio/gpio43/value"));
        if !rev {
            if prev_rev && !rev_exit_done {
                thread::sleep(Duration::from_secs(2));
                capture_heavy_snapshot(&stage, "reverse_exit");
                rev_exit_done = true;
            }
            if !heavy_done && (up >= 15 || once) {
                capture_heavy_snapshot(&stage, "startup");
                heavy_done = true;
            }
            if !post90_done && up >= 90 {
                capture_wlcore_post90(&stage.join("wlcore-post90.txt"));
                post90_done = true;
            }
            if !alsa_done && is_alsa_running(Path::new("/proc/asound/card0/pcm0p/sub0/status")) {
                capture_heavy_snapshot(&stage, "alsa_running");
                alsa_done = true;
            }
            if last_wifi.elapsed() >= Duration::from_secs(1) {
                if let Ok(line) = serde_json::to_string(&sample_wifi_1hz(up, "tick")) {
                    append_jsonl_capped(&stage.join("wifi-1hz.jsonl"), &line, WIFI_JSONL_CAP);
                }
                last_wifi = Instant::now();
            }
            if last_telem.elapsed() >= Duration::from_secs(10) {
                if let Ok(line) = serde_json::to_string(&sample_telemetry(up)) {
                    append_jsonl_capped(&stage.join("telemetry.jsonl"), &line, TELEM_JSONL_CAP);
                }
                last_telem = Instant::now();
            }
        }
        prev_rev = rev;

        let sig_flush = FLUSH_REQ.swap(false, Ordering::Relaxed);
        let stopping = STOP_REQ.load(Ordering::Relaxed);
        if once || sig_flush || stopping || last_flush.elapsed() >= Duration::from_secs(30) {
            let _ = flush_target(&target, &mut state, &stage);
            if sig_flush || stopping {
                let _ = fs::write(FLUSHED_FILE, format!("{up}\n"));
            }
            last_flush = Instant::now();
            if once || stopping {
                break;
            }
        }
        thread::sleep(Duration::from_millis(500));
    }
    if auto_scan {
        let _ = fs::remove_file(PID_FILE);
    }
    Ok(())
}

fn detect_diag_target() -> Option<DiagTarget> {
    let mnt = Path::new("/tmp/mzd-diag-probe");
    for dev in list_removable_fat_sd_devs(Path::new("/dev"), Path::new("/sys/block")) {
        if with_usb_mount(&dev, mnt, false, || {
            Ok(file_exists_regular(&mnt.join("MZD_DRIVE_DIAG")))
        })
        .unwrap_or(false)
        {
            return Some(DiagTarget::UsbDev(dev));
        }
    }
    if file_exists_regular(Path::new("/var/lib/mzd/system/dev-diag-ram"))
        || file_exists_regular(Path::new("/run/mzd-init/dev-diag-ram"))
    {
        return Some(DiagTarget::RamOnly);
    }
    None
}

fn flush_target(target: &DiagTarget, state: &mut FlushState, stage: &Path) -> Result<(), String> {
    let prev_src = Path::new("/mnt/p3-persist/diag-tail/last-shutdown");
    let live_usb = file_exists_regular(Path::new("/run/mzd-init/live-usb-zero-write"));
    match target {
        DiagTarget::ExplicitDir(dir) => state
            .flush_to_root(dir, stage, prev_src, live_usb)
            .map(|_| ()),
        DiagTarget::RamOnly => Ok(()),
        DiagTarget::UsbDev(dev) => {
            let mnt = Path::new("/tmp/mzd-diag-usb");
            with_usb_mount(dev, mnt, true, || {
                state
                    .flush_to_root(mnt, stage, prev_src, live_usb)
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
        let flags = (libc::MS_NOATIME
            | libc::MS_NOSUID
            | libc::MS_NODEV
            | libc::MS_NOEXEC
            | if rw { 0 } else { libc::MS_RDONLY }) as libc::c_ulong;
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
        // SAFETY: Unmount transient diag mountpoint before releasing lock.
        unsafe { libc::umount2(cm.as_ptr(), libc::MNT_DETACH) };
    }
    // SAFETY: Unlock descriptor before drop.
    unsafe { libc::flock(lk.as_raw_fd(), libc::LOCK_UN) };
    res
}
