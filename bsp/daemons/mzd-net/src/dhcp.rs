// SPDX-License-Identifier: GPL-3.0-or-later
//! BusyBox `udhcpd` config generation, `-a 0` fast-ARP detection, and zero-write lease sync.

use crate::identity::{normalize_unicast_mac, read_first_line, validate_ap_dhcp_ip};
use std::collections::HashSet;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU32, Ordering};
use std::thread;
use std::time::Duration;

pub const DEFAULT_DHCP_LEASES_PERSIST: &str = "/var/lib/mzd/system/dhcp-leases.txt";
pub const DEFAULT_UDHCPD_LEASES_BIN: &str = "/var/lib/misc/udhcpd.leases";
pub const DEFAULT_UDHCPD_NOTIFY_BIN: &str = "/usr/sbin/mzd-lease-sync";
pub const UDHCPD_CONF_PATH: &str = "/tmp/udhcpd.conf";
pub const UDHCPD_PID_PATH: &str = "/run/mzd-init/udhcpd.pid";

static TMP_SEQ: AtomicU32 = AtomicU32::new(1);

pub fn write_atomic(p: &Path, data: &[u8], mode: u32) -> std::io::Result<()> {
    if fs::symlink_metadata(p).is_ok_and(|m| m.file_type().is_symlink() || m.file_type().is_dir()) {
        return Err(std::io::Error::from(std::io::ErrorKind::InvalidInput));
    }
    let parent = p
        .parent()
        .ok_or_else(|| std::io::Error::from(std::io::ErrorKind::InvalidInput))?;
    fs::create_dir_all(parent)?;
    let name = p.file_name().and_then(|n| n.to_str()).unwrap_or("tmp");
    let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp = parent.join(format!(".{name}.tmp.{}.{seq}", std::process::id()));
    let _ = fs::remove_file(&tmp);
    let mut f = OpenOptions::new()
        .write(true)
        .create_new(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .mode(mode)
        .open(&tmp)?;
    if let Err(e) = f.write_all(data) {
        let _ = fs::remove_file(&tmp);
        return Err(e);
    }
    drop(f);
    let _ = fs::set_permissions(&tmp, fs::Permissions::from_mode(mode));
    fs::rename(&tmp, p).inspect_err(|_| {
        let _ = fs::remove_file(&tmp);
    })
}

pub fn generate_udhcpd_conf(
    out_conf: &Path,
    leases_txt: &Path,
    notify_file: &str,
    max_entries: usize,
) -> Result<(), String> {
    let mut body = String::from(
        "interface wlan0\nstart 192.168.100.100\nend 192.168.100.200\n\
         opt subnet 255.255.255.0\nopt lease 86400\nauto_time 15\n\
         pidfile /run/mzd-init/udhcpd.pid\nlease_file /var/lib/misc/udhcpd.leases\n",
    );
    if !notify_file.is_empty() && notify_file != "none" {
        body.push_str(&format!("notify_file {notify_file}\n"));
    }
    if fs::symlink_metadata(leases_txt).is_ok_and(|m| m.file_type().is_file())
        && let Ok(raw) = fs::read_to_string(leases_txt)
    {
        let (mut macs, mut ips, mut n) = (HashSet::new(), HashSet::new(), 0usize);
        for line in raw.lines() {
            if n >= max_entries {
                break;
            }
            let mut t = line.split_ascii_whitespace();
            let (Some(m), Some(ip)) = (t.next(), t.next()) else {
                continue;
            };
            if m.starts_with('#') || !validate_ap_dhcp_ip(ip) {
                continue;
            }
            if let Some(norm) = normalize_unicast_mac(m)
                && macs.insert(norm.clone())
                && ips.insert(ip.to_owned())
            {
                body.push_str(&format!("static_lease {norm} {ip}\n"));
                n += 1;
            }
        }
    }
    write_atomic(out_conf, body.as_bytes(), 0o644).map_err(|e| e.to_string())
}

pub fn udhcpd_supports_fast_arp(bin: &Path) -> bool {
    Command::new(bin)
        .arg("--help")
        .stdin(Stdio::null())
        .output()
        .is_ok_and(|o| {
            String::from_utf8_lossy(&o.stdout).contains("-a ")
                || String::from_utf8_lossy(&o.stderr).contains("-a ")
        })
}

pub fn merge_dhcp_leases(dumpleases: &str, existing: &str, max_entries: usize) -> String {
    let (mut active, mut expired) = (Vec::new(), Vec::new());
    for line in dumpleases.lines() {
        let t: Vec<&str> = line.split_ascii_whitespace().collect();
        if t.len() < 2
            || matches!(t[0], "Mac" | "MAC")
            || t[0].starts_with('#')
            || !validate_ap_dhcp_ip(t[1])
        {
            continue;
        }
        if let Some(m) = normalize_unicast_mac(t[0]) {
            if t[2..].contains(&"expired") {
                expired.push((m, t[1].to_owned()));
            } else {
                active.push((m, t[1].to_owned()));
            }
        }
    }
    let (mut macs, mut ips, mut out, mut n) =
        (HashSet::new(), HashSet::new(), String::new(), 0usize);
    let mut push = |m: &str, ip: &str| {
        if n < max_entries
            && validate_ap_dhcp_ip(ip)
            && let Some(norm) = normalize_unicast_mac(m)
            && macs.insert(norm.clone())
            && ips.insert(ip.to_owned())
        {
            out.push_str(&format!("{norm} {ip}\n"));
            n += 1;
        }
    };
    for (m, ip) in active.iter().chain(expired.iter()) {
        push(m, ip);
    }
    for line in existing.lines() {
        let mut t = line.split_ascii_whitespace();
        if let (Some(m), Some(ip)) = (t.next(), t.next())
            && !m.starts_with('#')
        {
            push(m, ip);
        }
    }
    out
}

pub fn sync_udhcpd_leases(
    lease_file: &Path,
    dst: &Path,
    run_init: &Path,
    max_entries: usize,
) -> Result<(), String> {
    if run_init.join("live-usb-zero-write").is_file() {
        return Ok(());
    }
    if run_init.join("p3-persist-active").is_file() && !run_init.join("p4-rw-ready").is_file() {
        return Ok(());
    }
    let is_sym = |p: &Path| fs::symlink_metadata(p).is_ok_and(|m| m.file_type().is_symlink());
    if is_sym(lease_file) || is_sym(dst) || dst.parent().is_none_or(|p| is_sym(p) || !p.is_dir()) {
        return Err("refusing invalid or symlink lease path".to_owned());
    }
    if !fs::symlink_metadata(lease_file).is_ok_and(|m| m.file_type().is_file() && m.len() > 0) {
        return Ok(());
    }
    let lf = lease_file.to_string_lossy();
    let dump = Command::new("/bin/busybox")
        .args(["dumpleases", "-f", &lf])
        .stdin(Stdio::null())
        .output()
        .ok()
        .filter(|o| o.status.success())
        .or_else(|| {
            Command::new("dumpleases")
                .args(["-f", &lf])
                .stdin(Stdio::null())
                .output()
                .ok()
                .filter(|o| o.status.success())
        });
    let Some(out) = dump else { return Ok(()) };
    let existing = fs::read_to_string(dst).unwrap_or_default();
    let merged = merge_dhcp_leases(
        &String::from_utf8_lossy(&out.stdout),
        &existing,
        max_entries,
    );
    if !merged.is_empty() && merged != existing {
        write_atomic(dst, merged.as_bytes(), 0o600).map_err(|e| e.to_string())?;
        // SAFETY: POSIX sync(2).
        unsafe { libc::sync() };
    }
    Ok(())
}

/// Signal verified `udhcpd` (`SIGUSR1`) to flush leases issued during RO boot, then persist them.
pub fn trigger_udhcpd_lease_sync() -> Result<(), String> {
    if let Some(pid) = read_first_line(Path::new(UDHCPD_PID_PATH), 32)
        .and_then(|s| s.parse::<libc::pid_t>().ok())
        .filter(|&p| p > 1)
        && read_first_line(&Path::new("/proc").join(pid.to_string()).join("comm"), 64)
            .is_some_and(|c| c.starts_with("udhcpd"))
    {
        // SAFETY: Verified udhcpd PID > 1 matching /proc/<pid>/comm.
        unsafe { libc::kill(pid, libc::SIGUSR1) };
        thread::sleep(Duration::from_millis(50));
    }
    sync_udhcpd_leases(
        Path::new(DEFAULT_UDHCPD_LEASES_BIN),
        Path::new(DEFAULT_DHCP_LEASES_PERSIST),
        Path::new("/run/mzd-init"),
        8,
    )
}

pub fn open_append_log(p: &Path) -> Stdio {
    if !fs::symlink_metadata(p).is_ok_and(|m| m.file_type().is_symlink() || m.file_type().is_dir())
        && let Ok(f) = OpenOptions::new()
            .create(true)
            .append(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
            .open(p)
    {
        return Stdio::from(f);
    }
    Stdio::null()
}
