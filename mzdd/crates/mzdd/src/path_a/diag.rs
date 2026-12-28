// SPDX-License-Identifier: GPL-3.0-or-later
//! Symlink-safe PID-file signaling, flight-recorder tmpfs dump, and `drive-diag.sh` flush sync.

use std::io::Read;
use std::path::Path;
use std::time::{Duration, Instant};

pub(crate) const DRIVE_DIAG_PID_PATH: &str = "/run/mzd-init/drive-diag.pid";
pub(crate) const DRIVE_DIAG_FLUSHED_PATH: &str = "/run/mzd-init/drive-diag-flushed";
pub(crate) const FLIGHT_RECORDER_TMP_PATH: &str = "/tmp/mzdd-flight-recorder.txt";
pub(crate) const DRIVE_DIAG_FLUSH_WAIT_MS: u64 = 800;

pub(crate) fn wait_pid_gone(pid: libc::pid_t, timeout_ms: u64) {
    let deadline = Instant::now() + Duration::from_millis(timeout_ms);
    loop {
        let rc = unsafe { libc::kill(pid, 0) };
        if rc != 0 && std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH) {
            return;
        }
        if Instant::now() >= deadline {
            return;
        }
        std::thread::sleep(Duration::from_millis(2));
    }
}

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

/// Atomically dump `mzdd`'s 64 KiB Flight Recorder to tmpfs (`path`) before signaling `drive-diag.sh`
/// `SIGTERM` so `drive-diag.sh`'s fast shutdown path captures the complete final flight trace with
/// ZERO Unix-socket IPC deadlock while `mzdd` waits `<= 800 ms`!
pub(crate) fn dump_flight_recorder_to_tmp(
    flight: &mzdd_core::flight::FlightRecorder,
    path: &Path,
) -> bool {
    if let Ok(meta) = std::fs::symlink_metadata(path) {
        if meta.file_type().is_symlink() || !meta.file_type().is_file() {
            return false;
        }
    }
    let Some(parent) = path.parent() else {
        return false;
    };
    if let Ok(pm) = std::fs::symlink_metadata(parent) {
        if pm.file_type().is_symlink() || !pm.file_type().is_dir() {
            return false;
        }
    } else {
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
        let marker_ready = std::fs::symlink_metadata(flushed_path)
            .is_ok_and(|m| !m.file_type().is_symlink() && m.file_type().is_file());
        if marker_ready || is_pid_gone_or_zombie(dpid) {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
}
