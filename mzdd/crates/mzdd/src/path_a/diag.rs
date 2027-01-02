// SPDX-License-Identifier: GPL-3.0-or-later
//! Symlink-safe PID-file signaling, flight-recorder tmpfs dump, `mzd-diag` flush sync, and
//! bounded (`<= 256 KiB`) internal `p4` ACC-OFF shutdown diagnostic tail staging.

#[cfg(any(target_os = "linux", test))]
use std::fmt::Write as _;
#[cfg(any(target_os = "linux", test))]
use std::fs::OpenOptions;
use std::io::Read;
#[cfg(any(target_os = "linux", test))]
use std::io::{Seek, SeekFrom, Write};
#[cfg(any(target_os = "linux", test))]
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::Path;
use std::time::{Duration, Instant};
#[cfg(any(target_os = "linux", test))]
use std::time::{SystemTime, UNIX_EPOCH};

pub(crate) const DRIVE_DIAG_PID_PATH: &str = "/run/mzd-init/drive-diag.pid";
pub(crate) const DRIVE_DIAG_FLUSHED_PATH: &str = "/run/mzd-init/drive-diag-flushed";
pub(crate) const FLIGHT_RECORDER_TMP_PATH: &str = "/tmp/mzdd-flight-recorder.txt";
pub(crate) const DRIVE_DIAG_FLUSH_WAIT_MS: u64 = 800;

#[cfg(any(target_os = "linux", test))]
pub(crate) const P4_DIAG_TAIL_DIR_REL: &str = "diag-tail";
#[cfg(any(target_os = "linux", test))]
pub(crate) const P4_LAST_SHUTDOWN_DIR_REL: &str = "diag-tail/last-shutdown";
#[cfg(any(target_os = "linux", test))]
pub(crate) const SHUTDOWN_TAIL_MAX_TOTAL_BYTES: usize = 256 * 1024;

#[cfg(any(target_os = "linux", test))]
const SHUTDOWN_TAIL_META_CAP: usize = 1_024;
#[cfg(any(target_os = "linux", test))]
const SHUTDOWN_TAIL_FLIGHT_CAP: usize = 64 * 1024;
#[cfg(any(target_os = "linux", test))]
const SHUTDOWN_TAIL_MZDD_LOG_CAP: usize = 60 * 1024;
#[cfg(any(target_os = "linux", test))]
const SHUTDOWN_TAIL_GUEST_LOG_CAP: usize = 48 * 1024;
#[cfg(any(target_os = "linux", test))]
const SHUTDOWN_TAIL_SIDECAR_LOG_CAP: usize = 44 * 1024;
#[cfg(target_os = "linux")]
const SERVICES_D_DIR: &str = "/etc/mzd/services.d";
#[cfg(any(target_os = "linux", test))]
const SHUTDOWN_TAIL_DMESG_CAP: usize = 39 * 1024;
#[cfg(target_os = "linux")]
const LIVE_USB_ZERO_WRITE_MARKER: &str = "/run/mzd-init/live-usb-zero-write";

/// Strictly symlink-safe PID-file reader: accepts ONLY regular non-symlink files (bounded to 32 B)
/// containing a positive PID (`> 1` and `!= own_pid`) so `mzdd` can never signal PID 1, a process
/// group (`<= 0`), itself, or follow an attacker/stale symlink.
pub(crate) fn read_pid_file_safe(path: &Path) -> Option<libc::pid_t> {
    let meta = std::fs::symlink_metadata(path).ok()?;
    if meta.file_type().is_symlink() || !meta.file_type().is_file() {
        return None;
    }
    let mut f = std::fs::File::open(path).ok()?;
    let mut buf = [0u8; 32];
    let n = f.read(&mut buf).ok()?;
    let s = std::str::from_utf8(&buf[..n]).ok()?.trim();
    let pid: libc::pid_t = s.parse().ok()?;
    let own = unsafe { libc::getpid() };
    if pid <= 1 || pid == own {
        return None;
    }
    Some(pid)
}

/// Returns `true` strictly when `path` exists as a regular non-symlink file.
pub(crate) fn is_regular_non_symlink_file(path: &Path) -> bool {
    std::fs::symlink_metadata(path)
        .is_ok_and(|m| !m.file_type().is_symlink() && m.file_type().is_file())
}

fn is_non_symlink_dir(path: &Path) -> bool {
    std::fs::symlink_metadata(path)
        .is_ok_and(|m| !m.file_type().is_symlink() && m.file_type().is_dir())
}

pub(super) fn remove_non_symlink_if_exists(path: &Path) {
    if let Ok(meta) = std::fs::symlink_metadata(path) {
        if !meta.file_type().is_symlink() && !meta.file_type().is_dir() {
            let _ = std::fs::remove_file(path);
        }
    }
}

/// Send `sig` to a daemon identified by a regular non-symlink PID file (`read_pid_file_safe`).
/// Returns `Some(pid)` when `kill(pid, sig)` succeeded, `None` if absent/invalid/already gone.
pub(crate) fn signal_process_from_pidfile(path: &Path, sig: libc::c_int) -> Option<libc::pid_t> {
    let pid = read_pid_file_safe(path)?;
    let rc = unsafe { libc::kill(pid, sig) };
    if rc == 0 {
        Some(pid)
    } else {
        None
    }
}

/// Send `SIGTERM` to a daemon identified by a regular non-symlink PID file (`read_pid_file_safe`).
/// Returns `Some(pid)` when `kill(pid, SIGTERM)` succeeded, `None` if absent/invalid/already gone.
pub(crate) fn stop_process_from_pidfile(path: &Path) -> Option<libc::pid_t> {
    signal_process_from_pidfile(path, libc::SIGTERM)
}

/// Atomically dump `mzdd`'s 64 KiB Flight Recorder to tmpfs (`path`) before signaling `mzd-diag`
/// `SIGTERM` so `mzd-diag`'s fast shutdown path captures the complete final flight trace with
/// ZERO Unix-socket IPC deadlock while `mzdd` waits `<= 800 ms`!
pub(crate) fn dump_flight_recorder_to_tmp(
    flight: &mzdd_core::flight::FlightRecorder,
    path: &Path,
) -> bool {
    if std::fs::symlink_metadata(path)
        .is_ok_and(|meta| meta.file_type().is_symlink() || !meta.file_type().is_file())
    {
        return false;
    }
    let Some(parent) = path.parent() else {
        return false;
    };
    if !is_non_symlink_dir(parent) {
        return false;
    }
    let tmp = parent.join(format!(
        ".{}.tmp.{}",
        path.file_name().and_then(|n| n.to_str()).unwrap_or("fr"),
        std::process::id()
    ));
    let _ = std::fs::remove_file(&tmp);
    if std::fs::write(&tmp, flight.dump_text()).is_err() {
        let _ = std::fs::remove_file(&tmp);
        return false;
    }
    if std::fs::rename(&tmp, path).is_err() {
        let _ = std::fs::remove_file(&tmp);
        return false;
    }
    true
}

/// Returns `true` if `pid` no longer exists (`ESRCH`) OR is already an exited zombie (`Z`/`X`)
/// awaiting PID 1 `/init` periodic reaping (so `wait_drive_diag_flushed` never spins 800 ms on a
/// finished zombie!).
pub(crate) fn is_pid_gone_or_zombie(pid: libc::pid_t) -> bool {
    let rc = unsafe { libc::kill(pid, 0) };
    if rc != 0 && std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH) {
        return true;
    }
    #[cfg(target_os = "linux")]
    {
        if let Ok(stat) = std::fs::read_to_string(format!("/proc/{pid}/stat")) {
            // Format: `<pid> (<comm>) <state> ...` — find last `)` in case `<comm>` contains `)`.
            if let Some(after) = stat.rsplit_once(')').map(|(_, rest)| rest.trim_start()) {
                if matches!(after.as_bytes().first(), Some(b'Z' | b'X' | b'x')) {
                    return true;
                }
            }
        }
    }
    false
}

/// Signal `drive-diag.sh` (`SIGUSR1`) for a fast NON-EXITING USB flush (clears any stale
/// `flushed_path` first so `wait_drive_diag_flushed` waits strictly for the new flush!). Keeps
/// `drive-diag.sh` alive across cancelled ACC-OFF / starter crank-sag so road-trip logging never dies!
pub(crate) fn signal_drive_diag_for_quiesce(
    pid_path: &Path,
    flushed_path: &Path,
) -> Option<libc::pid_t> {
    remove_non_symlink_if_exists(flushed_path);
    signal_process_from_pidfile(pid_path, libc::SIGUSR1)
}

/// Signal `drive-diag.sh` (`SIGTERM`) for an exiting fast USB shutdown flush (pre-reboot).
/// Clears any stale `flushed_path` first. Returns `Some(pid)` if signaled, `None` if absent.
pub(crate) fn signal_drive_diag_for_shutdown(
    pid_path: &Path,
    flushed_path: &Path,
) -> Option<libc::pid_t> {
    remove_non_symlink_if_exists(flushed_path);
    stop_process_from_pidfile(pid_path)
}

/// Wait up to `timeout_ms` for a previously signaled `drive-diag.sh` to complete its fast flush
/// (marked by regular non-symlink `flushed_path` or process exit/zombie). Returns immediately
/// (`0 ms`) when `pid` is `None`.
pub(crate) fn wait_drive_diag_flushed(
    pid: Option<libc::pid_t>,
    flushed_path: &Path,
    timeout_ms: u64,
) -> bool {
    let Some(dpid) = pid else {
        return true;
    };
    let deadline = Instant::now() + Duration::from_millis(timeout_ms);
    loop {
        if is_regular_non_symlink_file(flushed_path) || is_pid_gone_or_zombie(dpid) {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
}

#[cfg(any(target_os = "linux", test))]
fn tail_slice_bounded(bytes: &[u8], cap: usize) -> &[u8] {
    if bytes.len() <= cap {
        return bytes;
    }
    let slice = &bytes[bytes.len() - cap..];
    // Prefer starting cleanly on a newline boundary if one appears near the head of the window.
    if let Some(nl) = slice.iter().take(256).position(|&b| b == b'\n') {
        if nl + 1 < slice.len() {
            return &slice[nl + 1..];
        }
    }
    slice
}

#[cfg(any(target_os = "linux", test))]
fn read_regular_file_tail_safe(path: &Path, max_bytes: usize) -> Option<Vec<u8>> {
    if max_bytes == 0 {
        return None;
    }
    let mut file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK)
        .open(path)
        .ok()?;
    let meta = file.metadata().ok()?;
    if !meta.file_type().is_file() {
        return None;
    }
    let len = meta.len();
    if len == 0 {
        return None;
    }
    let start = len.saturating_sub(max_bytes as u64);
    if start > 0 && file.seek(SeekFrom::Start(start)).is_err() {
        return None;
    }
    let mut buf = Vec::with_capacity((len - start).min(max_bytes as u64) as usize);
    file.take(max_bytes as u64).read_to_end(&mut buf).ok()?;
    if buf.is_empty() {
        return None;
    }
    if start > 0 {
        let clean = tail_slice_bounded(&buf, max_bytes).to_vec();
        return (!clean.is_empty()).then_some(clean);
    }
    Some(buf)
}

#[cfg(any(target_os = "linux", test))]
fn read_kernel_dmesg_tail(max_bytes: usize) -> Option<Vec<u8>> {
    #[cfg(target_os = "linux")]
    {
        if max_bytes == 0 {
            return None;
        }
        const SYSLOG_ACTION_READ_ALL: libc::c_int = 3;
        let mut buf = vec![0u8; max_bytes];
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
        buf.truncate((n as usize).min(max_bytes));
        Some(buf)
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = max_bytes;
        None
    }
}

#[cfg(any(target_os = "linux", test))]
fn write_file_strict_0600(dir: &Path, name: &str, data: &[u8]) -> std::io::Result<()> {
    let dst = dir.join(name);
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .mode(0o600)
        .open(&dst)?;
    file.write_all(data)
}

#[cfg(any(target_os = "linux", test))]
fn commit_non_symlink_dir(dir: &Path) {
    // On Linux (`mmcblk0p4` ext4), commit all staged files + directory metadata in a single
    // `fsync` + `syncfs(2)` transaction (avoids 6+ separate JBD2 commits inside the 250 ms
    // ACC-OFF barrier while guaranteeing ordered durability across atomic rename).
    #[cfg(target_os = "linux")]
    {
        let _ = super::syncfs_dir(dir);
    }
    #[cfg(not(target_os = "linux"))]
    {
        // On non-Linux hosts (`stage_p4_shutdown_tail` is Linux-only), validate non-symlink
        // directory open without invoking macOS APFS container-wide fsync barriers in parallel tests.
        let _ = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC)
            .open(dir);
    }
}

#[cfg(any(target_os = "linux", test))]
fn ensure_non_symlink_dir_0700(path: &Path) -> Result<(), String> {
    match std::fs::symlink_metadata(path) {
        Ok(meta) => {
            if meta.file_type().is_symlink() || !meta.file_type().is_dir() {
                return Err(format!(
                    "refusing symlink or non-directory {}",
                    path.display()
                ));
            }
            Ok(())
        }
        Err(_) => {
            std::fs::create_dir(path).map_err(|e| format!("create {}: {e}", path.display()))?;
            let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700));
            Ok(())
        }
    }
}

#[cfg(any(target_os = "linux", test))]
fn remove_stale_non_symlink_dir(path: &Path) -> Result<(), String> {
    let Ok(meta) = std::fs::symlink_metadata(path) else {
        return Ok(());
    };
    if meta.file_type().is_symlink() || !meta.file_type().is_dir() {
        return Err(format!(
            "refusing symlink or non-directory {}",
            path.display()
        ));
    }
    std::fs::remove_dir_all(path).map_err(|e| format!("clean {}: {e}", path.display()))
}

#[cfg(any(target_os = "linux", test))]
fn swap_shutdown_tail_dir_atomic(
    diag_dir: &Path,
    tmp_dir: &Path,
    final_dir: &Path,
) -> Result<(), String> {
    let old_dir = diag_dir.join(".last-shutdown.old");
    remove_stale_non_symlink_dir(&old_dir)?;
    let had_final = match std::fs::symlink_metadata(final_dir) {
        Ok(meta) => {
            if meta.file_type().is_symlink() || !meta.file_type().is_dir() {
                return Err(format!(
                    "refusing symlink or non-directory {}",
                    final_dir.display()
                ));
            }
            true
        }
        Err(_) => false,
    };
    if had_final {
        std::fs::rename(final_dir, &old_dir)
            .map_err(|e| format!("rotate previous {}: {e}", final_dir.display()))?;
    }
    if let Err(e) = std::fs::rename(tmp_dir, final_dir) {
        if had_final {
            let _ = std::fs::rename(&old_dir, final_dir);
        }
        return Err(format!("publish {}: {e}", final_dir.display()));
    }
    if had_final {
        let _ = std::fs::remove_dir_all(&old_dir);
    }
    Ok(())
}

#[cfg(any(target_os = "linux", test))]
fn format_shutdown_reason(reason: Option<mzd_protocol::ShutdownReason>) -> &'static str {
    match reason {
        Some(mzd_protocol::ShutdownReason::AccOff) => "acc_off",
        Some(mzd_protocol::ShutdownReason::LowVoltage) => "low_voltage",
        Some(mzd_protocol::ShutdownReason::Thermal) => "thermal",
        Some(mzd_protocol::ShutdownReason::User) => "user",
        None => "unknown",
    }
}

#[cfg(any(target_os = "linux", test))]
const MAX_SIDECAR_MANIFESTS: usize = 32;
#[cfg(any(target_os = "linux", test))]
const MAX_SIDECAR_LOGS: usize = 16;

#[cfg(any(target_os = "linux", test))]
fn parse_service_tmp_log_name(toml_text: &str) -> Option<String> {
    const RESERVED: &[&str] = &[
        "meta.txt",
        "mzdd-flight-recorder.txt",
        "mzdd.log",
        "mzd-guest.log",
        "dmesg.txt",
    ];
    let text = toml_text.strip_prefix('\u{feff}').unwrap_or(toml_text);
    let mut in_service = false;
    for raw_line in text.lines() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if line.starts_with('[') {
            let header = line.split('#').next().unwrap_or("").trim();
            in_service = !header.starts_with("[[")
                && header
                    .strip_prefix('[')
                    .and_then(|s| s.strip_suffix(']'))
                    .is_some_and(|inner| inner.trim() == "service");
            continue;
        }
        if !in_service {
            continue;
        }
        let Some((key, rest)) = line.split_once('=') else {
            continue;
        };
        if key.trim() != "log_file" {
            continue;
        }
        let val_raw = rest.trim();
        if val_raw.starts_with("\"\"\"") || val_raw.starts_with("'''") {
            continue;
        }
        let quote = match val_raw.as_bytes().first() {
            Some(b'"') => '"',
            Some(b'\'') => '\'',
            _ => continue,
        };
        let Some(end_idx) = val_raw[1..].find(quote) else {
            continue;
        };
        let trailing = val_raw[2 + end_idx..].trim();
        if !trailing.is_empty() && !trailing.starts_with('#') {
            continue;
        }
        let log_path = &val_raw[1..1 + end_idx];
        let Some(name) = log_path.strip_prefix("/tmp/") else {
            continue;
        };
        if name.is_empty()
            || name.len() > 64
            || name.starts_with('.')
            || name.contains("..")
            || !name
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
            || RESERVED.contains(&name)
        {
            continue;
        }
        return Some(name.to_owned());
    }
    None
}

/// Discover safe sidecar log filenames (`/tmp/<name>`) declaratively from
/// `<services_dir>/*.toml` (`O_NOFOLLOW | O_NONBLOCK`, bounded to 64 KiB, strictly `libc`-only)
/// so Layer 1 captures sidecar shutdown tails (`cprxd.log`, `aarxd.log`, etc.) with zero
/// hardcoded service names and zero FIFO block risk inside the 410 ms ACC-OFF window.
#[cfg(any(target_os = "linux", test))]
fn discover_sidecar_log_names(services_dir: &Path) -> Vec<String> {
    if !is_non_symlink_dir(services_dir) {
        return Vec::new();
    }
    let Ok(rd) = std::fs::read_dir(services_dir) else {
        return Vec::new();
    };
    let mut files: Vec<std::path::PathBuf> = rd
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().and_then(|e| e.to_str()) == Some("toml"))
        .collect();
    files.sort();
    let mut out = Vec::new();
    for p in files.into_iter().take(MAX_SIDECAR_MANIFESTS) {
        if out.len() >= MAX_SIDECAR_LOGS {
            break;
        }
        let Ok(f) = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK)
            .open(&p)
        else {
            continue;
        };
        if !f.metadata().is_ok_and(|m| m.file_type().is_file()) {
            continue;
        }
        let mut buf = Vec::new();
        if f.take(64 * 1024).read_to_end(&mut buf).is_err() {
            continue;
        }
        let Ok(text) = std::str::from_utf8(&buf) else {
            continue;
        };
        if let Some(name) = parse_service_tmp_log_name(text) {
            if !out.contains(&name) {
                out.push(name);
            }
        }
    }
    out
}

/// Atomically stage a bounded (`<= 256 KiB` total, strictly zero secrets, `O_NOFOLLOW`-guarded)
/// post-ACC-OFF shutdown diagnostic tail into `<persist_root>/diag-tail/last-shutdown/`.
///
/// Commits staged files + temp directory via `commit_non_symlink_dir(&tmp_dir)` BEFORE the atomic
/// directory swap; the caller's immediately following `quiesce_p3_persist_ro_for_powerdown()`
/// commits the renamed directory entry and remounts `/mnt/p3-persist` RO in one final barrier.
#[cfg(any(target_os = "linux", test))]
#[allow(clippy::too_many_arguments)]
pub(crate) fn stage_shutdown_diag_tail_into(
    persist_root: &Path,
    log_dir: &Path,
    services_dir: &Path,
    flight: &mzdd_core::flight::FlightRecorder,
    now_ms: u64,
    reason: Option<mzd_protocol::ShutdownReason>,
    guest_acked: bool,
    dmesg_override: Option<&[u8]>,
) -> Result<usize, String> {
    let root_meta = std::fs::symlink_metadata(persist_root)
        .map_err(|e| format!("stat {}: {e}", persist_root.display()))?;
    if root_meta.file_type().is_symlink() || !root_meta.file_type().is_dir() {
        return Err(format!(
            "refusing symlink or non-directory {}",
            persist_root.display()
        ));
    }
    let diag_dir = persist_root.join(P4_DIAG_TAIL_DIR_REL);
    ensure_non_symlink_dir_0700(&diag_dir)?;
    let tmp_dir = diag_dir.join(".last-shutdown.tmp");
    remove_stale_non_symlink_dir(&tmp_dir)?;
    std::fs::create_dir(&tmp_dir).map_err(|e| format!("create {}: {e}", tmp_dir.display()))?;
    let _ = std::fs::set_permissions(&tmp_dir, std::fs::Permissions::from_mode(0o700));

    let res = (|| -> Result<usize, String> {
        let mut remaining = SHUTDOWN_TAIL_MAX_TOTAL_BYTES.saturating_sub(SHUTDOWN_TAIL_META_CAP);
        let mut payload_bytes = 0usize;
        let mut summary = String::new();

        let flight_text = flight.dump_text();
        let reason_str = format_shutdown_reason(reason);
        let flight_cap = SHUTDOWN_TAIL_FLIGHT_CAP.min(remaining);
        let flight_slice = tail_slice_bounded(flight_text.as_bytes(), flight_cap);
        if !flight_slice.is_empty() {
            write_file_strict_0600(&tmp_dir, "mzdd-flight-recorder.txt", flight_slice)
                .map_err(|e| format!("write mzdd-flight-recorder.txt: {e}"))?;
            remaining = remaining.saturating_sub(flight_slice.len());
            payload_bytes += flight_slice.len();
            let _ = writeln!(summary, "mzdd-flight-recorder.txt={}", flight_slice.len());
        }

        let log_specs = [
            ("mzdd.log", SHUTDOWN_TAIL_MZDD_LOG_CAP),
            ("mzd-guest.log", SHUTDOWN_TAIL_GUEST_LOG_CAP),
        ];
        for (name, cap) in log_specs {
            let allow = cap.min(remaining);
            if let Some(bytes) = read_regular_file_tail_safe(&log_dir.join(name), allow) {
                write_file_strict_0600(&tmp_dir, name, &bytes)
                    .map_err(|e| format!("write {name}: {e}"))?;
                remaining = remaining.saturating_sub(bytes.len());
                payload_bytes += bytes.len();
                let _ = writeln!(summary, "{name}={}", bytes.len());
            }
        }

        let sidecar_logs: Vec<String> = discover_sidecar_log_names(services_dir)
            .into_iter()
            .filter(|name| {
                std::fs::symlink_metadata(log_dir.join(name)).is_ok_and(|m| {
                    !m.file_type().is_symlink() && m.file_type().is_file() && m.len() > 0
                })
            })
            .collect();
        let mut sidecar_budget = SHUTDOWN_TAIL_SIDECAR_LOG_CAP.min(remaining);
        for (idx, name) in sidecar_logs.iter().enumerate() {
            let left = sidecar_logs.len() - idx;
            let allow = (sidecar_budget / left).min(remaining);
            if let Some(bytes) = read_regular_file_tail_safe(&log_dir.join(name), allow) {
                write_file_strict_0600(&tmp_dir, name, &bytes)
                    .map_err(|e| format!("write {name}: {e}"))?;
                sidecar_budget = sidecar_budget.saturating_sub(bytes.len());
                remaining = remaining.saturating_sub(bytes.len());
                payload_bytes += bytes.len();
                let _ = writeln!(summary, "{name}={}", bytes.len());
            }
        }

        let dmesg_allow = SHUTDOWN_TAIL_DMESG_CAP.min(remaining);
        let dmesg_buf = match dmesg_override {
            Some(raw) => Some(tail_slice_bounded(raw, dmesg_allow).to_vec()),
            None => read_kernel_dmesg_tail(dmesg_allow),
        };
        if let Some(bytes) = dmesg_buf.filter(|b| !b.is_empty()) {
            write_file_strict_0600(&tmp_dir, "dmesg.txt", &bytes)
                .map_err(|e| format!("write dmesg.txt: {e}"))?;
            payload_bytes += bytes.len();
            let _ = writeln!(summary, "dmesg.txt={}", bytes.len());
        }

        let epoch_s = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let mut meta_txt = format!(
            "schema=1\nepoch_s={epoch_s}\nmono_ms={now_ms}\nreason={reason_str}\nguest_acked={guest_acked}\npayload_bytes={payload_bytes}\n{summary}"
        );
        if meta_txt.len() > SHUTDOWN_TAIL_META_CAP {
            let mut cut = SHUTDOWN_TAIL_META_CAP;
            while cut > 0 && !meta_txt.is_char_boundary(cut) {
                cut -= 1;
            }
            meta_txt.truncate(cut);
        }
        write_file_strict_0600(&tmp_dir, "meta.txt", meta_txt.as_bytes())
            .map_err(|e| format!("write meta.txt: {e}"))?;
        let total_bytes = payload_bytes + meta_txt.len();
        commit_non_symlink_dir(&tmp_dir);

        let final_dir = diag_dir.join("last-shutdown");
        swap_shutdown_tail_dir_atomic(&diag_dir, &tmp_dir, &final_dir)?;
        Ok(total_bytes)
    })();

    if res.is_err() {
        let _ = std::fs::remove_dir_all(&tmp_dir);
    }
    res
}

/// Production ACC-OFF shutdown tail stager targeting `/mnt/p3-persist/diag-tail/last-shutdown/`.
/// Skips immediately with ZERO writes in RAM-only Live-USB Try mode (`live_usb == true` or
/// `live-usb-zero-write` marker), during idle Door-Open Stealth Pre-Wake (`!acc_ever_on`, so a
/// prior real drive's `last-shutdown` tail is preserved), or when `/mnt/p3-persist` is not mounted
/// RW ext4.
pub(crate) fn stage_p4_shutdown_tail(
    live_usb: bool,
    acc_ever_on: bool,
    flight: &mzdd_core::flight::FlightRecorder,
    now_ms: u64,
    reason: Option<mzd_protocol::ShutdownReason>,
    guest_acked: bool,
) -> bool {
    if live_usb || !acc_ever_on {
        return false;
    }
    #[cfg(target_os = "linux")]
    {
        if Path::new(LIVE_USB_ZERO_WRITE_MARKER).exists() || !super::is_p3_persist_mounted_rw() {
            return false;
        }
        match stage_shutdown_diag_tail_into(
            Path::new(super::PATH_A_PERSIST_MNT),
            Path::new("/tmp"),
            Path::new(SERVICES_D_DIR),
            flight,
            now_ms,
            reason,
            guest_acked,
            None,
        ) {
            Ok(bytes) => {
                eprintln!(
                    "mzdd: ACC-OFF staged p4 shutdown diagnostic tail ({bytes} B) in {}/{}",
                    super::PATH_A_PERSIST_MNT,
                    P4_LAST_SHUTDOWN_DIR_REL
                );
                true
            }
            Err(e) => {
                eprintln!("mzdd: WARNING: ACC-OFF p4 shutdown diagnostic tail skipped: {e}");
                false
            }
        }
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (flight, now_ms, reason, guest_acked);
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mk_temp_dir(tag: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "mzdd-p4-tail-{tag}-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn shutdown_tail_enforces_256kib_cap_preserves_log_tails_and_swaps_atomically() {
        let base = mk_temp_dir("cap");
        let persist = base.join("p3-persist");
        let logs = base.join("tmp-logs");
        let services = base.join("services.d");
        std::fs::create_dir_all(&persist).unwrap();
        std::fs::create_dir_all(&logs).unwrap();
        std::fs::create_dir_all(&services).unwrap();

        // Declaratively discover multiple sidecar logs (e.g. aarxd.log + cprxd.log) while ignoring
        // unsafe or non-/tmp paths and sharing the bounded 44 KiB sidecar budget.
        std::fs::write(
            services.join("aarxd.toml"),
            "[service]\nname = \"aarxd\"\nexec = \"/usr/bin/aarxd\"\nlog_file = \"/tmp/aarxd.log\"\n",
        )
        .unwrap();
        std::fs::write(
            services.join("cprxd.toml"),
            "[service]\nname = \"cprxd\"\nexec = \"/usr/bin/cprxd\"\nlog_file = \"/tmp/cprxd.log\"\n",
        )
        .unwrap();
        std::fs::write(
            services.join("escape.toml"),
            "[service]\nname = \"escape\"\nexec = \"/usr/bin/x\"\nlog_file = \"/etc/shadow\"\n",
        )
        .unwrap();

        // Oversized inputs (~340 KiB combined, each exceeding its individual cap) must hard-cap
        // total staged output <= 256 KiB and keep the trailing (most recent) shutdown lines!
        let mut big_mzdd = "EARLY_MZDD_LINE\n".repeat(4_500);
        big_mzdd.push_str("FINAL_MZDD_ACC_OFF_TAIL\n");
        let mut big_guest = "EARLY_GUEST_LINE\n".repeat(3_500);
        big_guest.push_str("FINAL_GUEST_ACK_TAIL\n");
        let mut big_aarxd = "EARLY_AARXD_LINE\n".repeat(2_000);
        big_aarxd.push_str("FINAL_AARXD_DISCONNECT_TAIL\n");
        let mut big_cprxd = "EARLY_CPRXD_LINE\n".repeat(3_500);
        big_cprxd.push_str("FINAL_CPRXD_DISCONNECT_TAIL\n");
        let mut big_dmesg = "EARLY_DMESG_LINE\n".repeat(3_500);
        big_dmesg.push_str("FINAL_DMESG_USB_DISCONNECT_TAIL\n");
        std::fs::write(logs.join("mzdd.log"), &big_mzdd).unwrap();
        std::fs::write(logs.join("mzd-guest.log"), &big_guest).unwrap();
        std::fs::write(logs.join("aarxd.log"), &big_aarxd).unwrap();
        std::fs::write(logs.join("cprxd.log"), &big_cprxd).unwrap();
        std::fs::write(logs.join("wifi-psk"), "TOP_SECRET_PSK").unwrap();

        // Include realistic trailing `acc_off_*` quiesce entries after a `LowVoltage` trip to prove
        // typed `ShutdownReason::LowVoltage` + `guest_acked=false` is never misclassified as acc_off!
        let mut flight = mzdd_core::flight::FlightRecorder::default();
        flight.record(9_400, "power", "shutdown_requested reason=LowVoltage");
        flight.record(9_500, "power", "acc_off_hostapd_stop pid=Some(412)");
        flight.record(9_600, "power", "acc_off_diag_flush done=false");

        let total = stage_shutdown_diag_tail_into(
            &persist,
            &logs,
            &services,
            &flight,
            9_900,
            Some(mzd_protocol::ShutdownReason::LowVoltage),
            false,
            Some(big_dmesg.as_bytes()),
        )
        .expect("stage shutdown tail");
        assert!(total <= SHUTDOWN_TAIL_MAX_TOTAL_BYTES, "total={total}");

        let out = persist.join(P4_LAST_SHUTDOWN_DIR_REL);
        let mut disk_total = 0usize;
        for name in [
            "meta.txt",
            "mzdd-flight-recorder.txt",
            "mzdd.log",
            "mzd-guest.log",
            "aarxd.log",
            "cprxd.log",
            "dmesg.txt",
        ] {
            let p = out.join(name);
            let meta = std::fs::symlink_metadata(&p).unwrap();
            assert_eq!(meta.permissions().mode() & 0o777, 0o600);
            disk_total += meta.len() as usize;
        }
        assert_eq!(disk_total, total);
        assert!(!out.join("wifi-psk").exists());
        let meta1 = std::fs::read_to_string(out.join("meta.txt")).unwrap();
        assert!(meta1.contains("reason=low_voltage\n"), "meta1={meta1}");
        assert!(meta1.contains("guest_acked=false\n"), "meta1={meta1}");
        assert!(std::fs::read_to_string(out.join("mzdd.log"))
            .unwrap()
            .ends_with("FINAL_MZDD_ACC_OFF_TAIL\n"));
        assert!(std::fs::read_to_string(out.join("mzd-guest.log"))
            .unwrap()
            .ends_with("FINAL_GUEST_ACK_TAIL\n"));
        assert!(std::fs::read_to_string(out.join("aarxd.log"))
            .unwrap()
            .ends_with("FINAL_AARXD_DISCONNECT_TAIL\n"));
        assert!(std::fs::read_to_string(out.join("cprxd.log"))
            .unwrap()
            .ends_with("FINAL_CPRXD_DISCONNECT_TAIL\n"));
        assert!(std::fs::read_to_string(out.join("dmesg.txt"))
            .unwrap()
            .ends_with("FINAL_DMESG_USB_DISCONNECT_TAIL\n"));

        // Second shutdown atomically replaces previous dir with AccOff + guest_acked=true and zero
        // leftover tmp/old dirs.
        let total2 = stage_shutdown_diag_tail_into(
            &persist,
            &logs,
            &services,
            &flight,
            12_345,
            Some(mzd_protocol::ShutdownReason::AccOff),
            true,
            Some(b"boot2_dmesg\n"),
        )
        .expect("second stage");
        assert!(total2 <= SHUTDOWN_TAIL_MAX_TOTAL_BYTES);
        let meta2 = std::fs::read_to_string(out.join("meta.txt")).unwrap();
        assert!(meta2.contains("reason=acc_off\n"), "meta2={meta2}");
        assert!(meta2.contains("guest_acked=true\n"), "meta2={meta2}");
        assert_eq!(
            format_shutdown_reason(Some(mzd_protocol::ShutdownReason::Thermal)),
            "thermal"
        );
        assert_eq!(
            format_shutdown_reason(Some(mzd_protocol::ShutdownReason::User)),
            "user"
        );
        assert_eq!(format_shutdown_reason(None), "unknown");
        assert_eq!(
            std::fs::read_to_string(out.join("dmesg.txt")).unwrap(),
            "boot2_dmesg\n"
        );
        assert!(!persist.join("diag-tail/.last-shutdown.tmp").exists());
        assert!(!persist.join("diag-tail/.last-shutdown.old").exists());
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn shutdown_tail_rejects_symlinks_fail_closed_on_dest_and_log_sources() {
        let base = mk_temp_dir("sym");
        let real_persist = base.join("real-persist");
        let sym_persist = base.join("sym-persist");
        let logs = base.join("logs");
        let services = base.join("services.d");
        let secret = base.join("secret.txt");
        std::fs::create_dir_all(&real_persist).unwrap();
        std::fs::create_dir_all(&logs).unwrap();
        std::fs::create_dir_all(&services).unwrap();
        std::fs::write(&secret, b"SUPER_SECRET_KEY").unwrap();
        std::os::unix::fs::symlink(&real_persist, &sym_persist).unwrap();
        std::fs::write(
            services.join("sidecar.toml"),
            "[service]\nname = \"sidecar\"\nexec = \"/usr/bin/sidecar\"\nlog_file = \"/tmp/sidecar.log\"\n",
        )
        .unwrap();
        // Symlinked services.d/*.toml must be ignored fail-closed.
        let evil_toml = base.join("evil.toml");
        std::fs::write(
            &evil_toml,
            "[service]\nname = \"evil\"\nexec = \"/usr/bin/evil\"\nlog_file = \"/tmp/evil.log\"\n",
        )
        .unwrap();
        std::os::unix::fs::symlink(&evil_toml, services.join("evil.toml")).unwrap();
        std::fs::write(logs.join("evil.log"), b"must_not_copy\n").unwrap();

        let flight = mzdd_core::flight::FlightRecorder::default();
        assert!(!stage_p4_shutdown_tail(
            true,
            true,
            &flight,
            50,
            Some(mzd_protocol::ShutdownReason::AccOff),
            true
        ));
        assert!(!stage_p4_shutdown_tail(
            false,
            false,
            &flight,
            55,
            Some(mzd_protocol::ShutdownReason::AccOff),
            true
        ));
        assert!(stage_shutdown_diag_tail_into(
            &sym_persist,
            &logs,
            &services,
            &flight,
            100,
            Some(mzd_protocol::ShutdownReason::AccOff),
            false,
            None,
        )
        .is_err());

        // Symlinked source `/tmp/mzdd.log` pointing to secret must NEVER be copied!
        std::os::unix::fs::symlink(&secret, logs.join("mzdd.log")).unwrap();
        std::fs::write(logs.join("sidecar.log"), b"clean_sidecar_line\n").unwrap();
        stage_shutdown_diag_tail_into(
            &real_persist,
            &logs,
            &services,
            &flight,
            200,
            Some(mzd_protocol::ShutdownReason::AccOff),
            false,
            None,
        )
        .unwrap();
        let out = real_persist.join(P4_LAST_SHUTDOWN_DIR_REL);
        assert!(!out.join("mzdd.log").exists());
        assert!(!out.join("evil.log").exists());
        assert_eq!(
            std::fs::read_to_string(out.join("sidecar.log")).unwrap(),
            "clean_sidecar_line\n"
        );

        // Symlinked `last-shutdown` destination must fail closed without touching target.
        let decoy = base.join("decoy");
        std::fs::create_dir_all(&decoy).unwrap();
        std::fs::remove_dir_all(&out).unwrap();
        std::os::unix::fs::symlink(&decoy, &out).unwrap();
        assert!(stage_shutdown_diag_tail_into(
            &real_persist,
            &logs,
            &services,
            &flight,
            300,
            Some(mzd_protocol::ShutdownReason::AccOff),
            false,
            None,
        )
        .is_err());
        assert!(std::fs::read_dir(&decoy).unwrap().next().is_none());
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn sidecar_log_parser_and_discovery_handle_toml_edges_fifos_and_missing_log_budget() {
        // Trimmed `[ service ]`, UTF-8 BOM, inline comment, and single-quoted TOML literal.
        assert_eq!(
            parse_service_tmp_log_name(
                "\u{feff}[ service ] # hdr\nlog_file = '/tmp/aarxd_01.log' # trailing\n"
            ),
            Some("aarxd_01.log".to_owned())
        );
        // Reject array-of-tables, triple-quoted strings, trailing garbage, non-ASCII, and > 64 B.
        for bad in [
            "[[service]]\nlog_file = \"/tmp/a.log\"\n",
            "[service]\nlog_file = \"\"\"/tmp/a.log\"\"\"\n",
            "[service]\nlog_file = '''/tmp/a.log'''\n",
            "[service]\nlog_file = \"/tmp/a.log\" trailing\n",
            "[service]\nlog_file = \"/tmp/café.log\"\n",
            "[service]\nlog_file = \"/tmp/space name.log\"\n",
            &format!("[service]\nlog_file = \"/tmp/{}.log\"\n", "a".repeat(62)),
            "[service]\nlog_file = \"/tmp/mzdd.log\"\n",
            "[service]\nlog_file = \"/tmp/.hidden.log\"\n",
        ] {
            assert_eq!(
                parse_service_tmp_log_name(bad),
                None,
                "expected rejection for:\n{bad}"
            );
        }

        // FIFOs in services.d or log_dir must NEVER hang O_NONBLOCK reads, and an absent later
        // sidecar log must NOT shrink an earlier present sidecar log's 44 KiB budget!
        let base = mk_temp_dir("fifo-budget");
        let persist = base.join("p3-persist");
        let logs = base.join("logs");
        let services = base.join("services.d");
        std::fs::create_dir_all(&persist).unwrap();
        std::fs::create_dir_all(&logs).unwrap();
        std::fs::create_dir_all(&services).unwrap();

        let mkfifo = |path: &Path| {
            let cpath = std::ffi::CString::new(path.to_str().unwrap()).unwrap();
            let rc = unsafe { libc::mkfifo(cpath.as_ptr(), 0o600) };
            assert_eq!(rc, 0, "mkfifo failed for {}", path.display());
        };
        mkfifo(&services.join("00-fifo.toml"));
        mkfifo(&logs.join("fifo.log"));
        std::fs::write(
            services.join("01-fifo-log.toml"),
            "[service]\nname = \"fifo\"\nexec = \"/usr/bin/fifo\"\nlog_file = \"/tmp/fifo.log\"\n",
        )
        .unwrap();
        std::fs::write(
            services.join("02-present.toml"),
            "[service]\nname = \"present\"\nexec = \"/usr/bin/p\"\nlog_file = \"/tmp/present.log\"\n",
        )
        .unwrap();
        std::fs::write(
            services.join("03-missing.toml"),
            "[service]\nname = \"missing\"\nexec = \"/usr/bin/m\"\nlog_file = \"/tmp/missing.log\"\n",
        )
        .unwrap();
        let big_present = "P".repeat(SHUTDOWN_TAIL_SIDECAR_LOG_CAP + 4096);
        std::fs::write(logs.join("present.log"), &big_present).unwrap();

        let flight = mzdd_core::flight::FlightRecorder::default();
        stage_shutdown_diag_tail_into(
            &persist,
            &logs,
            &services,
            &flight,
            500,
            Some(mzd_protocol::ShutdownReason::AccOff),
            true,
            None,
        )
        .unwrap();
        let out = persist.join(P4_LAST_SHUTDOWN_DIR_REL);
        assert!(!out.join("fifo.log").exists());
        assert!(!out.join("missing.log").exists());
        assert_eq!(
            std::fs::metadata(out.join("present.log")).unwrap().len() as usize,
            SHUTDOWN_TAIL_SIDECAR_LOG_CAP
        );
        let _ = std::fs::remove_dir_all(&base);
    }
}
