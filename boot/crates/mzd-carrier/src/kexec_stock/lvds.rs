// SPDX-License-Identifier: GPL-3.0-or-later
//! Pre-kexec LVDS backlight blanking, HDCP-off UART1 disarm, and Stock `lvds_service` pause guard.

use std::path::{Path, PathBuf};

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
/// `oc_kexec_jump.ko` / `SYS_reboot(KEXEC)` resets IPU1/LDB so Stage 2 boots with 0-snow video.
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
fn proc_pid_comm_matches(proc_dir: &Path, pid: u32, target_comm: &str) -> bool {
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

/// RAII guard that pauses Stock `74.00.324A`'s `lvds_service` (`SIGSTOP`) so it cannot collide on
/// `/dev/ttymxc0` during the 75 ms pre-kexec HDCP-off disarm window, and sends `SIGCONT` on `Drop`
/// (verifying `/proc/<pid>/comm` still matches to prevent signaling a reused PID) if kexec fails.
pub struct LvdsServicePauseGuard<O: crate::platform::ProcessQuiesceOps> {
    proc_dir: PathBuf,
    target_comm: &'static str,
    stopped_pids: Vec<u32>,
    ops: O,
}

impl<O: crate::platform::ProcessQuiesceOps> LvdsServicePauseGuard<O> {
    const STOP_POLL_MS: u64 = 5;
    const STOP_MAX_POLLS: usize = 4; // up to 20 ms
    const UART_DRAIN_MS: u64 = 5;

    pub fn pause_matching(
        proc_dir: &Path,
        target_comm: &'static str,
        self_pid: u32,
        mut ops: O,
    ) -> Self {
        let candidates = discover_pids_by_comm(proc_dir, target_comm, self_pid);
        let mut stopped_pids = Vec::new();
        for pid in candidates {
            match ops.sigstop(pid) {
                Ok(true) => stopped_pids.push(pid),
                Ok(false) => {}
                Err(e) => {
                    eprintln!("WARN: lvds_service SIGSTOP pid {pid} failed: {e}");
                }
            }
        }
        if !stopped_pids.is_empty() {
            for _ in 0..Self::STOP_MAX_POLLS {
                if stopped_pids
                    .iter()
                    .all(|&pid| crate::platform::is_pid_fully_stopped_or_gone(proc_dir, pid))
                {
                    break;
                }
                ops.sleep_ms(Self::STOP_POLL_MS);
            }
            ops.sleep_ms(Self::UART_DRAIN_MS);
        }
        Self {
            proc_dir: proc_dir.to_path_buf(),
            target_comm,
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

impl<O: crate::platform::ProcessQuiesceOps> Drop for LvdsServicePauseGuard<O> {
    fn drop(&mut self) {
        for pid in self.stopped_pids.drain(..).rev() {
            if proc_pid_comm_matches(&self.proc_dir, pid, self.target_comm) {
                self.ops.sigcont(pid);
            }
        }
    }
}

#[cfg(target_os = "linux")]
impl LvdsServicePauseGuard<crate::platform::LinuxProcessQuiesceOps> {
    pub fn pause_stock_lvds_service() -> Self {
        Self::pause_matching(
            Path::new("/proc"),
            STOCK_LVDS_SERVICE_COMM,
            std::process::id(),
            crate::platform::LinuxProcessQuiesceOps,
        )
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
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            eprintln!(
                "mzd-carrier: lvds pre-kexec blank+hdcp-off skipped (/dev/ttymxc0 absent; stopped_lvds_service={stopped_lvds_service})"
            );
            return;
        }
        Err(e) => {
            eprintln!(
                "mzd-carrier: lvds pre-kexec blank+hdcp-off failed (stopped_lvds_service={stopped_lvds_service}): open /dev/ttymxc0: {e}"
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
                "mzd-carrier: lvds pre-kexec TCSETS /dev/ttymxc0 warn (stopped_lvds_service={stopped_lvds_service}): {}",
                std::io::Error::last_os_error()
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
                    let err = std::io::Error::last_os_error();
                    if err.kind() == std::io::ErrorKind::Interrupted {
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
            "mzd-carrier: lvds pre-kexec blank+hdcp-off ok (stopped_lvds_service={stopped_lvds_service})"
        );
    } else {
        eprintln!(
            "mzd-carrier: lvds pre-kexec blank+hdcp-off failed (stopped_lvds_service={stopped_lvds_service}): {}",
            write_err.as_deref().unwrap_or("incomplete sequence")
        );
    }
}

/// Convenience wrapper for callers without an already-constructed [`LvdsServicePauseGuard`]:
/// pauses Stock `lvds_service` (`SIGSTOP` -> RAII `SIGCONT`) across the 75 ms PWM=0 + 2-pass
/// GMSL HDCP-off disarm.
#[cfg(target_os = "linux")]
pub fn blank_lvds_backlight_best_effort() {
    let lvds_guard = LvdsServicePauseGuard::pause_stock_lvds_service();
    blank_lvds_backlight_with_stopped_count(lvds_guard.stopped_pids().len());
}

#[cfg(not(target_os = "linux"))]
pub fn blank_lvds_backlight_best_effort() {}
