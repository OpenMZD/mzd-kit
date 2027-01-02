// SPDX-License-Identifier: GPL-3.0-or-later
//! Background local AP (`wlan0`) STA eviction executors and non-blocking [`AsyncWifiStaCleaner`]
//! worker serving both explicit `CmdEvictWifiSta` requests and periodic dual-STA PS sweeps.

use super::wifi_coex::{
    dump_wifi_stations, hostapd_deauth_sta, is_live_hostapd_ctrl_sock,
    select_all_non_service_wifi_stas_to_evict, select_idle_wifi_stas_to_evict_excluding,
    WifiStationInfo, ACTIVE_STA_CEILING_MS, HOSTAPD_WLAN0_CTRL_SOCK, IDLE_STA_EVICT_THRESHOLD_MS,
    WIFI_AP_IFACE,
};
use super::wifi_sta_net::{
    is_valid_ap_client_ipv4, read_proc_net_tcp_service_state, ApLeaseResolver,
    ProcNetTcpServiceState, ProtectedStaResolution, PROC_NET_ARP_PATH, PROC_NET_TCP_PATH,
    UDHCPD_CONF_PATH, UDHCPD_LEASES_PATH,
};
use std::collections::{BTreeSet, VecDeque};
use std::net::Ipv4Addr;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;

#[derive(Clone, Copy)]
pub(super) struct WifiStaPaths<'a> {
    pub(super) proc_tcp: &'a Path,
    pub(super) proc_arp: &'a Path,
    pub(super) udhcpd_leases: &'a Path,
    pub(super) udhcpd_conf: &'a Path,
}

impl WifiStaPaths<'static> {
    fn system() -> Self {
        Self {
            proc_tcp: Path::new(PROC_NET_TCP_PATH),
            proc_arp: Path::new(PROC_NET_ARP_PATH),
            udhcpd_leases: Path::new(UDHCPD_LEASES_PATH),
            udhcpd_conf: Path::new(UDHCPD_CONF_PATH),
        }
    }
}

fn deauth_single_sta(ctrl_sock: &Path, mac: &str) -> bool {
    match hostapd_deauth_sta(ctrl_sock, mac) {
        Ok(()) => true,
        Err(e) => {
            eprintln!("mzd-wifi-sta: hostapd DEAUTHENTICATE {mac} failed: {e}");
            false
        }
    }
}

fn deauth_targets(ctrl_sock: &Path, targets: Vec<String>) -> Vec<String> {
    let mut evicted = Vec::new();
    for mac in targets {
        if deauth_single_sta(ctrl_sock, &mac) {
            evicted.push(mac);
        }
    }
    evicted
}

fn resolve_protected_macs(
    iface: &str,
    svc: &ProcNetTcpServiceState,
    paths: WifiStaPaths<'_>,
) -> Option<BTreeSet<String>> {
    if svc.protected_ips.is_empty() {
        return Some(BTreeSet::new());
    }
    let mut resolver = ApLeaseResolver::from_paths(
        iface,
        paths.proc_arp,
        paths.udhcpd_leases,
        paths.udhcpd_conf,
    );
    match resolver.resolve_protected(&svc.protected_ips) {
        ProtectedStaResolution::Resolved(macs) => Some(macs),
        ProtectedStaResolution::FailSafeSkip => None,
    }
}

pub(super) fn evict_idle_wifi_stas_with(
    iface: &str,
    ctrl_sock: &Path,
    stations: &[WifiStationInfo],
    paths: WifiStaPaths<'_>,
) -> Vec<String> {
    if stations.len() < 2 || !is_live_hostapd_ctrl_sock(ctrl_sock) {
        return Vec::new();
    }
    let Ok(svc) = read_proc_net_tcp_service_state(paths.proc_tcp) else {
        return Vec::new();
    };
    if svc.http_portal_listening {
        return Vec::new();
    }
    let Some(protected_macs) = resolve_protected_macs(iface, &svc, paths) else {
        return Vec::new();
    };
    let targets = select_idle_wifi_stas_to_evict_excluding(
        stations,
        IDLE_STA_EVICT_THRESHOLD_MS,
        ACTIVE_STA_CEILING_MS,
        &protected_macs,
    );
    deauth_targets(ctrl_sock, targets)
}

pub(super) fn evict_all_non_service_wifi_stas_with(
    iface: &str,
    ctrl_sock: &Path,
    stations: &[WifiStationInfo],
    paths: WifiStaPaths<'_>,
) -> Vec<String> {
    if stations.is_empty() || !is_live_hostapd_ctrl_sock(ctrl_sock) {
        return Vec::new();
    }
    let Ok(svc) = read_proc_net_tcp_service_state(paths.proc_tcp) else {
        return Vec::new();
    };
    let Some(protected_macs) = resolve_protected_macs(iface, &svc, paths) else {
        return Vec::new();
    };
    let targets = select_all_non_service_wifi_stas_to_evict(stations, &protected_macs);
    deauth_targets(ctrl_sock, targets)
}

pub(super) fn evict_wifi_sta_by_ipv4_with(
    iface: &str,
    ctrl_sock: &Path,
    ipv4: [u8; 4],
    paths: WifiStaPaths<'_>,
) -> Option<String> {
    if !is_valid_ap_client_ipv4(ipv4) || !is_live_hostapd_ctrl_sock(ctrl_sock) {
        return None;
    }
    let svc = read_proc_net_tcp_service_state(paths.proc_tcp).ok()?;
    if svc.protected_ips.contains(&ipv4) {
        return None;
    }
    let mut resolver = ApLeaseResolver::from_paths(
        iface,
        paths.proc_arp,
        paths.udhcpd_leases,
        paths.udhcpd_conf,
    );
    let ProtectedStaResolution::Resolved(protected_macs) =
        resolver.resolve_protected(&svc.protected_ips)
    else {
        return None;
    };
    let mac = resolver.lookup(ipv4)?;
    if protected_macs.contains(&mac) {
        return None;
    }
    deauth_single_sta(ctrl_sock, &mac).then_some(mac)
}

/// Reason a local AP (`wlan0`) STA was evicted by [`AsyncWifiStaCleaner`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WifiStaEvictReason {
    IdleDualSta,
    TargetedIpv4([u8; 4]),
    ClearAllNonService,
}

/// Structured eviction record drained by `mzdd` for flight-recorder logging.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WifiStaEvicted {
    pub mac: String,
    pub reason: WifiStaEvictReason,
}

impl WifiStaEvicted {
    pub fn format_log(&self, iface: &str) -> String {
        match self.reason {
            WifiStaEvictReason::IdleDualSta => {
                format!("evicted idle {iface} STA {} (dual-STA PS guard)", self.mac)
            }
            WifiStaEvictReason::TargetedIpv4(ip) => format!(
                "evicted targeted {iface} STA {} (ip={})",
                self.mac,
                Ipv4Addr::from(ip)
            ),
            WifiStaEvictReason::ClearAllNonService => {
                format!("evicted {iface} STA {} (clear-all non-service)", self.mac)
            }
        }
    }
}

#[derive(Default)]
struct WifiStaCleanerState {
    sweep_requested: bool,
    pending_evicts: VecDeque<[u8; 4]>,
    stop: bool,
    evicted: Vec<WifiStaEvicted>,
}

/// Non-blocking single-thread background worker executing explicit `CmdEvictWifiSta` requests and
/// periodic displaced idle STA sweeps on `wlan0` without stalling `mzdd`'s 200 Hz reactor.
pub struct AsyncWifiStaCleaner {
    shared: Arc<(Mutex<WifiStaCleanerState>, Condvar)>,
}

fn push_evicted_records(
    lock: &Mutex<WifiStaCleanerState>,
    iface: &str,
    records: Vec<WifiStaEvicted>,
) {
    if records.is_empty() {
        return;
    }
    for rec in &records {
        eprintln!("mzdd: {}", rec.format_log(iface));
    }
    if let Ok(mut g) = lock.lock() {
        const MAX_QUEUED: usize = 32;
        for rec in records {
            if g.evicted.len() < MAX_QUEUED {
                g.evicted.push(rec);
            }
        }
    }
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
                let sys_paths = WifiStaPaths::system();
                loop {
                    let (next_evict, run_sweep) = {
                        let Ok(mut g) = lock.lock() else { return };
                        while g.pending_evicts.is_empty() && !g.sweep_requested && !g.stop {
                            let Ok(next) = cvar.wait(g) else { return };
                            g = next;
                        }
                        if g.stop {
                            return;
                        }
                        if let Some(ipv4) = g.pending_evicts.pop_front() {
                            (Some(ipv4), false)
                        } else {
                            g.sweep_requested = false;
                            (None, true)
                        }
                    };
                    let records: Vec<WifiStaEvicted> = if let Some(ipv4) = next_evict {
                        if ipv4 == [0; 4] {
                            let stations = if is_live_hostapd_ctrl_sock(&ctrl_sock) {
                                dump_wifi_stations(&iface)
                            } else {
                                Vec::new()
                            };
                            evict_all_non_service_wifi_stas_with(
                                &iface, &ctrl_sock, &stations, sys_paths,
                            )
                            .into_iter()
                            .map(|mac| WifiStaEvicted {
                                mac,
                                reason: WifiStaEvictReason::ClearAllNonService,
                            })
                            .collect()
                        } else if is_valid_ap_client_ipv4(ipv4) {
                            evict_wifi_sta_by_ipv4_with(&iface, &ctrl_sock, ipv4, sys_paths)
                                .into_iter()
                                .map(|mac| WifiStaEvicted {
                                    mac,
                                    reason: WifiStaEvictReason::TargetedIpv4(ipv4),
                                })
                                .collect()
                        } else {
                            Vec::new()
                        }
                    } else if run_sweep {
                        let stations = if is_live_hostapd_ctrl_sock(&ctrl_sock) {
                            dump_wifi_stations(&iface)
                        } else {
                            Vec::new()
                        };
                        evict_idle_wifi_stas_with(&iface, &ctrl_sock, &stations, sys_paths)
                            .into_iter()
                            .map(|mac| WifiStaEvicted {
                                mac,
                                reason: WifiStaEvictReason::IdleDualSta,
                            })
                            .collect()
                    } else {
                        Vec::new()
                    };
                    push_evicted_records(lock, &iface, records);
                }
            })
        {
            eprintln!("mzd-wifi-sta: failed to spawn Wi-Fi STA cleaner thread: {e}");
        }
        Self { shared }
    }

    /// Enqueue an explicit `CmdEvictWifiSta` request (O(1), non-blocking, bounded & deduplicated).
    pub fn request_evict(&self, ipv4: [u8; 4]) {
        if ipv4 != [0; 4] && !is_valid_ap_client_ipv4(ipv4) {
            return;
        }
        let (lock, cvar) = &*self.shared;
        if let Ok(mut g) = lock.lock() {
            const MAX_PENDING_EVICTS: usize = 16;
            if !g.pending_evicts.contains(&ipv4) && g.pending_evicts.len() < MAX_PENDING_EVICTS {
                g.pending_evicts.push_back(ipv4);
            }
            cvar.notify_one();
        }
    }

    /// Wake the background cleaner thread for a passive dual-STA sweep (O(1), non-blocking).
    pub fn request_sweep(&self) {
        let (lock, cvar) = &*self.shared;
        if let Ok(mut g) = lock.lock() {
            g.sweep_requested = true;
            cvar.notify_one();
        }
    }

    /// Drain recently evicted STA records for `mzdd` flight-recorder logging (O(1) when empty).
    pub fn drain_evicted(&self) -> Vec<WifiStaEvicted> {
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
