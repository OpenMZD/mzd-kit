// SPDX-License-Identifier: GPL-3.0-or-later
//! TI WL1285Q SoftGemini BT/Wi-Fi coex sysfs writer and displaced idle Wi-Fi STA eviction worker.

use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::os::unix::fs::{FileTypeExt, OpenOptionsExt};
use std::os::unix::net::UnixDatagram;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::Duration;

/// Primary Mazda Connect Gen-1 TI WL1285Q SoftGemini BT/Wi-Fi coex sysfs control node.
pub const WL12XX_BT_COEX_DEFAULT_PATH: &str =
    "/sys/bus/platform/devices/wl12xx.0.auto/bt_coex_state";
/// Isolated CarPlay AP interface & `hostapd` UNIX `SOCK_DGRAM` control socket.
pub const WIFI_AP_IFACE: &str = "wlan0";
pub const HOSTAPD_WLAN0_CTRL_SOCK: &str = "/var/run/hostapd/wlan0";
/// Idle STA eviction policy: when >= 2 STAs are associated on `wlan0` while an active phone is
/// streaming (`inactive_ms <= ACTIVE_STA_CEILING_MS`), evict any displaced peer that has been
/// silent for >= `IDLE_STA_EVICT_THRESHOLD_MS` so `wl1285q` exits dual-STA PS arbitration (`0x0c`).
pub const IDLE_STA_EVICT_THRESHOLD_MS: u64 = 5_000;
pub const ACTIVE_STA_CEILING_MS: u64 = 2_000;

static WL12XX_BT_COEX_CACHE: Mutex<Option<PathBuf>> = Mutex::new(None);
static HOSTAPD_CTRL_SEQ: AtomicU64 = AtomicU64::new(0);

/// Write WL1285Q `bt_coex_state` to a specific sysfs/debugfs path (`O_NOFOLLOW | O_CLOEXEC`):
/// - `wifi_priority == true`  -> `"0\n"` (silence BT coex arbitration for uncontested 2.4 GHz Wi-Fi)
/// - `wifi_priority == false` -> `"1\n"` (enable BT/Wi-Fi coex — default & mandatory during BT pairing)
pub fn write_bt_coex_to_path(path: &Path, wifi_priority: bool) -> io::Result<()> {
    let mut f = OpenOptions::new()
        .write(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(path)?;
    let val: &[u8] = if wifi_priority { b"0\n" } else { b"1\n" };
    f.write_all(val)
}

/// Cached `wl12xx/bt_coex_state` writer with automatic stale-path invalidation & re-discovery.
#[must_use = "check whether bt_coex_state write succeeded and retry/log on failure"]
pub fn write_wl12xx_bt_coex_cached(
    cache: &Mutex<Option<PathBuf>>,
    default_path: &Path,
    platform_dir: &Path,
    debugfs_dir: &Path,
    wifi_priority: bool,
) -> bool {
    let cached = cache.lock().ok().and_then(|g| g.clone());
    if let Some(path) = cached {
        if write_bt_coex_to_path(&path, wifi_priority).is_ok() {
            return true;
        }
        if let Ok(mut g) = cache.lock() {
            if g.as_ref() == Some(&path) {
                *g = None;
            }
        }
    }

    let store_hit = |found: PathBuf| -> bool {
        if let Ok(mut g) = cache.lock() {
            *g = Some(found);
        }
        true
    };

    if write_bt_coex_to_path(default_path, wifi_priority).is_ok() {
        return store_hit(default_path.to_path_buf());
    }
    if let Ok(entries) = fs::read_dir(platform_dir) {
        for ent in entries.flatten() {
            let name = ent.file_name();
            if name.to_string_lossy().starts_with("wl12xx") {
                let candidate = ent.path().join("bt_coex_state");
                if write_bt_coex_to_path(&candidate, wifi_priority).is_ok() {
                    return store_hit(candidate);
                }
            }
        }
    }
    if let Ok(entries) = fs::read_dir(debugfs_dir) {
        for ent in entries.flatten() {
            let candidate = ent.path().join("wlcore/bt_coex_state");
            if write_bt_coex_to_path(&candidate, wifi_priority).is_ok() {
                return store_hit(candidate);
            }
        }
    }
    false
}

/// Single-writer Layer-1 `wl12xx/bt_coex_state` updater (Fork B).
/// Caches the discovered `/sys/bus/platform/devices/wl12xx*.auto/bt_coex_state` node across
/// toggles (zero repeated `read_dir` scans!) and re-probes transparently if the node rebinds.
#[must_use = "check whether bt_coex_state write succeeded and retry/log on failure"]
pub fn write_wl12xx_bt_coex(wifi_priority: bool) -> bool {
    write_wl12xx_bt_coex_cached(
        &WL12XX_BT_COEX_CACHE,
        Path::new(WL12XX_BT_COEX_DEFAULT_PATH),
        Path::new("/sys/bus/platform/devices"),
        Path::new("/sys/kernel/debug/ieee80211"),
        wifi_priority,
    )
}

/// Strict lowercase/uppercase unicast Wi-Fi MAC validator (`xx:xx:xx:xx:xx:xx`).
pub fn is_valid_wifi_sta_mac(mac: &str) -> bool {
    let b = mac.as_bytes();
    if b.len() != 17 {
        return false;
    }
    for (idx, &ch) in b.iter().enumerate() {
        if idx % 3 == 2 {
            if ch != b':' {
                return false;
            }
        } else if !ch.is_ascii_hexdigit() {
            return false;
        }
    }
    !mac.eq_ignore_ascii_case("00:00:00:00:00:00") && !mac.eq_ignore_ascii_case("ff:ff:ff:ff:ff:ff")
}

/// Parsed per-station snapshot from `/usr/bin/iw dev <iface> station dump`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WifiStationInfo {
    pub mac: String,
    pub inactive_ms: Option<u64>,
    pub rx_packets: u64,
    pub tx_packets: u64,
}

/// Pure parser for `/usr/bin/iw dev <iface> station dump` output.
pub fn parse_iw_station_dump(output: &str) -> Vec<WifiStationInfo> {
    let mut stations = Vec::new();
    let mut current: Option<WifiStationInfo> = None;

    for raw_line in output.lines() {
        if let Some(rest) = raw_line.strip_prefix("Station ") {
            if let Some(prev) = current.take() {
                stations.push(prev);
            }
            if let Some(mac_tok) = rest.split_whitespace().next() {
                if is_valid_wifi_sta_mac(mac_tok) {
                    current = Some(WifiStationInfo {
                        mac: mac_tok.to_ascii_lowercase(),
                        inactive_ms: None,
                        rx_packets: 0,
                        tx_packets: 0,
                    });
                }
            }
            continue;
        }
        let Some(sta) = current.as_mut() else {
            continue;
        };
        let trimmed = raw_line.trim();
        if let Some(val) = trimmed.strip_prefix("inactive time:") {
            if let Some(num) = val.split_whitespace().next() {
                if let Ok(ms) = num.parse::<u64>() {
                    sta.inactive_ms = Some(ms);
                }
            }
        } else if let Some(val) = trimmed.strip_prefix("rx packets:") {
            if let Some(num) = val.split_whitespace().next() {
                if let Ok(pkts) = num.parse::<u64>() {
                    sta.rx_packets = pkts;
                }
            }
        } else if let Some(val) = trimmed.strip_prefix("tx packets:") {
            if let Some(num) = val.split_whitespace().next() {
                if let Ok(pkts) = num.parse::<u64>() {
                    sta.tx_packets = pkts;
                }
            }
        }
    }
    if let Some(prev) = current.take() {
        stations.push(prev);
    }
    stations
}

/// Select displaced idle Wi-Fi STAs to evict from an isolated local AP (`wlan0`).
///
/// Safety invariants:
/// - Never evicts when `< 2` STAs are associated (solo phone is strictly untouched).
/// - Never evicts unless at least one STA is actively streaming (`inactive_ms <= active_ceiling_ms`).
/// - Evicts only OTHER STAs whose explicitly reported `inactive_ms >= idle_threshold_ms`.
pub fn select_idle_wifi_stas_to_evict(
    stations: &[WifiStationInfo],
    idle_threshold_ms: u64,
    active_ceiling_ms: u64,
) -> Vec<String> {
    if stations.len() < 2 {
        return Vec::new();
    }
    let Some((active_idx, active_sta)) = stations
        .iter()
        .enumerate()
        .filter_map(|(i, s)| s.inactive_ms.map(|ms| (i, s, ms)))
        .min_by(|(_, a, ams), (_, b, bms)| {
            ams.cmp(bms).then_with(|| {
                b.tx_packets
                    .saturating_add(b.rx_packets)
                    .cmp(&a.tx_packets.saturating_add(a.rx_packets))
            })
        })
        .map(|(i, s, _)| (i, s))
    else {
        return Vec::new();
    };
    if active_sta.inactive_ms.unwrap_or(u64::MAX) > active_ceiling_ms {
        return Vec::new();
    }
    stations
        .iter()
        .enumerate()
        .filter(|(i, s)| {
            *i != active_idx && s.inactive_ms.is_some_and(|ms| ms >= idle_threshold_ms)
        })
        .map(|(_, s)| s.mac.clone())
        .collect()
}

struct EphemeralSockCleanup(PathBuf);
impl Drop for EphemeralSockCleanup {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

/// Evict a single MAC via `hostapd`'s UNIX `SOCK_DGRAM` control socket (`DEAUTHENTICATE <mac> reason=4`).
/// Sends an IEEE 802.11 Deauthentication frame (reason 4: inactivity) and clears both `hostapd`
/// and kernel `nl80211` STA state without spawning any external CLI.
pub fn hostapd_deauth_sta(ctrl_sock: &Path, mac: &str) -> io::Result<()> {
    if !is_valid_wifi_sta_mac(mac) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "invalid Wi-Fi STA MAC address",
        ));
    }
    let meta = fs::symlink_metadata(ctrl_sock)?;
    if meta.file_type().is_symlink() || !meta.file_type().is_socket() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "hostapd control path is not a regular UNIX socket",
        ));
    }
    let seq = HOSTAPD_CTRL_SEQ.fetch_add(1, Ordering::Relaxed);
    let client_dir = if fs::symlink_metadata("/run/mzd")
        .is_ok_and(|m| m.file_type().is_dir() && !m.file_type().is_symlink())
    {
        PathBuf::from("/run/mzd")
    } else {
        std::env::temp_dir()
    };
    let client_path = client_dir.join(format!(
        "mzd-hostapd-ctrl-{}-{seq}.sock",
        std::process::id()
    ));
    let _ = fs::remove_file(&client_path);
    let sock = UnixDatagram::bind(&client_path)?;
    let _cleanup = EphemeralSockCleanup(client_path);
    sock.set_read_timeout(Some(Duration::from_millis(500)))?;
    sock.set_write_timeout(Some(Duration::from_millis(500)))?;
    sock.connect(ctrl_sock)?;
    let cmd = format!("DEAUTHENTICATE {} reason=4", mac.to_ascii_lowercase());
    sock.send(cmd.as_bytes())?;
    let mut reply = [0u8; 64];
    let n = sock.recv(&mut reply)?;
    if reply[..n].starts_with(b"OK") {
        Ok(())
    } else {
        Err(io::Error::other(format!(
            "hostapd ctrl reply: {}",
            String::from_utf8_lossy(&reply[..n]).trim()
        )))
    }
}

fn iw_del_wifi_sta(iface: &str, mac: &str) -> bool {
    if !is_valid_wifi_sta_mac(mac) {
        return false;
    }
    Command::new("/usr/bin/iw")
        .args(["dev", iface, "station", "del", &mac.to_ascii_lowercase()])
        .status()
        .is_ok_and(|st| st.success())
}

/// Inspect `wlan0` STAs and evict any displaced idle peer(s) while an active peer is streaming.
/// Uses `hostapd` `DEAUTHENTICATE <mac> reason=4` first, falling back to `iw dev <iface> station del`.
pub fn evict_idle_wifi_stas(iface: &str, ctrl_sock: &Path) -> Vec<String> {
    let Ok(out) = Command::new("/usr/bin/iw")
        .args(["dev", iface, "station", "dump"])
        .output()
    else {
        return Vec::new();
    };
    if !out.status.success() {
        return Vec::new();
    }
    let dump = String::from_utf8_lossy(&out.stdout);
    let stations = parse_iw_station_dump(&dump);
    let targets = select_idle_wifi_stas_to_evict(
        &stations,
        IDLE_STA_EVICT_THRESHOLD_MS,
        ACTIVE_STA_CEILING_MS,
    );
    let mut evicted = Vec::new();
    for mac in targets {
        if hostapd_deauth_sta(ctrl_sock, &mac).is_ok() || iw_del_wifi_sta(iface, &mac) {
            evicted.push(mac);
        }
    }
    evicted
}

#[derive(Default)]
struct WifiStaCleanerState {
    sweep_requested: bool,
    stop: bool,
    evicted: Vec<String>,
}

/// Non-blocking single-thread background sweeper that evicts displaced idle STAs on `wlan0`
/// without ever stalling `mzdd`'s 200 Hz VIP/GPIO/input reactor.
pub struct AsyncWifiStaCleaner {
    shared: Arc<(Mutex<WifiStaCleanerState>, Condvar)>,
}

impl AsyncWifiStaCleaner {
    pub fn spawn_default() -> Self {
        Self::spawn(
            WIFI_AP_IFACE.to_string(),
            PathBuf::from(HOSTAPD_WLAN0_CTRL_SOCK),
        )
    }

    pub fn spawn(iface: String, ctrl_sock: PathBuf) -> Self {
        let shared = Arc::new((Mutex::new(WifiStaCleanerState::default()), Condvar::new()));
        let bg = Arc::clone(&shared);
        if let Err(e) = thread::Builder::new()
            .name("mzd-wifi-sta".into())
            .spawn(move || {
                let (lock, cvar) = &*bg;
                loop {
                    {
                        let Ok(mut g) = lock.lock() else { return };
                        while !g.sweep_requested && !g.stop {
                            let Ok(next) = cvar.wait(g) else { return };
                            g = next;
                        }
                        if g.stop {
                            return;
                        }
                        g.sweep_requested = false;
                    }
                    let evicted = evict_idle_wifi_stas(&iface, &ctrl_sock);
                    if !evicted.is_empty() {
                        for mac in &evicted {
                            eprintln!(
                                "mzdd: evicted displaced idle Wi-Fi STA {mac} on {iface} (dual-STA PS guard)"
                            );
                        }
                        if let Ok(mut g) = lock.lock() {
                            const MAX_QUEUED: usize = 16;
                            for mac in evicted {
                                if g.evicted.len() < MAX_QUEUED {
                                    g.evicted.push(mac);
                                }
                            }
                        }
                    }
                }
            })
        {
            eprintln!("mzd-wifi-sta: failed to spawn Wi-Fi STA cleaner thread: {e}");
        }
        Self { shared }
    }

    /// Wake the background cleaner thread (O(1), non-blocking; coalesces back-to-back requests).
    pub fn request_sweep(&self) {
        let (lock, cvar) = &*self.shared;
        if let Ok(mut g) = lock.lock() {
            g.sweep_requested = true;
            cvar.notify_one();
        }
    }

    /// Drain recently evicted MACs for `mzdd` flight-recorder logging (O(1) when empty).
    pub fn drain_evicted(&self) -> Vec<String> {
        let (lock, _) = &*self.shared;
        match lock.try_lock() {
            Ok(mut g) if !g.evicted.is_empty() => std::mem::take(&mut g.evicted),
            _ => Vec::new(),
        }
    }
}

impl Drop for AsyncWifiStaCleaner {
    fn drop(&mut self) {
        let (lock, cvar) = &*self.shared;
        if let Ok(mut g) = lock.lock() {
            g.stop = true;
            cvar.notify_one();
        }
    }
}
