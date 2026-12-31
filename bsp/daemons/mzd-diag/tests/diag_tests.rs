// SPDX-License-Identifier: GPL-3.0-or-later
//! Focused unit tests for `mzd-diag`: `hw-prefs.cfg` sanitization, declarative sidecar log
//! discovery, `iw`/`wlcore` parsers, USB probe cache, monotonic `boot-NNN` pruning,
//! incremental append, SHA-256 skip, and allowlisted `prev-shutdown` export.

use mzd_diag::collector::{FlushState, UsbProbeCache, allocate_boot_dir};
use mzd_diag::probes::{
    WifiSample, discover_sidecar_log_files, has_fat_boot_sector, parse_iw_station_dump,
    parse_wlcore_driver_state, sanitize_hw_prefs,
};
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
        "Station aa:bb:cc:dd:ee:ff (on wlan0)\n\ttx retries:\t12\n\ttx failed:\t1\n\tsignal:\t-52 dBm\n\ttx bitrate:\t65.0 MBit/s\n",
        &mut s,
    );
    parse_wlcore_driver_state("recovery_count = 2\ntx_queue_stopped = 1\n", &mut s);
    assert_eq!(s.stations, 1);
    assert_eq!(s.tx_retries, 12);
    assert_eq!(s.tx_failed, 1);
    assert_eq!(s.signal_dbm, Some(-52));
    assert_eq!(s.wlcore_recovery, 2);
    assert!(s.tx_queue_stopped);
    assert!(
        serde_json::to_string(&s)
            .unwrap()
            .contains("\"stations\":1")
    );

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
