// SPDX-License-Identifier: GPL-3.0-or-later
//! Coordinated Wi-Fi SoftAP (`mzd-wifi-ap`) `pause`, `resume`, and `status` controller.

use crate::dhcp::{UDHCPD_CONF_PATH, open_append_log, udhcpd_supports_fast_arp, write_atomic};
use crate::identity::{read_first_line, read_no_symlink};
use std::ffi::OsString;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

pub const AP_CIDR: &str = "192.168.100.1/24";
pub const HOSTAPD_CONF: &str = "/tmp/hostapd.conf";

const RUN_INIT_DIR: &str = "/run/mzd-init";
const PROC_DIR: &str = "/proc";
const SYS_NET_DIR: &str = "/sys/class/net";
const DEBUGFS_IEEE80211: &str = "/sys/kernel/debug/ieee80211";
const HOSTAPD_CTRL_DIR: &str = "/var/run/hostapd";
const HOSTAPD_BIN: &str = "/usr/sbin/hostapd";
const HOSTAPD_LOG: &str = "/tmp/hostapd.log";
const UDHCPD_BIN: &str = "/bin/udhcpd";
const UDHCPD_CONF_FALLBACK: &str = "/etc/udhcpd.conf";
const UDHCPD_LOG: &str = "/tmp/udhcpd.log";
const IW_BIN: &str = "/usr/bin/iw";
const CARRIER_TIMEOUT_MS: u64 = 1_000;

pub fn validate_iface_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 15
        && !name.starts_with('-')
        && !matches!(name, "." | "..")
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.'))
}

fn uid_allowed(uid: u32) -> bool {
    // SAFETY: POSIX geteuid(2).
    uid == 0 || uid == unsafe { libc::geteuid() }
}

/// Accept regular root/euid-owned non-writable binaries AND single-hop BusyBox applet symlinks.
pub fn is_safe_exec_bin(path: &Path) -> bool {
    let Ok(m) = fs::symlink_metadata(path) else {
        return false;
    };
    if !uid_allowed(m.uid()) {
        return false;
    }
    if m.file_type().is_file() {
        let mode = m.permissions().mode();
        return (mode & 0o111) != 0 && (mode & 0o022) == 0;
    }
    if !m.file_type().is_symlink() {
        return false;
    }
    let Ok(target) = fs::read_link(path) else {
        return false;
    };
    let ts = target.to_string_lossy();
    let Some(parent) = path.parent() else {
        return false;
    };
    if ts.is_empty() || ts.split('/').any(|s| s == "..") {
        return false;
    }
    let resolved = if target.is_absolute() {
        if !(target.starts_with(parent)
            || ["/bin/", "/sbin/", "/usr/bin/", "/usr/sbin/"]
                .iter()
                .any(|p| target.starts_with(p)))
        {
            return false;
        }
        target
    } else if target.components().count() == 1 {
        parent.join(target)
    } else {
        return false;
    };
    fs::symlink_metadata(&resolved).is_ok_and(|tm| {
        let mode = tm.permissions().mode();
        tm.file_type().is_file()
            && !tm.file_type().is_symlink()
            && uid_allowed(tm.uid())
            && (mode & 0o111) != 0
            && (mode & 0o022) == 0
    })
}

pub(crate) fn run_quiet(bin: &Path, args: &[&str]) -> bool {
    Command::new(bin)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

pub(crate) fn write_sysctl(p: &Path, val: &str) {
    if let Ok(mut f) = OpenOptions::new()
        .write(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(p)
    {
        let _ = f.write_all(format!("{val}\n").as_bytes());
    }
}

/// Fail-closed PID liveness and `comm` verification: returns `false` if `/proc/<pid>/comm`
/// is unreadable when `comm` is requested (never signals an unverified PID).
pub fn pid_alive(proc_dir: &Path, pid: libc::pid_t, comm: Option<&str>) -> bool {
    if pid <= 1 {
        return false;
    }
    // SAFETY: kill(pid, 0) checks liveness only.
    if unsafe { libc::kill(pid, 0) } != 0
        && std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH)
    {
        return false;
    }
    if let Some(b) = read_no_symlink(&proc_dir.join(pid.to_string()).join("status"), 4096)
        && String::from_utf8_lossy(&b).lines().any(|l| {
            l.strip_prefix("State:")
                .is_some_and(|r| r.trim_start().starts_with('Z'))
        })
    {
        return false;
    }
    comm.is_none_or(|want| {
        read_first_line(&proc_dir.join(pid.to_string()).join("comm"), 64)
            .is_some_and(|a| a.starts_with(want))
    })
}

/// Directory-based RAII mutual-exclusion lock shared with `mzdd` (`/run/mzd-init/wifi-ap-ctl.lock`).
pub struct WifiApLock(PathBuf);

impl WifiApLock {
    pub fn acquire(lock_dir: &Path, proc_dir: &Path) -> Result<Self, String> {
        if let Some(p) = lock_dir.parent() {
            let _ = fs::create_dir_all(p);
        }
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut no_pid: Option<Instant> = None;
        loop {
            if fs::symlink_metadata(lock_dir).is_ok_and(|m| m.file_type().is_symlink()) {
                return Err(format!("refusing symlink lock {}", lock_dir.display()));
            }
            match fs::create_dir(lock_dir) {
                Ok(()) => {
                    let _ = write_atomic(
                        &lock_dir.join("pid"),
                        format!("{}\n", std::process::id()).as_bytes(),
                        0o644,
                    );
                    return Ok(Self(lock_dir.to_path_buf()));
                }
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                    let pf = lock_dir.join("pid");
                    let stale = match read_first_line(&pf, 32).and_then(|s| s.parse().ok()) {
                        Some(pid) => {
                            no_pid = None;
                            !pid_alive(proc_dir, pid, None)
                        }
                        None => {
                            no_pid.get_or_insert_with(Instant::now).elapsed()
                                >= Duration::from_millis(500)
                        }
                    };
                    if stale {
                        let _ = fs::remove_file(&pf);
                        let _ = fs::remove_dir(lock_dir);
                        no_pid = None;
                        continue;
                    }
                    if Instant::now() >= deadline {
                        return Err("wifi-ap lock timeout".into());
                    }
                    thread::sleep(Duration::from_millis(25));
                }
                Err(e) => return Err(e.to_string()),
            }
        }
    }
}

impl Drop for WifiApLock {
    fn drop(&mut self) {
        let _ = fs::remove_file(self.0.join("pid"));
        let _ = fs::remove_dir(&self.0);
    }
}

fn stop_daemon(pidfile: &Path, comm: &str, proc_dir: &Path) {
    if let Some(pid) = read_first_line(pidfile, 32).and_then(|s| s.parse().ok())
        && pid_alive(proc_dir, pid, Some(comm))
    {
        // SAFETY: Verified PID > 1 matching comm.
        unsafe { libc::kill(pid, libc::SIGTERM) };
        let end = Instant::now() + Duration::from_millis(500);
        while Instant::now() < end && pid_alive(proc_dir, pid, Some(comm)) {
            thread::sleep(Duration::from_millis(20));
        }
        if pid_alive(proc_dir, pid, Some(comm)) {
            // SAFETY: Escalate after 500 ms SIGTERM grace.
            unsafe { libc::kill(pid, libc::SIGKILL) };
            thread::sleep(Duration::from_millis(100));
        }
    }
    let _ = fs::remove_file(pidfile);
}

fn flush_sta_ipv4(iface: &str) {
    let ip_bin = Path::new("ip");
    for _ in 0..8 {
        if !run_quiet(ip_bin, &["-4", "route", "del", "default", "dev", iface]) {
            break;
        }
    }
    let _ = run_quiet(ip_bin, &["-4", "addr", "flush", "dev", iface]);
}

fn set_sleep_auth_zero() {
    if let Ok(rd) = fs::read_dir(DEBUGFS_IEEE80211) {
        for e in rd.flatten() {
            if e.file_name().to_str().is_some_and(|s| s.starts_with("phy")) {
                write_sysctl(&e.path().join("wlcore/sleep_auth"), "0");
            }
        }
    }
}

/// Build the `hostapd` CLI argument vector, including `-f <log_path>` strictly when the log
/// target was validated as a regular non-symlink file.
pub fn build_hostapd_args(
    pidfile: &Path,
    log_path: Option<&Path>,
    conf_path: &Path,
) -> Vec<OsString> {
    let mut args: Vec<OsString> = vec![
        OsString::from("-B"),
        OsString::from("-t"),
        OsString::from("-P"),
        pidfile.as_os_str().to_os_string(),
    ];
    if let Some(lp) = log_path {
        args.push(OsString::from("-f"));
        args.push(lp.as_os_str().to_os_string());
    }
    args.push(conf_path.as_os_str().to_os_string());
    args
}

pub fn pause_ap(iface: &str, sta_iface: &str) -> Result<String, String> {
    if !validate_iface_name(iface) || !validate_iface_name(sta_iface) {
        return Err("invalid iface".into());
    }
    if sta_iface != iface {
        let msg = format!("MZD_WIFI_AP_NOOP: action=pause iface={iface} sta_iface={sta_iface}");
        println!("{msg}");
        return Ok(msg);
    }
    let run_init = Path::new(RUN_INIT_DIR);
    let proc_dir = Path::new(PROC_DIR);
    let _lk = WifiApLock::acquire(&run_init.join("wifi-ap-ctl.lock"), proc_dir)?;
    write_atomic(
        &run_init.join("wifi-ap-sta-paused"),
        format!("iface={iface}\n").as_bytes(),
        0o644,
    )
    .map_err(|e| e.to_string())?;
    stop_daemon(&run_init.join("hostapd.pid"), "hostapd", proc_dir);
    stop_daemon(&run_init.join("udhcpd.pid"), "udhcpd", proc_dir);
    let _ = fs::remove_file(Path::new(HOSTAPD_CTRL_DIR).join(iface));
    flush_sta_ipv4(iface);
    let msg = format!("MZD_WIFI_AP_PAUSED: iface={iface}");
    println!("{msg}");
    Ok(msg)
}

/// Safely prepare `log_path` for `hostapd -f <log_path>` without following symlinks on either
/// the parent directory or the log file itself. Returns `(stdout, stderr, safe_for_f_flag)`:
/// when `safe_for_f_flag` is `true`, `log_path` is a verified regular non-symlink file with
/// `0o644` permissions; when `false`, `hostapd` must NOT be passed `-f <log_path>`.
pub fn prepare_hostapd_log(log_path: &Path) -> (Stdio, Stdio, bool) {
    let parent_ok = log_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .is_some_and(|parent| {
            fs::symlink_metadata(parent)
                .is_ok_and(|m| !m.file_type().is_symlink() && m.file_type().is_dir())
        });
    if !parent_ok {
        eprintln!(
            "mzd-net: WARNING: refusing hostapd log {} (missing or symlink parent); omitting -f",
            log_path.display()
        );
        return (Stdio::null(), Stdio::null(), false);
    }
    if fs::symlink_metadata(log_path)
        .is_ok_and(|m| m.file_type().is_symlink() || !m.file_type().is_file())
    {
        eprintln!(
            "mzd-net: WARNING: refusing hostapd log {} (symlink or non-regular file); omitting -f",
            log_path.display()
        );
        return (Stdio::null(), Stdio::null(), false);
    }
    let f = match OpenOptions::new()
        .create(true)
        .append(true)
        .mode(0o644)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(log_path)
    {
        Ok(f) => f,
        Err(err) => {
            eprintln!(
                "mzd-net: WARNING: failed to open hostapd log {} ({err}); omitting -f",
                log_path.display()
            );
            return (Stdio::null(), Stdio::null(), false);
        }
    };
    if !f.metadata().is_ok_and(|m| m.file_type().is_file()) {
        eprintln!(
            "mzd-net: WARNING: refusing non-regular hostapd log {}; omitting -f",
            log_path.display()
        );
        return (Stdio::null(), Stdio::null(), false);
    }
    let stderr = f.try_clone().map_or_else(|_| Stdio::null(), Stdio::from);
    (Stdio::from(f), stderr, true)
}

pub fn resume_ap(iface: &str, sta_iface: &str) -> Result<String, String> {
    if !validate_iface_name(iface) || !validate_iface_name(sta_iface) {
        return Err("invalid iface".into());
    }
    if sta_iface != iface {
        let msg = format!("MZD_WIFI_AP_NOOP: action=resume iface={iface} sta_iface={sta_iface}");
        println!("{msg}");
        return Ok(msg);
    }
    let run_init = Path::new(RUN_INIT_DIR);
    let proc_dir = Path::new(PROC_DIR);
    let hostapd_bin = Path::new(HOSTAPD_BIN);
    let hostapd_conf = Path::new(HOSTAPD_CONF);
    let hostapd_log = Path::new(HOSTAPD_LOG);
    let udhcpd_bin = Path::new(UDHCPD_BIN);
    let ip_bin = Path::new("ip");
    let iw_bin = Path::new(IW_BIN);

    let _lk = WifiApLock::acquire(&run_init.join("wifi-ap-ctl.lock"), proc_dir)?;
    if !is_safe_exec_bin(hostapd_bin)
        || !fs::symlink_metadata(hostapd_conf).is_ok_and(|m| m.file_type().is_file())
    {
        return Err("hostapd binary or config invalid".into());
    }
    let hap_pid = run_init.join("hostapd.pid");
    stop_daemon(&hap_pid, "hostapd", proc_dir);
    stop_daemon(&run_init.join("udhcpd.pid"), "udhcpd", proc_dir);
    let _ = fs::remove_file(Path::new(HOSTAPD_CTRL_DIR).join(iface));

    let _ = run_quiet(ip_bin, &["link", "set", iface, "down"]);
    flush_sta_ipv4(iface);
    if iw_bin.exists() {
        let _ = run_quiet(iw_bin, &["dev", iface, "set", "type", "__ap"]);
    }
    let v6 = proc_dir.join(format!("sys/net/ipv6/conf/{iface}"));
    write_sysctl(&v6.join("accept_ra"), "0");
    write_sysctl(&v6.join("disable_ipv6"), "1");
    set_sleep_auth_zero();
    if !run_quiet(ip_bin, &["addr", "replace", AP_CIDR, "dev", iface]) {
        let _ = run_quiet(ip_bin, &["addr", "add", AP_CIDR, "dev", iface]);
    }
    let (hap_stdout, hap_stderr, use_log_file) = prepare_hostapd_log(hostapd_log);
    let hap_args = build_hostapd_args(&hap_pid, use_log_file.then_some(hostapd_log), hostapd_conf);
    let ok = Command::new(hostapd_bin)
        .args(&hap_args)
        .stdin(Stdio::null())
        .stdout(hap_stdout)
        .stderr(hap_stderr)
        .status()
        .is_ok_and(|s| s.success());
    if !ok {
        return Err("hostapd restart failed".into());
    }

    let _ = run_quiet(ip_bin, &["addr", "replace", AP_CIDR, "dev", iface]);
    if iw_bin.exists() {
        let _ = run_quiet(iw_bin, &["dev", iface, "set", "power_save", "off"]);
    }
    set_sleep_auth_zero();

    let uconf = [Path::new(UDHCPD_CONF_PATH), Path::new(UDHCPD_CONF_FALLBACK)]
        .into_iter()
        .find(|c| fs::symlink_metadata(c).is_ok_and(|m| m.file_type().is_file()));
    if let Some(conf) = uconf {
        if !is_safe_exec_bin(udhcpd_bin) {
            return Err(format!(
                "unsafe or missing udhcpd binary {}",
                udhcpd_bin.display()
            ));
        }
        let mut cmd = Command::new(udhcpd_bin);
        if udhcpd_supports_fast_arp(udhcpd_bin) {
            cmd.args(["-a", "0"]);
        }
        let udhcpd_log = Path::new(UDHCPD_LOG);
        let u_ok = cmd
            .arg(conf)
            .stdin(Stdio::null())
            .stdout(open_append_log(udhcpd_log))
            .stderr(open_append_log(udhcpd_log))
            .status()
            .is_ok_and(|s| s.success());
        if !u_ok {
            return Err("udhcpd restart failed".into());
        }
    }

    let carrier = Path::new(SYS_NET_DIR).join(iface).join("carrier");
    let end = Instant::now() + Duration::from_millis(CARRIER_TIMEOUT_MS);
    let mut carrier_up = false;
    while Instant::now() <= end {
        if read_first_line(&carrier, 16).as_deref() == Some("1") {
            carrier_up = true;
            break;
        }
        thread::sleep(Duration::from_millis(20));
    }
    if !carrier_up {
        return Err(format!("no {iface} carrier after resume"));
    }
    let _ = fs::remove_file(run_init.join("wifi-ap-sta-paused"));
    let msg = format!("MZD_WIFI_AP_RESUMED: iface={iface}");
    println!("{msg}");
    Ok(msg)
}

pub fn status_ap(iface: &str) -> Result<String, String> {
    if !validate_iface_name(iface) {
        return Err("invalid iface".into());
    }
    let run_init = Path::new(RUN_INIT_DIR);
    let proc_dir = Path::new(PROC_DIR);
    let paused = u8::from(
        fs::symlink_metadata(run_init.join("wifi-ap-sta-paused"))
            .is_ok_and(|m| m.file_type().is_file()),
    );
    let hap = read_first_line(&run_init.join("hostapd.pid"), 32)
        .and_then(|s| s.parse().ok())
        .is_some_and(|pid| pid_alive(proc_dir, pid, Some("hostapd")));
    let udh = read_first_line(&run_init.join("udhcpd.pid"), 32)
        .and_then(|s| s.parse().ok())
        .is_some_and(|pid| pid_alive(proc_dir, pid, Some("udhcpd")));
    let carrier = read_first_line(&Path::new(SYS_NET_DIR).join(iface).join("carrier"), 16)
        .unwrap_or_else(|| "unknown".into());
    let msg = format!(
        "MZD_WIFI_AP_STATUS: iface={iface} paused={paused} hostapd={} udhcpd={} carrier={carrier}",
        if hap { "up" } else { "down" },
        if udh { "up" } else { "down" }
    );
    println!("{msg}");
    Ok(msg)
}
