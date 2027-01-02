// SPDX-License-Identifier: GPL-3.0-or-later
//! Silicon-proven pre-kexec LVDS backlight blanking, 2-pass GMSL HDCP-off UART1 disarm,
//! and Stock `74.00.324A` `lvds_service` pause guard.

#[cfg(target_os = "linux")]
use std::io;
use std::path::Path;
#[cfg(target_os = "linux")]
use std::path::PathBuf;

/// Mazda Gen-1 11-byte write-only LVDS backlight PWM=0 frame (`0..=10_000`, checksum `0x87`).
pub const LVDS_BACKLIGHT_BLANK_CMD: [u8; 11] = [
    0x79, 0x04, 0x00, 0x06, 0x01, 0x01, 0x02, 0x00, 0x00, 0x00, 0x87,
];
/// Verified 11-byte Stock-matched `LVDS_SendSleepMode()` command (mode 6 sleep, checksum `0x87`).
pub const LVDS_SLEEP_MODE_CMD: [u8; 11] = [
    0x79, 0x04, 0x00, 0x06, 0x01, 0x01, 0x01, 0x01, 0x00, 0x00, 0x87,
];
/// MAX9259 serializer HDCP-off command (`0x79 0x80 0x95 0x01 0x00`).
pub const LVDS_SER_HDCP_OFF_CMD: [u8; 5] = [0x79, 0x80, 0x95, 0x01, 0x00];
/// GMSL deserializer HDCP-off command (`0x79 0x90 0x95 0x01 0x00`).
pub const LVDS_DESER_HDCP_OFF_CMD: [u8; 5] = [0x79, 0x90, 0x95, 0x01, 0x00];
/// GMSL deserializer auto-reset command (`0x79 0x90 0x06 0x01 0x4f`).
pub const LVDS_DESER_AUTO_RESET_CMD: [u8; 5] = [0x79, 0x90, 0x06, 0x01, 0x4f];
/// Verified 11-byte write-only LVDS normal display mode command (`checksum 0x88`).
pub const LVDS_NORMAL_MODE_CMD: [u8; 11] = [
    0x79, 0x04, 0x00, 0x06, 0x01, 0x01, 0x01, 0x02, 0x00, 0x00, 0x88,
];
/// Inter-frame settle delay (ms) between pre-kexec LVDS blank and HDCP-off frames.
pub const LVDS_PRE_KEXEC_FRAME_GAP_MS: u64 = 15;
/// Number of serializer/deserializer HDCP-off passes issued before kexec handover.
pub const LVDS_PRE_KEXEC_HDCP_OFF_PASSES: usize = 2;
/// Stock `74.00.324A` LVDS daemon process `comm` name paused across pre-kexec UART1 disarm.
pub const STOCK_LVDS_SERVICE_COMM: &str = "lvds_service";

/// Encode a Mazda Gen-1 11-byte write-only LVDS backlight PWM frame (`0..=10_000`).
pub fn encode_lvds_brightness_cmd(level: u16) -> [u8; 11] {
    let clamped = level.min(10_000);
    let [lo, hi] = clamped.to_le_bytes();
    let csum = 0x87u8.wrapping_add(lo).wrapping_add(hi);
    [0x79, 0x04, 0x00, 0x06, 0x01, 0x01, 0x02, 0x00, lo, hi, csum]
}

/// Execute the silicon-proven pre-kexec LVDS disarm sequence:
/// `PWM=0` (`15 ms`) -> `2×` (`SER_HDCP_OFF` `15 ms` -> `DESER_HDCP_OFF` `15 ms`) = `75 ms`.
///
/// Disarms Stock `74.00.324A`'s active GMSL HDCP cipher cleanly BEFORE
/// `oc_kexec_jump.ko` / `SYS_reboot(KEXEC)` resets IPU1/LDB so Stage 2 / target OS boots
/// with zero HDCP RGB snow.
pub fn run_lvds_pre_kexec_disarm<W, S>(mut write_frame: W, mut sleep_ms: S) -> bool
where
    W: FnMut(&[u8]) -> bool,
    S: FnMut(u64),
{
    if !write_frame(&LVDS_BACKLIGHT_BLANK_CMD) {
        return false;
    }
    sleep_ms(LVDS_PRE_KEXEC_FRAME_GAP_MS);
    for _ in 0..LVDS_PRE_KEXEC_HDCP_OFF_PASSES {
        for frame in [
            LVDS_SER_HDCP_OFF_CMD.as_slice(),
            LVDS_DESER_HDCP_OFF_CMD.as_slice(),
        ] {
            if !write_frame(frame) {
                return false;
            }
            sleep_ms(LVDS_PRE_KEXEC_FRAME_GAP_MS);
        }
    }
    true
}

/// Read `/proc/<pid>/comm` (rejecting symlinks/non-files) and check exact match with `target_comm`.
pub fn proc_pid_comm_matches(proc_dir: &Path, pid: u32, target_comm: &str) -> bool {
    let comm_path = proc_dir.join(pid.to_string()).join("comm");
    let Ok(meta) = std::fs::symlink_metadata(&comm_path) else {
        return false;
    };
    if meta.file_type().is_symlink() || !meta.file_type().is_file() {
        return false;
    }
    std::fs::read_to_string(&comm_path)
        .map(|raw| raw.trim_end_matches(['\n', '\r']) == target_comm)
        .unwrap_or(false)
}

/// Discover non-PID-1, non-self PIDs under `proc_dir` whose `/proc/<pid>/comm` equals
/// `target_comm` (rejecting symlinks and non-numeric entries).
pub fn discover_pids_by_comm(proc_dir: &Path, target_comm: &str, self_pid: u32) -> Vec<u32> {
    let mut out = Vec::new();
    let Ok(rd) = std::fs::read_dir(proc_dir) else {
        return out;
    };
    for entry in rd.flatten() {
        let fname = entry.file_name();
        let Some(s) = fname.to_str() else { continue };
        if s.is_empty() || !s.bytes().all(|b| b.is_ascii_digit()) {
            continue;
        }
        let Ok(pid) = s.parse::<u32>() else { continue };
        if pid <= 1 || pid == self_pid {
            continue;
        }
        if proc_pid_comm_matches(proc_dir, pid, target_comm) {
            out.push(pid);
        }
    }
    out.sort_unstable();
    out
}

/// Parse the single-character Linux process state from `/proc/<pid>/stat` (e.g. `'R'`, `'S'`,
/// `'D'`, `'T'`, `'t'`, `'Z'`). Uses the last `')'` so process names containing spaces or
/// parentheses are parsed unambiguously.
pub fn parse_proc_stat_state(raw: &str) -> Option<char> {
    let close_paren = raw.rfind(')')?;
    raw[close_paren + 1..].trim_start().chars().next()
}

/// Return `true` iff every thread of `pid` under `proc_dir` is already stopped (`'T'`/`'t'`)
/// or exited.
pub fn is_pid_fully_stopped_or_gone(proc_dir: &Path, pid: u32) -> bool {
    let pid_dir = proc_dir.join(pid.to_string());
    if !pid_dir.exists() {
        return true;
    }
    let task_dir = pid_dir.join("task");
    if let Ok(tasks) = std::fs::read_dir(&task_dir) {
        let mut saw_task = false;
        for entry in tasks.flatten() {
            saw_task = true;
            if let Ok(raw) = std::fs::read_to_string(entry.path().join("stat")) {
                if let Some(st) = parse_proc_stat_state(&raw) {
                    if !matches!(st, 'T' | 't' | 'Z' | 'X') {
                        return false;
                    }
                }
            }
        }
        if saw_task {
            return true;
        }
    }
    match std::fs::read_to_string(pid_dir.join("stat")) {
        Ok(raw) => {
            parse_proc_stat_state(&raw).is_some_and(|st| matches!(st, 'T' | 't' | 'Z' | 'X'))
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => true,
        Err(_) => false,
    }
}

/// RAII Linux guard that pauses Stock `74.00.324A`'s `lvds_service` (`SIGSTOP`) so it cannot
/// collide on `/dev/ttymxc0` during the 75 ms pre-kexec HDCP-off disarm window, and sends
/// `SIGCONT` on `Drop` (verifying `/proc/<pid>/comm` still matches) if kexec fails.
#[cfg(target_os = "linux")]
pub struct LvdsServicePauseGuard {
    proc_dir: PathBuf,
    target_comm: &'static str,
    stopped_pids: Vec<u32>,
}

#[cfg(target_os = "linux")]
impl LvdsServicePauseGuard {
    const STOP_POLL_MS: u64 = 5;
    const STOP_MAX_POLLS: usize = 4; // up to 20 ms
    const UART_DRAIN_MS: u64 = 5;

    pub fn pause_matching(proc_dir: &Path, target_comm: &'static str, self_pid: u32) -> Self {
        let candidates = discover_pids_by_comm(proc_dir, target_comm, self_pid);
        let mut stopped_pids = Vec::new();
        for pid in candidates {
            let Ok(raw_pid) = libc::pid_t::try_from(pid) else {
                continue;
            };
            if raw_pid <= 1 {
                continue;
            }
            // SAFETY: Validated non-PID-1 PID discovered under `proc_dir`.
            let rc = unsafe { libc::kill(raw_pid, libc::SIGSTOP) };
            if rc == 0 {
                stopped_pids.push(pid);
            } else {
                let err = io::Error::last_os_error();
                if err.raw_os_error() != Some(libc::ESRCH) {
                    eprintln!("WARN: lvds_service SIGSTOP pid {pid} failed: {err}");
                }
            }
        }
        if !stopped_pids.is_empty() {
            for _ in 0..Self::STOP_MAX_POLLS {
                if stopped_pids
                    .iter()
                    .all(|&pid| is_pid_fully_stopped_or_gone(proc_dir, pid))
                {
                    break;
                }
                std::thread::sleep(std::time::Duration::from_millis(Self::STOP_POLL_MS));
            }
            std::thread::sleep(std::time::Duration::from_millis(Self::UART_DRAIN_MS));
        }
        Self {
            proc_dir: proc_dir.to_path_buf(),
            target_comm,
            stopped_pids,
        }
    }

    pub fn pause_stock_lvds_service() -> Self {
        Self::pause_matching(
            Path::new("/proc"),
            STOCK_LVDS_SERVICE_COMM,
            std::process::id(),
        )
    }

    pub fn stopped_pids(&self) -> &[u32] {
        &self.stopped_pids
    }
}

#[cfg(target_os = "linux")]
impl Drop for LvdsServicePauseGuard {
    fn drop(&mut self) {
        for pid in self.stopped_pids.drain(..).rev() {
            if proc_pid_comm_matches(&self.proc_dir, pid, self.target_comm) {
                if let Ok(raw_pid) = libc::pid_t::try_from(pid) {
                    if raw_pid > 1 {
                        // SAFETY: Validated PID still matching `target_comm` in `/proc/<pid>/comm`.
                        unsafe {
                            let _ = libc::kill(raw_pid, libc::SIGCONT);
                        }
                    }
                }
            }
        }
    }
}

/// Open `/dev/ttymxc0` strictly write-only (`O_NOCTTY | O_NOFOLLOW | O_CLOEXEC`) and configure
/// `230400 8E1`, `CREAD=0`, raw TX-only via `libc::termios`.
#[cfg(target_os = "linux")]
pub fn open_lvds_tx_only() -> io::Result<std::fs::File> {
    use std::fs::OpenOptions;
    use std::os::unix::fs::OpenOptionsExt;
    use std::os::unix::io::AsRawFd;

    let file = OpenOptions::new()
        .write(true)
        .custom_flags(libc::O_NOCTTY | libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open("/dev/ttymxc0")?;
    let fd = file.as_raw_fd();
    // SAFETY: `libc::termios` is POD and initialized by `tcgetattr` below.
    let mut tio: libc::termios = unsafe { std::mem::zeroed() };
    // SAFETY: Valid open write-only TTY fd and initialized `termios` pointer.
    if unsafe { libc::tcgetattr(fd, &mut tio) } != 0 {
        return Err(io::Error::last_os_error());
    }
    tio.c_iflag = 0;
    tio.c_oflag = 0;
    tio.c_lflag = 0;
    tio.c_cflag = (tio.c_cflag
        & !(libc::CSIZE | libc::PARODD | libc::CSTOPB | libc::CRTSCTS | libc::CREAD))
        | libc::CS8
        | libc::PARENB
        | libc::CLOCAL;
    // SAFETY: Standard POSIX `cfsetispeed`/`cfsetospeed`/`tcsetattr` on valid `termios` & fd.
    unsafe {
        if libc::cfsetispeed(&mut tio, libc::B230400) != 0
            || libc::cfsetospeed(&mut tio, libc::B230400) != 0
            || libc::tcsetattr(fd, libc::TCSANOW, &tio) != 0
        {
            return Err(io::Error::last_os_error());
        }
    }
    Ok(file)
}

/// Write `frame` completely to `fd`, retrying `EINTR` and failing on `0`-byte short writes.
#[cfg(target_os = "linux")]
pub fn write_all_tty_retry(fd: libc::c_int, frame: &[u8]) -> io::Result<()> {
    let mut off = 0usize;
    while off < frame.len() {
        // SAFETY: Valid open write-only fd and bounded slice.
        let n = unsafe {
            libc::write(
                fd,
                frame[off..].as_ptr().cast::<libc::c_void>(),
                frame.len() - off,
            )
        };
        if n < 0 {
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(err);
        }
        if n == 0 {
            return Err(io::Error::new(
                io::ErrorKind::WriteZero,
                "zero-byte write on /dev/ttymxc0",
            ));
        }
        off += n as usize;
    }
    Ok(())
}

/// Best-effort write-only LVDS PWM=0 blanking + 2-pass GMSL HDCP-off disarm
/// (`230400 8E1`, `CREAD=0`, zero touch RX; `75 ms` total) BEFORE `oc_kexec_jump.ko` /
/// `SYS_reboot(LINUX_REBOOT_CMD_KEXEC)` resets IPU1/2 and drops `GPIO5_IO20`.
#[cfg(target_os = "linux")]
pub fn blank_lvds_backlight_with_stopped_count(stopped_lvds_service: usize) {
    use std::os::unix::io::AsRawFd;
    use std::time::Duration;

    let file = match open_lvds_tx_only() {
        Ok(f) => f,
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            eprintln!(
                "mzd-boot-kexec: lvds pre-kexec blank+hdcp-off skipped (/dev/ttymxc0 absent; stopped_lvds_service={stopped_lvds_service})"
            );
            return;
        }
        Err(e) => {
            eprintln!(
                "mzd-boot-kexec: lvds pre-kexec blank+hdcp-off failed (stopped_lvds_service={stopped_lvds_service}): /dev/ttymxc0: {e}"
            );
            return;
        }
    };
    let fd = file.as_raw_fd();
    let mut write_err: Option<String> = None;
    let ok = run_lvds_pre_kexec_disarm(
        |frame| match write_all_tty_retry(fd, frame) {
            Ok(()) => true,
            Err(err) => {
                write_err = Some(format!("write /dev/ttymxc0: {err}"));
                false
            }
        },
        |ms| std::thread::sleep(Duration::from_millis(ms)),
    );
    if ok {
        eprintln!(
            "mzd-boot-kexec: lvds pre-kexec blank+hdcp-off ok (stopped_lvds_service={stopped_lvds_service})"
        );
    } else {
        eprintln!(
            "mzd-boot-kexec: lvds pre-kexec blank+hdcp-off failed (stopped_lvds_service={stopped_lvds_service}): {}",
            write_err.as_deref().unwrap_or("incomplete sequence")
        );
    }
}
