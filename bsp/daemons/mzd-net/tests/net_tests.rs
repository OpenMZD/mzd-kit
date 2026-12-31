// SPDX-License-Identifier: GPL-3.0-or-later
//! Focused unit tests for `mzd-net`: identity/MAC derivation, quiet channel scoring,
//! DHCP lease merge, BusyBox symlink exec guard, fail-closed `pid_alive`, and `mzd-wifi-ap`.

use mzd_net::ap::{
    WifiApPaths, is_safe_exec_bin, pause_ap, pid_alive, prepare_hostapd_log, resume_ap, status_ap,
    validate_iface_name,
};
use mzd_net::boot::{render_hostapd_conf, select_quiet_wifi_channel};
use mzd_net::dhcp::{generate_udhcpd_conf, merge_dhcp_leases};
use mzd_net::identity::{
    check_early_radio, compute_bt_mac_from_wlan_mac, derive_mazda_name, resolve_wifi_ssid,
    validate_ap_dhcp_ip, validate_wifi_psk,
};
use mzd_net::udhcpc::{
    UdhcpcEnv, parse_dns_servers, parse_subnet_prefix, run_udhcpc_hook_with, write_resolv_conf,
};
use std::fs;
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
fn wifi_ap_pause_resume_fail_closed_and_symlink_lock() {
    assert!(validate_iface_name("wlan0"));
    assert!(!validate_iface_name("../wlan0"));
    let d = tmp_dir("ap");
    let ok_bin = d.join("ok_bin");
    let fail_bin = d.join("fail_bin");
    fs::write(&ok_bin, "#!/bin/sh\nexit 0\n").unwrap();
    fs::write(&fail_bin, "#!/bin/sh\nexit 1\n").unwrap();
    fs::set_permissions(&ok_bin, fs::Permissions::from_mode(0o755)).unwrap();
    fs::set_permissions(&fail_bin, fs::Permissions::from_mode(0o755)).unwrap();
    fs::write(d.join("hostapd.conf"), "interface=wlan0\n").unwrap();
    fs::write(d.join("udhcpd.conf"), "interface wlan0\n").unwrap();

    let mut paths = WifiApPaths {
        run_init_dir: d.join("run"),
        proc_dir: d.join("proc"),
        sys_net_dir: d.join("net"),
        debugfs_ieee80211: d.join("debugfs"),
        hostapd_ctrl_dir: d.join("ctrl"),
        hostapd_bin: ok_bin.clone(),
        hostapd_conf: d.join("hostapd.conf"),
        hostapd_log: d.join("hostapd.log"),
        udhcpd_bin: fail_bin.clone(),
        udhcpd_conf: d.join("udhcpd.conf"),
        udhcpd_conf_fallback: d.join("missing.conf"),
        udhcpd_log: d.join("udhcpd.log"),
        ip_bin: ok_bin.clone(),
        iw_bin: ok_bin.clone(),
        carrier_timeout_ms: 80,
    };
    fs::create_dir_all(paths.sys_net_dir.join("wlan0")).unwrap();
    fs::write(paths.sys_net_dir.join("wlan0/carrier"), "0\n").unwrap();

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

    // udhcpd failure must fail loudly and keep pause marker intact.
    assert!(resume_ap(&paths, "wlan0", "wlan0").is_err());
    assert!(paths.run_init_dir.join("wifi-ap-sta-paused").is_file());

    // carrier=0 must fail loudly and keep pause marker intact until carrier=1.
    paths.udhcpd_bin = ok_bin.clone();
    assert!(resume_ap(&paths, "wlan0", "wlan0").is_err());
    assert!(paths.run_init_dir.join("wifi-ap-sta-paused").is_file());

    // carrier=1 succeeds and clears pause marker.
    fs::write(paths.sys_net_dir.join("wlan0/carrier"), "1\n").unwrap();
    assert!(
        resume_ap(&paths, "wlan0", "wlan0")
            .unwrap()
            .contains("MZD_WIFI_AP_RESUMED")
    );
    assert!(!paths.run_init_dir.join("wifi-ap-sta-paused").exists());
    assert!(status_ap(&paths, "wlan0").unwrap().contains("paused=0"));

    // Symlink lock_dir fails closed immediately (not after 5 s spin).
    symlink(
        d.join("target"),
        paths.run_init_dir.join("wifi-ap-ctl.lock"),
    )
    .unwrap();
    let t0 = Instant::now();
    assert!(pause_ap(&paths, "wlan0", "wlan0").is_err());
    assert!(t0.elapsed().as_millis() < 500);
    let _ = fs::remove_dir_all(&d);
}

#[test]
fn resume_ap_passes_hostapd_log_file_flag_and_blocks_symlinks() {
    let d = tmp_dir("hostapd-args");
    let args_out = d.join("recorded-args.txt");
    let ok_bin = d.join("ok_bin");
    let hostapd_stub = d.join("hostapd_stub");
    fs::write(&ok_bin, "#!/bin/sh\nexit 0\n").unwrap();
    fs::write(
        &hostapd_stub,
        format!(
            "#!/bin/sh\nprintf '%s\\n' \"$@\" > {:?}\nexit 0\n",
            args_out.to_string_lossy()
        ),
    )
    .unwrap();
    fs::set_permissions(&ok_bin, fs::Permissions::from_mode(0o755)).unwrap();
    fs::set_permissions(&hostapd_stub, fs::Permissions::from_mode(0o755)).unwrap();
    fs::write(d.join("hostapd.conf"), "interface=wlan0\n").unwrap();
    fs::write(d.join("udhcpd.conf"), "interface wlan0\n").unwrap();

    let mut paths = WifiApPaths {
        run_init_dir: d.join("run"),
        proc_dir: d.join("proc"),
        sys_net_dir: d.join("net"),
        debugfs_ieee80211: d.join("debugfs"),
        hostapd_ctrl_dir: d.join("ctrl"),
        hostapd_bin: hostapd_stub,
        hostapd_conf: d.join("hostapd.conf"),
        hostapd_log: d.join("hostapd.log"),
        udhcpd_bin: ok_bin.clone(),
        udhcpd_conf: d.join("udhcpd.conf"),
        udhcpd_conf_fallback: d.join("missing.conf"),
        udhcpd_log: d.join("udhcpd.log"),
        ip_bin: ok_bin.clone(),
        iw_bin: ok_bin,
        carrier_timeout_ms: 80,
    };
    fs::create_dir_all(paths.sys_net_dir.join("wlan0")).unwrap();
    fs::write(paths.sys_net_dir.join("wlan0/carrier"), "1\n").unwrap();

    resume_ap(&paths, "wlan0", "wlan0").unwrap();
    let argv: Vec<String> = fs::read_to_string(&args_out)
        .unwrap()
        .lines()
        .map(str::to_owned)
        .collect();
    assert_eq!(
        argv,
        vec![
            "-B".to_owned(),
            "-t".to_owned(),
            "-P".to_owned(),
            paths
                .run_init_dir
                .join("hostapd.pid")
                .to_string_lossy()
                .into_owned(),
            "-f".to_owned(),
            paths.hostapd_log.to_string_lossy().into_owned(),
            paths.hostapd_conf.to_string_lossy().into_owned(),
        ]
    );
    let log_meta = fs::symlink_metadata(&paths.hostapd_log).unwrap();
    assert!(log_meta.file_type().is_file());
    assert_eq!(log_meta.permissions().mode() & 0o022, 0);

    // Symlinked hostapd_log must be refused (never passed to hostapd -f).
    let secret = d.join("secret.txt");
    fs::write(&secret, "KEEP").unwrap();
    let sym_log = d.join("sym-hostapd.log");
    symlink(&secret, &sym_log).unwrap();
    let (_, _, ok_sym) = prepare_hostapd_log(&sym_log);
    assert!(!ok_sym);
    paths.hostapd_log = sym_log;
    resume_ap(&paths, "wlan0", "wlan0").unwrap();
    let argv_sym: Vec<String> = fs::read_to_string(&args_out)
        .unwrap()
        .lines()
        .map(str::to_owned)
        .collect();
    assert!(!argv_sym.iter().any(|a| a == "-f"));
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
fn udhcpc_hook_plans_routes_dns_and_rejects_symlinks() {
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
    let mut cmds: Vec<Vec<String>> = Vec::new();
    let env = UdhcpcEnv {
        interface: "eth0",
        ip: Some("192.0.2.12"),
        mask: None,
        subnet: Some("255.255.255.0"),
        broadcast: Some("192.0.2.255"),
        router: Some("bad 192.0.2.1 192.0.2.2"),
        dns: Some("1.1.1.1 8.8.8.8 9.9.9.9 4.2.2.2"),
        resolv_conf_path: &rc,
    };
    run_udhcpc_hook_with("bound", &env, |args| {
        cmds.push(args.iter().map(|s| (*s).to_owned()).collect());
        // Simulate 1 existing default route removed, then none left.
        if args.starts_with(&["-4", "route", "del"]) {
            return cmds
                .iter()
                .filter(|c| {
                    c.starts_with(&["-4".to_string(), "route".to_string(), "del".to_string()])
                })
                .count()
                == 1;
        }
        true
    })
    .unwrap();
    assert!(cmds.iter().any(|c| {
        c == &[
            "-4",
            "addr",
            "add",
            "192.0.2.12/24",
            "broadcast",
            "192.0.2.255",
            "dev",
            "eth0",
        ]
    }));
    assert!(cmds.iter().any(|c| {
        c == &[
            "-4",
            "route",
            "add",
            "default",
            "via",
            "192.0.2.1",
            "dev",
            "eth0",
        ]
    }));
    assert!(!cmds.iter().any(|c| c.contains(&"192.0.2.2".to_string())));
    assert_eq!(
        fs::read_to_string(&rc).unwrap(),
        "nameserver 1.1.1.1\nnameserver 8.8.8.8\nnameserver 9.9.9.9\n"
    );

    // deconfig flushes address and removes resolv.conf.
    run_udhcpc_hook_with("deconfig", &env, |_| false).unwrap();
    assert!(!rc.exists());

    // Reject invalid interface (including leading dash) and symlink resolv.conf.
    let bad_if = UdhcpcEnv {
        interface: "-eth0",
        ..env.clone()
    };
    assert!(run_udhcpc_hook_with("deconfig", &bad_if, |_| true).is_err());
    let target = d.join("real");
    fs::write(&target, "keep").unwrap();
    symlink(&target, &rc).unwrap();
    assert!(write_resolv_conf(&rc, Some("1.1.1.1")).is_err());
    assert_eq!(fs::read_to_string(&target).unwrap(), "keep");
    let _ = fs::remove_dir_all(&d);
}
