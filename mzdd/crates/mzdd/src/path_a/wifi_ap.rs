// SPDX-License-Identifier: GPL-3.0-or-later
//! Zero-fork `wlan0` `IFF_UP` ioctl control and symmetrical Wi-Fi AP recovery across ACC-OFF/ON.

use super::diag::{
    is_pid_gone_or_zombie, is_regular_non_symlink_file, remove_non_symlink_if_exists,
    stop_process_from_pidfile,
};
use super::spawn_and_wait_logged;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

pub(crate) const HOSTAPD_PID_PATH: &str = "/run/mzd-init/hostapd.pid";
pub(crate) const HOSTAPD_BIN_PATH: &str = "/usr/sbin/hostapd";
pub(crate) const HOSTAPD_CONF_PATH: &str = "/tmp/hostapd.conf";
pub(crate) const HOSTAPD_LOG_PATH: &str = "/tmp/hostapd.log";
pub(crate) const HOSTAPD_CTRL_SOCK_PATH: &str = "/var/run/hostapd/wlan0";
pub(crate) const BUSYBOX_BIN_PATH: &str = "/bin/busybox";
pub(crate) const IW_BIN_PATH: &str = "/usr/bin/iw";
pub(crate) const WIFI_AP_IP_CIDR: &str = "192.168.100.1/24";

/// Immediately signal `hostapd` (`SIGTERM` -> 802.11 Deauth to connected phones) on ACC-OFF.
pub(crate) fn stop_hostapd_for_acc_off() -> Option<libc::pid_t> {
    stop_process_from_pidfile(Path::new(HOSTAPD_PID_PATH))
}

/// Bring `wlan0` down directly via `SIOCSIFFLAGS` clearing `IFF_UP` (zero shell fork!).
/// Returns `Ok(true)` if `IFF_UP` was cleared, `Ok(false)` if already down or interface absent.
pub(crate) fn bring_wlan0_down_ioctl() -> Result<bool, String> {
    set_iface_up_ioctl("wlan0", false)
}

/// Bring `wlan0` up directly via `SIOCSIFFLAGS` setting `IFF_UP` (zero shell fork!).
/// Returns `Ok(true)` if `IFF_UP` was set, `Ok(false)` if already up or interface absent.
pub(crate) fn bring_wlan0_up_ioctl() -> Result<bool, String> {
    set_iface_up_ioctl("wlan0", true)
}

#[cfg(target_os = "linux")]
fn set_iface_up_ioctl(ifname: &str, up: bool) -> Result<bool, String> {
    if ifname.is_empty() || ifname.len() >= libc::IFNAMSIZ || ifname.contains('\0') {
        return Err(format!("invalid interface name: {ifname:?}"));
    }
    struct FdGuard(libc::c_int);
    impl Drop for FdGuard {
        fn drop(&mut self) {
            if self.0 >= 0 {
                unsafe {
                    libc::close(self.0);
                }
            }
        }
    }
    let fd = unsafe { libc::socket(libc::AF_INET, libc::SOCK_DGRAM | libc::SOCK_CLOEXEC, 0) };
    if fd < 0 {
        return Err(format!(
            "socket(AF_INET, SOCK_DGRAM): {}",
            std::io::Error::last_os_error()
        ));
    }
    let guard = FdGuard(fd);
    let mut ifr: libc::ifreq = unsafe { std::mem::zeroed() };
    for (dst, &src) in ifr.ifr_name.iter_mut().zip(ifname.as_bytes().iter()) {
        *dst = src as libc::c_char;
    }
    let grc = unsafe { libc::ioctl(guard.0, libc::SIOCGIFFLAGS as _, &mut ifr) };
    if grc != 0 {
        let err = std::io::Error::last_os_error();
        if err.raw_os_error() == Some(libc::ENODEV) {
            return Ok(false);
        }
        return Err(format!("SIOCGIFFLAGS({ifname}): {err}"));
    }
    let cur_flags = unsafe { ifr.ifr_ifru.ifru_flags };
    let is_up = (cur_flags & (libc::IFF_UP as libc::c_short)) != 0;
    if is_up == up {
        return Ok(false);
    }
    ifr.ifr_ifru.ifru_flags = if up {
        cur_flags | (libc::IFF_UP as libc::c_short)
    } else {
        cur_flags & !(libc::IFF_UP as libc::c_short)
    };
    let src = unsafe { libc::ioctl(guard.0, libc::SIOCSIFFLAGS as _, &mut ifr) };
    if src != 0 {
        let label = if up { "IFF_UP" } else { "~IFF_UP" };
        return Err(format!(
            "SIOCSIFFLAGS({ifname}, {label}): {}",
            std::io::Error::last_os_error()
        ));
    }
    Ok(true)
}

#[cfg(not(target_os = "linux"))]
fn set_iface_up_ioctl(_ifname: &str, _up: bool) -> Result<bool, String> {
    Ok(false)
}

/// Symmetrical Wi-Fi AP recovery after a cancelled ACC-OFF (e.g. Mazda starter crank-sag > 3 s,
/// ignition OFF->ON within VIP hold window, or late ACC-ON after Stealth Pre-Wake).
///
/// Runs on a short-lived background thread (`mzd-ap-recover`) so `mzdd`'s main reactor loop never
/// stalls on `hostapd` firmware bring-up (~750 ms). Guards against double-bounce OFF->ON->OFF races
/// via `recover_gen`: if a newer ACC-OFF incremented `recover_gen` while `hostapd` was starting,
/// tears the AP back down immediately!
pub(crate) fn spawn_wifi_ap_recovery_after_cancelled_acc_off(
    prev_hostapd_pid: Option<libc::pid_t>,
    recover_gen: Arc<AtomicU64>,
    expected_gen: u64,
) -> bool {
    if !is_regular_non_symlink_file(Path::new(HOSTAPD_BIN_PATH))
        || !is_regular_non_symlink_file(Path::new(HOSTAPD_CONF_PATH))
    {
        return false;
    }
    match std::thread::Builder::new()
        .name("mzd-ap-recover".to_owned())
        .spawn(move || {
            recover_wifi_ap_blocking(prev_hostapd_pid, &recover_gen, expected_gen);
        }) {
        Ok(_) => true,
        Err(e) => {
            eprintln!("mzdd: WARNING: failed to spawn mzd-ap-recover thread: {e}");
            false
        }
    }
}

fn recover_wifi_ap_blocking(
    prev_hostapd_pid: Option<libc::pid_t>,
    recover_gen: &AtomicU64,
    expected_gen: u64,
) {
    // 1. Wait briefly for prior `hostapd` SIGTERM exit so nl80211 AP interface & control socket
    //    are completely released before relaunching (bounded 500 ms + SIGKILL fallback).
    if let Some(pid) = prev_hostapd_pid {
        let deadline = Instant::now() + Duration::from_millis(500);
        while !is_pid_gone_or_zombie(pid) && Instant::now() < deadline {
            if recover_gen.load(Ordering::Acquire) != expected_gen {
                return;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        if !is_pid_gone_or_zombie(pid) {
            let _ = unsafe { libc::kill(pid, libc::SIGKILL) };
            let kill_deadline = Instant::now() + Duration::from_millis(100);
            while !is_pid_gone_or_zombie(pid) && Instant::now() < kill_deadline {
                std::thread::sleep(Duration::from_millis(5));
            }
        }
    }
    if recover_gen.load(Ordering::Acquire) != expected_gen {
        return;
    }
    if !is_regular_non_symlink_file(Path::new(HOSTAPD_BIN_PATH))
        || !is_regular_non_symlink_file(Path::new(HOSTAPD_CONF_PATH))
    {
        return;
    }

    // 2. Clean stale PID/control socket files (non-symlink only) and re-assert IPv6 nodad + IFF_UP.
    remove_non_symlink_if_exists(Path::new(HOSTAPD_PID_PATH));
    remove_non_symlink_if_exists(Path::new(HOSTAPD_CTRL_SOCK_PATH));
    for sysctl in [
        "/proc/sys/net/ipv6/conf/wlan0/dad_transmits",
        "/proc/sys/net/ipv6/conf/wlan0/accept_dad",
    ] {
        if is_regular_non_symlink_file(Path::new(sysctl)) {
            let _ = std::fs::write(sysctl, b"0\n");
        }
    }
    if let Err(e) = bring_wlan0_up_ioctl() {
        eprintln!("mzdd: WARNING: AP recovery failed to raise wlan0 IFF_UP: {e}");
    }

    // 3. Relaunch `hostapd -B` cleanly (reaped via `.status()`, stdout/stderr appended to
    //    non-symlink `/tmp/hostapd.log` or `/dev/null` so background daemon never holds a pipe).
    let open_log = || -> Stdio {
        let log_path = Path::new(HOSTAPD_LOG_PATH);
        let symlink_safe = std::fs::symlink_metadata(log_path)
            .map(|m| !m.file_type().is_symlink() && m.file_type().is_file())
            .unwrap_or(true);
        if symlink_safe {
            if let Ok(f) = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(log_path)
            {
                return Stdio::from(f);
            }
        }
        Stdio::null()
    };
    match Command::new(HOSTAPD_BIN_PATH)
        .args(["-B", "-P", HOSTAPD_PID_PATH, HOSTAPD_CONF_PATH])
        .stdin(Stdio::null())
        .stdout(open_log())
        .stderr(open_log())
        .status()
    {
        Ok(st) if st.success() => {
            // 4. Re-assert static AP IPv4 (`192.168.100.1/24`) & disable power_save on `wlan0`.
            if is_regular_non_symlink_file(Path::new(BUSYBOX_BIN_PATH)) {
                let ip_args = [
                    "ip".to_owned(),
                    "addr".to_owned(),
                    "replace".to_owned(),
                    WIFI_AP_IP_CIDR.to_owned(),
                    "dev".to_owned(),
                    "wlan0".to_owned(),
                ];
                if let Err(e) = spawn_and_wait_logged(BUSYBOX_BIN_PATH, &ip_args) {
                    eprintln!("mzdd: WARNING: AP recovery ip addr replace failed: {e}");
                }
            }
            if is_regular_non_symlink_file(Path::new(IW_BIN_PATH)) {
                let iw_args = [
                    "dev".to_owned(),
                    "wlan0".to_owned(),
                    "set".to_owned(),
                    "power_save".to_owned(),
                    "off".to_owned(),
                ];
                if let Err(e) = spawn_and_wait_logged(IW_BIN_PATH, &iw_args) {
                    eprintln!("mzdd: WARNING: AP recovery wlan0 power_save off failed: {e}");
                }
            }
            eprintln!("mzdd: Wi-Fi AP recovered after cancelled ACC-OFF");
        }
        Ok(st) => {
            eprintln!("mzdd: WARNING: AP recovery hostapd exited non-zero: {st}");
        }
        Err(e) => {
            eprintln!("mzdd: WARNING: AP recovery failed to launch hostapd: {e}");
        }
    }

    // 5. Double-bounce race guard: if ACC dropped OFF *again* while `hostapd -B` was booting,
    //    immediately tear the AP back down so RF stays off!
    if recover_gen.load(Ordering::Acquire) != expected_gen {
        let _ = stop_hostapd_for_acc_off();
        if let Err(e) = bring_wlan0_down_ioctl() {
            eprintln!("mzdd: WARNING: AP double-bounce teardown wlan0 down failed: {e}");
        }
    }
}
