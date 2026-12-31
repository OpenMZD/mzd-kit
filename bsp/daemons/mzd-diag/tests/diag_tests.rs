// SPDX-License-Identifier: GPL-3.0-or-later
//! Focused unit tests for `mzd-diag`: `hw-prefs.cfg` sanitization, declarative sidecar log
//! discovery, `iw`/`wlcore` parsers, USB probe cache, monotonic `boot-NNN` pruning,
//! incremental append, SHA-256 skip, and allowlisted `prev-shutdown` export.

use mzd_diag::collector::{FlushState, UsbProbeCache, allocate_boot_dir, probe_usb_candidates};
use mzd_diag::probes::{
    DevSkipReason, WifiSample, discover_sidecar_log_files, has_fat_boot_sector,
    parse_iw_station_dump, parse_wlcore_driver_state, sanitize_hw_prefs,
    scan_removable_sd_devs_with,
};
use mzd_diag::usb_mount::{
    DiagLogTracker, MountBackend, MountMode, is_dev_mounted_ro, is_mountpoint_active,
    with_usb_mount_backend,
};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

fn tmp_dir(tag: &str) -> PathBuf {
    let ts = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let dir = std::env::temp_dir().join(format!("mzd-diag-{tag}-{}-{ts}", std::process::id()));
    fs::create_dir_all(&dir).unwrap();
    dir
}

#[test]
fn hw_prefs_sanitization_drops_secrets() {
    let raw = "\
display_brightness=80
wifi_psk=SuperSecretPassword
camera_vdic_enabled=1
homekit_key=0123456789abcdef
audio_balance=-2
bad_val=1;rm -rf /
";
    let clean = sanitize_hw_prefs(raw);
    assert_eq!(
        clean,
        "display_brightness=80\ncamera_vdic_enabled=1\naudio_balance=-2\n"
    );
    assert!(!clean.contains("Secret"));
    assert!(!clean.contains("homekit"));
}

#[test]
fn iw_wlcore_parsers_and_usb_probe_cache() {
    let mut s = WifiSample {
        ts_s: 42,
        event: "tick",
        ..WifiSample::default()
    };
    parse_iw_station_dump(
        "Station aa:bb:cc:dd:ee:ff (on wlan0)\n\ttx retries:\t12\n\ttx failed:\t1\n\tsignal:\t-52 dBm\n\ttx bitrate:\t65.0 MBit/s\n\trx bitrate:\t72.2 MBit/s MCS 7 short GI\n",
        &mut s,
    );
    parse_wlcore_driver_state("recovery_count = 2\ntx_queue_stopped = 1\n", &mut s);
    assert_eq!(s.stations, 1);
    assert_eq!(s.tx_retries, 12);
    assert_eq!(s.tx_failed, 1);
    assert_eq!(s.signal_dbm, Some(-52));
    assert_eq!(s.tx_bitrate.as_deref(), Some("65.0 MBit/s"));
    assert_eq!(s.rx_bitrate.as_deref(), Some("72.2 MBit/s MCS 7 short GI"));
    assert_eq!(s.wlcore_recovery, 2);
    assert!(s.tx_queue_stopped);
    let json = serde_json::to_string(&s).unwrap();
    assert!(json.contains("\"stations\":1"));
    assert!(json.contains("\"rx_bitrate\":\"72.2 MBit/s MCS 7 short GI\""));

    // WL1285Q station dump omits tx bitrate while reporting rx bitrate.
    let mut rx_only = WifiSample {
        ts_s: 43,
        event: "tick",
        ..WifiSample::default()
    };
    parse_iw_station_dump(
        "Station 11:22:33:44:55:66 (on wlan0)\n\tsignal:\t-44 dBm\n\trx bitrate:\t54.0 MBit/s\n",
        &mut rx_only,
    );
    assert_eq!(rx_only.tx_bitrate, None);
    assert_eq!(rx_only.rx_bitrate.as_deref(), Some("54.0 MBit/s"));

    let mut cache = UsbProbeCache::default();
    let sda1 = PathBuf::from("/dev/sda1");
    assert!(cache.should_probe(&sda1, 1024));
    cache.mark_non_diag(sda1.clone(), 1024);
    assert!(!cache.should_probe(&sda1, 1024));
    // Hotplug detach clears cache so re-insertion re-probes.
    cache.retain_present(&[]);
    assert!(cache.should_probe(&sda1, 1024));
}

#[test]
fn boot_dir_pruning_incremental_flush_sidecar_and_prev_shutdown() {
    let d = tmp_dir("flush");
    let logs = d.join("mzd-drive-logs");
    assert_eq!(
        allocate_boot_dir(&logs, 2).unwrap().file_name().unwrap(),
        "boot-001"
    );
    assert_eq!(
        allocate_boot_dir(&logs, 2).unwrap().file_name().unwrap(),
        "boot-002"
    );
    assert_eq!(
        allocate_boot_dir(&logs, 2).unwrap().file_name().unwrap(),
        "boot-003"
    );
    assert!(!logs.join("boot-001").exists());
    assert!(logs.join("boot-002").exists());
    assert!(logs.join("boot-003").exists());

    let svcs = d.join("services.d");
    fs::create_dir_all(&svcs).unwrap();
    fs::write(
        svcs.join("demo.toml"),
        "[service]\nlog_file = \"/tmp/demo-sidecar.log\"\n",
    )
    .unwrap();
    fs::write(
        svcs.join("bad.toml"),
        "[service]\nlog_file = \"/etc/shadow\"\n",
    )
    .unwrap();
    let discovered = discover_sidecar_log_files(&svcs);
    assert_eq!(
        discovered,
        vec![(
            PathBuf::from("/tmp/demo-sidecar.log"),
            "demo-sidecar.log".into()
        )]
    );

    let usb = d.join("usb");
    let stage = d.join("stage");
    let prev = d.join("prev-shutdown");
    fs::create_dir_all(&stage).unwrap();
    fs::create_dir_all(&prev).unwrap();
    fs::write(stage.join("wifi-1hz.jsonl"), "{\"ts_s\":1}\n").unwrap();
    fs::write(stage.join("drive-diag-heavy-cam.txt"), "mode=weave_30i\n").unwrap();
    fs::write(prev.join("meta.txt"), "reason=acc_off\n").unwrap();
    fs::write(prev.join("unallowlisted-secret.key"), "DO_NOT_COPY\n").unwrap();

    let mut st = FlushState::default();
    let b1 = st.flush_to_root(&usb, &stage, &prev, &svcs, false).unwrap();
    assert!(b1.join("prev-shutdown/meta.txt").is_file());
    assert!(!b1.join("prev-shutdown/unallowlisted-secret.key").exists());
    assert!(
        !prev.join("meta.txt").exists(),
        "allowlisted file unlinked after verified flush"
    );
    assert!(
        prev.join("unallowlisted-secret.key").exists(),
        "unallowlisted file untouched"
    );

    // Incremental append on second flush.
    fs::write(stage.join("wifi-1hz.jsonl"), "{\"ts_s\":1}\n{\"ts_s\":2}\n").unwrap();
    let b2 = st.flush_to_root(&usb, &stage, &prev, &svcs, false).unwrap();
    assert_eq!(b1, b2);
    assert_eq!(
        fs::read_to_string(b2.join("wifi-1hz.jsonl")).unwrap(),
        "{\"ts_s\":1}\n{\"ts_s\":2}\n"
    );

    let mut fat = vec![0u8; 512];
    fat[82..87].copy_from_slice(b"FAT32");
    fat[510] = 0x55;
    fat[511] = 0xAA;
    let img = d.join("fat.img");
    fs::write(&img, &fat).unwrap();
    assert!(has_fat_boot_sector(&img));
    let _ = fs::remove_dir_all(&d);
}

#[derive(Default)]
struct MockMountBackend {
    mounts: String,
    ops: Vec<String>,
    warnings: Vec<String>,
    fail_rw_errno: Option<i32>,
    fail_remount_rw: bool,
    remount_ro_failures: usize,
    umount_failures: usize,
}

impl MountBackend for MockMountBackend {
    fn read_mounts(&self) -> String {
        self.mounts.clone()
    }

    fn mount_vfat(&mut self, dev: &Path, mnt: &Path, rw: bool) -> io::Result<()> {
        let mode = if rw { "rw" } else { "ro" };
        self.ops
            .push(format!("mount:{}:{}:{mode}", dev.display(), mnt.display()));
        if rw && let Some(errno) = self.fail_rw_errno.take() {
            return Err(io::Error::from_raw_os_error(errno));
        }
        Ok(())
    }

    fn remount_rw_sync(&mut self, mnt: &Path) -> io::Result<()> {
        self.ops.push(format!("remount_rw:{}", mnt.display()));
        if self.fail_remount_rw {
            return Err(io::Error::from_raw_os_error(libc::EROFS));
        }
        Ok(())
    }

    fn remount_ro(&mut self, mnt: &Path) -> io::Result<()> {
        self.ops.push(format!("remount_ro:{}", mnt.display()));
        if self.remount_ro_failures > 0 {
            self.remount_ro_failures -= 1;
            return Err(io::Error::from_raw_os_error(libc::EBUSY));
        }
        Ok(())
    }

    fn umount(&mut self, mnt: &Path, detach: bool) -> io::Result<()> {
        let kind = if detach { "umount_detach" } else { "umount" };
        self.ops.push(format!("{kind}:{}", mnt.display()));
        if !detach && self.umount_failures > 0 {
            self.umount_failures -= 1;
            return Err(io::Error::from_raw_os_error(libc::EBUSY));
        }
        Ok(())
    }

    fn sync_all(&mut self) {
        self.ops.push("sync".into());
    }

    fn retry_delay(&mut self) {
        self.ops.push("delay".into());
    }

    fn warn(&mut self, line: String) {
        self.warnings.push(line);
    }
}

#[test]
fn proc_mounts_ro_detection_and_ro_remount_rw_raii_lifecycle() {
    let mounts = "\
/dev/mmcblk0p4 /mnt/p3-persist ext4 rw,noatime,errors=remount-ro 0 0
/dev/sda1 /run/mzd/usb-bundle/sda1 vfat ro,nosuid,nodev,noexec,noatime 0 0
/dev/sdb1 /mnt/other vfat rw,sync 0 0
";
    assert!(is_dev_mounted_ro(mounts, Path::new("/dev/sda1")));
    assert!(!is_dev_mounted_ro(mounts, Path::new("/dev/mmcblk0p4")));
    assert!(!is_dev_mounted_ro(mounts, Path::new("/dev/sdb1")));
    assert!(!is_dev_mounted_ro(mounts, Path::new("/dev/sda")));
    assert!(is_mountpoint_active(
        mounts,
        Path::new("/run/mzd/usb-bundle/sda1")
    ));
    assert!(!is_mountpoint_active(
        mounts,
        Path::new("/tmp/mzd-diag-usb")
    ));

    let d = tmp_dir("mount-raii");
    let lock = d.join("usb.lock");
    let mnt = d.join("mnt");
    let dev = PathBuf::from("/dev/sda1");

    // 1. Already RO in /proc/mounts -> skips doomed RW mount, uses RO -> remount_rw -> remount_ro -> umount.
    let mut b_ro = MockMountBackend {
        mounts: mounts.to_owned(),
        ..MockMountBackend::default()
    };
    let res = with_usb_mount_backend(&mut b_ro, &lock, &dev, &mnt, MountMode::ReadWrite, || {
        Ok(42)
    });
    assert_eq!(res.unwrap(), 42);
    assert_eq!(
        b_ro.ops,
        vec![
            format!("mount:{}:{}:ro", dev.display(), mnt.display()),
            format!("remount_rw:{}", mnt.display()),
            format!("remount_ro:{}", mnt.display()),
            format!("umount:{}", mnt.display()),
        ]
    );

    // 2. Race condition: not RO in /proc/mounts, direct RW mount hits EBUSY -> falls back to RO -> remount_rw.
    let mut b_ebusy = MockMountBackend {
        fail_rw_errno: Some(libc::EBUSY),
        ..MockMountBackend::default()
    };
    assert!(
        with_usb_mount_backend(
            &mut b_ebusy,
            &lock,
            &dev,
            &mnt,
            MountMode::ReadWrite,
            || { Ok(()) }
        )
        .is_ok()
    );
    assert_eq!(
        b_ebusy.ops,
        vec![
            format!("mount:{}:{}:rw", dev.display(), mnt.display()),
            format!("mount:{}:{}:ro", dev.display(), mnt.display()),
            format!("remount_rw:{}", mnt.display()),
            format!("remount_ro:{}", mnt.display()),
            format!("umount:{}", mnt.display()),
        ]
    );

    // 3. remount_rw failure after mount RO -> RAII Drop unmounts without calling remount_ro.
    let mut b_fail = MockMountBackend {
        mounts: mounts.to_owned(),
        fail_remount_rw: true,
        ..MockMountBackend::default()
    };
    let err = with_usb_mount_backend(&mut b_fail, &lock, &dev, &mnt, MountMode::ReadWrite, || {
        Ok(())
    })
    .unwrap_err();
    assert!(err.contains("remount"));
    assert_eq!(
        b_fail.ops,
        vec![
            format!("mount:{}:{}:ro", dev.display(), mnt.display()),
            format!("remount_rw:{}", mnt.display()),
            format!("umount:{}", mnt.display()),
        ]
    );

    // 4. Exhausted remount_ro retries fall back to sync; exhausted umount retries fall back to MNT_DETACH.
    let mut b_fallback = MockMountBackend {
        remount_ro_failures: 3,
        umount_failures: 3,
        ..MockMountBackend::default()
    };
    assert!(
        with_usb_mount_backend(
            &mut b_fallback,
            &lock,
            &dev,
            &mnt,
            MountMode::ReadWrite,
            || Ok(())
        )
        .is_ok()
    );
    assert!(b_fallback.ops.contains(&"sync".to_owned()));
    assert!(
        b_fallback
            .ops
            .contains(&format!("umount_detach:{}", mnt.display()))
    );
    assert_eq!(b_fallback.warnings.len(), 2);

    // 5. ReadOnly probe mode never issues remount_rw or remount_ro.
    let mut b_probe = MockMountBackend::default();
    assert!(
        with_usb_mount_backend(&mut b_probe, &lock, &dev, &mnt, MountMode::ReadOnly, || Ok(
            ()
        ))
        .is_ok()
    );
    assert_eq!(
        b_probe.ops,
        vec![
            format!("mount:{}:{}:ro", dev.display(), mnt.display()),
            format!("umount:{}", mnt.display()),
        ]
    );
    let _ = fs::remove_dir_all(&d);
}

#[test]
fn probe_error_does_not_negative_cache_and_skip_logs_are_edge_deduplicated() {
    let mut cache = UsbProbeCache::default();
    let mut log = DiagLogTracker::default();
    let sda1 = PathBuf::from("/dev/sda1");
    let sdb1 = PathBuf::from("/dev/sdb1");
    let candidates = vec![(sda1.clone(), 4096), (sdb1.clone(), 8192)];

    // First scan: sda1 hits transient EBUSY (MUST NOT negative-cache); sdb1 mounts RO cleanly and lacks marker (MUST cache).
    let mut probe_calls = 0usize;
    let (found1, logs1) = probe_usb_candidates(&candidates, &mut cache, &mut log, |dev| {
        probe_calls += 1;
        if dev == sda1 {
            Err("mount /dev/sda1 ro: Device or resource busy".into())
        } else {
            Ok(false)
        }
    });
    assert_eq!(found1, None);
    assert_eq!(probe_calls, 2);
    assert!(cache.should_probe(&sda1, 4096));
    assert!(!cache.should_probe(&sdb1, 8192));
    assert_eq!(
        logs1,
        vec![
            "DRIVE_DIAG_ERR: dev=/dev/sda1 op=probe err=mount /dev/sda1 ro: Device or resource busy"
        ]
    );

    // Second scan with identical error: sda1 retries without spamming duplicate error; sdb1 is cached and skipped.
    probe_calls = 0;
    let (found2, logs2) = probe_usb_candidates(&candidates, &mut cache, &mut log, |dev| {
        probe_calls += 1;
        assert_eq!(dev, sda1);
        Err("mount /dev/sda1 ro: Device or resource busy".into())
    });
    assert_eq!(found2, None);
    assert_eq!(probe_calls, 1);
    assert!(logs2.is_empty());

    // Third scan: sda1 succeeds cleanly and arms.
    let (found3, logs3) = probe_usb_candidates(&candidates, &mut cache, &mut log, |dev| {
        assert_eq!(dev, sda1);
        Ok(true)
    });
    assert_eq!(found3, Some(sda1));
    assert!(logs3.is_empty());
    assert_eq!(
        log.note_armed("/dev/sda1").as_deref(),
        Some("DRIVE_DIAG_ARMED: target=/dev/sda1")
    );
    assert_eq!(log.note_armed("/dev/sda1"), None);
    assert_eq!(
        log.note_detached("/dev/sda1", "unplugged"),
        "DRIVE_DIAG_DETACHED: target=/dev/sda1 reason=unplugged"
    );
}

#[test]
fn removable_sd_scan_reports_write_protected_and_non_fat_without_parent_disk_spam() {
    let d = tmp_dir("sd-scan");
    let dev_dir = d.join("dev");
    let sys_block = d.join("sys_block");
    fs::create_dir_all(&dev_dir).unwrap();

    let mut fat = vec![0u8; 512];
    fat[82..87].copy_from_slice(b"FAT32");
    fat[510] = 0x55;
    fat[511] = 0xAA;
    let non_fat = vec![0u8; 512];

    // sda + sda1: write-protected removable card (ro=1, size > 0) -> single write_protected skip on sda.
    fs::write(dev_dir.join("sda"), &non_fat).unwrap();
    fs::write(dev_dir.join("sda1"), &fat).unwrap();
    fs::create_dir_all(sys_block.join("sda/sda1")).unwrap();
    fs::write(sys_block.join("sda/removable"), "1\n").unwrap();
    fs::write(sys_block.join("sda/ro"), "1\n").unwrap();
    fs::write(sys_block.join("sda/size"), "100000\n").unwrap();
    fs::write(sys_block.join("sda/sda1/size"), "99000\n").unwrap();

    // sdb + sdb1 (non-FAT) + sdb2 (FAT32): sdb parent disk silent, sdb1 non_fat skip, sdb2 candidate.
    fs::write(dev_dir.join("sdb"), &non_fat).unwrap();
    fs::write(dev_dir.join("sdb1"), &non_fat).unwrap();
    fs::write(dev_dir.join("sdb2"), &fat).unwrap();
    fs::create_dir_all(sys_block.join("sdb/sdb1")).unwrap();
    fs::create_dir_all(sys_block.join("sdb/sdb2")).unwrap();
    fs::write(sys_block.join("sdb/removable"), "1\n").unwrap();
    fs::write(sys_block.join("sdb/ro"), "0\n").unwrap();
    fs::write(sys_block.join("sdb/size"), "200000\n").unwrap();
    fs::write(sys_block.join("sdb/sdb1/size"), "50000\n").unwrap();
    fs::write(sys_block.join("sdb/sdb2/size"), "140000\n").unwrap();

    // sdc: empty card reader slot (ro=1, size=0) -> completely silent.
    fs::write(dev_dir.join("sdc"), &non_fat).unwrap();
    fs::create_dir_all(sys_block.join("sdc")).unwrap();
    fs::write(sys_block.join("sdc/removable"), "1\n").unwrap();
    fs::write(sys_block.join("sdc/ro"), "1\n").unwrap();
    fs::write(sys_block.join("sdc/size"), "0\n").unwrap();

    let scan = scan_removable_sd_devs_with(&dev_dir, &sys_block, |m| {
        !m.file_type().is_symlink() && m.file_type().is_file()
    });
    assert_eq!(scan.candidates, vec![(dev_dir.join("sdb2"), 140_000)]);
    assert_eq!(
        scan.skipped,
        vec![
            (dev_dir.join("sda"), DevSkipReason::WriteProtected),
            (dev_dir.join("sdb1"), DevSkipReason::NonFat),
        ]
    );

    let mut log = DiagLogTracker::default();
    let lines1 = log.sync_skips(&scan.skipped);
    assert_eq!(
        lines1,
        vec![
            format!(
                "DRIVE_DIAG_SKIP: dev={} reason=write_protected",
                dev_dir.join("sda").display()
            ),
            format!(
                "DRIVE_DIAG_SKIP: dev={} reason=non_fat",
                dev_dir.join("sdb1").display()
            ),
        ]
    );
    // Repeated identical scan emits zero spam.
    assert!(log.sync_skips(&scan.skipped).is_empty());
    // Unplugging sda then reinserting logs write_protected again cleanly.
    assert!(log.sync_skips(&scan.skipped[1..]).is_empty());
    assert_eq!(
        log.sync_skips(&scan.skipped),
        vec![format!(
            "DRIVE_DIAG_SKIP: dev={} reason=write_protected",
            dev_dir.join("sda").display()
        )]
    );
    let _ = fs::remove_dir_all(&d);
}
