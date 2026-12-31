// SPDX-License-Identifier: GPL-3.0-or-later
//! Boot-time network bring-up, 2.4 GHz quiet-channel scoring, `hostapd.conf` rendering,
//! deterministic WL1285Q BD_ADDR programming, and opt-in bench `eth0`.

use crate::ap::{HOSTAPD_CONF, WifiApPaths, resume_ap, run_quiet, write_sysctl};
use crate::dhcp::{
    DEFAULT_DHCP_LEASES_PERSIST, DEFAULT_UDHCPD_NOTIFY_BIN, UDHCPD_CONF_PATH, generate_udhcpd_conf,
    write_atomic,
};
use crate::identity::{
    find_expected_bt_adapter_mac, load_service_radio_docs, read_first_line, resolve_bt_alias,
    resolve_wifi_ssid, validate_mac, validate_wifi_psk,
};
use std::fs::{self, File};
use std::io::Read;
use std::net::Ipv4Addr;
use std::path::Path;
use std::process::{Command, Stdio};
use std::thread;
use std::time::Duration;

const HOSTAPD_BASE: &str = "\
interface=wlan0\ndriver=nl80211\ncountry_code=US\nieee80211d=1\nauth_algs=3\nhw_mode=g\n\
wpa=2\nwpa_key_mgmt=WPA-PSK\nrsn_pairwise=CCMP\nwpa_pairwise=CCMP\nwpa_group_rekey=86400\n\
max_num_sta=7\nap_max_inactivity=120\ndisassoc_low_ack=0\ndtim_period=1\n\
interworking=1\ninternet=0\nvenue_group=10\nvenue_type=1\naccess_network_type=4\n\
beacon_int=40\nuapsd_advertisement_enabled=0\nrts_threshold=2347\nfragm_threshold=2346\n\
supported_rates=60 90 120 180 240 360 480 540\nbasic_rates=60 120 240\n\
wmm_enabled=1\nwmm_ac_bk_cwmin=4\nwmm_ac_bk_cwmax=10\nwmm_ac_bk_aifs=7\nwmm_ac_bk_txop_limit=0\n\
wmm_ac_be_cwmin=4\nwmm_ac_be_cwmax=10\nwmm_ac_be_aifs=3\nwmm_ac_be_txop_limit=0\n\
wmm_ac_vi_cwmin=3\nwmm_ac_vi_cwmax=4\nwmm_ac_vi_aifs=2\nwmm_ac_vi_txop_limit=94\n\
wmm_ac_vo_cwmin=2\nwmm_ac_vo_cwmax=3\nwmm_ac_vo_aifs=2\nwmm_ac_vo_txop_limit=47\n\
ieee80211n=1\nht_capab=[SHORT-GI-20][RX-STBC1]\nctrl_interface=/var/run/hostapd\n";

/// Score 2.4 GHz channels (1/6/11) from `iw scan` output (tie-break `11 -> 1 -> 6`).
pub fn select_quiet_wifi_channel(scan: &str) -> u8 {
    const MANT: [f64; 10] = [
        100.0, 126.0, 158.0, 200.0, 251.0, 316.0, 398.0, 501.0, 631.0, 794.0,
    ];
    const CANDS: [(u8, i32); 3] = [(1, 2412), (6, 2437), (11, 2462)];
    let (mut scores, mut freq, mut ch, mut sig, mut active) =
        ([0.0f64; 3], 0i32, 0i32, -95i32, false);
    let mut flush = |on: bool, f: i32, c: i32, s: i32| {
        let ef = if (1..=13).contains(&c) {
            2407 + c * 5
        } else {
            f
        };
        if !on || !(2412..=2472).contains(&ef) {
            return;
        }
        let db = (s + 100).clamp(0, 90) as usize;
        let mut p = MANT[db % 10];
        for _ in 0..(db / 10) {
            p *= 10.0;
        }
        for (i, &(_, cf)) in CANDS.iter().enumerate() {
            let df = (ef - cf).abs();
            if df <= 20 {
                scores[i] += p * f64::from(25 - df) / 25.0;
            }
        }
    };
    for line in scan.lines() {
        let t = line.trim();
        if line.starts_with("BSS ") {
            flush(active, freq, ch, sig);
            (active, freq, ch, sig) = (true, 0, 0, -95);
        } else if let Some(v) = t
            .strip_prefix("freq:")
            .and_then(|r| r.split_ascii_whitespace().next())
            .and_then(|n| n.parse::<f64>().ok())
        {
            freq = v.round() as i32;
        } else if let Some(v) = t
            .strip_prefix("DS Parameter set:")
            .and_then(|r| r.split("channel").nth(1))
            .and_then(|s| s.split_ascii_whitespace().next())
            .and_then(|n| n.parse().ok())
        {
            ch = v;
        } else if let Some(v) = t
            .strip_prefix("signal:")
            .and_then(|r| r.split_ascii_whitespace().next())
            .and_then(|n| n.parse::<f64>().ok())
        {
            sig = v.round() as i32;
        }
    }
    flush(active, freq, ch, sig);
    let mut best = 2;
    if scores[0] < scores[best] {
        best = 0;
    }
    if scores[1] < scores[best] {
        best = 1;
    }
    CANDS[best].0
}

pub fn render_hostapd_conf(ssid: &str, psk: &str, channel: u8, vendor_ie: Option<&str>) -> String {
    let mut c = format!("{HOSTAPD_BASE}ssid={ssid}\nchannel={channel}\nwpa_passphrase={psk}\n");
    if let Some(ie) = vendor_ie
        && !ie.is_empty()
    {
        c.push_str(&format!("vendor_elements={ie}\nassocresp_elements={ie}\n"));
    }
    c
}

pub fn boot_network() -> Result<(), String> {
    let run_init = Path::new("/run/mzd-init");
    let etc_mzd = Path::new("/etc/mzd");
    let wlan_addr = Path::new("/sys/class/net/wlan0/address");
    let _ = run_quiet(Path::new("ip"), &["link", "set", "lo", "up"]);
    for _ in 0..500 {
        if read_first_line(wlan_addr, 64)
            .as_deref()
            .and_then(validate_mac)
            .is_some()
        {
            break;
        }
        thread::sleep(Duration::from_millis(10));
    }
    let bt_alias = resolve_bt_alias(run_init, etc_mzd);
    let ssid = resolve_wifi_ssid(etc_mzd, wlan_addr);
    let bt_mac = find_expected_bt_adapter_mac(Path::new("/var/lib/bluetooth"), wlan_addr);
    let _ = write_atomic(
        &run_init.join("bt-alias"),
        format!("{bt_alias}\n").as_bytes(),
        0o644,
    );
    let _ = write_atomic(
        &run_init.join("wifi-ssid"),
        format!("{ssid}\n").as_bytes(),
        0o644,
    );
    let _ = write_atomic(
        Path::new("/tmp/mzd-wifi-ssid"),
        format!("{ssid}\n").as_bytes(),
        0o644,
    );
    if let Some(ref m) = bt_mac {
        let _ = write_atomic(
            &run_init.join("bt-adapter-mac"),
            format!("{m}\n").as_bytes(),
            0o644,
        );
        if Path::new("/bin/mzd-carrier").exists() {
            let _ = run_quiet(
                Path::new("/bin/mzd-carrier"),
                &["bt-addr", "--index", "0", "--timeout-ms", "8000", m],
            );
        }
    }
    let _ = write_atomic(&run_init.join("bt-addr-ready"), b"1\n", 0o644);

    // Resolve and publish wifi-channel BEFORE wifi-psk and hostapd so declarative sidecars
    // never observe a stale default channel.
    let ch = resolve_wifi_channel(run_init);
    let _ = write_atomic(
        &run_init.join("wifi-channel"),
        format!("{ch}\n").as_bytes(),
        0o644,
    );
    let psk = ensure_wifi_psk(run_init)?;
    let vendor_ie = build_vendor_ie(wlan_addr, bt_mac.as_deref());
    let _ = generate_udhcpd_conf(
        Path::new(UDHCPD_CONF_PATH),
        Path::new(DEFAULT_DHCP_LEASES_PERSIST),
        DEFAULT_UDHCPD_NOTIFY_BIN,
        8,
    );
    write_atomic(
        Path::new(HOSTAPD_CONF),
        render_hostapd_conf(&ssid, &psk, ch, vendor_ie.as_deref()).as_bytes(),
        0o600,
    )
    .map_err(|e| e.to_string())?;
    if Path::new("/sys/class/net/wlan0").is_dir() {
        resume_ap(&WifiApPaths::default(), "wlan0", "wlan0")?;
    }
    apply_wireless_tcp_sysctls();
    let _ = write_atomic(&run_init.join("wifi-ap-ready"), b"1\n", 0o644);
    setup_bench_eth0();
    Ok(())
}

fn apply_wireless_tcp_sysctls() {
    for (p, v) in [
        ("/proc/sys/net/ipv4/tcp_low_latency", "1"),
        ("/proc/sys/net/ipv4/tcp_ecn", "0"),
        ("/proc/sys/net/ipv4/tcp_slow_start_after_idle", "0"),
        ("/proc/sys/net/ipv4/tcp_autocorking", "0"),
        ("/proc/sys/net/ipv4/tcp_thin_linear_timeouts", "1"),
        ("/proc/sys/net/ipv4/tcp_no_metrics_save", "1"),
        ("/proc/sys/net/ipv4/tcp_rmem", "4096 262144 1048576"),
        ("/proc/sys/net/ipv4/tcp_wmem", "4096 65536 770048"),
        ("/proc/sys/net/core/rmem_max", "4194304"),
        ("/proc/sys/net/core/wmem_max", "4194304"),
    ] {
        write_sysctl(Path::new(p), v);
    }
}

fn ensure_wifi_psk(run_init: &Path) -> Result<String, String> {
    let run_psk = run_init.join("wifi-psk");
    let p4_psk = Path::new("/mnt/p3-persist/mzd-boot/persist/init/wifi-psk");
    if let Some(p) = read_first_line(&run_psk, 128).filter(|s| validate_wifi_psk(s)) {
        return Ok(p);
    }
    if let Some(p) = read_first_line(p4_psk, 128).filter(|s| validate_wifi_psk(s)) {
        let _ = write_atomic(&run_psk, format!("{p}\n").as_bytes(), 0o600);
        return Ok(p);
    }
    if Path::new("/usr/bin/mzd-persist").exists() {
        let _ = run_quiet(
            Path::new("/usr/bin/mzd-persist"),
            &["wifi-psk", "--out", &run_psk.to_string_lossy()],
        );
        if let Some(p) = read_first_line(&run_psk, 128).filter(|s| validate_wifi_psk(s)) {
            return Ok(p);
        }
    }
    let mut f = File::open("/dev/urandom").map_err(|e| e.to_string())?;
    let (mut buf, mut psk) = ([0u8; 40], String::with_capacity(20));
    const ABC: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789";
    while psk.len() < 20 {
        let n = f.read(&mut buf).map_err(|e| e.to_string())?;
        for &b in &buf[..n] {
            if b < 248 && psk.len() < 20 {
                psk.push(ABC[(b % 62) as usize] as char);
            }
        }
    }
    write_atomic(&run_psk, format!("{psk}\n").as_bytes(), 0o600).map_err(|e| e.to_string())?;
    if p4_psk.parent().is_some_and(Path::is_dir) {
        let _ = write_atomic(p4_psk, format!("{psk}\n").as_bytes(), 0o600);
    }
    Ok(psk)
}

fn resolve_wifi_channel(run_init: &Path) -> u8 {
    let cmd = fs::read_to_string("/proc/cmdline").unwrap_or_default();
    for tok in cmd.split_ascii_whitespace() {
        if let Some((k, v)) = tok.split_once('=')
            && matches!(k, "mzd.wifi_channel" | "MZD_WIFI_CHANNEL")
            && let Ok(ch @ (1 | 6 | 11)) = v.parse::<u8>()
        {
            return ch;
        }
    }
    if cmd
        .split_ascii_whitespace()
        .any(|t| matches!(t, "mzd.wifi_auto_channel=1" | "MZD_WIFI_AUTO_CHANNEL=1"))
        && let Ok(o) = Command::new("/usr/bin/iw")
            .args(["dev", "wlan0", "scan"])
            .stdin(Stdio::null())
            .output()
        && o.status.success()
    {
        return select_quiet_wifi_channel(&String::from_utf8_lossy(&o.stdout));
    }
    read_first_line(&run_init.join("wifi-channel"), 16)
        .or_else(|| {
            read_first_line(
                Path::new("/mnt/p3-persist/mzd-boot/persist/init/wifi-channel"),
                16,
            )
        })
        .and_then(|s| s.parse::<u8>().ok())
        .filter(|&c| matches!(c, 1 | 6 | 11))
        .unwrap_or(11)
}

fn build_vendor_ie(wlan_addr: &Path, bt_mac: Option<&str>) -> Option<String> {
    let to_hex = |m: &str| {
        validate_mac(m).map(|o| {
            format!(
                "{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
                o[0], o[1], o[2], o[3], o[4], o[5]
            )
        })
    };
    let wlan_hex = to_hex(&read_first_line(wlan_addr, 64)?)?;
    let bt_hex = to_hex(bt_mac?)?;
    let mut all = String::new();
    for doc in load_service_radio_docs(Path::new("/etc/mzd/services.d")) {
        if let Some(w) = doc.wifi_ap {
            let s = w
                .vendor_ie
                .replace("{wlan_oui_hex}", &wlan_hex[..6])
                .replace("{bt_mac_hex}", &bt_hex)
                .replace("{wlan_mac_hex}", &wlan_hex);
            if !s.is_empty()
                && s.len().is_multiple_of(2)
                && s.bytes().all(|b| b.is_ascii_hexdigit())
            {
                all.push_str(&s);
            }
        }
    }
    (!all.is_empty()).then_some(all)
}

fn setup_bench_eth0() {
    let cmd = fs::read_to_string("/proc/cmdline").unwrap_or_default();
    let (mut ip, mut gw, mut telnet) = (None, None, false);
    for tok in cmd.split_ascii_whitespace() {
        if tok == "mzd.telnet=1" {
            telnet = true;
        }
        if let Some((k, v)) = tok.split_once('=') {
            if k == "mzd.bench_ip" {
                ip = Some(v.to_owned());
            }
            if k == "mzd.bench_gw" {
                gw = Some(v.to_owned());
            }
        }
    }
    let Some(ref cidr) = ip else { return };
    let eth0 = Path::new("/sys/class/net/eth0");
    for _ in 0..6 {
        if eth0.is_dir() {
            break;
        }
        thread::sleep(Duration::from_millis(500));
    }
    if !eth0.is_dir() {
        return;
    }
    let Some((addr, pfx)) = cidr.split_once('/') else {
        return;
    };
    if addr.parse::<Ipv4Addr>().is_err() || !pfx.parse::<u8>().is_ok_and(|b| (1..=32).contains(&b))
    {
        return;
    }
    let _ = run_quiet(Path::new("ip"), &["addr", "add", cidr, "dev", "eth0"]);
    let _ = run_quiet(Path::new("ip"), &["link", "set", "eth0", "up"]);
    if let Some(ref g) = gw
        && g.parse::<Ipv4Addr>().is_ok()
    {
        let _ = run_quiet(Path::new("ip"), &["route", "add", "default", "via", g]);
    }
    let telnetd = Path::new("/bin/telnetd");
    if telnet
        && telnetd.exists()
        && Command::new(telnetd)
            .arg("--help")
            .stdin(Stdio::null())
            .output()
            .is_ok_and(|o| {
                String::from_utf8_lossy(&o.stdout).contains("-b")
                    || String::from_utf8_lossy(&o.stderr).contains("-b")
            })
    {
        let _ = run_quiet(telnetd, &["-b", addr, "-l", "/bin/sh", "-p", "2323"]);
    }
}
