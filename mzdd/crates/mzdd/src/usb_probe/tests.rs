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
          "schema": 1,
          "name": "Greenlight",
          "version": "0.5.0",
          "board": "mazda-gen1-imx6q",
          "kexec_module": null,
          "kernel": {{"path": "boot/zImage", "bytes": 4123456, "sha256": "{TEST_SHA_KERNEL}"}},
          "dtb": {{"path": "boot/imx6q-mazda-cmu.dtb", "bytes": 45678, "sha256": "{TEST_SHA_KERNEL}", "bootargs": null}},
          "initramfs": {{"path": "boot/initramfs.cpio.zst", "bytes": 5123456, "sha256": "{TEST_SHA_INITRAMFS}"}},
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
    let parsed = parse_verify_bundle_json(&sample, Path::new("/run/mzd/usb-bundle/sda1"), true)
        .expect("valid frozen verify-bundle JSON");
    assert!(parsed.info.present);
    assert!(parsed.info.can_install);
    assert!(parsed.info.has_initramfs);
    assert_eq!(parsed.info.schema, 1);
    assert_eq!(parsed.info.name, "Greenlight");
    assert_eq!(parsed.info.version, "0.5.0");
    assert_eq!(parsed.info.display_label(), "Greenlight 0.5.0");
    assert_eq!(parsed.info.board, "mazda-gen1-imx6q");
    assert_eq!(parsed.info.kernel_bytes, 4_123_456);
    assert_eq!(parsed.info.initramfs_bytes, 5_123_456);
    assert_eq!(parsed.info.total_bytes, 4_123_456 + 5_123_456 + 45_678);
    assert_eq!(parsed.info.sha256, TEST_SHA_KERNEL);
    assert_eq!(parsed.kernel_rel_path, "boot/zImage");
    assert_eq!(parsed.dtb_rel_path, "boot/imx6q-mazda-cmu.dtb");
    assert_eq!(parsed.dtb_sha256, TEST_SHA_KERNEL);
    assert_eq!(parsed.cmdline.as_deref(), Some("console=ttymxc0,115200"));
    assert_eq!(
        parsed.initramfs_rel_path.as_deref(),
        Some("boot/initramfs.cpio.zst")
    );
    assert_eq!(parsed.initramfs_sha256.as_deref(), Some(TEST_SHA_INITRAMFS));

    // Minimal bundle without explicit name (both `name_explicit: false` AND `"<unnamed>"`
    // emitted by mzd-boot verify-bundle --json) normalizes cleanly to `name == ""`!
    let unnamed = format!(
        r#"{{
          "status": "BUNDLE_VERIFY_OK",
          "schema": 1,
          "name": "<unnamed>",
          "board": "mazda-gen1-imx6q",
          "kernel": {{"path": "boot/zImage", "bytes": 4123456, "sha256": "{TEST_SHA_KERNEL}"}},
          "dtb": {{"path": "boot/imx6q-mazda-cmu.dtb", "bytes": 45678, "sha256": "{TEST_SHA_KERNEL}"}},
          "initramfs": null
        }}"#
    );
    let parsed_unnamed =
        parse_verify_bundle_json(&unnamed, Path::new("/run/mzd/usb-bundle/sdb1"), false)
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
    let evil = sample.replace("boot/zImage", "../../etc/passwd");
    assert!(parse_verify_bundle_json(&evil, Path::new("/mnt/usb"), true).is_none());

    // Non-OK status MUST be rejected fail-closed!
    let bad_status = sample.replace("BUNDLE_VERIFY_OK", "BUNDLE_VERIFY_FAILED");
    assert!(parse_verify_bundle_json(&bad_status, Path::new("/mnt/usb"), true).is_none());

    // Fast pre-filter ignores music USB stick (no cmu-boot.toml) and finds root or boot/ manifest.
    let music_dir = mktemp("music");
    fs::write(music_dir.join("track01.mp3"), b"mp3").unwrap();
    assert_eq!(find_bundle_manifest_dir(&music_dir), None);
    fs::create_dir_all(music_dir.join("boot")).unwrap();
    fs::write(music_dir.join("boot/cmu-boot.toml"), b"schema = 1\n").unwrap();
    assert_eq!(
        find_bundle_manifest_dir(&music_dir),
        Some(music_dir.join("boot"))
    );
    let _ = fs::remove_dir_all(&music_dir);
}

#[test]
fn proc_mounts_parser_ignores_ephemeral_mounts_and_unescapes_utf8_safely() {
    let mounts = "\
/dev/mmcblk0p2 / ext4 ro 0 0\n\
/dev/sda1 /tmp/mzd-diag-usb vfat rw 0 0\n\
/dev/sdb1 /tmp/mzd-diag-probe vfat ro 0 0\n\
/dev/sdc1 /mnt/liveusb vfat rw 0 0\n\
/dev/sdd1 /tmp/mzd-diag-usb vfat rw 0 0\n\
/dev/sdd1 /run/mzd/usb-bundle/sdd1 vfat ro 0 0\n\
/dev/sde1 /media/My\\040Caf\\303\\251 vfat ro 0 0\n\
tmpfs /run tmpfs rw 0 0\n";
    let map = parse_proc_mounts(mounts);
    assert_eq!(map.len(), 2);
    assert!(!map.contains_key("/dev/sda1"));
    assert!(!map.contains_key("/dev/sdb1"));
    assert!(!map.contains_key("/dev/sdc1"));
    assert_eq!(
        map.get("/dev/sdd1").map(|p| p.as_path()),
        Some(Path::new("/run/mzd/usb-bundle/sdd1"))
    );
    assert_eq!(
        map.get("/dev/sde1").map(|p| p.as_path()),
        Some(Path::new("/media/My Café"))
    );
    assert!(is_ephemeral_usb_mount(Path::new("/tmp/mzd-diag-usb")));
    assert!(is_ephemeral_usb_mount(Path::new("/tmp/mzd-diag-probe")));
    assert!(is_ephemeral_usb_mount(Path::new("/mnt/liveusb")));
    assert!(!is_ephemeral_usb_mount(Path::new(
        "/run/mzd/usb-bundle/sda1"
    )));
    // Out-of-range octal escapes (> \377) must not panic with u8 shift overflow.
    assert_eq!(unescape_mount_path("/media/\\777"), "/media/\\777");
}

#[test]
fn usb_fat32_lock_defers_without_negative_caching_when_busy_and_rejects_symlinks() {
    let root = mktemp("usb-lock");
    let sys = root.join("sys_block");
    let lock_path = root.join("usb-fat32.lock");
    fs::create_dir_all(sys.join("sda/sda1")).unwrap();
    fs::write(sys.join("sda/removable"), "1\n").unwrap();
    fs::write(sys.join("sda/size"), "10000\n").unwrap();
    fs::write(sys.join("sda/sda1/size"), "9000\n").unwrap();
    fs::write(sys.join("sda/sda1/dev"), "8:1\n").unwrap();

    // Hold LOCK_EX externally (simulating `mzd-diag` or `mzd-persist` mid-flush).
    let held = OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(&lock_path)
        .unwrap();
    // SAFETY: Valid open fd owned by `held`.
    assert_eq!(unsafe { libc::flock(held.as_raw_fd(), libc::LOCK_EX) }, 0);
    assert!(matches!(
        try_acquire_usb_fat32_lock(&lock_path),
        UsbLockTryResult::Busy
    ));

    let mut probe = UsbBundleProbe::with_booted_os(
        root.join("missing-stock.bin"),
        true,
        BootedOsIdentity::default(),
    );
    probe.sys_block_dir = sys;
    probe.lock_file = lock_path.clone();

    // While lock is busy, poll_once must defer without poisoning `negative_cache`.
    assert!(probe.poll_once().is_none());
    assert!(
        probe.negative_cache.is_empty(),
        "busy usb-fat32.lock must never negative-cache removable candidates"
    );

    // Once released, lock acquisition succeeds immediately.
    drop(held);
    let guard = match try_acquire_usb_fat32_lock(&lock_path) {
        UsbLockTryResult::Acquired(g) => g,
        other => panic!("expected lock acquisition after release, got {other:?}"),
    };
    drop(guard);

    // Symlink lock path must be rejected fail-closed.
    #[cfg(unix)]
    {
        let link = root.join("link.lock");
        std::os::unix::fs::symlink(&lock_path, &link).unwrap();
        assert!(matches!(
            try_acquire_usb_fat32_lock(&link),
            UsbLockTryResult::Error(_)
        ));
    }

    let _ = fs::remove_dir_all(&root);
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
