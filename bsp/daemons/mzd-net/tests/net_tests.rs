// SPDX-License-Identifier: GPL-3.0-or-later
//! Focused unit tests for `mzd-net`: identity/MAC derivation, quiet channel scoring,
//! DHCP lease merge, BusyBox symlink exec guard, fail-closed `pid_alive`, `WifiApLock`,
//! `hostapd` log/argv guards, and pure `udhcpc` planning (zero shell-script mocks).

use mzd_net::ap::{
    WifiApLock, build_hostapd_args, is_safe_exec_bin, pid_alive, prepare_hostapd_log,
    validate_iface_name,
};
use mzd_net::boot::{render_hostapd_conf, select_quiet_wifi_channel};
use mzd_net::dhcp::{generate_udhcpd_conf, merge_dhcp_leases};
use mzd_net::identity::{
    check_early_radio, compute_bt_mac_from_wlan_mac, derive_mazda_name, resolve_wifi_ssid,
    validate_ap_dhcp_ip, validate_wifi_psk,
};
use mzd_net::udhcpc::{
    UdhcpcEnv, build_default_route_args, clear_resolv_conf, parse_dns_servers,
    parse_preserve_resolv, parse_route_metric, parse_subnet_prefix, plan_udhcpc_bound,
    write_resolv_conf, write_resolv_conf_with_policy,
};
use std::ffi::OsString;
use std::fs;
use std::net::Ipv4Addr;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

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
        derive_mazda_name("Amber OS v2.0.0", 32).as_deref(),
        Some("Mazda Amber")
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
    fs::write(d.join("guest.toml"), "[guest]\nname = \"Amber OS v1.2\"\n").unwrap();
    let mac = d.join("addr");
    fs::write(&mac, "aa:bb:cc:dd:12:ab\n").unwrap();
    assert_eq!(resolve_wifi_ssid(&d, &mac), "Mazda Amber-12AB");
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
fn safe_exec_bin_and_fail_closed_pid_alive() {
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

    // Unreadable /proc/<pid>/comm MUST fail closed when a comm name is required.
    let self_pid = std::process::id() as libc::pid_t;
    assert!(!pid_alive(&d.join("empty_proc"), self_pid, Some("hostapd")));
    let _ = fs::remove_dir_all(&d);
}

#[test]
fn wifi_ap_iface_lock_and_hostapd_log_guards() {
    assert!(validate_iface_name("wlan0"));
    assert!(!validate_iface_name("../wlan0"));
    assert!(!validate_iface_name("-wlan0"));

    let d = tmp_dir("ap-guards");
    let proc_dir = d.join("proc");
    let lock_dir = d.join("run/wifi-ap-ctl.lock");

    // Acquire and release RAII directory lock cleanly.
    {
        let _lk = WifiApLock::acquire(&lock_dir, &proc_dir).unwrap();
        assert!(lock_dir.join("pid").is_file());
    }
    assert!(!lock_dir.exists());

    // Symlink lock_dir fails closed immediately (not after 5 s spin).
    symlink(d.join("target"), &lock_dir).unwrap();
    let t0 = Instant::now();
    assert!(WifiApLock::acquire(&lock_dir, &proc_dir).is_err());
    assert!(t0.elapsed().as_millis() < 500);

    // Regular hostapd log file succeeds with 0644 permissions and builds `-f` argv.
    let log = d.join("hostapd.log");
    let (_, _, ok_reg) = prepare_hostapd_log(&log);
    assert!(ok_reg);
    let log_meta = fs::symlink_metadata(&log).unwrap();
    assert!(log_meta.file_type().is_file());
    assert_eq!(log_meta.permissions().mode() & 0o022, 0);

    let pidfile = d.join("hostapd.pid");
    let conf = d.join("hostapd.conf");
    assert_eq!(
        build_hostapd_args(&pidfile, Some(&log), &conf),
        vec![
            OsString::from("-B"),
            OsString::from("-t"),
            OsString::from("-P"),
            pidfile.as_os_str().to_os_string(),
            OsString::from("-f"),
            log.as_os_str().to_os_string(),
            conf.as_os_str().to_os_string(),
        ]
    );
    assert!(
        !build_hostapd_args(&pidfile, None, &conf)
            .iter()
            .any(|a| a == "-f")
    );

    // Symlinked hostapd_log must be refused without touching target.
    let secret = d.join("secret.txt");
    fs::write(&secret, "KEEP").unwrap();
    let sym_log = d.join("sym-hostapd.log");
    symlink(&secret, &sym_log).unwrap();
    let (_, _, ok_sym) = prepare_hostapd_log(&sym_log);
    assert!(!ok_sym);
    assert_eq!(fs::read_to_string(&secret).unwrap(), "KEEP");
    let _ = fs::remove_dir_all(&d);
}

#[test]
fn early_radio_checks_real_toml_and_bluez() {
    let d = tmp_dir("early");
    let svcs = d.join("services.d");
    let bz = d.join("bluetooth");
    let store = d.join("store.bin");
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
        format!(
            "[early_radio]\nenabled = true\nrequire_bluez_bonded = true\nrequire_json_store = {:?}\n",
            store.to_string_lossy()
        ),
    )
    .unwrap();
    assert!(check_early_radio(&svcs, &bz));
    assert!(!check_early_radio(&svcs, Path::new("/nonexistent")));
    let _ = fs::remove_dir_all(&d);
}

#[test]
fn udhcpc_planning_and_resolv_conf_symlink_guards() {
    assert_eq!(parse_subnet_prefix("255.255.255.0"), Some(24));
    assert_eq!(parse_subnet_prefix("255.255.0.0"), Some(16));
    assert_eq!(parse_subnet_prefix("255.255.255.255"), Some(32));
    assert_eq!(parse_subnet_prefix("0.0.0.0"), Some(0));
    assert_eq!(parse_subnet_prefix("255.0.255.0"), None);
    assert_eq!(parse_subnet_prefix("not-a-mask"), None);
    assert_eq!(
        parse_dns_servers("1.1.1.1 bad 8.8.8.8 9.9.9.9 4.2.2.2").len(),
        3
    );

    let d = tmp_dir("udhcpc");
    let rc = d.join("resolv.conf");
    let env = UdhcpcEnv {
        interface: "eth0",
        ip: Some("192.0.2.12"),
        mask: None,
        subnet: Some("255.255.255.0"),
        broadcast: Some("192.0.2.255"),
        router: Some("bad 192.0.2.1 192.0.2.2"),
        dns: Some("1.1.1.1 8.8.8.8 9.9.9.9 4.2.2.2"),
        resolv_conf_path: &rc,
        route_metric: None,
        preserve_resolv: false,
    };
    let plan = plan_udhcpc_bound(&env).unwrap();
    assert_eq!(plan.interface, "eth0");
    assert_eq!(plan.cidr, "192.0.2.12/24");
    assert_eq!(plan.broadcast, Some(Ipv4Addr::new(192, 0, 2, 255)));
    assert_eq!(
        plan.routers,
        vec![Ipv4Addr::new(192, 0, 2, 1), Ipv4Addr::new(192, 0, 2, 2)]
    );
    assert_eq!(plan.route_metric, None);

    // Reject invalid interface (including leading dash) and missing/bad IP.
    assert!(
        plan_udhcpc_bound(&UdhcpcEnv {
            interface: "-eth0",
            ..env.clone()
        })
        .is_err()
    );
    assert!(
        plan_udhcpc_bound(&UdhcpcEnv {
            ip: None,
            ..env.clone()
        })
        .is_err()
    );
    assert!(
        plan_udhcpc_bound(&UdhcpcEnv {
            subnet: Some("255.0.255.0"),
            ..env.clone()
        })
        .is_err()
    );

    write_resolv_conf(&rc, env.dns).unwrap();
    assert_eq!(
        fs::read_to_string(&rc).unwrap(),
        "nameserver 1.1.1.1\nnameserver 8.8.8.8\nnameserver 9.9.9.9\n"
    );
    clear_resolv_conf(&rc);
    assert!(!rc.exists());

    // Refuse symlink resolv.conf without modifying target.
    let target = d.join("real");
    fs::write(&target, "keep").unwrap();
    symlink(&target, &rc).unwrap();
    assert!(write_resolv_conf(&rc, Some("1.1.1.1")).is_err());
    assert!(write_resolv_conf_with_policy(&rc, Some("1.1.1.1"), true).is_err());
    assert_eq!(fs::read_to_string(&target).unwrap(), "keep");
    let _ = fs::remove_dir_all(&d);
}

#[test]
fn udhcpc_metric_and_preserve_resolv_policy() {
    assert_eq!(parse_route_metric(None).unwrap(), None);
    assert_eq!(parse_route_metric(Some("")).unwrap(), None);
    assert_eq!(parse_route_metric(Some("0")).unwrap(), Some(0));
    assert_eq!(parse_route_metric(Some("200")).unwrap(), Some(200));
    for bad in ["-1", "+200", "200 ", " 200", "200a", "4294967296"] {
        assert!(
            parse_route_metric(Some(bad)).is_err(),
            "expected metric `{bad}` to be rejected"
        );
    }

    assert!(!parse_preserve_resolv(None).unwrap());
    assert!(!parse_preserve_resolv(Some("")).unwrap());
    assert!(!parse_preserve_resolv(Some("0")).unwrap());
    assert!(parse_preserve_resolv(Some("1")).unwrap());
    assert!(parse_preserve_resolv(Some("yes")).is_err());

    let gw = Ipv4Addr::new(192, 0, 2, 1);
    assert_eq!(
        build_default_route_args(gw, "wlan0", None),
        vec![
            "-4",
            "route",
            "add",
            "default",
            "via",
            "192.0.2.1",
            "dev",
            "wlan0"
        ]
    );
    assert_eq!(
        build_default_route_args(gw, "eth0", Some(200)),
        vec![
            "-4",
            "route",
            "replace",
            "default",
            "via",
            "192.0.2.1",
            "dev",
            "eth0",
            "metric",
            "200"
        ]
    );

    let d = tmp_dir("udhcpc-preserve");
    let rc = d.join("resolv.conf");
    let env = UdhcpcEnv {
        interface: "eth0",
        ip: Some("192.0.2.12"),
        mask: Some("24"),
        subnet: None,
        broadcast: None,
        router: Some("192.0.2.1"),
        dns: Some("1.1.1.1"),
        resolv_conf_path: &rc,
        route_metric: Some("200"),
        preserve_resolv: true,
    };
    assert_eq!(plan_udhcpc_bound(&env).unwrap().route_metric, Some(200));
    assert!(
        plan_udhcpc_bound(&UdhcpcEnv {
            route_metric: Some("-5"),
            ..env.clone()
        })
        .is_err()
    );

    // Absent or empty resolv.conf is populated (e.g. cold-boot eth0-only SNTP).
    write_resolv_conf_with_policy(&rc, Some("1.1.1.1"), true).unwrap();
    assert_eq!(fs::read_to_string(&rc).unwrap(), "nameserver 1.1.1.1\n");

    // Existing non-empty resolv.conf is preserved (both with new DNS and empty DNS).
    write_resolv_conf_with_policy(&rc, Some("9.9.9.9"), true).unwrap();
    assert_eq!(fs::read_to_string(&rc).unwrap(), "nameserver 1.1.1.1\n");
    write_resolv_conf_with_policy(&rc, None, true).unwrap();
    assert_eq!(fs::read_to_string(&rc).unwrap(), "nameserver 1.1.1.1\n");

    // 0-byte resolv.conf is populated cleanly.
    fs::write(&rc, "").unwrap();
    write_resolv_conf_with_policy(&rc, Some("8.8.8.8"), true).unwrap();
    assert_eq!(fs::read_to_string(&rc).unwrap(), "nameserver 8.8.8.8\n");
    let _ = fs::remove_dir_all(&d);
}
