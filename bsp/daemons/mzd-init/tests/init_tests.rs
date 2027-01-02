// SPDX-License-Identifier: GPL-3.0-or-later
//! Focused unit tests for `mzd-init`: cmdline parsing, BusyBox symlink exec guard,
//! GNSS straps, imx-drm lookup, camera pipeline error propagation, Mesa shader staging/sync,
//! declarative `services.d/*.toml` (`wait_for` + quarantine), and supervisor logic.

use mzd_init::hardware::{
    bring_up_interface, bring_up_loopback, configure_camera_pipeline, discover_imx_drm_node,
    init_gnss_board_gpio, reprobe_early_usb_wifi,
};
use mzd_init::mounts::{stage_mesa_shader_cache, sync_mesa_shader_cache};
use mzd_init::services::{GuestManifest, ServiceManifest, TemplateVars};
use mzd_init::supervisor::{
    Supervisor, SupervisorCmd, create_wakeup_channel, next_backoff_secs, rotate_log_if_needed,
};
use mzd_init::util::{BootCmdline, CmdlineOverride, is_exec, validate_posix_tz};
use std::fs;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

fn tmp_dir(tag: &str) -> PathBuf {
    let ts = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let dir = std::env::temp_dir().join(format!("mzd-init-{tag}-{}-{ts}", std::process::id()));
    fs::create_dir_all(&dir).unwrap();
    dir
}

#[test]
fn cmdline_clean_room_and_busybox_exec() {
    let cfg = BootCmdline::parse(
        "console=ttymxc0 mzd_boot.live_usb=1 mzd.mzdd=0 mzd.tz=CST6CDT,M3.2.0,M11.1.0",
    );
    assert!(cfg.live_usb);
    assert_eq!(cfg.mzdd_override, CmdlineOverride::ForceOff);
    assert_eq!(cfg.tz_cmdline.as_deref(), Some("CST6CDT,M3.2.0,M11.1.0"));
    assert!(!cfg.should_launch_mzdd(Path::new("/nonexistent"), true));

    // Layer-1 must ignore non-mzd prefixes.
    let ignored = BootCmdline::parse("amber.mzdd=0 amber.tz=EST5EDT");
    assert_eq!(ignored.mzdd_override, CmdlineOverride::Default);
    assert_eq!(ignored.tz_cmdline, None);

    assert!(validate_posix_tz("UTC0"));
    assert!(!validate_posix_tz("../etc/passwd"));
    assert!(!validate_posix_tz("/etc/localtime"));

    // BusyBox single-hop symlink (e.g. /bin/sh -> busybox) must be accepted; traversal rejected.
    let d = tmp_dir("exec");
    let bb = d.join("busybox");
    fs::write(&bb, "#!/bin/sh\n").unwrap();
    fs::set_permissions(&bb, fs::Permissions::from_mode(0o755)).unwrap();
    let sh = d.join("sh");
    symlink("busybox", &sh).unwrap();
    assert!(is_exec(&sh));
    let bad = d.join("bad");
    symlink("../busybox", &bad).unwrap();
    assert!(!is_exec(&bad));
    let _ = fs::remove_dir_all(&d);
}

#[test]
fn gnss_strap_selection_and_failsafe() {
    let d = tmp_dir("gnss");
    for pin in [115, 135, 83, 161] {
        fs::create_dir_all(d.join(format!("gpio{pin}"))).unwrap();
        fs::write(d.join(format!("gpio{pin}/direction")), "in\n").unwrap();
    }
    fs::write(d.join("gpio115/value"), "0\n").unwrap();
    fs::write(d.join("gpio135/value"), "0\n").unwrap();
    assert!(init_gnss_board_gpio(&d).contains("rev=legacy-teseo2"));
    assert_eq!(
        fs::read_to_string(d.join("gpio83/direction"))
            .unwrap()
            .trim(),
        "high"
    );
    assert_eq!(
        fs::read_to_string(d.join("gpio161/direction"))
            .unwrap()
            .trim(),
        "low"
    );

    fs::write(d.join("gpio115/value"), "1\n").unwrap();
    assert!(init_gnss_board_gpio(&d).contains("rev=wcp-ublox-m8l"));
    assert_eq!(
        fs::read_to_string(d.join("gpio83/direction"))
            .unwrap()
            .trim(),
        "low"
    );
    assert_eq!(
        fs::read_to_string(d.join("gpio161/direction"))
            .unwrap()
            .trim(),
        "high"
    );

    fs::write(d.join("gpio115/value"), "invalid\n").unwrap();
    assert!(init_gnss_board_gpio(&d).contains("skipped"));
    let _ = fs::remove_dir_all(&d);
}

#[test]
fn usb_wifi_reprobe_touches_only_dongles_on_installed_boots() {
    let d = tmp_dir("usb-wifi");
    let usb = d.join("usb");
    for drv in ["rtw88_8821au", "mt7921u", "asix"] {
        let dir = usb.join("drivers").join(drv);
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("unbind"), "").unwrap();
    }
    fs::write(usb.join("drivers_probe"), "").unwrap();
    for (name, class, driver, has_net) in [
        ("1-1.1:1.0", "ff", None, false),
        ("1-1.2:1.0", "ff", Some("mt7921u"), false),
        ("1-1.3:1.0", "ff", Some("rtw88_8821au"), true),
        ("1-1.4:1.0", "ff", Some("asix"), true),
        ("1-1.5:1.0", "08", None, false),
        ("1-1.6", "ff", None, false),
        ("1-1.7:1.0", "ff", None, true),
    ] {
        let dev = usb.join("devices").join(name);
        fs::create_dir_all(&dev).unwrap();
        fs::write(dev.join("bInterfaceClass"), format!("{class}\n")).unwrap();
        if let Some(drv) = driver {
            symlink(format!("../../drivers/{drv}"), dev.join("driver")).unwrap();
        }
        if has_net {
            fs::create_dir(dev.join("net")).unwrap();
        }
    }
    let read = |p: &str| fs::read_to_string(usb.join(p)).unwrap();

    // Live-USB boots have no p3-booted stamp: nothing is touched.
    let stamp = d.join("p3-booted");
    assert!(reprobe_early_usb_wifi(&usb, &stamp).is_empty());
    assert_eq!(read("drivers_probe"), "");

    fs::write(&stamp, "").unwrap();
    let mut probed = reprobe_early_usb_wifi(&usb, &stamp);
    probed.sort();
    // rtw88 keeps its network device when firmware loading fails, so `net/` must not hide it.
    assert_eq!(probed, ["1-1.1:1.0", "1-1.2:1.0", "1-1.3:1.0"]);
    assert_eq!(read("drivers/mt7921u/unbind"), "1-1.2:1.0\n");
    assert!(read("drivers_probe").contains(":1.0\n"));
    assert_eq!(read("drivers/rtw88_8821au/unbind"), "1-1.3:1.0\n");
    assert_eq!(read("drivers/asix/unbind"), "");
    let _ = fs::remove_dir_all(&d);
}

#[test]
fn camera_pipeline_error_propagation_and_drm_discovery() {
    let d = tmp_dir("cam-fail");
    let fake_mctl = d.join("media-ctl");
    fs::write(&fake_mctl, "#!/bin/sh\nexit 1\n").unwrap();
    fs::set_permissions(&fake_mctl, fs::Permissions::from_mode(0o755)).unwrap();
    let ready_file = d.join("ready");
    assert!(configure_camera_pipeline(&fake_mctl, &ready_file).is_err());
    assert!(
        !ready_file.exists(),
        "must not stamp camera-pipeline-ready when media-ctl fails"
    );

    fs::create_dir_all(d.join("card0/device")).unwrap();
    fs::write(d.join("card0/device/uevent"), "DRIVER=etnaviv\n").unwrap();
    fs::create_dir_all(d.join("card1/device")).unwrap();
    fs::write(d.join("card1/device/uevent"), "DRIVER=imx-drm\n").unwrap();
    assert_eq!(
        discover_imx_drm_node(&d, Path::new("/dev/dri")),
        Some(PathBuf::from("/dev/dri/card1"))
    );
    let _ = fs::remove_dir_all(&d);
}

#[test]
fn mesa_shader_cache_stage_and_steady_state_sync() {
    let d = tmp_dir("shaders");
    let persist = d.join("persist");
    let tmpfs = d.join("tmpfs");
    fs::create_dir_all(persist.join("ab")).unwrap();
    fs::write(persist.join("ab/blob1"), b"shader-data-1").unwrap();
    fs::write(persist.join("index"), b"idx1").unwrap();

    assert_eq!(
        stage_mesa_shader_cache(&persist, &tmpfs, 1024 * 1024).unwrap(),
        2
    );
    assert_eq!(fs::read(tmpfs.join("ab/blob1")).unwrap(), b"shader-data-1");
    // Steady-state sync copies 0 files when nothing changed.
    assert_eq!(
        sync_mesa_shader_cache(&tmpfs, &persist, 1024 * 1024).unwrap(),
        0
    );

    // New shader blob triggers blob + index sync.
    fs::write(tmpfs.join("ab/blob2"), b"shader-data-2").unwrap();
    fs::write(tmpfs.join("index"), b"idx2").unwrap();
    assert_eq!(
        sync_mesa_shader_cache(&tmpfs, &persist, 1024 * 1024).unwrap(),
        2
    );
    assert_eq!(
        fs::read(persist.join("ab/blob2")).unwrap(),
        b"shader-data-2"
    );
    let _ = fs::remove_dir_all(&d);
}

#[test]
fn sidecar_toml_wait_for_and_quarantine() {
    let manifest_path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../mazda-gen1/layers/cprxd/etc/mzd/services.d/cprxd.toml");
    let svc = ServiceManifest::load_file(&manifest_path).expect("parse real sidecar toml");
    assert!(svc.early_radio.enabled);

    let d = tmp_dir("waitfor");
    let run_init = d.join("run");
    let wlan_addr = d.join("wlan_addr");
    fs::create_dir_all(&run_init).unwrap();
    assert!(!svc.wait_for_ready(&run_init, &wlan_addr));
    fs::write(&wlan_addr, "aa:bb:cc:dd:ee:ff\n").unwrap();
    fs::write(run_init.join("wifi-channel"), "11\n").unwrap();
    fs::write(run_init.join("wifi-psk"), "StrongPass1234\n").unwrap();
    fs::write(run_init.join("bt-alias"), "Mazda Test\n").unwrap();
    assert!(svc.wait_for_ready(&run_init, &wlan_addr));

    let vars = TemplateVars::from_runtime(&run_init, &wlan_addr);
    let (args, env) = svc.render_launch(&vars);
    assert!(args.iter().any(|a| a == "Mazda Test"));
    assert!(env.iter().any(|(k, v)| k == "CPRX_CHANNEL" && v == "11"));

    let bad = d.join("bad.toml");
    fs::write(
        &bad,
        "[service]\nname = \"bad\"\nexec = \"/usr/bin/bad\"\n[[dirs]]\npath = \"/run/mzd/escape\"\n",
    )
    .unwrap();
    assert!(ServiceManifest::load_file(&bad).is_err());
    let _ = fs::remove_dir_all(&d);
}

#[test]
fn dev_ssh_reference_layer_manifest_and_pubkey_only_config() {
    let layer = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../mazda-gen1/layers/dev-ssh");
    let svc = ServiceManifest::load_file(&layer.join("etc/mzd/services.d/sshd.toml"))
        .expect("parse dev-ssh sshd.toml");
    assert_eq!(svc.service.name, "sshd");
    assert_eq!(svc.service.exec, "/usr/sbin/sshd");
    assert_eq!(svc.service.log_file.as_deref(), Some("/tmp/sshd.log"));
    assert!(svc.service.args.iter().any(|a| a == "/etc/ssh/sshd_config"));

    let cfg = fs::read_to_string(layer.join("etc/ssh/sshd_config")).expect("read sshd_config");
    for required in [
        "PermitRootLogin prohibit-password",
        "PubkeyAuthentication yes",
        "PasswordAuthentication no",
        "KbdInteractiveAuthentication no",
        "AuthorizedKeysFile /root/.ssh/authorized_keys",
    ] {
        assert!(
            cfg.lines().any(|l| l.trim() == required),
            "dev-ssh sshd_config missing `{required}`"
        );
    }
    assert!(
        !cfg.lines().any(|l| l.trim().starts_with("UsePAM")),
        "dev-ssh sshd_config must omit UsePAM for --without-pam OpenSSH builds"
    );
}

#[test]
fn supervisor_backoff_and_log_rotation() {
    assert_eq!(next_backoff_secs(1, Duration::from_secs(2)), 2);
    assert_eq!(next_backoff_secs(8, Duration::from_secs(2)), 15);
    assert_eq!(next_backoff_secs(15, Duration::from_secs(30)), 1);

    let d = tmp_dir("sup");
    let log = d.join("svc.log");
    fs::write(&log, "0123456789abcdef").unwrap();
    rotate_log_if_needed(&log, 8);
    assert!(d.join("svc.log.prev").is_file());
    let _ = fs::remove_dir_all(&d);
}

#[test]
fn supervisor_shutdown_cmd_exits_run_loop_promptly() {
    let (handle, rx, wake_rd, wake_wr) = create_wakeup_channel();
    let t0 = Instant::now();
    let jh = std::thread::spawn(move || {
        Supervisor::new(PathBuf::from("/proc")).run_loop(rx, wake_rd, wake_wr, false);
    });
    handle.send(SupervisorCmd::Shutdown);
    jh.join().expect("supervisor run_loop must return cleanly");
    assert!(t0.elapsed() < Duration::from_secs(1));
}

#[test]
fn guest_manifest_validates_id_and_entrypoint() {
    let d = tmp_dir("guest-val");
    let ok_path = d.join("ok.toml");
    fs::write(
        &ok_path,
        "[guest]\nid = \"amber-os\"\nname = \"Amber OS\"\nentrypoint = \"/usr/bin/amber\"\nargs = [\"--cmu\"]\n",
    )
    .unwrap();
    assert!(GuestManifest::load(&ok_path).is_some());

    for (name, body) in [
        (
            "bad_id_slash.toml",
            "[guest]\nid = \"../escape\"\nname = \"Bad\"\n",
        ),
        (
            "bad_id_space.toml",
            "[guest]\nid = \"amber os\"\nname = \"Bad\"\n",
        ),
        ("bad_id_empty.toml", "[guest]\nid = \"\"\nname = \"Bad\"\n"),
        (
            "bad_ep_rel.toml",
            "[guest]\nid = \"ok\"\nname = \"Bad\"\nentrypoint = \"bin/app\"\n",
        ),
        (
            "bad_ep_trav.toml",
            "[guest]\nid = \"ok\"\nname = \"Bad\"\nentrypoint = \"/usr/../bin/app\"\n",
        ),
    ] {
        let p = d.join(name);
        fs::write(&p, body).unwrap();
        assert!(
            GuestManifest::load(&p).is_none(),
            "expected rejection for {name}"
        );
    }
    let _ = fs::remove_dir_all(&d);
}

#[test]
fn loopback_interface_bringup_validation() {
    assert!(bring_up_interface("").is_err());
    assert!(bring_up_interface("lo\0x").is_err());
    assert!(bring_up_interface("0123456789abcdef").is_err());
    assert!(bring_up_loopback().is_ok());
    #[cfg(target_os = "linux")]
    assert!(bring_up_interface("mzd-no-such0").is_err());
}
