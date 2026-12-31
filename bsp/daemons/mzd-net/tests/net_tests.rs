// SPDX-License-Identifier: GPL-3.0-or-later
//! Focused unit tests for `mzd-net`: identity/MAC derivation, quiet channel scoring,
//! DHCP lease merge, BusyBox symlink exec guard, and `mzd-wifi-ap` pause/resume/status.

use mzd_net::ap::{WifiApPaths, is_safe_exec_bin, pause_ap, status_ap, validate_iface_name};
use mzd_net::boot::{render_hostapd_conf, select_quiet_wifi_channel};
use mzd_net::dhcp::{generate_udhcpd_conf, merge_dhcp_leases};
use mzd_net::identity::{
    check_early_radio, compute_bt_mac_from_wlan_mac, derive_mazda_name, resolve_wifi_ssid,
    validate_ap_dhcp_ip, validate_wifi_psk,
};
use std::fs;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

fn tmp_dir(tag: &str) -> PathBuf {
    let ts = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let dir = std::env::temp_dir().join(format!("mzd-net-{tag}-{}-{ts}", std::process::id()));
    fs::create_dir_all(&dir).unwrap();
    dir
}

#[test]
fn identity_mac_and_ssid_derivation() {
    assert_eq!(
        derive_mazda_name("Greenlight OS v2.0.0", 32).as_deref(),
        Some("Mazda Greenlight")
    );
    assert_eq!(
        derive_mazda_name("Mazda Connect", 32).as_deref(),
        Some("Mazda Connect")
    );
    assert_eq!(
        compute_bt_mac_from_wlan_mac("00:11:22:33:00:00").as_deref(),
        Some("02:11:22:32:FF:FF")
    );
    assert!(validate_wifi_psk("ValidPass123"));
    assert!(!validate_wifi_psk("short"));
    assert!(validate_ap_dhcp_ip("192.168.100.105"));
    assert!(!validate_ap_dhcp_ip("192.168.100.1"));

    let d = tmp_dir("ssid");
    fs::write(d.join("guest.toml"), "[guest]\nname = \"Test OS v1.2\"\n").unwrap();
    let mac = d.join("addr");
    fs::write(&mac, "aa:bb:cc:dd:12:ab\n").unwrap();
    assert_eq!(resolve_wifi_ssid(&d, &mac), "Mazda Test-12AB");
    let _ = fs::remove_dir_all(&d);
}

#[test]
fn quiet_channel_and_dhcp_merge() {
    let scan = "\
BSS 00:11:22:33:44:55(on wlan0)
  freq: 2462
  signal: -45.00 dBm
BSS 00:11:22:33:44:66(on wlan0)
  freq: 2437
  signal: -50.00 dBm
";
    assert_eq!(select_quiet_wifi_channel(scan), 1);
    assert_eq!(select_quiet_wifi_channel(""), 11);

    let merged = merge_dhcp_leases(
        "Mac IP Expires\nAA:BB:CC:DD:EE:01 192.168.100.101 01:00:00\nAA:BB:CC:DD:EE:02 192.168.100.102 expired\n01:00:5e:00:00:01 192.168.100.103 01:00:00\n",
        "aa:bb:cc:dd:ee:03 192.168.100.103\n",
        8,
    );
    assert_eq!(
        merged,
        "aa:bb:cc:dd:ee:01 192.168.100.101\naa:bb:cc:dd:ee:02 192.168.100.102\naa:bb:cc:dd:ee:03 192.168.100.103\n"
    );

    let d = tmp_dir("udhcpd");
    let leases = d.join("leases.txt");
    let conf = d.join("udhcpd.conf");
    fs::write(&leases, &merged).unwrap();
    generate_udhcpd_conf(&conf, &leases, "/usr/sbin/mzd-lease-sync", 2).unwrap();
    let txt = fs::read_to_string(&conf).unwrap();
    assert!(txt.contains("notify_file /usr/sbin/mzd-lease-sync"));
    assert_eq!(txt.matches("static_lease ").count(), 2);
    let _ = fs::remove_dir_all(&d);

    let hconf = render_hostapd_conf("Mazda-1234", "SecretPass12", 11, Some("dd04aabbccdd"));
    assert!(hconf.contains("vendor_elements=dd04aabbccdd"));
    assert!(hconf.contains("assocresp_elements=dd04aabbccdd"));
}

#[test]
fn safe_exec_bin_allows_busybox_symlink_and_blocks_traversal() {
    let d = tmp_dir("exec");
    let bb = d.join("busybox");
    fs::write(&bb, "#!/bin/sh\n").unwrap();
    fs::set_permissions(&bb, fs::Permissions::from_mode(0o755)).unwrap();
    let udh = d.join("udhcpd");
    symlink("busybox", &udh).unwrap();
    assert!(is_safe_exec_bin(&bb));
    assert!(is_safe_exec_bin(&udh));

    let bad = d.join("bad_link");
    symlink("../busybox", &bad).unwrap();
    assert!(!is_safe_exec_bin(&bad));

    fs::set_permissions(&bb, fs::Permissions::from_mode(0o777)).unwrap();
    assert!(!is_safe_exec_bin(&udh));
    let _ = fs::remove_dir_all(&d);
}

#[test]
fn wifi_ap_pause_noop_and_status() {
    assert!(validate_iface_name("wlan0"));
    assert!(!validate_iface_name("../wlan0"));
    let d = tmp_dir("ap");
    let paths = WifiApPaths {
        run_init_dir: d.join("run"),
        proc_dir: d.join("proc"),
        sys_net_dir: d.join("net"),
        ip_bin: PathBuf::from("/usr/bin/true"),
        ..WifiApPaths::default()
    };
    fs::create_dir_all(paths.sys_net_dir.join("wlan0")).unwrap();
    fs::write(paths.sys_net_dir.join("wlan0/carrier"), "1\n").unwrap();
    assert!(
        pause_ap(&paths, "wlan0", "wlan1")
            .unwrap()
            .contains("MZD_WIFI_AP_NOOP")
    );
    assert!(
        pause_ap(&paths, "wlan0", "wlan0")
            .unwrap()
            .contains("MZD_WIFI_AP_PAUSED")
    );
    let st = status_ap(&paths, "wlan0").unwrap();
    assert!(st.contains("paused=1"));
    assert!(st.contains("hostapd=down"));
    assert!(st.contains("carrier=1"));
    let _ = fs::remove_dir_all(&d);
}

#[test]
fn early_radio_checks_real_toml_and_bluez() {
    let d = tmp_dir("early");
    let svcs = d.join("services.d");
    let bz = d.join("bluetooth");
    let store = d.join("homekit.bin");
    fs::create_dir_all(bz.join("AA:BB:CC:DD:EE:FF/11:22:33:44:55:66")).unwrap();
    fs::create_dir_all(&svcs).unwrap();
    fs::write(
        bz.join("AA:BB:CC:DD:EE:FF/11:22:33:44:55:66/info"),
        "[LinkKey]\nPaired=true\n",
    )
    .unwrap();
    fs::write(&store, r#"{"device":"11:22:33:44:55:66"}"#).unwrap();
    fs::write(
        svcs.join("test.toml"),
        format!("[early_radio]\nenabled = true\nrequire_bluez_bonded = true\nrequire_json_store = {:?}\n", store.to_string_lossy()),
    )
    .unwrap();
    assert!(check_early_radio(&svcs, &bz));
    assert!(!check_early_radio(&svcs, Path::new("/nonexistent")));
    let _ = fs::remove_dir_all(&d);
}
