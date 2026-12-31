// SPDX-License-Identifier: GPL-3.0-or-later
//! Focused unit tests for `mzd-init`: cmdline parsing, BusyBox symlink exec guard,
//! GNSS straps, imx-drm lookup, VDIC/camera boot mode, Mesa shader staging/sync,
//! declarative `services.d/*.toml` (`wait_for` + quarantine), and supervisor logic.

use mzd_init::hardware::{
    CameraPipelineMode, bring_up_interface, bring_up_loopback, configure_camera_pipeline,
    discover_imx_drm_node, init_gnss_board_gpio, parse_camera_boot_mode_token,
    reprobe_early_usb_wifi, verify_vdic_topology,
};
use mzd_init::mounts::{stage_mesa_shader_cache, sync_mesa_shader_cache};
use mzd_init::services::{GuestManifest, ServiceManifest, TemplateVars};
use mzd_init::supervisor::{
    Supervisor, SupervisorCmd, create_wakeup_channel, next_backoff_secs,
    record_crash_and_check_rescue, rotate_log_if_needed,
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
        "console=ttymxc0 mzd_boot.live_usb=1 mzd.cam_vdic=1 mzd.mzdd=0 mzd.tz=CST6CDT,M3.2.0,M11.1.0",
    );
    assert!(cfg.live_usb);
    assert_eq!(cfg.cam_vdic, CmdlineOverride::ForceOn);
    assert_eq!(cfg.mzdd_override, CmdlineOverride::ForceOff);
    assert_eq!(cfg.tz_cmdline.as_deref(), Some("CST6CDT,M3.2.0,M11.1.0"));
    assert!(!cfg.should_launch_mzdd(Path::new("/nonexistent"), true));

    // Layer-1 must ignore non-mzd prefixes.
    let ignored = BootCmdline::parse("amber.cam_vdic=1 amber.tz=EST5EDT");
    assert_eq!(ignored.cam_vdic, CmdlineOverride::Default);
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
fn camera_boot_modes_vdic_and_weave_error_propagation() {
    assert_eq!(parse_camera_boot_mode_token("standard"), ("0", "standard"));
    assert_eq!(
        parse_camera_boot_mode_token("progressive"),
        ("1", "progressive")
    );
    assert_eq!(parse_camera_boot_mode_token("auto-standard"), ("0", "auto"));
    assert_eq!(
        parse_camera_boot_mode_token("auto-progressive\n"),
        ("1", "auto")
    );

    let d = tmp_dir("cam-fail");
    let fake_mctl = d.join("media-ctl");
    fs::write(&fake_mctl, "#!/bin/sh\nexit 1\n").unwrap();
    fs::set_permissions(&fake_mctl, fs::Permissions::from_mode(0o755)).unwrap();
    let mode_file = d.join("mode");
    assert!(
        configure_camera_pipeline(CameraPipelineMode::Weave, false, &fake_mctl, &mode_file)
            .is_err()
    );
    assert!(
        !mode_file.exists(),
        "must not stamp weave_30i when media-ctl fails"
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

    let good = "\
- entity 1: ipu2_csi1 (3 pads)
  pad1: Source
    -> \"ipu2_vdic\":0 [ENABLED]
- entity 2: ipu2_vdic (3 pads)
  pad0: Sink
    [fmt:AYUV8_1X32/720x480 field:seq-bt]
  pad2: Source
    [fmt:AYUV8_1X32/720x480 field:none]
    -> \"ipu2_ic_prp\":0 [ENABLED]
- entity 3: ipu2_ic_prp (3 pads)
  pad2: Source
    -> \"ipu2_ic_prpvf\":0 [ENABLED]
- entity 4: ipu2_ic_prpvf (2 pads)
  pad0: Sink
    [fmt:AYUV8_1X32/720x480 field:none]
  pad1: Source
    -> \"ipu2_ic_prpvf capture\":0 [ENABLED]
";
    assert!(verify_vdic_topology(good));
    assert!(!verify_vdic_topology(&format!(
        "{good}\n- entity 1: ipu2_csi1 (3 pads)\n  pad2: Source\n    -> \"ipu2_csi1 capture\":0 [ENABLED]\n"
    )));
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
fn supervisor_backoff_rotation_and_crash_rescue() {
    assert_eq!(next_backoff_secs(1, Duration::from_secs(2)), 2);
    assert_eq!(next_backoff_secs(8, Duration::from_secs(2)), 15);
    assert_eq!(next_backoff_secs(15, Duration::from_secs(30)), 1);

    let now = Instant::now();
    let mut crashes = Vec::new();
    assert!(!record_crash_and_check_rescue(&mut crashes, now));
    assert!(!record_crash_and_check_rescue(
        &mut crashes,
        now + Duration::from_secs(5)
    ));
    assert!(record_crash_and_check_rescue(
        &mut crashes,
        now + Duration::from_secs(10)
    ));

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
        Supervisor::new(PathBuf::from("/proc"), PathBuf::from("/bin/mzd-carrier"))
            .run_loop(rx, wake_rd, wake_wr, false);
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
