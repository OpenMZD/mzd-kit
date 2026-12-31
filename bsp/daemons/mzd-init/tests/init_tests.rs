// SPDX-License-Identifier: GPL-3.0-or-later
//! Focused unit tests for `mzd-init`: cmdline parsing, GNSS straps, imx-drm lookup,
//! VDIC topology verification, declarative `services.d/*.toml` validation, and supervisor logic.

use mzd_init::hardware::{discover_imx_drm_node, init_gnss_board_gpio, verify_vdic_topology};
use mzd_init::services::{ServiceManifest, TemplateVars};
use mzd_init::supervisor::{
    next_backoff_secs, record_crash_and_check_rescue, rotate_log_if_needed,
};
use mzd_init::util::{BootCmdline, CmdlineOverride, validate_posix_tz};
use std::fs;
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
fn cmdline_and_validators_fail_closed() {
    let cfg = BootCmdline::parse(
        "console=ttymxc0 mzd_boot.live_usb=1 mzd.cam_vdic=1 mzd.mzdd=0 mzd.tz=CST6CDT,M3.2.0,M11.1.0",
    );
    assert!(cfg.live_usb);
    assert_eq!(cfg.cam_vdic, CmdlineOverride::ForceOn);
    assert_eq!(cfg.mzdd_override, CmdlineOverride::ForceOff);
    assert_eq!(cfg.tz_cmdline.as_deref(), Some("CST6CDT,M3.2.0,M11.1.0"));
    assert!(!cfg.should_launch_mzdd(Path::new("/nonexistent"), true));

    assert!(validate_posix_tz("UTC0"));
    assert!(!validate_posix_tz("../etc/passwd"));
    assert!(!validate_posix_tz("/etc/localtime"));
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
    let legacy = init_gnss_board_gpio(&d);
    assert!(legacy.contains("rev=legacy-teseo2"));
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
    let wcp = init_gnss_board_gpio(&d);
    assert!(wcp.contains("rev=wcp-ublox-m8l"));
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
    let skip = init_gnss_board_gpio(&d);
    assert!(skip.contains("skipped"));
    let _ = fs::remove_dir_all(&d);
}

#[test]
fn imx_drm_discovery_and_vdic_topology() {
    let d = tmp_dir("drm");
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
  pad0: Sink [fmt:AYUV8_1X32/720x480 field:seq-bt]
  pad2: Source [fmt:AYUV8_1X32/720x480 field:none]
    -> \"ipu2_ic_prp\":0 [ENABLED]
- entity 3: ipu2_ic_prp (3 pads)
  pad2: Source
    -> \"ipu2_ic_prpvf\":0 [ENABLED]
- entity 4: ipu2_ic_prpvf (2 pads)
  pad0: Sink [fmt:AYUV8_1X32/720x480 field:none]
  pad1: Source
    -> \"ipu2_ic_prpvf capture\":0 [ENABLED]
";
    assert!(verify_vdic_topology(good));
    assert!(!verify_vdic_topology(&format!(
        "{good}\n- entity 1: ipu2_csi1 (3 pads)\n  pad2: Source\n    -> \"ipu2_csi1 capture\":0 [ENABLED]\n"
    )));
}

#[test]
fn cprxd_toml_manifest_and_quarantine() {
    let manifest_path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../mazda-gen1/layers/cprxd/etc/mzd/services.d/cprxd.toml");
    let svc = ServiceManifest::load_file(&manifest_path).expect("parse real cprxd.toml");
    assert_eq!(svc.service.name, "cprxd");
    assert!(svc.early_radio.enabled);

    let vars = TemplateVars {
        bt_alias: "Mazda Test".into(),
        wifi_ssid: "Mazda Test-ABCD".into(),
        wifi_psk: "StrongPass1234".into(),
        wifi_channel: "11".into(),
        wlan_mac: Some("aa:bb:cc:dd:ee:ff".into()),
        bt_adapter_mac: None,
    };
    let (args, env) = svc.render_launch(&vars);
    assert!(args.iter().any(|a| a == "Mazda Test"));
    assert!(
        env.iter()
            .any(|(k, v)| k == "CPRX_SSID" && v == "Mazda Test-ABCD")
    );
    assert!(!env.iter().any(|(k, _)| k == "CPRX_BT_MAC"));

    let d = tmp_dir("quarantine");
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
