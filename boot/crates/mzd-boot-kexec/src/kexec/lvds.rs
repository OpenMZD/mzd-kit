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
/// MAX9259 serializer HDCP-off command (`0x79 0x80 0x95 0x01 0x00`).
pub const LVDS_SER_HDCP_OFF_CMD: [u8; 5] = [0x79, 0x80, 0x95, 0x01, 0x00];
/// GMSL deserializer HDCP-off command (`0x79 0x90 0x95 0x01 0x00`).
pub const LVDS_DESER_HDCP_OFF_CMD: [u8; 5] = [0x79, 0x90, 0x95, 0x01, 0x00];
/// Inter-frame settle delay (ms) between pre-kexec LVDS blank and HDCP-off frames.
pub const LVDS_PRE_KEXEC_FRAME_GAP_MS: u64 = 15;
/// Number of serializer/deserializer HDCP-off passes issued before kexec handover.
pub const LVDS_PRE_KEXEC_HDCP_OFF_PASSES: usize = 2;
/// Stock `74.00.324A` LVDS daemon process `comm` name paused across pre-kexec UART1 disarm.
pub const STOCK_LVDS_SERVICE_COMM: &str = "lvds_service";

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

/// Best-effort write-only LVDS PWM=0 blanking + 2-pass GMSL HDCP-off disarm
/// (`230400 8E1`, `CREAD=0`, zero touch RX; `75 ms` total) BEFORE `oc_kexec_jump.ko` /
/// `SYS_reboot(LINUX_REBOOT_CMD_KEXEC)` resets IPU1/2 and drops `GPIO5_IO20`.
#[cfg(target_os = "linux")]
pub fn blank_lvds_backlight_with_stopped_count(stopped_lvds_service: usize) {
    use std::fs::OpenOptions;
    use std::os::unix::fs::OpenOptionsExt;
    use std::os::unix::io::AsRawFd;
    use std::time::Duration;

    const TCGETS: usize = 0x5401;
    const TCSETS: usize = 0x5402;
    const B230400: u32 = 0o010003;
    const CBAUD: u32 = 0o010017;
    const CSIZE: u32 = 0o000060;
    const CS8: u32 = 0o000060;
    const CREAD: u32 = 0o000200;
    const PARENB: u32 = 0o000400;
    const PARODD: u32 = 0o001000;
    const CSTOPB: u32 = 0o000100;
    const CLOCAL: u32 = 0o004000;
    const CRTSCTS: u32 = 0o20000000000;

    #[repr(C)]
    struct KernelTermios {
        c_iflag: u32,
        c_oflag: u32,
        c_cflag: u32,
        c_lflag: u32,
        c_line: u8,
        c_cc: [u8; 19],
    }
    const _: () = assert!(std::mem::size_of::<KernelTermios>() == 36);

    let file = match OpenOptions::new()
        .write(true)
        .custom_flags(libc::O_NOCTTY | libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open("/dev/ttymxc0")
    {
        Ok(f) => f,
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            eprintln!(
                "mzd-boot-kexec: lvds pre-kexec blank+hdcp-off skipped (/dev/ttymxc0 absent; stopped_lvds_service={stopped_lvds_service})"
            );
            return;
        }
        Err(e) => {
            eprintln!(
                "mzd-boot-kexec: lvds pre-kexec blank+hdcp-off failed (stopped_lvds_service={stopped_lvds_service}): open /dev/ttymxc0: {e}"
            );
            return;
        }
    };
    let fd = file.as_raw_fd();
    // SAFETY: Zeroed 36-byte Linux kernel UAPI `struct termios` matches glibc and musl on ARMv7/x86_64/AArch64.
    let mut tio: KernelTermios = unsafe { std::mem::zeroed() };
    // SAFETY: Valid open write-only TTY fd and initialized KernelTermios pointer.
    if unsafe { libc::ioctl(fd, TCGETS as _, &mut tio) } == 0 {
        tio.c_iflag = 0;
        tio.c_oflag = 0;
        tio.c_lflag = 0;
        tio.c_cflag = (tio.c_cflag & !(CSIZE | PARODD | CSTOPB | CRTSCTS | CBAUD | CREAD))
            | CS8
            | PARENB
            | CLOCAL
            | B230400;
        // SAFETY: Valid open write-only TTY fd and updated KernelTermios pointer.
        if unsafe { libc::ioctl(fd, TCSETS as _, &tio) } != 0 {
            eprintln!(
                "mzd-boot-kexec: lvds pre-kexec TCSETS /dev/ttymxc0 warn (stopped_lvds_service={stopped_lvds_service}): {}",
                io::Error::last_os_error()
            );
        }
    }
    let mut write_err: Option<String> = None;
    let ok = run_lvds_pre_kexec_disarm(
        |frame| {
            let mut off = 0usize;
            while off < frame.len() {
                // SAFETY: Valid open write-only TTY fd and bounded slice.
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
                    write_err = Some(format!("write /dev/ttymxc0: {err}"));
                    return false;
                }
                if n == 0 {
                    write_err = Some("zero-byte write on /dev/ttymxc0".to_string());
                    return false;
                }
                off += n as usize;
            }
            true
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

/// Pause Stock `lvds_service` (`SIGSTOP` -> RAII `SIGCONT`) across the 75 ms PWM=0 + 2-pass
/// GMSL HDCP-off disarm.
///
/// Kexec callers must hold [`LvdsServicePauseGuard`] and call
/// [`blank_lvds_backlight_with_stopped_count`] directly across the reboot/kexec syscall so
/// `lvds_service` stays paused until handover instead of resuming on return.
#[cfg(target_os = "linux")]
pub fn blank_lvds_backlight_best_effort() {
    let lvds_guard = LvdsServicePauseGuard::pause_stock_lvds_service();
    blank_lvds_backlight_with_stopped_count(lvds_guard.stopped_pids().len());
}

#[cfg(not(target_os = "linux"))]
pub fn blank_lvds_backlight_best_effort() {}
