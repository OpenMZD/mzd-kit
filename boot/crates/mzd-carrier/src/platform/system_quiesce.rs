// SPDX-License-Identifier: GPL-3.0-or-later
//! Pre-kexec CPU hotplug offline, CPU 0 affinity pin, and PU-domain client quiesce RAII guards.

use super::{PlatformError, read_bounded_to_string};
use std::fs;
use std::io::{self, Read};
use std::path::{Path, PathBuf};

/// Parse a sysfs CPU directory name (`"cpu1"`, `"cpu2"`, ...) into a secondary CPU ID (`>= 1`).
/// Always returns `None` for `"cpu0"` (boot CPU) and non-numeric entries (`"cpufreq"`, `"cpuidle"`).
pub fn parse_secondary_cpu_id(name: &str) -> Option<u32> {
    let digits = name.strip_prefix("cpu")?;
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let id = digits.parse::<u32>().ok()?;
    (id > 0).then_some(id)
}

/// Discover all secondary CPU `online` sysfs paths (`cpu1/online`, `cpu2/online`, ...) under
/// `cpu_sysfs_dir`, sorted ascending by CPU ID. Never includes `cpu0`.
pub fn discover_secondary_cpu_online_paths(cpu_sysfs_dir: &Path) -> Vec<(u32, PathBuf)> {
    let Ok(entries) = fs::read_dir(cpu_sysfs_dir) else {
        return Vec::new();
    };
    let mut found = Vec::new();
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else {
            continue;
        };
        let Some(cpu_id) = parse_secondary_cpu_id(name_str) else {
            continue;
        };
        let cpu_dir = entry.path();
        let Ok(dir_meta) = fs::symlink_metadata(&cpu_dir) else {
            continue;
        };
        if dir_meta.file_type().is_symlink() || !dir_meta.file_type().is_dir() {
            continue;
        }
        let online_path = cpu_dir.join("online");
        if fs::symlink_metadata(&online_path).is_ok() {
            found.push((cpu_id, online_path));
        }
    }
    found.sort_by_key(|(cpu_id, _)| *cpu_id);
    found
}

/// Read a sysfs `cpu<N>/online` attribute (`"0"` or `"1"`) safely (`O_NOFOLLOW | O_CLOEXEC`).
fn read_sysfs_cpu_online(path: &Path) -> io::Result<bool> {
    use std::os::unix::fs::OpenOptionsExt;

    let file = fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK | libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(path)?;
    let meta = file.metadata()?;
    if !meta.file_type().is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("{} is not a regular file", path.display()),
        ));
    }
    let mut raw = String::new();
    file.take(17).read_to_string(&mut raw)?;
    if raw.len() > 16 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("{} exceeds 16-byte limit", path.display()),
        ));
    }
    match raw.trim() {
        "1" => Ok(true),
        "0" => Ok(false),
        other => Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "unexpected cpu online value {other:?} in {}",
                path.display()
            ),
        )),
    }
}

/// Write `"0\n"` or `"1\n"` to an existing sysfs `cpu<N>/online` attribute (`O_NOFOLLOW | O_CLOEXEC`,
/// never `O_CREAT`).
fn write_sysfs_cpu_online(path: &Path, online: bool) -> io::Result<()> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;

    let mut file = fs::OpenOptions::new()
        .write(true)
        .truncate(true)
        .custom_flags(libc::O_NONBLOCK | libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(path)?;
    let meta = file.metadata()?;
    if !meta.file_type().is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("{} is not a regular file", path.display()),
        ));
    }
    file.write_all(if online { b"1\n" } else { b"0\n" })
}

/// RAII guard that cleanly offlines secondary CPUs (`cpu[1..N]/online <- 0`) before soft-kexec
/// and automatically restores every offlined CPU back online (`1`) in reverse order on drop
/// (e.g., if `SYS_init_module` returns an error and we fall through to stock Mazda Connect).
#[derive(Debug)]
pub struct SecondaryCpuOfflineGuard {
    offlined_paths: Vec<PathBuf>,
}

impl SecondaryCpuOfflineGuard {
    const MAX_RETRIES: usize = 5;
    const RETRY_DELAY_MS: u64 = 20;

    /// Offline all currently-online secondary CPUs under `cpu_sysfs_dir`.
    ///
    /// - CPUs already reading `"0"` are untouched (and not re-onlined on rollback).
    /// - Transient `EBUSY`/`EAGAIN`/`EINTR` writes are retried briefly (up to 5 tries).
    /// - `ENOSYS`/`EOPNOTSUPP` (kernel without hotplug for that CPU) logs a warning and continues.
    /// - Any other error (symlink `ELOOP`, permission denied, readback staying `"1"`) fails closed
    ///   and immediately restores any CPUs already offlined via `Drop`.
    pub fn offline_all(cpu_sysfs_dir: &Path) -> Result<Self, PlatformError> {
        let mut guard = Self {
            offlined_paths: Vec::new(),
        };

        for (cpu_id, online_path) in discover_secondary_cpu_online_paths(cpu_sysfs_dir) {
            let is_online = match read_sysfs_cpu_online(&online_path) {
                Ok(v) => v,
                Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
                Err(e) => {
                    return Err(PlatformError::KexecFailed(format!(
                        "failed reading cpu{cpu_id} online state ({}): {e}",
                        online_path.display()
                    )));
                }
            };
            if !is_online {
                continue;
            }
            guard.offline_single_cpu(cpu_id, &online_path)?;
        }

        Ok(guard)
    }

    fn offline_single_cpu(&mut self, cpu_id: u32, online_path: &Path) -> Result<(), PlatformError> {
        let mut last_err = String::new();
        let mut recorded_for_rollback = false;

        for attempt in 0..Self::MAX_RETRIES {
            match write_sysfs_cpu_online(online_path, false) {
                Ok(()) => {
                    if !recorded_for_rollback {
                        self.offlined_paths.push(online_path.to_path_buf());
                        recorded_for_rollback = true;
                    }
                    match read_sysfs_cpu_online(online_path) {
                        Ok(false) => return Ok(()),
                        Ok(true) => {
                            last_err = format!(
                                "cpu{cpu_id} ({}) remained online after writing 0",
                                online_path.display()
                            );
                        }
                        Err(e) => {
                            last_err = format!(
                                "failed confirming cpu{cpu_id} offline ({}): {e}",
                                online_path.display()
                            );
                        }
                    }
                }
                Err(e)
                    if matches!(
                        e.raw_os_error(),
                        Some(libc::ENOSYS) | Some(libc::EOPNOTSUPP)
                    ) =>
                {
                    eprintln!(
                        "WARN: kexec_load_module: cpu{cpu_id} hotplug offline unsupported ({e}); continuing pinned to CPU0"
                    );
                    return Ok(());
                }
                Err(e)
                    if matches!(
                        e.raw_os_error(),
                        Some(libc::EBUSY) | Some(libc::EAGAIN) | Some(libc::EINTR)
                    ) =>
                {
                    last_err = format!(
                        "transient error offlining cpu{cpu_id} ({}): {e}",
                        online_path.display()
                    );
                }
                Err(e) => {
                    return Err(PlatformError::KexecFailed(format!(
                        "failed to offline cpu{cpu_id} ({}): {e}",
                        online_path.display()
                    )));
                }
            }
            if attempt + 1 < Self::MAX_RETRIES {
                std::thread::sleep(std::time::Duration::from_millis(Self::RETRY_DELAY_MS));
            }
        }

        Err(PlatformError::KexecFailed(last_err))
    }

    pub fn offlined_paths(&self) -> &[PathBuf] {
        &self.offlined_paths
    }
}

impl Drop for SecondaryCpuOfflineGuard {
    fn drop(&mut self) {
        for path in self.offlined_paths.drain(..).rev() {
            let _ = write_sysfs_cpu_online(&path, true);
        }
    }
}

/// Return `true` if a `/proc/<pid>/fd/*` symlink target refers to an i.MX6 PU-domain device
/// (Vivante GPU `/dev/galcore*` or CODA960 VPU `/dev/mxc_vpu*`).
///
/// Never matches display/VIP/watchdog devices (`/dev/fb*`, `/dev/spidev*`, `/dev/cmu_io`, etc.)
/// so `lvds_service` and `vim_app` (`DO_WDI`) continue uninterrupted.
pub fn is_pu_device_path(target: &str) -> bool {
    let clean = target.strip_suffix(" (deleted)").unwrap_or(target);
    clean == "/dev/galcore"
        || clean == "/dev/graphics/galcore"
        || clean == "/dev/mxc_vpu"
        || clean
            .strip_prefix("/dev/galcore")
            .is_some_and(|rest| !rest.is_empty() && rest.bytes().all(|b| b.is_ascii_digit()))
        || clean
            .strip_prefix("/dev/mxc_vpu")
            .is_some_and(|rest| !rest.is_empty() && rest.bytes().all(|b| b.is_ascii_digit()))
}

/// Parse the single-character Linux process state from `/proc/<pid>/stat` (e.g. `'R'`, `'S'`,
/// `'D'`, `'T'`, `'t'`, `'Z'`). Uses the last `')'` so process names containing spaces or
/// parentheses are parsed unambiguously.
pub fn parse_proc_stat_state(raw: &str) -> Option<char> {
    let close_paren = raw.rfind(')')?;
    raw[close_paren + 1..].trim_start().chars().next()
}

/// Read whether every thread of `pid` under `proc_dir` is already stopped (`'T'`/`'t'`) or exited.
/// Returns `Ok(true)` if the process is gone or all threads are stopped, `Ok(false)` if any thread
/// is still runnable/sleeping/in-syscall (`'R'`/`'S'`/`'D'`).
pub fn is_pid_fully_stopped_or_gone(proc_dir: &Path, pid: u32) -> bool {
    let pid_dir = proc_dir.join(pid.to_string());
    if !pid_dir.exists() {
        return true;
    }
    let task_dir = pid_dir.join("task");
    if let Ok(tasks) = fs::read_dir(&task_dir) {
        let mut saw_task = false;
        for entry in tasks.flatten() {
            saw_task = true;
            let stat_path = entry.path().join("stat");
            if let Ok(raw) = read_bounded_to_string(&stat_path, 4096)
                && let Some(st) = parse_proc_stat_state(&raw)
                && !matches!(st, 'T' | 't' | 'Z' | 'X')
            {
                return false;
            }
        }
        if saw_task {
            return true;
        }
    }
    match read_bounded_to_string(&pid_dir.join("stat"), 4096) {
        Ok(raw) => match parse_proc_stat_state(&raw) {
            Some(st) => matches!(st, 'T' | 't' | 'Z' | 'X'),
            None => false,
        },
        Err(e) if e.kind() == io::ErrorKind::NotFound => true,
        Err(_) => false,
    }
}

/// Extract the optional pathname column from a Linux `/proc/<pid>/maps` line
/// (`addr perms offset dev inode    pathname...`), resilient to arbitrary column padding
/// while preserving trailing `" (deleted)"` markers.
fn proc_maps_pathname(line: &str) -> Option<&str> {
    let mut s = line.trim_start();
    for _ in 0..5 {
        let end = s.find(char::is_whitespace)?;
        s = s[end..].trim_start();
    }
    let path = s.trim_end();
    (!path.is_empty()).then_some(path)
}

/// Return `true` if `pid_dir` (`/proc/<pid>`) currently references a PU-domain device via either
/// an open `/proc/<pid>/fd/*` descriptor or a `/proc/<pid>/maps` mapping.
fn pid_dir_holds_pu_device(pid_dir: &Path) -> bool {
    if let Ok(fds) = fs::read_dir(pid_dir.join("fd")) {
        for fd_entry in fds.flatten() {
            if let Ok(target) = fs::read_link(fd_entry.path())
                && let Some(target_str) = target.to_str()
                && is_pu_device_path(target_str)
            {
                return true;
            }
        }
    }
    if let Ok(maps) = read_bounded_to_string(&pid_dir.join("maps"), 256 * 1024) {
        for line in maps.lines() {
            if let Some(pathname) = proc_maps_pathname(line)
                && is_pu_device_path(pathname)
            {
                return true;
            }
        }
    }
    false
}

/// Discover all live userspace PIDs (`pid > 1`, not in `exclude_pids`, not already stopped/zombie)
/// under `proc_dir` holding an open fd or mapping to a PU-domain device (`/dev/galcore*` or `/dev/mxc_vpu*`).
pub fn discover_pu_client_pids(proc_dir: &Path, exclude_pids: &[u32]) -> Vec<u32> {
    let Ok(entries) = fs::read_dir(proc_dir) else {
        return Vec::new();
    };
    let mut pids = Vec::new();
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else {
            continue;
        };
        if name_str.is_empty() || !name_str.bytes().all(|b| b.is_ascii_digit()) {
            continue;
        }
        let Ok(pid) = name_str.parse::<u32>() else {
            continue;
        };
        if pid <= 1 || exclude_pids.contains(&pid) {
            continue;
        }
        // Skip processes already stopped/zombie so we never spuriously SIGCONT them on rollback.
        let pid_dir = entry.path();
        if let Ok(raw_stat) = read_bounded_to_string(&pid_dir.join("stat"), 4096)
            && let Some(st) = parse_proc_stat_state(&raw_stat)
            && matches!(st, 'T' | 't' | 'Z' | 'X')
        {
            continue;
        }
        if pid_dir_holds_pu_device(&pid_dir) {
            pids.push(pid);
        }
    }
    pids.sort_unstable();
    pids
}

/// Signal/sleep abstraction for [`PuClientQuiesceGuard`] (enables deterministic host testing
/// without signaling arbitrary OS processes).
pub trait ProcessQuiesceOps {
    /// Send `SIGSTOP` to `pid`; returns `Ok(true)` if delivered, `Ok(false)` if process exited (`ESRCH`).
    fn sigstop(&mut self, pid: u32) -> io::Result<bool>;
    /// Send `SIGCONT` to `pid` (best-effort rollback).
    fn sigcont(&mut self, pid: u32);
    /// Sleep for `ms` milliseconds.
    fn sleep_ms(&mut self, ms: u64);
}

#[cfg(target_os = "linux")]
pub(crate) struct LinuxProcessQuiesceOps;

#[cfg(target_os = "linux")]
impl ProcessQuiesceOps for LinuxProcessQuiesceOps {
    fn sigstop(&mut self, pid: u32) -> io::Result<bool> {
        let Ok(raw_pid) = libc::pid_t::try_from(pid) else {
            return Ok(false);
        };
        if raw_pid <= 1 {
            return Ok(false);
        }
        let rc = unsafe { libc::kill(raw_pid, libc::SIGSTOP) };
        if rc == 0 {
            return Ok(true);
        }
        let err = io::Error::last_os_error();
        if err.raw_os_error() == Some(libc::ESRCH) {
            return Ok(false);
        }
        Err(err)
    }

    fn sigcont(&mut self, pid: u32) {
        if let Ok(raw_pid) = libc::pid_t::try_from(pid)
            && raw_pid > 1
        {
            unsafe {
                let _ = libc::kill(raw_pid, libc::SIGCONT);
            }
        }
    }

    fn sleep_ms(&mut self, ms: u64) {
        std::thread::sleep(std::time::Duration::from_millis(ms));
    }
}

/// RAII guard that pauses active userspace Vivante GC2000/GC320/GC355 (`/dev/galcore`) and
/// CODA960 VPU (`/dev/mxc_vpu`) clients via `SIGSTOP` and waits for in-flight AXI GPU/VPU bursts
/// to drain idle BEFORE `oc_kexec_jump.ko` asserts `SRC_SCR.pu_rst` + `GPC_CNTR.gpu_vpu_pdn_req`!
///
/// Asserting i.MX6Q PU reset / GPC power-gate mid-GC2000 AXI burst deadlocks the NIC-301 AXI
/// interconnect permanently between breadcrumbs `'P'` and `'Q'`. On any kexec error rollback,
/// `Drop` sends `SIGCONT` to every process we paused (that is still in stopped `'T'` state) so
/// stock Mazda Connect UI resumes cleanly.
pub struct PuClientQuiesceGuard<O: ProcessQuiesceOps> {
    proc_dir: PathBuf,
    stopped_pids: Vec<u32>,
    ops: O,
}

impl<O: ProcessQuiesceOps> PuClientQuiesceGuard<O> {
    const STOP_WAIT_POLL_MS: u64 = 5;
    const STOP_WAIT_MAX_POLLS: usize = 30; // up to 150 ms for threads to exit ioctl -> T state
    const HW_DRAIN_MS: u64 = 150; // allow in-flight GC2000/VPU command buffers to finish idle
    const MAX_SCAN_PASSES: usize = 2;

    /// Discover, `SIGSTOP`, and drain all active PU-domain clients under `proc_dir`.
    pub fn quiesce(proc_dir: &Path, exclude_pids: &[u32], mut ops: O) -> Self {
        let mut stopped_pids: Vec<u32> = Vec::new();

        for _pass in 0..Self::MAX_SCAN_PASSES {
            let candidates = discover_pu_client_pids(proc_dir, exclude_pids);
            let mut newly_stopped = Vec::new();
            for pid in candidates {
                if stopped_pids.contains(&pid) {
                    continue;
                }
                match ops.sigstop(pid) {
                    Ok(true) => {
                        stopped_pids.push(pid);
                        newly_stopped.push(pid);
                    }
                    Ok(false) => {}
                    Err(e) => {
                        eprintln!(
                            "WARN: kexec_load_module: failed SIGSTOP on PU client pid {pid}: {e}"
                        );
                    }
                }
            }
            if newly_stopped.is_empty() {
                break;
            }
            // Wait until every newly signaled process reaches stopped ('T') state across all
            // threads so no thread remains mid-ioctl(/dev/galcore) submitting a new GPU command.
            for _ in 0..Self::STOP_WAIT_MAX_POLLS {
                if newly_stopped
                    .iter()
                    .all(|&pid| is_pid_fully_stopped_or_gone(proc_dir, pid))
                {
                    break;
                }
                ops.sleep_ms(Self::STOP_WAIT_POLL_MS);
            }
            // Let any already-queued GC2000/GC320/VPU hardware command buffer drain 100% idle.
            ops.sleep_ms(Self::HW_DRAIN_MS);
        }

        Self {
            proc_dir: proc_dir.to_path_buf(),
            stopped_pids,
            ops,
        }
    }

    pub fn stopped_pids(&self) -> &[u32] {
        &self.stopped_pids
    }

    pub fn ops(&self) -> &O {
        &self.ops
    }
}

impl<O: ProcessQuiesceOps> Drop for PuClientQuiesceGuard<O> {
    fn drop(&mut self) {
        for pid in self.stopped_pids.drain(..).rev() {
            // Only send SIGCONT if the PID still exists AND is either in stopped ('T'/'t') state
            // or still holds a PU device fd/mapping (guards against signaling an unrelated reused
            // PID while still resuming a client transiently in 'D' state at drop time).
            let pid_dir = self.proc_dir.join(pid.to_string());
            let still_ours = match read_bounded_to_string(&pid_dir.join("stat"), 4096) {
                Ok(raw) => {
                    matches!(parse_proc_stat_state(&raw), Some('T' | 't'))
                        || pid_dir_holds_pu_device(&pid_dir)
                }
                Err(_) => false,
            };
            if still_ours {
                self.ops.sigcont(pid);
            }
        }
    }
}

/// RAII guard that pins the calling thread strictly to CPU 0 (`sched_setaffinity`) before
/// offlining secondary CPUs and invoking `SYS_init_module(oc_kexec_jump.ko)`.
///
/// Running `oc_kexec_jump.ko` on CPU 1 causes CPU 1 to stop CPU 0 via `smp_send_stop()` and
/// then hardware-reset itself via `SRC_SCR.CORE1_ENABLE = 0`! On error rollback, `Drop`
/// restores the previous CPU affinity mask cleanly.
#[cfg(target_os = "linux")]
pub(super) struct Cpu0AffinityGuard {
    prev_set: Option<libc::cpu_set_t>,
}

#[cfg(target_os = "linux")]
impl Cpu0AffinityGuard {
    pub(super) fn pin_current_thread_to_cpu0() -> Result<Self, PlatformError> {
        let mut prev_set: libc::cpu_set_t = unsafe { std::mem::zeroed() };
        let have_prev = unsafe {
            libc::sched_getaffinity(0, std::mem::size_of::<libc::cpu_set_t>(), &mut prev_set) == 0
        };

        let mut target_set: libc::cpu_set_t = unsafe { std::mem::zeroed() };
        unsafe {
            libc::CPU_ZERO(&mut target_set);
            libc::CPU_SET(0, &mut target_set);
        }

        let rc = unsafe {
            libc::sched_setaffinity(0, std::mem::size_of::<libc::cpu_set_t>(), &target_set)
        };
        if rc != 0 {
            let err = io::Error::last_os_error();
            return Err(PlatformError::KexecFailed(format!(
                "sched_setaffinity(CPU0) failed (refusing unsafe non-CPU0 kexec): {err}"
            )));
        }

        let guard = Self {
            prev_set: have_prev.then_some(prev_set),
        };

        // Confirm migration onto CPU 0 completed (ARM EABI SYS_getcpu #345, Linux >= 2.6.19).
        let cpu = unsafe { libc::sched_getcpu() };
        if cpu > 0 {
            return Err(PlatformError::KexecFailed(format!(
                "thread remained on CPU {cpu} after sched_setaffinity(CPU0)"
            )));
        }

        Ok(guard)
    }
}

#[cfg(target_os = "linux")]
impl Drop for Cpu0AffinityGuard {
    fn drop(&mut self) {
        if let Some(ref prev) = self.prev_set {
            unsafe {
                let _ = libc::sched_setaffinity(0, std::mem::size_of::<libc::cpu_set_t>(), prev);
            }
        }
    }
}
