// SPDX-License-Identifier: GPL-3.0-or-later
//! Pure Linux procfs (`/proc/net/arp`, `/proc/net/tcp`) and Layer-1 DHCP lease parsers for local
//! AP (`wlan0`) Wi-Fi STA resolution and active local service (`:80` HTTP / `:22` SSH) protection.

use super::wifi_coex::is_valid_wifi_sta_mac;
use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, OpenOptions};
use std::io::{self, Read};
use std::net::Ipv4Addr;
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;
use std::process::Command;

/// Kernel ARP/neighbor cache path on Linux.
pub(super) const PROC_NET_ARP_PATH: &str = "/proc/net/arp";
/// Kernel IPv4 TCP socket table path on Linux.
pub(super) const PROC_NET_TCP_PATH: &str = "/proc/net/tcp";
/// Live BusyBox `udhcpd` binary lease file on `mzd-kit`.
pub(super) const UDHCPD_LEASES_PATH: &str = "/var/lib/misc/udhcpd.leases";
/// Layer-1 runtime `udhcpd` config containing validated `static_lease <mac> <ip>` directives.
pub(super) const UDHCPD_CONF_PATH: &str = "/tmp/udhcpd.conf";

/// Local AP gateway IPv4 (`wlan0`).
pub(super) const WIFI_AP_GATEWAY_IPV4: [u8; 4] = [192, 168, 100, 1];
/// Inclusive DHCP client pool range on the local AP (`192.168.100.100..=200`).
const WIFI_AP_CLIENT_OCTET_MIN: u8 = 100;
const WIFI_AP_CLIENT_OCTET_MAX: u8 = 200;
/// Local HTTP setup portal port on `192.168.100.1`.
const PROTECTED_HTTP_PORT: u16 = 80;
/// Local SSH daemon port on `192.168.100.1`.
const PROTECTED_SSH_PORT: u16 = 22;

/// Maximum bounded read for procfs / lease text files (`256 KiB`).
const MAX_NET_TABLE_BYTES: u64 = 256 * 1024;
/// Linux `ATF_COM` flag bit in `/proc/net/arp` indicating a completed neighbor entry.
const ARP_FLAG_COMPLETE: u32 = 0x2;
/// Linux `/proc/net/tcp` `st` codes (`include/net/tcp_states.h`).
const TCP_STATE_ESTABLISHED: u8 = 0x01;
const TCP_STATE_SYN_RECV: u8 = 0x03;
const TCP_STATE_FIN_WAIT1: u8 = 0x04;
const TCP_STATE_FIN_WAIT2: u8 = 0x05;
const TCP_STATE_TIME_WAIT: u8 = 0x06;
const TCP_STATE_CLOSE_WAIT: u8 = 0x08;
const TCP_STATE_LAST_ACK: u8 = 0x09;
const TCP_STATE_LISTEN: u8 = 0x0A;

/// Parsed local AP service activity observed in Linux `/proc/net/tcp`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(super) struct ProcNetTcpServiceState {
    /// AP client IPv4s (`192.168.100.100..=200`) protected by active/recent `:80` or `:22` sockets.
    pub(super) protected_ips: BTreeSet<[u8; 4]>,
    /// True when a `LISTEN` (`0x0A`) socket is bound specifically to `192.168.100.1:80`.
    pub(super) http_portal_listening: bool,
}

/// Returns `true` iff `ipv4` is inside the local AP client pool (`192.168.100.100..=200`).
#[inline]
pub(super) const fn is_valid_ap_client_ipv4(ipv4: [u8; 4]) -> bool {
    ipv4[0] == WIFI_AP_GATEWAY_IPV4[0]
        && ipv4[1] == WIFI_AP_GATEWAY_IPV4[1]
        && ipv4[2] == WIFI_AP_GATEWAY_IPV4[2]
        && ipv4[3] >= WIFI_AP_CLIENT_OCTET_MIN
        && ipv4[3] <= WIFI_AP_CLIENT_OCTET_MAX
}

/// Parse a dotted-quad IPv4 string strictly inside the local AP client pool (`192.168.100.100..=200`).
pub(super) fn parse_ap_client_ipv4(s: &str) -> Option<[u8; 4]> {
    let octets = s.trim().parse::<Ipv4Addr>().ok()?.octets();
    is_valid_ap_client_ipv4(octets).then_some(octets)
}

/// Parse a Linux `/proc/net/tcp` `HHHHHHHH:PPPP` endpoint token.
///
/// The Linux kernel formats `inet_rcv_saddr`/`inet_daddr` (`__be32`) with `%08X` in native host
/// byte order, so `u32::to_ne_bytes()` recovers network-order IPv4 octets `[a, b, c, d]` cleanly
/// on both little-endian (ARMv7/x86_64/aarch64) and big-endian hosts.
fn parse_proc_tcp_endpoint(tok: &str) -> Option<([u8; 4], u16)> {
    let (ip_hex, port_hex) = tok.split_once(':')?;
    if ip_hex.len() != 8 || port_hex.len() != 4 {
        return None;
    }
    let ip_raw = u32::from_str_radix(ip_hex, 16).ok()?;
    let port = u16::from_str_radix(port_hex, 16).ok()?;
    Some((ip_raw.to_ne_bytes(), port))
}

#[inline]
const fn is_protected_http_state(state: u8) -> bool {
    matches!(
        state,
        TCP_STATE_ESTABLISHED
            | TCP_STATE_SYN_RECV
            | TCP_STATE_FIN_WAIT1
            | TCP_STATE_FIN_WAIT2
            | TCP_STATE_TIME_WAIT
            | TCP_STATE_CLOSE_WAIT
            | TCP_STATE_LAST_ACK
    )
}

#[inline]
const fn is_protected_ssh_state(state: u8) -> bool {
    matches!(state, TCP_STATE_ESTABLISHED | TCP_STATE_SYN_RECV)
}

/// Parse Linux `/proc/net/tcp` for local AP gateway (`192.168.100.1`) service activity:
/// - Port `80` (`LISTEN` `0x0A`): sets `http_portal_listening = true` so passive idle sweeps pause.
/// - Port `80` (`ESTABLISHED`/`SYN_RECV`/`FIN_WAIT1`/`FIN_WAIT2`/`TIME_WAIT`/`CLOSE_WAIT`/`LAST_ACK`):
///   protects stateless `Connection: close` HTTP peers across Linux's 60 s `TIME_WAIT` window.
/// - Port `22` (`ESTABLISHED`/`SYN_RECV`): protects active and authenticating SSH sessions.
pub(super) fn parse_proc_net_tcp_service_state(
    content: &str,
    gateway_ipv4: [u8; 4],
) -> ProcNetTcpServiceState {
    let mut out = ProcNetTcpServiceState::default();
    for line in content.lines() {
        let mut cols = line.split_whitespace();
        let Some(sl) = cols.next() else { continue };
        if !sl.ends_with(':') {
            continue;
        }
        let (Some(local_tok), Some(rem_tok), Some(state_tok)) =
            (cols.next(), cols.next(), cols.next())
        else {
            continue;
        };
        let Ok(state) = u8::from_str_radix(state_tok, 16) else {
            continue;
        };
        let Some((local_ip, local_port)) = parse_proc_tcp_endpoint(local_tok) else {
            continue;
        };
        if local_ip != gateway_ipv4 {
            continue;
        }
        if local_port == PROTECTED_HTTP_PORT && state == TCP_STATE_LISTEN {
            out.http_portal_listening = true;
            continue;
        }
        let protected_state = match local_port {
            PROTECTED_HTTP_PORT => is_protected_http_state(state),
            PROTECTED_SSH_PORT => is_protected_ssh_state(state),
            _ => false,
        };
        if !protected_state {
            continue;
        }
        let Some((rem_ip, _rem_port)) = parse_proc_tcp_endpoint(rem_tok) else {
            continue;
        };
        if is_valid_ap_client_ipv4(rem_ip) {
            out.protected_ips.insert(rem_ip);
        }
    }
    out
}

fn parse_arp_flags(tok: &str) -> Option<u32> {
    let hex = tok
        .strip_prefix("0x")
        .or_else(|| tok.strip_prefix("0X"))
        .unwrap_or(tok);
    u32::from_str_radix(hex, 16).ok()
}

/// Parse Linux `/proc/net/arp` and return complete (`ATF_COM`) AP-client `ipv4 -> mac` mappings
/// strictly matching `iface` (lowercase validated unicast MACs).
pub(super) fn parse_proc_net_arp_for_iface(
    content: &str,
    iface: &str,
) -> BTreeMap<[u8; 4], String> {
    let mut out = BTreeMap::new();
    for line in content.lines() {
        let cols: Vec<&str> = line.split_whitespace().collect();
        if cols.len() < 6 || cols[5] != iface {
            continue;
        }
        let Some(ipv4) = parse_ap_client_ipv4(cols[0]) else {
            continue;
        };
        let Some(flags) = parse_arp_flags(cols[2]) else {
            continue;
        };
        if (flags & ARP_FLAG_COMPLETE) == 0 {
            continue;
        }
        if is_valid_wifi_sta_mac(cols[3]) {
            out.insert(ipv4, cols[3].to_ascii_lowercase());
        }
    }
    out
}

/// Parse BusyBox `dumpleases -f` stdout into validated AP-client `ipv4 -> mac` mappings.
/// Active leases always take precedence over `expired` entries sharing the same IPv4.
pub(super) fn parse_dumpleases_output(content: &str) -> BTreeMap<[u8; 4], String> {
    let mut active = Vec::new();
    let mut expired = Vec::new();
    for line in content.lines() {
        let mut cols = line.split_whitespace();
        let (Some(raw_mac), Some(raw_ip)) = (cols.next(), cols.next()) else {
            continue;
        };
        if raw_mac.starts_with('#')
            || raw_mac.eq_ignore_ascii_case("mac")
            || !is_valid_wifi_sta_mac(raw_mac)
        {
            continue;
        }
        let Some(ipv4) = parse_ap_client_ipv4(raw_ip) else {
            continue;
        };
        let mac = raw_mac.to_ascii_lowercase();
        let is_expired = cols.any(|tok| tok == "expired");
        if is_expired {
            expired.push((ipv4, mac));
        } else {
            active.push((ipv4, mac));
        }
    }
    let mut out = BTreeMap::new();
    for (ipv4, mac) in active.into_iter().chain(expired) {
        out.entry(ipv4).or_insert(mac);
    }
    out
}

/// Parse Layer-1 `/tmp/udhcpd.conf` `static_lease <mac> <ip>` directives into validated AP-client
/// `ipv4 -> mac` mappings (earlier entries win, matching `generate_udhcpd_conf`).
pub(super) fn parse_udhcpd_conf_static_leases(content: &str) -> BTreeMap<[u8; 4], String> {
    let mut out = BTreeMap::new();
    for line in content.lines() {
        let mut cols = line.split_whitespace();
        let Some(keyword) = cols.next() else { continue };
        if keyword != "static_lease" {
            continue;
        }
        let (Some(raw_mac), Some(raw_ip)) = (cols.next(), cols.next()) else {
            continue;
        };
        if !is_valid_wifi_sta_mac(raw_mac) {
            continue;
        }
        let Some(ipv4) = parse_ap_client_ipv4(raw_ip) else {
            continue;
        };
        out.entry(ipv4)
            .or_insert_with(|| raw_mac.to_ascii_lowercase());
    }
    out
}

fn arp_maps_mac_to_different_ip(arp: &BTreeMap<[u8; 4], String>, mac: &str, ipv4: [u8; 4]) -> bool {
    arp.iter()
        .any(|(&live_ip, live_mac)| live_ip != ipv4 && live_mac == mac)
}

/// Outcome of resolving active protected service (`:80` / `:22`) STA MACs before eviction.
/// Fails safe (`FailSafeSkip`) if `/proc/net/tcp` cannot be read or any protected peer IP cannot
/// be mapped to a MAC.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum ProtectedStaResolution {
    Resolved(BTreeSet<String>),
    FailSafeSkip,
}

/// Single lazy resolver unifying prioritized `ARP -> udhcpd.leases -> static_lease` lookup with
/// live-ARP conflict rejection (no stale lease can alias onto a MAC currently bound to another IP).
pub(super) struct ApLeaseResolver<'a> {
    arp: BTreeMap<[u8; 4], String>,
    udhcpd_leases_path: &'a Path,
    udhcpd_conf_path: &'a Path,
    udhcpd: Option<BTreeMap<[u8; 4], String>>,
    static_leases: Option<BTreeMap<[u8; 4], String>>,
}

impl<'a> ApLeaseResolver<'a> {
    pub(super) fn from_paths(
        iface: &str,
        proc_arp_path: &'a Path,
        udhcpd_leases_path: &'a Path,
        udhcpd_conf_path: &'a Path,
    ) -> Self {
        Self {
            arp: read_arp_table(proc_arp_path, iface),
            udhcpd_leases_path,
            udhcpd_conf_path,
            udhcpd: None,
            static_leases: None,
        }
    }

    #[cfg(test)]
    pub(super) fn from_tables(
        arp: BTreeMap<[u8; 4], String>,
        udhcpd: BTreeMap<[u8; 4], String>,
        static_leases: BTreeMap<[u8; 4], String>,
    ) -> Self {
        Self {
            arp,
            udhcpd_leases_path: Path::new(""),
            udhcpd_conf_path: Path::new(""),
            udhcpd: Some(udhcpd),
            static_leases: Some(static_leases),
        }
    }

    pub(super) fn lookup(&mut self, ipv4: [u8; 4]) -> Option<String> {
        if !is_valid_ap_client_ipv4(ipv4) {
            return None;
        }
        if let Some(mac) = self.arp.get(&ipv4) {
            return Some(mac.clone());
        }
        let ud = self
            .udhcpd
            .get_or_insert_with(|| read_busybox_udhcpd_leases(self.udhcpd_leases_path));
        if let Some(mac) = ud.get(&ipv4) {
            if !arp_maps_mac_to_different_ip(&self.arp, mac, ipv4) {
                return Some(mac.clone());
            }
        }
        let st = self
            .static_leases
            .get_or_insert_with(|| read_udhcpd_conf_static_leases(self.udhcpd_conf_path));
        st.get(&ipv4)
            .filter(|mac| !arp_maps_mac_to_different_ip(&self.arp, mac, ipv4))
            .cloned()
    }

    pub(super) fn resolve_protected(
        &mut self,
        protected_ips: &BTreeSet<[u8; 4]>,
    ) -> ProtectedStaResolution {
        let mut macs = BTreeSet::new();
        for &ip in protected_ips {
            let Some(mac) = self.lookup(ip) else {
                return ProtectedStaResolution::FailSafeSkip;
            };
            macs.insert(mac);
        }
        ProtectedStaResolution::Resolved(macs)
    }
}

/// Read a non-symlink regular file up to `MAX_NET_TABLE_BYTES` (`O_NOFOLLOW | O_CLOEXEC`).
fn read_regular_text_bounded(path: &Path) -> io::Result<String> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(path)?;
    if !file.metadata()?.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "path is not a regular file",
        ));
    }
    let mut buf = String::new();
    file.take(MAX_NET_TABLE_BYTES).read_to_string(&mut buf)?;
    Ok(buf)
}

/// Read local AP gateway (`192.168.100.1`) `:80`/`:22` TCP service state from procfs.
pub(super) fn read_proc_net_tcp_service_state(
    proc_tcp_path: &Path,
) -> io::Result<ProcNetTcpServiceState> {
    let content = read_regular_text_bounded(proc_tcp_path)?;
    Ok(parse_proc_net_tcp_service_state(
        &content,
        WIFI_AP_GATEWAY_IPV4,
    ))
}

fn read_arp_table(proc_arp_path: &Path, iface: &str) -> BTreeMap<[u8; 4], String> {
    read_regular_text_bounded(proc_arp_path)
        .map(|t| parse_proc_net_arp_for_iface(&t, iface))
        .unwrap_or_default()
}

fn read_busybox_udhcpd_leases(lease_path: &Path) -> BTreeMap<[u8; 4], String> {
    let Ok(meta) = fs::symlink_metadata(lease_path) else {
        return BTreeMap::new();
    };
    if meta.file_type().is_symlink() || !meta.file_type().is_file() || meta.len() == 0 {
        return BTreeMap::new();
    }
    let busybox = Path::new("/bin/busybox");
    let output = if fs::symlink_metadata(busybox)
        .is_ok_and(|m| !m.file_type().is_symlink() && m.file_type().is_file())
    {
        Command::new(busybox)
            .arg("dumpleases")
            .arg("-f")
            .arg(lease_path)
            .output()
    } else {
        Command::new("dumpleases")
            .arg("-f")
            .arg(lease_path)
            .output()
    };
    let Ok(out) = output else {
        return BTreeMap::new();
    };
    if !out.status.success() {
        return BTreeMap::new();
    }
    parse_dumpleases_output(&String::from_utf8_lossy(&out.stdout))
}

fn read_udhcpd_conf_static_leases(udhcpd_conf_path: &Path) -> BTreeMap<[u8; 4], String> {
    read_regular_text_bounded(udhcpd_conf_path)
        .map(|t| parse_udhcpd_conf_static_leases(&t))
        .unwrap_or_default()
}
