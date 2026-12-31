// SPDX-License-Identifier: GPL-3.0-or-later
//! Centralized event-driven PID-1 process supervisor and `waitpid(-1)` zombie reaper.
//!
//! Uses a non-blocking self-pipe with `poll(2)` so idle PID 1 wakes at ~0 Hz and reacts
//! immediately to `SIGCHLD`, `SIGTERM`, `SupervisorCmd`, and exact restart backoff deadlines.

use crate::hardware::promote_pid_nice0;
use crate::util::{init_log, is_exec, is_regular, is_symlink, reboot_system, sync_all_fs};
use std::fs::{self, OpenOptions};
use std::os::unix::fs::OpenOptionsExt;
use std::os::unix::io::RawFd;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::time::{Duration, Instant};

static SHUTDOWN_FLAG: AtomicBool = AtomicBool::new(false);
static WAKE_WR_FD: AtomicI32 = AtomicI32::new(-1);

fn notify_wake_fd(fd: RawFd) {
    if fd >= 0 {
        let byte = 1u8;
        // SAFETY: Async-signal-safe 1-byte write to non-blocking self-pipe.
        unsafe {
            libc::write(fd, (&raw const byte).cast(), 1);
        }
    }
}

extern "C" fn handle_sigchld(_: libc::c_int) {
    notify_wake_fd(WAKE_WR_FD.load(Ordering::Relaxed));
}

extern "C" fn handle_shutdown(_: libc::c_int) {
    SHUTDOWN_FLAG.store(true, Ordering::Relaxed);
    notify_wake_fd(WAKE_WR_FD.load(Ordering::Relaxed));
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RestartPolicy {
    Always,
    OneShot,
}

#[derive(Debug, Clone)]
pub struct ServiceSpec {
    pub name: String,
    pub exec: PathBuf,
    pub args: Vec<String>,
    pub env: Vec<(String, String)>,
    pub log_file: Option<PathBuf>,
    pub max_log_bytes: u64,
    pub restart: RestartPolicy,
    pub nice: i32,
    pub crash_rescue_stock: Option<PathBuf>,
    pub console_tty: Option<PathBuf>,
}

#[derive(Debug)]
pub enum SupervisorCmd {
    AddAndStart(ServiceSpec),
    PromoteNice0(String),
    Shutdown,
}

/// Cloneable sender handle that wakes PID 1's `poll(2)` loop immediately on command enqueue.
#[derive(Clone)]
pub struct SupervisorHandle {
    tx: Sender<SupervisorCmd>,
    wake_wr: RawFd,
}

impl SupervisorHandle {
    pub fn send(&self, cmd: SupervisorCmd) {
        if self.tx.send(cmd).is_ok() {
            notify_wake_fd(self.wake_wr);
        }
    }
}

struct ManagedService {
    spec: ServiceSpec,
    pid: Option<libc::pid_t>,
    started_at: Option<Instant>,
    next_start_at: Option<Instant>,
    backoff_secs: u64,
    recent_crashes: Vec<Instant>,
    stopped: bool,
}

pub fn next_backoff_secs(current: u64, uptime: Duration) -> u64 {
    if uptime >= Duration::from_secs(30) || current == 0 {
        1
    } else {
        current.saturating_mul(2).min(15)
    }
}

pub fn record_crash_and_check_rescue(recent: &mut Vec<Instant>, now: Instant) -> bool {
    recent.retain(|&ts| now.saturating_duration_since(ts) <= Duration::from_secs(30));
    recent.push(now);
    recent.len() >= 3
}

pub fn rotate_log_if_needed(log_file: &Path, max_bytes: u64) {
    if max_bytes > 0
        && is_regular(log_file)
        && fs::metadata(log_file).is_ok_and(|m| m.len() > max_bytes)
    {
        let mut prev = log_file.as_os_str().to_os_string();
        prev.push(".prev");
        let prev_path = PathBuf::from(prev);
        if !is_symlink(&prev_path) {
            let _ = fs::rename(log_file, &prev_path);
        }
    }
}

pub fn create_wakeup_channel() -> (SupervisorHandle, Receiver<SupervisorCmd>, RawFd, RawFd) {
    let mut fds = [-1i32; 2];
    // SAFETY: Standard POSIX pipe(2) + fcntl(O_NONBLOCK|O_CLOEXEC).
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
    let (tx, rx) = mpsc::channel();
    (
        SupervisorHandle {
            tx,
            wake_wr: fds[1],
        },
        rx,
        fds[0],
        fds[1],
    )
}

pub struct Supervisor {
    services: Vec<ManagedService>,
    proc_dir: PathBuf,
    carrier_bin: PathBuf,
}

impl Supervisor {
    pub fn new(proc_dir: PathBuf, carrier_bin: PathBuf) -> Self {
        Self {
            services: Vec::new(),
            proc_dir,
            carrier_bin,
        }
    }

    pub fn add_and_start(&mut self, spec: ServiceSpec) {
        if let Some(ex) = self.services.iter_mut().find(|s| s.spec.name == spec.name) {
            if ex.pid.is_none() {
                ex.spec = spec;
                ex.stopped = false;
                ex.next_start_at = Some(Instant::now());
            }
            return;
        }
        let mut svc = ManagedService {
            spec,
            pid: None,
            started_at: None,
            next_start_at: Some(Instant::now()),
            backoff_secs: 1,
            recent_crashes: Vec::new(),
            stopped: false,
        };
        Self::try_spawn(&mut svc);
        self.services.push(svc);
    }

    pub fn run_loop(
        &mut self,
        rx: Receiver<SupervisorCmd>,
        wake_rd: RawFd,
        wake_wr: RawFd,
        reboot_on_exit: bool,
    ) {
        WAKE_WR_FD.store(wake_wr, Ordering::Release);
        install_signals();
        'main: loop {
            loop {
                match rx.try_recv() {
                    Ok(SupervisorCmd::AddAndStart(spec)) => self.add_and_start(spec),
                    Ok(SupervisorCmd::PromoteNice0(name)) => {
                        if let Some(pid) = self
                            .services
                            .iter()
                            .find(|s| s.spec.name == name)
                            .and_then(|s| s.pid)
                        {
                            promote_pid_nice0(&self.proc_dir, pid);
                        }
                    }
                    Ok(SupervisorCmd::Shutdown) => {
                        self.shutdown_all(wake_rd, reboot_on_exit);
                        break 'main;
                    }
                    Err(mpsc::TryRecvError::Empty | mpsc::TryRecvError::Disconnected) => break,
                }
            }
            if SHUTDOWN_FLAG.swap(false, Ordering::Relaxed) {
                self.shutdown_all(wake_rd, reboot_on_exit);
                break 'main;
            }
            self.reap_all_nonblocking();
            let now = Instant::now();
            let mut next_due: Option<Instant> = None;
            for svc in &mut self.services {
                if svc.stopped || svc.pid.is_some() {
                    continue;
                }
                if let Some(due) = svc.next_start_at {
                    if now >= due {
                        Self::try_spawn(svc);
                    } else {
                        next_due = Some(next_due.map_or(due, |cur| cur.min(due)));
                    }
                }
            }
            let timeout_ms = next_due.map_or(-1, |due| {
                due.saturating_duration_since(Instant::now())
                    .as_millis()
                    .clamp(1, i32::MAX as u128) as libc::c_int
            });
            wait_wakeup(wake_rd, timeout_ms);
        }
        WAKE_WR_FD.store(-1, Ordering::Release);
        if wake_rd >= 0 {
            // SAFETY: Close owned read end of wakeup pipe on loop exit.
            unsafe { libc::close(wake_rd) };
        }
        if wake_wr >= 0 {
            // SAFETY: Close owned write end of wakeup pipe on loop exit.
            unsafe { libc::close(wake_wr) };
        }
    }

    pub fn reap_all_nonblocking(&mut self) -> usize {
        let mut count = 0;
        loop {
            let mut status: libc::c_int = 0;
            // SAFETY: Standard non-blocking POSIX waitpid(-1).
            let pid = unsafe { libc::waitpid(-1, &raw mut status, libc::WNOHANG) };
            if pid <= 0 {
                break;
            }
            count += 1;
            let Some(svc) = self.services.iter_mut().find(|s| s.pid == Some(pid)) else {
                continue;
            };
            let now = Instant::now();
            svc.pid = None;
            let uptime = svc
                .started_at
                .take()
                .map_or(Duration::ZERO, |t0| now.saturating_duration_since(t0));
            if svc.stopped || svc.spec.restart == RestartPolicy::OneShot {
                svc.next_start_at = None;
                continue;
            }
            init_log(&format!(
                "SUPERVISOR_EXIT: service={} pid={pid}",
                svc.spec.name
            ));
            if let Some(ref stock) = svc.spec.crash_rescue_stock
                && record_crash_and_check_rescue(&mut svc.recent_crashes, now)
                && is_regular(stock)
                && is_exec(&self.carrier_bin)
            {
                svc.recent_crashes.clear();
                svc.stopped = true;
                svc.next_start_at = None;
                init_log(&format!(
                    "CRASH_RESCUE: service={} -> kexec-stock {}",
                    svc.spec.name,
                    stock.display()
                ));
                let _ = Command::new(&self.carrier_bin)
                    .args(["kexec-stock", "--ffx00-image", &stock.to_string_lossy()])
                    .stdin(Stdio::null())
                    .spawn();
                continue;
            }
            svc.backoff_secs = next_backoff_secs(svc.backoff_secs, uptime);
            svc.next_start_at = Some(now + Duration::from_secs(svc.backoff_secs));
        }
        count
    }

    fn try_spawn(svc: &mut ManagedService) {
        if let Some(ref log) = svc.spec.log_file {
            rotate_log_if_needed(log, svc.spec.max_log_bytes);
        }
        let mut cmd = Command::new(&svc.spec.exec);
        cmd.args(&svc.spec.args)
            .envs(svc.spec.env.iter().map(|(k, v)| (k.as_str(), v.as_str())));
        if let Some(ref tty) = svc.spec.console_tty
            && let Ok(f) = OpenOptions::new().read(true).write(true).open(tty)
            && let (Ok(fo), Ok(fe)) = (f.try_clone(), f.try_clone())
        {
            cmd.stdin(Stdio::from(f))
                .stdout(Stdio::from(fo))
                .stderr(Stdio::from(fe));
        } else {
            let open_log = || {
                svc.spec
                    .log_file
                    .as_ref()
                    .and_then(|p| {
                        (!is_symlink(p))
                            .then(|| {
                                OpenOptions::new()
                                    .create(true)
                                    .append(true)
                                    .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
                                    .open(p)
                                    .ok()
                            })
                            .flatten()
                    })
                    .map_or_else(Stdio::null, Stdio::from)
            };
            cmd.stdin(Stdio::null())
                .stdout(open_log())
                .stderr(open_log());
        }
        let (nice, is_tty) = (svc.spec.nice, svc.spec.console_tty.is_some());
        // SAFETY: Async-signal-safe setpriority/setsid only.
        unsafe {
            cmd.pre_exec(move || {
                if nice != 0 {
                    libc::setpriority(libc::PRIO_PROCESS, 0, nice);
                }
                if is_tty {
                    libc::setsid();
                }
                Ok(())
            });
        }
        if let Ok(child) = cmd.spawn() {
            svc.pid = Some(child.id() as libc::pid_t);
            svc.started_at = Some(Instant::now());
            svc.next_start_at = None;
            drop(child);
        } else {
            svc.next_start_at = (svc.spec.restart == RestartPolicy::Always)
                .then(|| Instant::now() + Duration::from_secs(svc.backoff_secs));
        }
    }

    pub fn shutdown_all(&mut self, wake_rd: RawFd, reboot_on_exit: bool) {
        for svc in &mut self.services {
            svc.stopped = true;
            svc.next_start_at = None;
            if let Some(pid) = svc.pid {
                // SAFETY: Valid supervised PID.
                unsafe { libc::kill(pid, libc::SIGTERM) };
            }
        }
        let end = Instant::now() + Duration::from_secs(2);
        while Instant::now() < end && self.services.iter().any(|s| s.pid.is_some()) {
            self.reap_all_nonblocking();
            let rem = end
                .saturating_duration_since(Instant::now())
                .as_millis()
                .clamp(1, 50) as libc::c_int;
            wait_wakeup(wake_rd, rem);
        }
        for svc in &self.services {
            if let Some(pid) = svc.pid {
                // SAFETY: Escalate stubborn child on shutdown.
                unsafe { libc::kill(pid, libc::SIGKILL) };
            }
        }
        self.reap_all_nonblocking();
        sync_all_fs();
        if reboot_on_exit {
            reboot_system();
        }
    }
}

fn wait_wakeup(wake_rd: RawFd, timeout_ms: libc::c_int) {
    if wake_rd < 0 {
        return;
    }
    let mut pfd = libc::pollfd {
        fd: wake_rd,
        events: libc::POLLIN,
        revents: 0,
    };
    // SAFETY: Valid pollfd pointing to open non-blocking wakeup pipe read end.
    unsafe {
        libc::poll(&raw mut pfd, 1, timeout_ms);
        let mut drain = [0u8; 64];
        while libc::read(wake_rd, drain.as_mut_ptr().cast(), drain.len()) > 0 {}
    }
}

fn install_signals() {
    // SAFETY: Signal handlers perform only async-signal-safe AtomicBool/write calls.
    unsafe {
        let mut sa: libc::sigaction = std::mem::zeroed();
        sa.sa_sigaction = handle_sigchld as *const () as libc::sighandler_t;
        sa.sa_flags = libc::SA_NOCLDSTOP;
        libc::sigemptyset(&raw mut sa.sa_mask);
        libc::sigaction(libc::SIGCHLD, &raw const sa, std::ptr::null_mut());

        let mut st: libc::sigaction = std::mem::zeroed();
        st.sa_sigaction = handle_shutdown as *const () as libc::sighandler_t;
        st.sa_flags = 0;
        libc::sigemptyset(&raw mut st.sa_mask);
        libc::sigaction(libc::SIGTERM, &raw const st, std::ptr::null_mut());
        libc::sigaction(libc::SIGINT, &raw const st, std::ptr::null_mut());
    }
}
