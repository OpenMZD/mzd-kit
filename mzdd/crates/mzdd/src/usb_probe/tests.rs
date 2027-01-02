// SPDX-License-Identifier: GPL-3.0-or-later
//! Unit tests for removable USB OS bundle discovery, verification parsing, and booted-OS matching.

use super::*;
use std::time::{SystemTime, UNIX_EPOCH};

const TEST_SHA_KERNEL: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
const TEST_SHA_INITRAMFS: &str = "fedcba9876543210fedcba9876543210fedcba9876543210fedcba9876543210";

fn mktemp(tag: &str) -> PathBuf {
    let ns = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let dir =
        std::env::temp_dir().join(format!("mzdd-usb-probe-{tag}-{}-{ns}", std::process::id()));
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn sample_verify_bundle_json() -> String {
    format!(
        r#"{{
          "status": "BUNDLE_VERIFY_OK",
          "schema": 2,
          "name": "Greenlight",
          "version": "0.5.0",
          "board": "mazda-gen1-imx6q",
          "kexec_module": null,
          "kernel": {{"path": "os/zImage", "bytes": 4123456, "sha256": "{TEST_SHA_KERNEL}"}},
          "dtb": {{"path": "os/board.dtb", "bytes": 45678, "sha256": "{TEST_SHA_KERNEL}", "bootargs": null}},
          "initramfs": {{"path": "os/initramfs.cpio.zst", "bytes": 5123456, "sha256": "{TEST_SHA_INITRAMFS}"}},
          "initramfs_install_error": null,
          "cmdline": "console=ttymxc0,115200",
          "safety": {{"max_unsettled_boots": 2, "defer_on_reverse": true, "escape_hatch": "hold-back"}}
        }}"#
    )
}

#[test]
fn sysfs_filter_only_accepts_removable_sd_devices_and_rejects_mmcblk_mtd() {
    let root = mktemp("sysblock");

    // Internal eMMC (MUST be ignored even if removable=1!)
    let mmc = root.join("mmcblk0");
    fs::create_dir_all(mmc.join("mmcblk0p1")).unwrap();
    fs::write(mmc.join("removable"), "1\n").unwrap();
    fs::write(mmc.join("size"), "100000\n").unwrap();

    // SPI-NOR mtd0 (MUST be ignored!)
    let mtd = root.join("mtd0");
    fs::create_dir_all(&mtd).unwrap();
    fs::write(mtd.join("removable"), "1\n").unwrap();
    fs::write(mtd.join("size"), "1000\n").unwrap();

    // Non-removable SATA/SCSI sda (removable=0 -> MUST be ignored!)
    let fixed = root.join("sda");
    fs::create_dir_all(fixed.join("sda1")).unwrap();
    fs::write(fixed.join("removable"), "0\n").unwrap();
    fs::write(fixed.join("size"), "500000\n").unwrap();
    fs::write(fixed.join("sda1/size"), "500000\n").unwrap();

    // Empty removable USB reader sdb (size=0 -> MUST be ignored!)
    let empty = root.join("sdb");
    fs::create_dir_all(&empty).unwrap();
    fs::write(empty.join("removable"), "1\n").unwrap();
    fs::write(empty.join("size"), "0\n").unwrap();

    // Valid removable USB stick sdc with sdc1 partition -> ACCEPTED!
    let usb = root.join("sdc");
    fs::create_dir_all(usb.join("sdc1")).unwrap();
    fs::write(usb.join("removable"), "1\n").unwrap();
    fs::write(usb.join("size"), "62521344\n").unwrap();
    fs::write(usb.join("sdc1/size"), "62519296\n").unwrap();
    fs::write(usb.join("sdc1/dev"), "8:33\n").unwrap();

    // Superfloppy removable USB stick sdd (no partitions) -> ACCEPTED!
    let superfloppy = root.join("sdd");
    fs::create_dir_all(&superfloppy).unwrap();
    fs::write(superfloppy.join("removable"), "1\n").unwrap();
    fs::write(superfloppy.join("size"), "15633408\n").unwrap();
    fs::write(superfloppy.join("dev"), "8:48\n").unwrap();

    let found = list_removable_usb_partitions(&root);
    let names: Vec<&str> = found.iter().map(|c| c.dev_name.as_str()).collect();
    assert_eq!(names, vec!["sdc1", "sdd"]);
    assert_eq!(found[0].device_key, "sdc1:8:33:62519296");
    assert_eq!(found[1].device_key, "sdd:8:48:15633408");

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn parse_verify_bundle_json_handles_frozen_schema_and_unnamed_bundles() {
    let sample = sample_verify_bundle_json();
    let parsed = parse_verify_bundle_json(
        &sample,
        Path::new("/run/mzd/usb-bundle/sda1/greenlight.mzd"),
        true,
    )
    .expect("valid frozen verify-bundle JSON");
    assert!(parsed.info.present);
    assert!(parsed.info.can_install);
    assert!(parsed.info.has_initramfs);
    assert_eq!(parsed.info.schema, 2);
    assert_eq!(parsed.info.name, "Greenlight");
    assert_eq!(parsed.info.version, "0.5.0");
    assert_eq!(parsed.info.display_label(), "Greenlight 0.5.0");
    assert_eq!(parsed.info.board, "mazda-gen1-imx6q");
    assert_eq!(parsed.info.kernel_bytes, 4_123_456);
    assert_eq!(parsed.info.initramfs_bytes, 5_123_456);
    assert_eq!(parsed.info.total_bytes, 4_123_456 + 5_123_456 + 45_678);
    assert_eq!(parsed.info.sha256, TEST_SHA_KERNEL);
    assert_eq!(parsed.kernel_rel_path, "os/zImage");
    assert_eq!(parsed.dtb_rel_path, "os/board.dtb");
    assert_eq!(parsed.dtb_sha256, TEST_SHA_KERNEL);
    assert_eq!(parsed.cmdline.as_deref(), Some("console=ttymxc0,115200"));
    assert_eq!(
        parsed.initramfs_rel_path.as_deref(),
        Some("os/initramfs.cpio.zst")
    );
    assert_eq!(parsed.initramfs_sha256.as_deref(), Some(TEST_SHA_INITRAMFS));
    assert_eq!(parsed.initramfs_install_error, None);
}

#[test]
fn parse_verify_bundle_json_handles_unnamed_bundles() {
    // Minimal bundle without explicit name (both `name_explicit: false` AND `"<unnamed>"`
    // emitted by mzd-boot verify-bundle --json) normalizes cleanly to `name == ""`!
    let unnamed = format!(
        r#"{{
          "status": "BUNDLE_VERIFY_OK",
          "schema": 2,
          "name": "<unnamed>",
          "board": "mazda-gen1-imx6q",
          "kernel": {{"path": "os/zImage", "bytes": 4123456, "sha256": "{TEST_SHA_KERNEL}"}},
          "dtb": {{"path": "os/board.dtb", "bytes": 45678, "sha256": "{TEST_SHA_KERNEL}"}},
          "initramfs": null
        }}"#
    );
    let parsed_unnamed = parse_verify_bundle_json(
        &unnamed,
        Path::new("/run/mzd/usb-bundle/sdb1/unnamed.mzd"),
        false,
    )
    .expect("minimal unnamed bundle must parse cleanly");
    assert!(parsed_unnamed.info.name.is_empty());
    assert!(parsed_unnamed.info.version.is_empty());
    assert_eq!(parsed_unnamed.info.display_label(), "<unnamed>");
    assert!(!parsed_unnamed.info.can_install);
    assert!(!parsed_unnamed.info.has_initramfs);
    assert_eq!(parsed_unnamed.cmdline, None);
}

#[test]
fn parse_verify_bundle_json_rejects_traversal_bad_status_and_music_sticks() {
    let sample = sample_verify_bundle_json();

    // Path traversal in kernel.path MUST be rejected fail-closed!
    let evil = sample.replace("os/zImage", "../../etc/passwd");
    assert!(parse_verify_bundle_json(&evil, Path::new("/mnt/usb/bad.mzd"), true).is_none());

    // Non-OK status MUST be rejected fail-closed!
    let bad_status = sample.replace("BUNDLE_VERIFY_OK", "BUNDLE_VERIFY_FAILED");
    assert!(parse_verify_bundle_json(&bad_status, Path::new("/mnt/usb/bad.mzd"), true).is_none());

    // Fast pre-filter ignores music USB stick, dot-files (._*.mzd), symlinks, dirs, and non-ZIP
    // .mzd files, returning sorted valid PK\x03\x04 *.mzd bundles.
    let usb_dir = mktemp("mzd-scan");
    fs::write(usb_dir.join("track01.mp3"), b"mp3").unwrap();
    fs::write(usb_dir.join("._ghost.mzd"), b"PK\x03\x04fake").unwrap();
    fs::write(usb_dir.join("not-a-zip.mzd"), b"hello world").unwrap();
    fs::create_dir_all(usb_dir.join("folder.mzd")).unwrap();
    assert!(find_mzd_bundles_in_dir(&usb_dir).is_empty());

    let real_b = usb_dir.join("beta.MZD");
    let real_a = usb_dir.join("alpha.mzd");
    fs::write(&real_b, b"PK\x03\x04beta").unwrap();
    fs::write(&real_a, b"PK\x03\x04alpha").unwrap();
    #[cfg(unix)]
    std::os::unix::fs::symlink(&real_a, usb_dir.join("link.mzd")).unwrap();

    assert_eq!(find_mzd_bundles_in_dir(&usb_dir), vec![real_a, real_b]);
    let _ = fs::remove_dir_all(&usb_dir);
}

#[test]
fn proc_mounts_parser_only_maps_sd_devices_unescapes_spaces_and_ignores_transient_mounts() {
    let mounts = "\
/dev/mmcblk0p2 / ext4 ro 0 0\n\
/dev/sda1 /tmp/mzd-diag-usb vfat rw 0 0\n\
/dev/sda1 /media/My\\040USB vfat ro 0 0\n\
/dev/sdb1 /tmp/mzd-diag-probe vfat ro 0 0\n\
/dev/sdc1 /mnt/liveusb vfat ro 0 0\n\
/dev/sdd1 /mnt/liveusb/sub vfat ro 0 0\n\
/dev/sde1 /mnt/liveusb2 vfat ro 0 0\n\
/dev/sdf1 /tmp/mzd-diag-usb\\0401 vfat ro 0 0\n\
tmpfs /run tmpfs rw 0 0\n";
    let map = parse_proc_mounts(mounts);
    assert_eq!(map.len(), 2);
    assert_eq!(
        map.get("/dev/sda1").map(|p| p.as_path()),
        Some(Path::new("/media/My USB"))
    );
    assert_eq!(
        map.get("/dev/sde1").map(|p| p.as_path()),
        Some(Path::new("/mnt/liveusb2"))
    );
    assert!(!map.contains_key("/dev/sdb1"));
    assert!(!map.contains_key("/dev/sdc1"));
    assert!(!map.contains_key("/dev/sdd1"));
    assert!(!map.contains_key("/dev/sdf1"));

    assert!(is_ignored_transient_mount("/tmp/mzd-diag-usb"));
    assert!(is_ignored_transient_mount("/tmp/mzd-diag-probe"));
    assert!(is_ignored_transient_mount("/mnt/liveusb"));
    assert!(is_ignored_transient_mount("/mnt/liveusb/data"));
    assert!(!is_ignored_transient_mount("/mnt/liveusb2"));
    assert!(!is_ignored_transient_mount("/run/mzd/usb-bundle/sda1"));
}

#[test]
fn booted_os_identity_suppresses_only_exact_triple_match_and_fails_open() {
    let root = mktemp("booted-os-match");
    fs::create_dir_all(&root).unwrap();

    let sha = "a1b2c3d4".repeat(8);
    let sha_upper = sha.to_ascii_uppercase();
    let other_sha = "f0e1d2c3".repeat(8);
    let k_sha = "11".repeat(32);
    let d_sha = "22".repeat(32);

    let p3_booted = root.join("p3-booted");
    let guest_toml = root.join("guest.toml");
    fs::write(
        &p3_booted,
        format!("target=os\nOS_ID=greenlight\nOS_VERSION=0.5.0\nROOTFS_TAR_SHA256={sha_upper}\n"),
    )
    .unwrap();
    fs::write(
        &guest_toml,
        "[guest]\nid = \"fallback-id\"\nversion = \"9.9.9\"\n",
    )
    .unwrap();

    let booted = BootedOsIdentity::load_from_paths(&p3_booted, &guest_toml);
    assert_eq!(booted.id.as_deref(), Some("greenlight"));
    assert_eq!(booted.version.as_deref(), Some("0.5.0"));
    assert_eq!(booted.rootfs_tar_sha256.as_deref(), Some(sha.as_str()));

    // Nested `rootfs_tar.sha256` + `id` + `version` exact match -> suppressed.
    let json_nested = format!(
        r#"{{"status":"BUNDLE_VERIFY_OK","schema":1,"id":"greenlight","name":"Greenlight","version":"0.5.0","board":"mazda-gen1-imx6q","kernel":{{"path":"boot/zImage","bytes":100,"sha256":"{k_sha}"}},"dtb":{{"path":"boot/cmu.dtb","bytes":50,"sha256":"{d_sha}"}},"rootfs_tar":{{"path":"rootfs.tar","bytes":2048,"sha256":"{sha}"}}}}"#
    );
    let b_nested = parse_verify_bundle_json(&json_nested, &root, true).expect("parse nested");
    assert!(booted.matches_bundle(&b_nested));

    // Top-level `rootfs_tar_sha256` exact match -> suppressed.
    let json_top = format!(
        r#"{{"status":"BUNDLE_VERIFY_OK","schema":1,"id":"greenlight","name":"Greenlight","version":"0.5.0","board":"mazda-gen1-imx6q","rootfs_tar_sha256":"{sha}","kernel":{{"path":"boot/zImage","bytes":100,"sha256":"{k_sha}"}},"dtb":{{"path":"boot/cmu.dtb","bytes":50,"sha256":"{d_sha}"}}}}"#
    );
    let b_top = parse_verify_bundle_json(&json_top, &root, true).expect("parse top");
    assert!(booted.matches_bundle(&b_top));

    // Differing id, version, or sha256 -> MUST NOT suppress (fail open to prompt).
    let mut b_diff_id = b_nested.clone();
    b_diff_id.id = Some("other-os".to_owned());
    assert!(!booted.matches_bundle(&b_diff_id));

    let mut b_diff_ver = b_nested.clone();
    b_diff_ver.info.version = "0.5.1".to_owned();
    assert!(!booted.matches_bundle(&b_diff_ver));

    let mut b_diff_sha = b_nested.clone();
    b_diff_sha.rootfs_tar_sha256 = Some(other_sha);
    assert!(!booted.matches_bundle(&b_diff_sha));

    // Missing any of the 3 fields on USB bundle or booted OS -> MUST NOT suppress.
    let mut b_no_id = b_nested.clone();
    b_no_id.id = None;
    assert!(!booted.matches_bundle(&b_no_id));

    let mut b_no_sha = b_nested.clone();
    b_no_sha.rootfs_tar_sha256 = None;
    assert!(!booted.matches_bundle(&b_no_sha));

    // Unified rootfs.tar-less bundle: `rootfs_tar_sha256: null` falls back to `initramfs.sha256`.
    let json_unified = format!(
        r#"{{"status":"BUNDLE_VERIFY_OK","schema":1,"id":"greenlight","name":"Greenlight","version":"0.5.0","board":"mazda-gen1-imx6q","rootfs_tar_sha256":null,"kernel":{{"path":"boot/zImage","bytes":100,"sha256":"{k_sha}"}},"dtb":{{"path":"boot/cmu.dtb","bytes":50,"sha256":"{d_sha}"}},"initramfs":{{"path":"boot/guest-initramfs.cpio.zst","bytes":4096,"sha256":"{sha}"}}}}"#
    );
    let b_unified = parse_verify_bundle_json(&json_unified, &root, true).expect("parse unified");
    assert!(b_unified.rootfs_tar_sha256.is_none());
    assert!(booted.matches_bundle(&b_unified));

    let mut b_unified_diff = b_unified;
    b_unified_diff.initramfs_sha256 = Some("f".repeat(64));
    assert!(!booted.matches_bundle(&b_unified_diff));

    // Fallback to `/etc/mzd/guest.toml` when `p3-booted` only stamps `ROOTFS_TAR_SHA256`.
    fs::write(&p3_booted, format!("target=os\nROOTFS_TAR_SHA256={sha}\n")).unwrap();
    fs::write(
        &guest_toml,
        "[guest]\nid = \"greenlight\"\nversion = \"0.5.0\"\n",
    )
    .unwrap();
    let booted_fb = BootedOsIdentity::load_from_paths(&p3_booted, &guest_toml);
    assert!(booted_fb.matches_bundle(&b_nested));

    // Symlinked `p3-booted` must be ignored fail-closed -> missing rootfs_tar_sha256 -> fails open to prompt.
    #[cfg(unix)]
    {
        let link_p3 = root.join("p3-booted-link");
        std::os::unix::fs::symlink(&p3_booted, &link_p3).unwrap();
        let booted_sym = BootedOsIdentity::load_from_paths(&link_p3, &guest_toml);
        assert!(booted_sym.rootfs_tar_sha256.is_none());
        assert!(!booted_sym.matches_bundle(&b_nested));
    }

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn usb_bundle_can_install_succeeds_on_installed_two_stage_without_split_toob_backup() {
    let missing = Path::new("/nonexistent/mzd-stock-backup-missing.bin");
    assert!(
        resolve_usb_bundle_can_install(missing, true),
        "installed Two-Stage car must advertise can_install=true even without /lib/stock/ffx00-stock.bin"
    );
    assert!(
        !resolve_usb_bundle_can_install(missing, false),
        "car with neither Two-Stage install nor stock backup must fail closed (can_install=false)"
    );
}
