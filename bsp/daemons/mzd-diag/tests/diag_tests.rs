// SPDX-License-Identifier: GPL-3.0-or-later
//! Focused unit tests for `mzd-diag`: `hw-prefs.cfg` sanitization, declarative sidecar log
//! discovery, `iw`/`wlcore` parsers, USB probe cache, monotonic `boot-NNN` pruning,
//! incremental append, SHA-256 skip, and allowlisted `prev-shutdown` export.

use mzd_diag::collector::{EdgeLogCache, FlushState, UsbProbeCache, allocate_boot_dir};
use mzd_diag::probes::{
    WifiSample, discover_sidecar_log_files, is_fat_boot_sector, is_sd_disk_name,
    is_sd_partition_of, parse_iw_station_dump, parse_wlcore_driver_state, probe_fat_boot_sector,
    sanitize_hw_prefs,
};
use std::collections::HashSet;
use std::fs;
use std::path::PathBuf;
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

    // Real wlcore AP dump often omits `tx bitrate:` while reporting `rx bitrate:`.
    let mut rx_only = WifiSample {
        ts_s: 43,
        event: "tick",
        ..WifiSample::default()
    };
    parse_iw_station_dump(
        "Station 11:22:33:44:55:66 (on wlan0)\n\tsignal:\t-47 dBm\n\trx bitrate:\t54.0 MBit/s\n",
        &mut rx_only,
    );
    assert_eq!(rx_only.tx_bitrate, None);
    assert_eq!(rx_only.rx_bitrate.as_deref(), Some("54.0 MBit/s"));
    let rx_json = serde_json::to_string(&rx_only).unwrap();
    assert!(rx_json.contains("\"tx_bitrate\":null"));
    assert!(rx_json.contains("\"rx_bitrate\":\"54.0 MBit/s\""));

    let mut cache = UsbProbeCache::default();
    let sda1 = PathBuf::from("/dev/sda1");
    assert!(cache.should_probe(&sda1, 1024));
    // Uncached transient probe failure leaves device retryable until explicitly marked non-diag.
    assert!(cache.should_probe(&sda1, 1024));
    cache.mark_non_diag(sda1.clone(), 1024);
    assert!(!cache.should_probe(&sda1, 1024));
    // Sector count change (swapped media) invalidates cache.
    assert!(cache.should_probe(&sda1, 2048));
    // Forget invalidates cache explicitly.
    cache.forget(&sda1);
    assert!(cache.should_probe(&sda1, 1024));
    // Hotplug detach clears cache so re-insertion re-probes.
    cache.mark_non_diag(sda1.clone(), 1024);
    cache.retain_present(&[]);
    assert!(cache.should_probe(&sda1, 1024));
}

#[test]
fn edge_log_cache_dedups_separates_probe_and_flush_and_evicts_unplugged_devices() {
    let mut log = EdgeLogCache::default();
    assert!(log.should_emit("target", "ram_only"));
    assert!(!log.should_emit("target", "ram_only"));

    // Separate probe and flush keys never clobber each other (preventing ping-pong).
    assert!(log.should_emit("probe:/dev/sda1", "discovered:1024"));
    assert!(log.should_emit("flush:/dev/sda1", "flush_err:periodic:remount rw"));
    assert!(!log.should_emit("probe:/dev/sda1", "discovered:1024"));
    assert!(!log.should_emit("flush:/dev/sda1", "flush_err:periodic:remount rw"));
    assert!(log.should_emit("flush:/dev/sda1", "flush_ok:boot-001"));
    assert!(!log.should_emit("flush:/dev/sda1", "flush_ok:boot-001"));

    // Unplug evicts both probe:/dev/sda1 and flush:/dev/sda1 without touching "target".
    let present: HashSet<String> = ["probe:/dev/sdb1".to_owned(), "flush:/dev/sdb1".to_owned()]
        .into_iter()
        .collect();
    log.retain_prefixed("probe:", &present);
    log.retain_prefixed("flush:", &present);
    assert!(!log.should_emit("target", "ram_only"));
    assert!(log.should_emit("probe:/dev/sda1", "discovered:1024"));
    assert!(log.should_emit("flush:/dev/sda1", "flush_ok:boot-001"));

    log.clear("target");
    assert!(log.should_emit("target", "ram_only"));
}

#[test]
fn sd_name_and_fat_boot_sector_classifiers() {
    assert!(is_sd_disk_name("sda"));
    assert!(is_sd_disk_name("sdab"));
    assert!(!is_sd_disk_name("sd"));
    assert!(!is_sd_disk_name("sda1"));
    assert!(!is_sd_disk_name("mmcblk0"));
    assert!(!is_sd_disk_name("mtd0"));

    assert!(is_sd_partition_of("sda", "sda1"));
    assert!(is_sd_partition_of("sda", "sda12"));
    assert!(!is_sd_partition_of("sda", "sda"));
    assert!(!is_sd_partition_of("sda", "sdb1"));
    assert!(!is_sd_partition_of("sda", "sda1a"));

    let mut fat16 = [0u8; 512];
    fat16[54..59].copy_from_slice(b"FAT16");
    fat16[510] = 0x55;
    fat16[511] = 0xAA;
    assert!(is_fat_boot_sector(&fat16));

    let mut ext4 = [0u8; 512];
    ext4[510] = 0x55;
    ext4[511] = 0xAA;
    assert!(!is_fat_boot_sector(&ext4));

    let d = tmp_dir("fat-probe");
    let short = d.join("short.img");
    fs::write(&short, [0u8; 64]).unwrap();
    assert!(!probe_fat_boot_sector(&short).unwrap());
    assert!(probe_fat_boot_sector(&d.join("missing.img")).is_err());
    let _ = fs::remove_dir_all(&d);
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
    assert!(probe_fat_boot_sector(&img).unwrap());
    let _ = fs::remove_dir_all(&d);
}

#[test]
fn flush_propagates_dst_write_errors_and_preserves_offsets_and_hashes() {
    let d = tmp_dir("write-err");
    let usb = d.join("usb");
    let stage = d.join("stage");
    let prev = d.join("prev");
    let svcs = d.join("svcs");
    fs::create_dir_all(&stage).unwrap();
    fs::create_dir_all(&prev).unwrap();
    fs::create_dir_all(&svcs).unwrap();

    fs::write(stage.join("wifi-1hz.jsonl"), "{\"ts_s\":1}\n").unwrap();
    fs::write(stage.join("drive-diag-heavy-cam.txt"), "mode=initial\n").unwrap();

    let mut st = FlushState::default();
    let boot_dir = st.flush_to_root(&usb, &stage, &prev, &svcs, false).unwrap();

    // Update both delta (.jsonl) and snapshot (.txt) stage files, then obstruct dst writes
    // with directories (fails with EISDIR even when tests run as root).
    fs::write(stage.join("wifi-1hz.jsonl"), "{\"ts_s\":1}\n{\"ts_s\":2}\n").unwrap();
    fs::write(stage.join("drive-diag-heavy-cam.txt"), "mode=updated\n").unwrap();

    let wifi_dst = boot_dir.join("wifi-1hz.jsonl");
    let saved_wifi = fs::read(&wifi_dst).unwrap();
    fs::remove_file(&wifi_dst).unwrap();
    fs::create_dir(&wifi_dst).unwrap();

    let err = st
        .flush_to_root(&usb, &stage, &prev, &svcs, false)
        .expect_err("append_delta dst failure must propagate");
    assert!(err.contains("wifi-1hz.jsonl"), "unexpected err: {err}");

    // Restore wifi dst, then obstruct snapshot dst to prove copy_if_changed also preserves hashes.
    fs::remove_dir(&wifi_dst).unwrap();
    fs::write(&wifi_dst, &saved_wifi).unwrap();

    let cam_dst = boot_dir.join("drive-diag-heavy-cam.txt");
    fs::remove_file(&cam_dst).unwrap();
    fs::create_dir(&cam_dst).unwrap();

    let err2 = st
        .flush_to_root(&usb, &stage, &prev, &svcs, false)
        .expect_err("copy_if_changed dst failure must propagate");
    assert!(
        err2.contains("drive-diag-heavy-cam.txt"),
        "unexpected err: {err2}"
    );

    // Clear obstruction: both preserved delta bytes and updated snapshot flush cleanly!
    fs::remove_dir(&cam_dst).unwrap();
    let boot_dir2 = st.flush_to_root(&usb, &stage, &prev, &svcs, false).unwrap();
    assert_eq!(boot_dir, boot_dir2);
    assert_eq!(
        fs::read_to_string(&wifi_dst).unwrap(),
        "{\"ts_s\":1}\n{\"ts_s\":2}\n"
    );
    assert_eq!(fs::read_to_string(&cam_dst).unwrap(), "mode=updated\n");
    let _ = fs::remove_dir_all(&d);
}
