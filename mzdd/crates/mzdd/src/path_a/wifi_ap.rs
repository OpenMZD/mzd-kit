// SPDX-License-Identifier: GPL-3.0-or-later
//! Zero-fork `wlan0` `IFF_UP` ioctl control and symmetrical Wi-Fi AP recovery across ACC-OFF/ON.

use super::diag::{
    is_pid_gone_or_zombie, is_regular_non_symlink_file, remove_non_symlink_if_exists,
    stop_process_from_pidfile,
};
use super::spawn_and_wait_logged;
use std::io::ErrorKind;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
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
pub(crate) const WLAN0_DISABLE_IPV6_PATH: &str = "/proc/sys/net/ipv6/conf/wlan0/disable_ipv6";
pub(crate) const WIFI_AP_STA_PAUSED_PATH: &str = "/run/mzd-init/wifi-ap-sta-paused";
pub(crate) const WIFI_AP_CTL_LOCK_DIR: &str = "/run/mzd-init/wifi-ap-ctl.lock";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ApRecoveryCancel {
    None,
    GenerationChanged,
    StaPaused,
}

fn check_recovery_cancel(
    recover_gen: &AtomicU64,
    expected_gen: u64,
    pause_marker: &Path,
) -> ApRecoveryCancel {
    if recover_gen.load(Ordering::Acquire) != expected_gen {
        ApRecoveryCancel::GenerationChanged
    } else if is_wifi_ap_sta_paused_at(pause_marker) {
        ApRecoveryCancel::StaPaused
    } else {
        ApRecoveryCancel::None
    }
}

/// Shared mkdir-based lock matching `/usr/sbin/mzd-wifi-ap` (`/run/mzd-init/wifi-ap-ctl.lock`)
/// so AP recovery and post-drive STA `pause`/`resume` transitions are strictly serialized.
struct WifiApLockGuard {
    lock_dir: PathBuf,
}

impl WifiApLockGuard {
    fn acquire(
        lock_dir: &Path,
        recover_gen: &AtomicU64,
        expected_gen: u64,
        timeout: Duration,
    ) -> Option<Self> {
        let parent = lock_dir.parent()?;
        let parent_meta = std::fs::symlink_metadata(parent).ok()?;
        if parent_meta.file_type().is_symlink() || !parent_meta.file_type().is_dir() {
            return None;
        }
        let deadline = Instant::now() + timeout;
        loop {
            if recover_gen.load(Ordering::Acquire) != expected_gen {
                return None;
            }
            if let Ok(meta) = std::fs::symlink_metadata(lock_dir) {
                if meta.file_type().is_symlink() {
                    return None;
                }
            }
            match std::fs::create_dir(lock_dir) {
                Ok(()) => {
                    let pid_path = lock_dir.join("pid");
                    let _ = std::fs::write(&pid_path, format!("{}\n", std::process::id()));
                    return Some(Self {
                        lock_dir: lock_dir.to_path_buf(),
                    });
                }
                Err(e) if e.kind() == ErrorKind::AlreadyExists => {
                    if Self::try_reclaim_stale(lock_dir) {
                        continue;
                    }
                    if Instant::now() >= deadline {
                        return None;
                    }
                    std::thread::sleep(Duration::from_millis(20));
                }
                Err(_) => return None,
            }
        }
    }

    fn try_reclaim_stale(lock_dir: &Path) -> bool {
        let pid_path = lock_dir.join("pid");
        if !is_regular_non_symlink_file(&pid_path) {
            return false;
        }
        let Ok(raw) = std::fs::read_to_string(&pid_path) else {
            return false;
        };
        let Some(owner_pid) = raw.trim().parse::<libc::pid_t>().ok().filter(|&p| p > 1) else {
            return false;
        };
        if !is_pid_gone_or_zombie(owner_pid) {
            return false;
        }
        remove_non_symlink_if_exists(&pid_path);
        std::fs::remove_dir(lock_dir).is_ok()
    }
}

impl Drop for WifiApLockGuard {
    fn drop(&mut self) {
        remove_non_symlink_if_exists(&self.lock_dir.join("pid"));
        let _ = std::fs::remove_dir(&self.lock_dir);
    }
}

/// Returns `true` when `/usr/sbin/mzd-wifi-ap pause` has stamped its regular non-symlink pause
/// marker, signaling that post-drive STA owns `wlan0` and `mzdd` must not relaunch `hostapd`.
pub(crate) fn is_wifi_ap_sta_paused_at(path: &Path) -> bool {
    is_regular_non_symlink_file(path)
}

/// Enforce IPv4-only mode strictly on `wlan0` by writing `1` to `disable_ipv6` (symlink-safe).
/// Keeping the isolated CarPlay SoftAP IPv4-only guarantees iOS preserves WMM AC_VO (`0xC0`)
/// tagging on UDP TimeSync replies while leaving `eth0`, loopback, and system IPv6 untouched.
pub(crate) fn enforce_wlan0_ipv4_only_at(path: &Path) -> bool {
    if is_regular_non_symlink_file(path) {
        std::fs::write(path, b"1\n").is_ok()
    } else {
        false
    }
}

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
    if is_wifi_ap_sta_paused_at(Path::new(WIFI_AP_STA_PAUSED_PATH)) {
        return false;
    }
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

fn flush_wlan0_ipv4_state(busybox_bin: &Path) {
    if !is_regular_non_symlink_file(busybox_bin) {
        return;
    }
    for _ in 0..8 {
        match Command::new(busybox_bin)
            .args(["ip", "-4", "route", "del", "default", "dev", "wlan0"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
        {
            Ok(st) if st.success() => {}
            _ => break,
        }
    }
    let flush_args = [
        "ip".to_owned(),
        "-4".to_owned(),
        "addr".to_owned(),
        "flush".to_owned(),
        "dev".to_owned(),
        "wlan0".to_owned(),
    ];
    if let Err(e) = spawn_and_wait_logged(busybox_bin.to_string_lossy().as_ref(), &flush_args) {
        eprintln!("mzdd: WARNING: AP recovery ip -4 addr flush failed: {e}");
    }
}

fn apply_wlan0_ap_ipv4_and_power_save() {
    let busybox = Path::new(BUSYBOX_BIN_PATH);
    flush_wlan0_ipv4_state(busybox);
    if is_regular_non_symlink_file(busybox) {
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
}

fn teardown_cancelled_recovery(
    cancel: ApRecoveryCancel,
    stop_hostapd: impl FnOnce(),
    bring_wlan0_down: impl FnOnce(),
) {
    match cancel {
        ApRecoveryCancel::None => {}
        // On STA pause (`recover_gen == expected_gen`), stop only our just-spawned `hostapd` and
        // never yank `wlan0` down so a live STA client is never disrupted.
        ApRecoveryCancel::StaPaused => stop_hostapd(),
        ApRecoveryCancel::GenerationChanged => {
            stop_hostapd();
            bring_wlan0_down();
        }
    }
}

fn finish_after_hostapd_launch(
    hostapd_ok: bool,
    mut check_cancel: impl FnMut() -> ApRecoveryCancel,
    apply_ap_net: impl FnOnce(),
    stop_hostapd: impl FnOnce(),
    bring_wlan0_down: impl FnOnce(),
) -> ApRecoveryCancel {
    let pre_cancel = check_cancel();
    if pre_cancel != ApRecoveryCancel::None {
        teardown_cancelled_recovery(pre_cancel, stop_hostapd, bring_wlan0_down);
        return pre_cancel;
    }
    if hostapd_ok {
        apply_ap_net();
    }
    let post_cancel = check_cancel();
    if post_cancel != ApRecoveryCancel::None {
        teardown_cancelled_recovery(post_cancel, stop_hostapd, bring_wlan0_down);
        return post_cancel;
    }
    ApRecoveryCancel::None
}

fn wait_prev_hostapd_exit(
    prev_hostapd_pid: Option<libc::pid_t>,
    recover_gen: &AtomicU64,
    expected_gen: u64,
) -> bool {
    let Some(pid) = prev_hostapd_pid else {
        return true;
    };
    let deadline = Instant::now() + Duration::from_millis(500);
    while !is_pid_gone_or_zombie(pid) && Instant::now() < deadline {
        if check_recovery_cancel(
            recover_gen,
            expected_gen,
            Path::new(WIFI_AP_STA_PAUSED_PATH),
        ) != ApRecoveryCancel::None
        {
            return false;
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
    true
}

fn prepare_hostapd_log_at(log_path: &Path) -> (Stdio, Stdio, bool) {
    let parent_ok = log_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .is_some_and(|parent| {
            std::fs::symlink_metadata(parent)
                .is_ok_and(|m| !m.file_type().is_symlink() && m.file_type().is_dir())
        });
    if !parent_ok {
        eprintln!(
            "mzdd: WARNING: refusing hostapd log {} (missing or symlink parent); omitting -f",
            log_path.display()
        );
        return (Stdio::null(), Stdio::null(), false);
    }
    if std::fs::symlink_metadata(log_path)
        .is_ok_and(|m| m.file_type().is_symlink() || !m.file_type().is_file())
    {
        eprintln!(
            "mzdd: WARNING: refusing hostapd log {} (symlink or non-regular file); omitting -f",
            log_path.display()
        );
        return (Stdio::null(), Stdio::null(), false);
    }
    let f = match std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .mode(0o644)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(log_path)
    {
        Ok(f) => f,
        Err(err) => {
            eprintln!(
                "mzdd: WARNING: failed to open hostapd log {} ({err}); omitting -f",
                log_path.display()
            );
            return (Stdio::null(), Stdio::null(), false);
        }
    };
    if !f.metadata().is_ok_and(|m| m.file_type().is_file()) {
        eprintln!(
            "mzdd: WARNING: refusing non-regular hostapd log {}; omitting -f",
            log_path.display()
        );
        return (Stdio::null(), Stdio::null(), false);
    }
    let stderr = f.try_clone().map_or_else(|_| Stdio::null(), Stdio::from);
    (Stdio::from(f), stderr, true)
}

fn recover_wifi_ap_blocking(
    prev_hostapd_pid: Option<libc::pid_t>,
    recover_gen: &AtomicU64,
    expected_gen: u64,
) {
    let pause_marker = Path::new(WIFI_AP_STA_PAUSED_PATH);
    // 1. Wait briefly for prior `hostapd` SIGTERM exit so nl80211 AP interface & control socket
    //    are completely released before relaunching (bounded 500 ms + SIGKILL fallback).
    if !wait_prev_hostapd_exit(prev_hostapd_pid, recover_gen, expected_gen) {
        return;
    }

    // Serialize AP bring-up against `/usr/sbin/mzd-wifi-ap pause|resume` via shared lockdir.
    let Some(_ap_lock) = WifiApLockGuard::acquire(
        Path::new(WIFI_AP_CTL_LOCK_DIR),
        recover_gen,
        expected_gen,
        Duration::from_secs(3),
    ) else {
        return;
    };
    if check_recovery_cancel(recover_gen, expected_gen, pause_marker) != ApRecoveryCancel::None {
        return;
    }
    if !is_regular_non_symlink_file(Path::new(HOSTAPD_BIN_PATH))
        || !is_regular_non_symlink_file(Path::new(HOSTAPD_CONF_PATH))
    {
        return;
    }

    // 2. Clean stale PID/control socket files (non-symlink only), flush any stale STA IPv4 state,
    //    restore `__ap` mode while down, and re-assert IPv4-only wlan0 + IFF_UP.
    remove_non_symlink_if_exists(Path::new(HOSTAPD_PID_PATH));
    remove_non_symlink_if_exists(Path::new(HOSTAPD_CTRL_SOCK_PATH));
    let _ = bring_wlan0_down_ioctl();
    flush_wlan0_ipv4_state(Path::new(BUSYBOX_BIN_PATH));
    if is_regular_non_symlink_file(Path::new(IW_BIN_PATH)) {
        let ap_mode_args = [
            "dev".to_owned(),
            "wlan0".to_owned(),
            "set".to_owned(),
            "type".to_owned(),
            "__ap".to_owned(),
        ];
        let _ = spawn_and_wait_logged(IW_BIN_PATH, &ap_mode_args);
    }
    let _ = enforce_wlan0_ipv4_only_at(Path::new(WLAN0_DISABLE_IPV6_PATH));
    if let Err(e) = bring_wlan0_up_ioctl() {
        eprintln!("mzdd: WARNING: AP recovery failed to raise wlan0 IFF_UP: {e}");
    }

    // 3. Relaunch `hostapd -B -t -P ... -f /tmp/hostapd.log` cleanly (reaped via `.status()`,
    //    log path verified non-symlink via `O_NOFOLLOW` before passing `-f`).
    let (hap_stdout, hap_stderr, use_log_file) =
        prepare_hostapd_log_at(Path::new(HOSTAPD_LOG_PATH));
    let mut hap_cmd = Command::new(HOSTAPD_BIN_PATH);
    hap_cmd.args(["-B", "-t", "-P", HOSTAPD_PID_PATH]);
    if use_log_file {
        hap_cmd.args(["-f", HOSTAPD_LOG_PATH]);
    }
    let hostapd_ok = match hap_cmd
        .arg(HOSTAPD_CONF_PATH)
        .stdin(Stdio::null())
        .stdout(hap_stdout)
        .stderr(hap_stderr)
        .status()
    {
        Ok(st) if st.success() => true,
        Ok(st) => {
            eprintln!("mzdd: WARNING: AP recovery hostapd exited non-zero: {st}");
            false
        }
        Err(e) => {
            eprintln!("mzdd: WARNING: AP recovery failed to launch hostapd: {e}");
            false
        }
    };

    // 4 & 5. Re-check cancel/STA-pause BEFORE touching wlan0 IPv4/power_save and again afterward;
    //    never yank `wlan0` down on STA pause when `recover_gen == expected_gen`.
    let cancel = finish_after_hostapd_launch(
        hostapd_ok,
        || check_recovery_cancel(recover_gen, expected_gen, pause_marker),
        apply_wlan0_ap_ipv4_and_power_save,
        || {
            let _ = stop_hostapd_for_acc_off();
            remove_non_symlink_if_exists(Path::new(HOSTAPD_CTRL_SOCK_PATH));
        },
        || {
            if let Err(e) = bring_wlan0_down_ioctl() {
                eprintln!("mzdd: WARNING: AP double-bounce teardown wlan0 down failed: {e}");
            }
        },
    );
    if hostapd_ok && cancel == ApRecoveryCancel::None {
        eprintln!("mzdd: Wi-Fi AP recovered after cancelled ACC-OFF");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn unique_tmp_dir(tag: &str) -> std::path::PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir =
            std::env::temp_dir().join(format!("mzd-wifi-ap-{tag}-{}-{nanos}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("create temp dir");
        dir
    }

    #[test]
    fn enforce_wlan0_ipv4_only_writes_one_and_rejects_symlinks() {
        assert_eq!(
            WLAN0_DISABLE_IPV6_PATH,
            "/proc/sys/net/ipv6/conf/wlan0/disable_ipv6"
        );
        let dir = unique_tmp_dir("ipv4-only");
        let regular = dir.join("disable_ipv6");
        std::fs::write(&regular, b"0\n").expect("seed disable_ipv6");
        assert!(enforce_wlan0_ipv4_only_at(&regular));
        assert_eq!(
            std::fs::read_to_string(&regular).expect("read disable_ipv6"),
            "1\n"
        );

        let target = dir.join("eth0_disable_ipv6");
        std::fs::write(&target, b"0\n").expect("seed symlink target");
        let link = dir.join("disable_ipv6_link");
        symlink(&target, &link).expect("create symlink");
        assert!(!enforce_wlan0_ipv4_only_at(&link));
        assert_eq!(
            std::fs::read_to_string(&target).expect("read target"),
            "0\n"
        );

        assert!(!enforce_wlan0_ipv4_only_at(&dir.join("missing")));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn wifi_ap_sta_paused_marker_requires_regular_non_symlink_file() {
        assert_eq!(WIFI_AP_STA_PAUSED_PATH, "/run/mzd-init/wifi-ap-sta-paused");
        let dir = unique_tmp_dir("sta-paused");
        let marker = dir.join("wifi-ap-sta-paused");
        assert!(!is_wifi_ap_sta_paused_at(&marker));

        std::fs::write(&marker, b"iface=wlan0\n").expect("write marker");
        assert!(is_wifi_ap_sta_paused_at(&marker));

        let sym = dir.join("wifi-ap-sta-paused-link");
        symlink(&marker, &sym).expect("symlink marker");
        assert!(!is_wifi_ap_sta_paused_at(&sym));

        let sub = dir.join("dir-marker");
        std::fs::create_dir(&sub).expect("create dir");
        assert!(!is_wifi_ap_sta_paused_at(&sub));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn post_hostapd_sta_pause_skips_ipv4_and_never_downs_wlan0() {
        let dir = unique_tmp_dir("post-hostapd-sta");
        let marker = dir.join("wifi-ap-sta-paused");
        std::fs::write(&marker, b"iface=wlan0\n").expect("write pause marker");
        let gen = AtomicU64::new(7);

        let (mut applied, mut stopped, mut downed) = (false, false, false);
        let cancel = finish_after_hostapd_launch(
            true,
            || check_recovery_cancel(&gen, 7, &marker),
            || applied = true,
            || stopped = true,
            || downed = true,
        );
        assert_eq!(cancel, ApRecoveryCancel::StaPaused);
        assert!(!applied, "Step 4 must not run once STA pause is active");
        assert!(stopped, "newly launched hostapd must be stopped");
        assert!(!downed, "STA pause must never bring live STA wlan0 down");

        // Contrast: ACC-OFF generation change MUST skip Step 4 AND bring wlan0 down.
        gen.store(8, Ordering::Release);
        let (mut applied2, mut stopped2, mut downed2) = (false, false, false);
        let cancel2 = finish_after_hostapd_launch(
            true,
            || check_recovery_cancel(&gen, 7, &marker),
            || applied2 = true,
            || stopped2 = true,
            || downed2 = true,
        );
        assert_eq!(cancel2, ApRecoveryCancel::GenerationChanged);
        assert!(!applied2);
        assert!(stopped2);
        assert!(downed2);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn wifi_ap_ctl_lock_serializes_and_reclaims_stale_dead_pid() {
        let dir = unique_tmp_dir("lock");
        let lock_dir = dir.join("wifi-ap-ctl.lock");
        let gen = AtomicU64::new(1);

        let guard = WifiApLockGuard::acquire(&lock_dir, &gen, 1, Duration::from_millis(200))
            .expect("initial lock acquire");
        assert!(lock_dir.is_dir());
        assert!(
            WifiApLockGuard::acquire(&lock_dir, &gen, 1, Duration::from_millis(40)).is_none(),
            "live holder must block concurrent acquire"
        );
        drop(guard);
        assert!(!lock_dir.exists(), "drop must remove lock directory");

        // Simulate crashed mzd-wifi-ap holding lock with dead PID -> must reclaim cleanly.
        std::fs::create_dir(&lock_dir).expect("create stale lockdir");
        std::fs::write(lock_dir.join("pid"), b"999999\n").expect("write dead pid");
        let reclaimed = WifiApLockGuard::acquire(&lock_dir, &gen, 1, Duration::from_millis(200));
        assert!(reclaimed.is_some(), "stale dead-PID lock must be reclaimed");
        drop(reclaimed);
        assert!(!lock_dir.exists());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn prepare_hostapd_log_at_creates_regular_file_and_refuses_symlinks() {
        let dir = unique_tmp_dir("hostapd-log");
        let log = dir.join("hostapd.log");
        let (_, _, ok) = prepare_hostapd_log_at(&log);
        assert!(ok);
        assert!(is_regular_non_symlink_file(&log));

        let secret = dir.join("secret.txt");
        std::fs::write(&secret, b"KEEP").unwrap();
        let sym = dir.join("sym.log");
        symlink(&secret, &sym).unwrap();
        let (_, _, ok_sym) = prepare_hostapd_log_at(&sym);
        assert!(!ok_sym);
        assert_eq!(std::fs::read_to_string(&secret).unwrap(), "KEEP");

        let _ = std::fs::remove_dir_all(&dir);
    }
}
