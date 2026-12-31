// SPDX-License-Identifier: GPL-3.0-or-later
//! Symlink-safe PID-file signaling, flight-recorder tmpfs dump, `drive-diag.sh` flush sync, and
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
const SHUTDOWN_TAIL_CPRXD_LOG_CAP: usize = 44 * 1024;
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
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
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

/// Atomically stage a bounded (`<= 256 KiB` total, strictly zero secrets, `O_NOFOLLOW`-guarded)
/// post-ACC-OFF shutdown diagnostic tail into `<persist_root>/diag-tail/last-shutdown/`.
///
/// Commits staged files + temp directory via `commit_non_symlink_dir(&tmp_dir)` BEFORE the atomic
/// directory swap; the caller's immediately following `quiesce_p3_persist_ro_for_powerdown()`
/// commits the renamed directory entry and remounts `/mnt/p3-persist` RO in one final barrier.
#[cfg(any(target_os = "linux", test))]
pub(crate) fn stage_shutdown_diag_tail_into(
    persist_root: &Path,
    log_dir: &Path,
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
            ("cprxd.log", SHUTDOWN_TAIL_CPRXD_LOG_CAP),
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
            meta_txt.truncate(SHUTDOWN_TAIL_META_CAP);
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
        std::fs::create_dir_all(&persist).unwrap();
        std::fs::create_dir_all(&logs).unwrap();

        // Oversized inputs (~300 KiB combined, each exceeding its individual cap) must hard-cap
        // total staged output <= 256 KiB and keep the trailing (most recent) shutdown lines!
        let mut big_mzdd = "EARLY_MZDD_LINE\n".repeat(4_500);
        big_mzdd.push_str("FINAL_MZDD_ACC_OFF_TAIL\n");
        let mut big_guest = "EARLY_GUEST_LINE\n".repeat(3_500);
        big_guest.push_str("FINAL_GUEST_ACK_TAIL\n");
        let mut big_cprxd = "EARLY_CPRXD_LINE\n".repeat(3_500);
        big_cprxd.push_str("FINAL_CPRXD_DISCONNECT_TAIL\n");
        let mut big_dmesg = "EARLY_DMESG_LINE\n".repeat(3_500);
        big_dmesg.push_str("FINAL_DMESG_USB_DISCONNECT_TAIL\n");
        std::fs::write(logs.join("mzdd.log"), &big_mzdd).unwrap();
        std::fs::write(logs.join("mzd-guest.log"), &big_guest).unwrap();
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
        let secret = base.join("secret.txt");
        std::fs::create_dir_all(&real_persist).unwrap();
        std::fs::create_dir_all(&logs).unwrap();
        std::fs::write(&secret, b"SUPER_SECRET_KEY").unwrap();
        std::os::unix::fs::symlink(&real_persist, &sym_persist).unwrap();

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
            &flight,
            100,
            Some(mzd_protocol::ShutdownReason::AccOff),
            false,
            None,
        )
        .is_err());

        // Symlinked source `/tmp/mzdd.log` pointing to secret must NEVER be copied!
        std::os::unix::fs::symlink(&secret, logs.join("mzdd.log")).unwrap();
        std::fs::write(logs.join("cprxd.log"), b"clean_cprxd_line\n").unwrap();
        stage_shutdown_diag_tail_into(
            &real_persist,
            &logs,
            &flight,
            200,
            Some(mzd_protocol::ShutdownReason::AccOff),
            false,
            None,
        )
        .unwrap();
        let out = real_persist.join(P4_LAST_SHUTDOWN_DIR_REL);
        assert!(!out.join("mzdd.log").exists());
        assert_eq!(
            std::fs::read_to_string(out.join("cprxd.log")).unwrap(),
            "clean_cprxd_line\n"
        );

        // Symlinked `last-shutdown` destination must fail closed without touching target.
        let decoy = base.join("decoy");
        std::fs::create_dir_all(&decoy).unwrap();
        std::fs::remove_dir_all(&out).unwrap();
        std::os::unix::fs::symlink(&decoy, &out).unwrap();
        assert!(stage_shutdown_diag_tail_into(
            &real_persist,
            &logs,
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

    struct FsStageOps {
        persist: std::path::PathBuf,
        logs: std::path::PathBuf,
    }

    impl crate::teardown::PowerTeardownOps for FsStageOps {
        fn stop_hostapd(&mut self) -> Option<libc::pid_t> {
            None
        }
        fn bring_wlan0_down(&mut self) -> Result<bool, String> {
            Ok(false)
        }
        fn recover_wifi_ap_async(
            &mut self,
            _: Option<libc::pid_t>,
            _: std::sync::Arc<std::sync::atomic::AtomicU64>,
            _: u64,
        ) -> bool {
            false
        }
        fn has_drive_diag_pid(&mut self) -> bool {
            false
        }
        fn dump_flight_recorder(&mut self, _: &mzdd_core::flight::FlightRecorder) -> bool {
            true
        }
        fn signal_drive_diag_quiesce(&mut self) -> Option<libc::pid_t> {
            None
        }
        fn drive_diag_flushed(&mut self, _: libc::pid_t) -> bool {
            true
        }
        fn stage_p4_shutdown_tail(
            &mut self,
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
            stage_shutdown_diag_tail_into(
                &self.persist,
                &self.logs,
                flight,
                now_ms,
                reason,
                guest_acked,
                Some(b"NEW_BOOT_DMESG\n"),
            )
            .is_ok()
        }
        fn quiesce_p3_persist_ro(&mut self) -> bool {
            true
        }
        fn resume_p3_persist_rw(&mut self) -> bool {
            true
        }
    }

    #[test]
    fn idle_prewake_powerdown_preserves_prior_real_drive_last_shutdown_on_disk() {
        let base = mk_temp_dir("preserve-prev");
        let persist = base.join("p3-persist");
        let logs = base.join("tmp-logs");
        std::fs::create_dir_all(&persist).unwrap();
        std::fs::create_dir_all(&logs).unwrap();

        // 1. Seed a real drive's ACC-OFF PowerHold shutdown tail (with dmesg + Home Wi-Fi sync).
        std::fs::write(
            logs.join("mzdd.log"),
            b"POWERHOLD_HOME_WIFI_SYNC_COMPLETE\n",
        )
        .unwrap();
        let mut drive_flight = mzdd_core::flight::FlightRecorder::default();
        drive_flight.record(600_000, "power", "real_drive_acc_off");
        stage_shutdown_diag_tail_into(
            &persist,
            &logs,
            &drive_flight,
            600_100,
            Some(mzd_protocol::ShutdownReason::AccOff),
            true,
            Some(b"REAL_DRIVE_DMESG_WLCORE_LOCKUP\n"),
        )
        .expect("stage real drive tail");

        // 2. Subsequent idle Door-Open Stealth Pre-Wake (`acc_ever_on == false`) shuts down
        //    through `PowerTeardownController`: MUST NOT overwrite the real drive's tail on disk.
        std::fs::write(logs.join("mzdd.log"), b"IDLE_PREWAKE_ONLY\n").unwrap();
        let mut prewake_flight = mzdd_core::flight::FlightRecorder::default();
        prewake_flight.record(45_000, "power", "prewake_timeout");
        let mut ctrl = crate::teardown::PowerTeardownController::with_ops(FsStageOps {
            persist: persist.clone(),
            logs: logs.clone(),
        });
        ctrl.stage_p4_shutdown_tail_for_powerdown(
            false,
            false,
            &mut prewake_flight,
            45_050,
            Some(mzd_protocol::ShutdownReason::AccOff),
            true,
        );

        let out = persist.join(P4_LAST_SHUTDOWN_DIR_REL);
        assert_eq!(
            std::fs::read_to_string(out.join("dmesg.txt")).unwrap(),
            "REAL_DRIVE_DMESG_WLCORE_LOCKUP\n"
        );
        assert_eq!(
            std::fs::read_to_string(out.join("mzdd.log")).unwrap(),
            "POWERHOLD_HOME_WIFI_SYNC_COMPLETE\n"
        );
        assert!(std::fs::read_to_string(out.join("meta.txt"))
            .unwrap()
            .contains("mono_ms=600100\n"));

        // 3. Once a subsequent real drive turns ACC ON (`acc_ever_on == true`), staging replaces it.
        std::fs::write(logs.join("mzdd.log"), b"SECOND_REAL_DRIVE_LOG\n").unwrap();
        ctrl.stage_p4_shutdown_tail_for_powerdown(
            false,
            true,
            &mut prewake_flight,
            120_000,
            Some(mzd_protocol::ShutdownReason::AccOff),
            true,
        );
        assert_eq!(
            std::fs::read_to_string(out.join("dmesg.txt")).unwrap(),
            "NEW_BOOT_DMESG\n"
        );
        assert_eq!(
            std::fs::read_to_string(out.join("mzdd.log")).unwrap(),
            "SECOND_REAL_DRIVE_LOG\n"
        );
        let _ = std::fs::remove_dir_all(&base);
    }
}
