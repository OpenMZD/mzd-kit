// SPDX-License-Identifier: GPL-3.0-or-later
//! Focused unit tests for `mzd-diag`: `hw-prefs.cfg` sanitization, `iw`/`wlcore` parsers,
//! monotonic `boot-NNN` pruning, incremental append, SHA-256 skip, and `prev-shutdown` export.

use mzd_diag::collector::{FlushState, allocate_boot_dir};
use mzd_diag::probes::{
    WifiSample, has_fat_boot_sector, parse_iw_station_dump, parse_wlcore_driver_state,
    sanitize_hw_prefs,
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
fn iw_and_wlcore_parsers_produce_valid_json() {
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
    let json = serde_json::to_string(&s).unwrap();
    assert!(json.contains("\"stations\":1"));
}

#[test]
fn boot_dir_pruning_incremental_flush_and_prev_shutdown() {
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

    let usb = d.join("usb");
    let stage = d.join("stage");
    let prev = d.join("prev-shutdown");
    fs::create_dir_all(&stage).unwrap();
    fs::create_dir_all(&prev).unwrap();
    fs::write(stage.join("wifi-1hz.jsonl"), "{\"ts_s\":1}\n").unwrap();
    fs::write(stage.join("camera-pipe.txt"), "mode=weave_30i\n").unwrap();
    fs::write(prev.join("meta.txt"), "reason=acc_off\n").unwrap();

    let mut st = FlushState::default();
    let b1 = st.flush_to_root(&usb, &stage, &prev, false).unwrap();
    assert!(b1.join("prev-shutdown/meta.txt").is_file());
    assert!(
        !prev.exists(),
        "prev-shutdown must unlink after verified non-live-usb flush"
    );

    // Incremental append on second flush
    fs::write(stage.join("wifi-1hz.jsonl"), "{\"ts_s\":1}\n{\"ts_s\":2}\n").unwrap();
    let b2 = st.flush_to_root(&usb, &stage, &prev, false).unwrap();
    assert_eq!(b1, b2);
    assert_eq!(
        fs::read_to_string(b2.join("wifi-1hz.jsonl")).unwrap(),
        "{\"ts_s\":1}\n{\"ts_s\":2}\n"
    );

    // Synthetic FAT32 signature check
    let mut fat = vec![0u8; 512];
    fat[82..87].copy_from_slice(b"FAT32");
    fat[510] = 0x55;
    fat[511] = 0xAA;
    let img = d.join("fat.img");
    fs::write(&img, &fat).unwrap();
    assert!(has_fat_boot_sector(&img));
    let _ = fs::remove_dir_all(&d);
}
