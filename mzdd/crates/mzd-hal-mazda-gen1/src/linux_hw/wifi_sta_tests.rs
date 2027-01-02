// SPDX-License-Identifier: GPL-3.0-or-later
//! Deterministic unit tests for local AP (`wlan0`) STA IPv4 validation, `/proc/net/arp` & Layer-1
//! `udhcpd` lease resolution, `/proc/net/tcp` `:80`/`:22` protection, live `hostapd` socket
//! gating, and end-to-end mock `hostapd` eviction.

use super::wifi_coex::{is_live_hostapd_ctrl_sock, is_valid_wifi_sta_mac, WifiStationInfo};
use super::wifi_sta_net::{
    is_valid_ap_client_ipv4, parse_ap_client_ipv4, parse_dumpleases_output,
    parse_proc_net_arp_for_iface, parse_proc_net_tcp_service_state,
    parse_udhcpd_conf_static_leases, ApLeaseResolver, ProtectedStaResolution, WIFI_AP_GATEWAY_IPV4,
};
use super::wifi_sta_worker::{
    evict_all_non_service_wifi_stas_with, evict_idle_wifi_stas_with, evict_wifi_sta_by_ipv4_with,
    WifiStaPaths,
};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::os::unix::net::UnixDatagram;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::Duration;

static TEST_DIR_SEQ: AtomicU64 = AtomicU64::new(0);

fn fresh_test_dir(tag: &str) -> PathBuf {
    let seq = TEST_DIR_SEQ.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "mzd-wifi-sta-test-{tag}-{}-{seq}",
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).expect("create test dir");
    dir
}

fn proc_tcp_ep(ip: [u8; 4], port: u16) -> String {
    format!("{:08X}:{:04X}", u32::from_ne_bytes(ip), port)
}

fn proc_tcp_line(
    sl: usize,
    local_ip: [u8; 4],
    local_port: u16,
    rem_ip: [u8; 4],
    rem_port: u16,
    st: u8,
) -> String {
    format!(
        "  {sl}: {} {} {:02X} 00000000:00000000 00:00000000 00000000     0        0 12345 1 00000000 20 4 30 10 -1",
        proc_tcp_ep(local_ip, local_port),
        proc_tcp_ep(rem_ip, rem_port),
        st
    )
}

fn gw_tcp_line(sl: usize, port: u16, host: u8, st: u8) -> String {
    proc_tcp_line(
        sl,
        WIFI_AP_GATEWAY_IPV4,
        port,
        [192, 168, 100, host],
        50000 + sl as u16,
        st,
    )
}

fn spawn_mock_hostapd_replies(
    sock_path: PathBuf,
    replies: &'static [&'static [u8]],
) -> thread::JoinHandle<Vec<String>> {
    let srv = UnixDatagram::bind(&sock_path).expect("bind mock hostapd");
    srv.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
    thread::spawn(move || {
        let mut received = Vec::with_capacity(replies.len());
        let mut buf = [0u8; 128];
        for reply in replies {
            let (n, peer) = srv.recv_from(&mut buf).expect("recv hostapd cmd");
            let cmd = String::from_utf8_lossy(&buf[..n]).to_string();
            let peer_path = peer.as_pathname().expect("peer pathname");
            srv.send_to(reply, peer_path).expect("send reply");
            received.push(cmd);
        }
        received
    })
}

fn spawn_mock_hostapd(sock_path: PathBuf, expected_cmds: usize) -> thread::JoinHandle<Vec<String>> {
    const OK_REPLIES: [&[u8]; 4] = [b"OK\n"; 4];
    spawn_mock_hostapd_replies(sock_path, &OK_REPLIES[..expected_cmds])
}

struct FixturePaths {
    dir: PathBuf,
    ctrl_sock: PathBuf,
    tcp: PathBuf,
    arp: PathBuf,
    udhcpd: PathBuf,
    udhcpd_conf: PathBuf,
}

impl FixturePaths {
    fn new(tag: &str, tcp_body: &str, arp_body: &str, udhcpd_conf_body: &str) -> Self {
        let dir = fresh_test_dir(tag);
        let tcp = dir.join("tcp");
        let arp = dir.join("arp");
        let udhcpd = dir.join("missing.leases");
        let udhcpd_conf = dir.join("udhcpd.conf");
        fs::write(&tcp, tcp_body).unwrap();
        fs::write(&arp, arp_body).unwrap();
        fs::write(&udhcpd_conf, udhcpd_conf_body).unwrap();
        Self {
            ctrl_sock: dir.join("wlan0"),
            dir,
            tcp,
            arp,
            udhcpd,
            udhcpd_conf,
        }
    }

    fn paths<'a>(&'a self, tcp: &'a Path) -> WifiStaPaths<'a> {
        WifiStaPaths {
            proc_tcp: tcp,
            proc_arp: &self.arp,
            udhcpd_leases: &self.udhcpd,
            udhcpd_conf: &self.udhcpd_conf,
        }
    }

    fn evict_ip(&self, ip: [u8; 4]) -> Option<String> {
        self.evict_ip_with(&self.ctrl_sock, ip, &self.tcp)
    }

    fn evict_ip_with(&self, sock: &Path, ip: [u8; 4], tcp: &Path) -> Option<String> {
        evict_wifi_sta_by_ipv4_with("wlan0", sock, ip, self.paths(tcp))
    }

    fn evict_idle_with(&self, sock: &Path, stas: &[WifiStationInfo], tcp: &Path) -> Vec<String> {
        evict_idle_wifi_stas_with("wlan0", sock, stas, self.paths(tcp))
    }

    fn evict_all_with(&self, sock: &Path, stas: &[WifiStationInfo], tcp: &Path) -> Vec<String> {
        evict_all_non_service_wifi_stas_with("wlan0", sock, stas, self.paths(tcp))
    }
}

fn sample_four_stations() -> Vec<WifiStationInfo> {
    vec![
        WifiStationInfo {
            mac: "de:a0:20:bc:52:4f".into(),
            inactive_ms: Some(120),
            rx_packets: 1200,
            tx_packets: 4500,
        },
        WifiStationInfo {
            mac: "58:e2:8f:45:90:a8".into(),
            inactive_ms: Some(25_000),
            rx_packets: 410,
            tx_packets: 980,
        },
        WifiStationInfo {
            mac: "22:33:44:55:66:05".into(),
            inactive_ms: Some(15_000),
            rx_packets: 50,
            tx_packets: 60,
        },
        WifiStationInfo {
            mac: "22:33:44:55:66:06".into(),
            inactive_ms: Some(18_000),
            rx_packets: 80,
            tx_packets: 90,
        },
    ]
}

#[test]
fn ap_client_ipv4_and_unicast_mac_validation_fail_closed() {
    assert!(is_valid_ap_client_ipv4([192, 168, 100, 100]));
    assert!(is_valid_ap_client_ipv4([192, 168, 100, 103]));
    assert!(is_valid_ap_client_ipv4([192, 168, 100, 200]));
    for bad in [
        [192, 168, 100, 1],
        [192, 168, 100, 99],
        [192, 168, 100, 201],
        [192, 168, 100, 255],
        [0, 0, 0, 0],
        [127, 0, 0, 1],
        [10, 94, 70, 100],
        [255, 255, 255, 255],
    ] {
        assert!(!is_valid_ap_client_ipv4(bad), "must reject {bad:?}");
    }
    assert_eq!(
        parse_ap_client_ipv4("192.168.100.103"),
        Some([192, 168, 100, 103])
    );
    assert_eq!(parse_ap_client_ipv4("192.168.100.1"), None);
    assert_eq!(parse_ap_client_ipv4("192.168.100.201"), None);
    assert_eq!(parse_ap_client_ipv4("0.0.0.0"), None);

    assert!(is_valid_wifi_sta_mac("de:a0:20:bc:52:4f"));
    assert!(is_valid_wifi_sta_mac("58:E2:8F:45:90:A8"));
    assert!(!is_valid_wifi_sta_mac("01:00:5e:00:00:01"));
    assert!(!is_valid_wifi_sta_mac("33:33:00:00:00:01"));
    assert!(!is_valid_wifi_sta_mac("00:00:00:00:00:00"));
    assert!(!is_valid_wifi_sta_mac("ff:ff:ff:ff:ff:ff"));
}

#[test]
fn arp_dumpleases_udhcpd_conf_parsers_precedence_and_arp_conflict_guard() {
    let arp_sample = "\
IP address       HW type     Flags       HW address            Mask     Device
192.168.100.103  0x1         0x2         E4:53:41:B8:C2:04     *        wlan0
192.168.100.104  0x1         0x0         00:00:00:00:00:00     *        wlan0
192.168.100.105  0x1         0x6         22:33:44:55:66:77     *        wlan0
192.168.100.106  0x1         0x2         aa:bb:cc:dd:ee:06     *        eth0
192.168.100.1    0x1         0x2         aa:bb:cc:dd:ee:01     *        wlan0
192.168.100.99   0x1         0x2         aa:bb:cc:dd:ee:99     *        wlan0
192.168.100.107  0x1         0x2         01:00:5e:00:00:01     *        wlan0
";
    let arp = parse_proc_net_arp_for_iface(arp_sample, "wlan0");
    assert_eq!(arp.len(), 2);
    assert_eq!(
        arp.get(&[192, 168, 100, 103]).map(String::as_str),
        Some("e4:53:41:b8:c2:04")
    );

    let dumpleases_sample = "\
Mac Address       IP Address      Host Name           Expires in
AA:BB:CC:DD:EE:02 192.168.100.103 CollidingExpired    expired
E4:53:41:B8:C2:05 192.168.100.103 Active Peer Name    23:59:58
58:E2:8F:45:90:A8 192.168.100.104 Idle Peer           expired
22:33:44:55:66:77 192.168.100.112 MovedTo105InArp     expired
01:00:5E:00:00:01 192.168.100.108 MulticastBad        23:59:00
AA:BB:CC:DD:EE:09 192.168.100.99  OutOfPool           23:59:00
";
    let ud = parse_dumpleases_output(dumpleases_sample);
    assert_eq!(ud.len(), 3);
    assert_eq!(
        ud.get(&[192, 168, 100, 103]).map(String::as_str),
        Some("e4:53:41:b8:c2:05")
    );

    let conf_sample = "\
interface wlan0
start 192.168.100.100
end 192.168.100.200
static_lease AA:BB:CC:DD:EE:10 192.168.100.110
static_lease 22:33:44:55:66:99 192.168.100.110
static_lease 22:33:44:55:66:77 192.168.100.113
static_lease 01:00:5e:00:00:01 192.168.100.111
static_lease aa:bb:cc:dd:ee:01 192.168.100.1
";
    let st = parse_udhcpd_conf_static_leases(conf_sample);
    assert_eq!(st.len(), 2);
    assert_eq!(
        st.get(&[192, 168, 100, 110]).map(String::as_str),
        Some("aa:bb:cc:dd:ee:10")
    );

    // Precedence: ARP > udhcpd.leases > /tmp/udhcpd.conf static_lease.
    let mut resolver = ApLeaseResolver::from_tables(arp, ud, st);
    assert_eq!(
        resolver.lookup([192, 168, 100, 103]).as_deref(),
        Some("e4:53:41:b8:c2:04")
    );
    assert_eq!(
        resolver.lookup([192, 168, 100, 104]).as_deref(),
        Some("58:e2:8f:45:90:a8")
    );
    assert_eq!(
        resolver.lookup([192, 168, 100, 110]).as_deref(),
        Some("aa:bb:cc:dd:ee:10")
    );
    // Live ARP conflict guard: 22:33:44:55:66:77 is live on .105 in ARP, so stale .112/.113 fail.
    assert_eq!(resolver.lookup([192, 168, 100, 112]), None);
    assert_eq!(resolver.lookup([192, 168, 100, 113]), None);
    assert_eq!(resolver.lookup([192, 168, 100, 1]), None);
}

#[test]
fn proc_net_tcp_protects_stateless_http_states_http_listen_and_ssh_handshake() {
    let tcp_sample = [
        "  sl  local_address rem_address   st tx_queue rx_queue".to_string(),
        proc_tcp_line(0, WIFI_AP_GATEWAY_IPV4, 80, [0, 0, 0, 0], 0, 0x0A),
        gw_tcp_line(1, 80, 101, 0x01),
        gw_tcp_line(2, 80, 102, 0x03),
        gw_tcp_line(3, 80, 103, 0x04),
        gw_tcp_line(4, 80, 104, 0x05),
        gw_tcp_line(5, 80, 105, 0x06),
        gw_tcp_line(6, 80, 106, 0x08),
        gw_tcp_line(7, 80, 107, 0x09),
        gw_tcp_line(8, 22, 108, 0x01),
        gw_tcp_line(9, 22, 109, 0x03),
        gw_tcp_line(10, 22, 110, 0x06),
        proc_tcp_line(11, [0, 0, 0, 0], 22, [0, 0, 0, 0], 0, 0x0A),
        gw_tcp_line(12, 7000, 111, 0x01),
        proc_tcp_line(13, [10, 94, 70, 12], 22, [192, 168, 100, 112], 50012, 0x01),
        gw_tcp_line(14, 80, 50, 0x01),
    ]
    .join("\n");

    let svc = parse_proc_net_tcp_service_state(&tcp_sample, WIFI_AP_GATEWAY_IPV4);
    assert!(svc.http_portal_listening);
    let expected: BTreeSet<[u8; 4]> = (101u8..=109u8).map(|o| [192, 168, 100, o]).collect();
    assert_eq!(svc.protected_ips, expected);

    let mut empty_resolver =
        ApLeaseResolver::from_tables(BTreeMap::new(), BTreeMap::new(), BTreeMap::new());
    assert_eq!(
        empty_resolver.resolve_protected(&svc.protected_ips),
        ProtectedStaResolution::FailSafeSkip
    );
}

#[test]
fn targeted_eviction_protects_http_time_wait_ssh_mac_alias_and_live_arp_conflicts() {
    let tcp_body = [
        "  sl  local_address rem_address   st",
        &proc_tcp_line(0, WIFI_AP_GATEWAY_IPV4, 80, [0, 0, 0, 0], 0, 0x0A),
        &proc_tcp_line(
            1,
            WIFI_AP_GATEWAY_IPV4,
            80,
            [192, 168, 100, 105],
            50001,
            0x06,
        ),
        &proc_tcp_line(
            2,
            WIFI_AP_GATEWAY_IPV4,
            22,
            [192, 168, 100, 106],
            50002,
            0x03,
        ),
    ]
    .join("\n");
    let arp_body = "\
IP address       HW type     Flags       HW address            Mask     Device
192.168.100.103  0x1         0x2         de:a0:20:bc:52:4f     *        wlan0
192.168.100.104  0x1         0x0         00:00:00:00:00:00     *        wlan0
192.168.100.105  0x1         0x2         22:33:44:55:66:05     *        wlan0
192.168.100.108  0x1         0x2         22:33:44:55:66:08     *        wlan0
";
    let conf_body = "\
static_lease 58:e2:8f:45:90:a8 192.168.100.104
static_lease 22:33:44:55:66:06 192.168.100.106
static_lease 22:33:44:55:66:06 192.168.100.109
static_lease 22:33:44:55:66:08 192.168.100.110
";
    let fx = FixturePaths::new("targeted", &tcp_body, arp_body, conf_body);
    let srv = spawn_mock_hostapd(fx.ctrl_sock.clone(), 2);

    // Gateway, HTTP TIME_WAIT (105), SSH SYN_RECV (106), stale lease aliasing protected SSH MAC
    // (109 -> ...:06), and stale lease aliasing live ARP MAC (110 -> ...:08) are all blocked.
    for blocked in [
        [192, 168, 100, 1],
        [192, 168, 100, 105],
        [192, 168, 100, 106],
        [192, 168, 100, 109],
        [192, 168, 100, 110],
    ] {
        assert_eq!(fx.evict_ip(blocked), None, "must block {blocked:?}");
    }

    let sym_tcp = fx.dir.join("tcp-sym");
    std::os::unix::fs::symlink(&fx.tcp, &sym_tcp).unwrap();
    assert_eq!(
        fx.evict_ip_with(&fx.ctrl_sock, [192, 168, 100, 103], &sym_tcp),
        None
    );

    // Non-protected 103 (ARP) and 104 (udhcpd.conf static_lease) succeed even while :80 LISTENs.
    assert_eq!(
        fx.evict_ip([192, 168, 100, 103]).as_deref(),
        Some("de:a0:20:bc:52:4f")
    );
    assert_eq!(
        fx.evict_ip([192, 168, 100, 104]).as_deref(),
        Some("58:e2:8f:45:90:a8")
    );

    assert_eq!(
        srv.join().unwrap(),
        vec![
            "DEAUTHENTICATE de:a0:20:bc:52:4f reason=4",
            "DEAUTHENTICATE 58:e2:8f:45:90:a8 reason=4",
        ]
    );
    let _ = fs::remove_dir_all(&fx.dir);
}

#[test]
fn clear_all_and_passive_sweeper_respect_http_listen_time_wait_and_missing_hostapd_sock() {
    let tcp_no_listen = [
        "  sl  local_address rem_address   st",
        &proc_tcp_line(
            0,
            WIFI_AP_GATEWAY_IPV4,
            80,
            [192, 168, 100, 105],
            50001,
            0x06,
        ),
        &proc_tcp_line(
            1,
            WIFI_AP_GATEWAY_IPV4,
            22,
            [192, 168, 100, 106],
            50002,
            0x01,
        ),
    ]
    .join("\n");
    let arp_body = "\
IP address       HW type     Flags       HW address            Mask     Device
192.168.100.103  0x1         0x2         de:a0:20:bc:52:4f     *        wlan0
192.168.100.104  0x1         0x2         58:e2:8f:45:90:a8     *        wlan0
192.168.100.105  0x1         0x2         22:33:44:55:66:05     *        wlan0
192.168.100.106  0x1         0x2         22:33:44:55:66:06     *        wlan0
";
    let fx = FixturePaths::new("protected", &tcp_no_listen, arp_body, "");
    let stations = sample_four_stations();

    // Missing hostapd control socket (AP paused in STA mode) fails closed with empty/None.
    let missing_sock = fx.dir.join("absent-hostapd-sock");
    assert!(!is_live_hostapd_ctrl_sock(&missing_sock));
    assert!(fx
        .evict_idle_with(&missing_sock, &stations, &fx.tcp)
        .is_empty());
    assert!(fx
        .evict_all_with(&missing_sock, &stations, &fx.tcp)
        .is_empty());
    assert_eq!(
        fx.evict_ip_with(&missing_sock, [192, 168, 100, 103], &fx.tcp),
        None
    );

    let srv = spawn_mock_hostapd(fx.ctrl_sock.clone(), 3);

    // Passive sweeper pauses when 192.168.100.1:80 is LISTENing (parked HTTP portal).
    let tcp_listening = fx.dir.join("tcp-listen");
    fs::write(
        &tcp_listening,
        format!(
            "  sl local_address rem_address st\n{}\n",
            proc_tcp_line(0, WIFI_AP_GATEWAY_IPV4, 80, [0, 0, 0, 0], 0, 0x0A)
        ),
    )
    .unwrap();
    assert!(fx
        .evict_idle_with(&fx.ctrl_sock, &stations, &tcp_listening)
        .is_empty());

    // Without HTTP LISTEN, passive sweeper protects HTTP TIME_WAIT (105) + SSH (106) and evicts 104.
    assert_eq!(
        fx.evict_idle_with(&fx.ctrl_sock, &stations, &fx.tcp),
        vec!["58:e2:8f:45:90:a8".to_string()]
    );

    // Clear-all evicts ONLY non-service 103 & 104, preserving HTTP TIME_WAIT (105) & SSH (106).
    assert_eq!(
        fx.evict_all_with(&fx.ctrl_sock, &stations, &fx.tcp),
        vec![
            "de:a0:20:bc:52:4f".to_string(),
            "58:e2:8f:45:90:a8".to_string()
        ]
    );

    // Unreadable /proc/net/tcp fails safe (0 evictions).
    assert!(fx
        .evict_all_with(&fx.ctrl_sock, &stations, &fx.dir.join("no-tcp"))
        .is_empty());

    assert_eq!(
        srv.join().unwrap(),
        vec![
            "DEAUTHENTICATE 58:e2:8f:45:90:a8 reason=4",
            "DEAUTHENTICATE de:a0:20:bc:52:4f reason=4",
            "DEAUTHENTICATE 58:e2:8f:45:90:a8 reason=4",
        ]
    );
    let _ = fs::remove_dir_all(&fx.dir);
}

#[test]
fn hostapd_error_replies_and_stale_socket_fail_closed_across_all_eviction_paths() {
    let arp_body = "\
IP address       HW type     Flags       HW address            Mask     Device
192.168.100.103  0x1         0x2         de:a0:20:bc:52:4f     *        wlan0
192.168.100.104  0x1         0x2         58:e2:8f:45:90:a8     *        wlan0
";
    let fx = FixturePaths::new(
        "hostapd-fail",
        "  sl  local_address rem_address   st\n",
        arp_body,
        "",
    );
    let stations = &sample_four_stations()[..2];

    let srv = spawn_mock_hostapd_replies(
        fx.ctrl_sock.clone(),
        &[b"FAIL\n", b"UNKNOWN COMMAND\n", b"FAIL\n", b"OK\n"],
    );

    // Targeted eviction fails closed on hostapd FAIL (no fallback invocation).
    assert_eq!(fx.evict_ip([192, 168, 100, 103]), None);
    // Passive dual-STA sweep fails closed on non-OK hostapd reply.
    assert!(fx
        .evict_idle_with(&fx.ctrl_sock, stations, &fx.tcp)
        .is_empty());
    // Clear-all reports only STAs confirmed OK by hostapd; rejected STAs fail closed.
    assert_eq!(
        fx.evict_all_with(&fx.ctrl_sock, stations, &fx.tcp),
        vec!["58:e2:8f:45:90:a8".to_string()]
    );
    assert_eq!(
        srv.join().unwrap(),
        vec![
            "DEAUTHENTICATE de:a0:20:bc:52:4f reason=4",
            "DEAUTHENTICATE 58:e2:8f:45:90:a8 reason=4",
            "DEAUTHENTICATE de:a0:20:bc:52:4f reason=4",
            "DEAUTHENTICATE 58:e2:8f:45:90:a8 reason=4",
        ]
    );

    // Stale UNIX socket file on disk (listener exited -> ECONNREFUSED) fails closed everywhere.
    let stale_sock = fx.dir.join("stale-hostapd");
    drop(UnixDatagram::bind(&stale_sock).expect("bind stale socket"));
    assert!(is_live_hostapd_ctrl_sock(&stale_sock));
    assert_eq!(
        fx.evict_ip_with(&stale_sock, [192, 168, 100, 103], &fx.tcp),
        None
    );
    assert!(fx
        .evict_idle_with(&stale_sock, stations, &fx.tcp)
        .is_empty());
    assert!(fx.evict_all_with(&stale_sock, stations, &fx.tcp).is_empty());

    let _ = fs::remove_dir_all(&fx.dir);
}
