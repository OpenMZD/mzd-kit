// SPDX-License-Identifier: GPL-3.0-or-later
//! Focused unit tests for `mzd-diag`: `hw-prefs.cfg` sanitization, declarative sidecar log
//! discovery, `iw`/`wlcore` parsers, USB probe cache, monotonic `boot-NNN` pruning,
//! incremental append, SHA-256 skip, and allowlisted `prev-shutdown` export.

use mzd_diag::collector::{
    EdgeLogCache, FlushState, PERIODIC_FLUSH_INTERVAL, UsbProbeCache, allocate_boot_dir,
    should_flush_now,
};
use mzd_diag::probes::{
    WifiSample, WifiStallDetector, append_capped_stage_text, capture_proc_snapshot,
    discover_sidecar_log_files, format_wifi_anomaly_snapshot, is_fat_boot_sector, is_sd_disk_name,
    is_sd_partition_of, parse_iw_station_dump, parse_wlcore_driver_state, probe_fat_boot_sector,
    read_wlcore_dir_fields, sanitize_hw_prefs, tail_bytes_line_aligned,
};
use mzd_diag::raw_bundle::{RawBundleConfig, run_bounded_snapshot_cmd, write_raw_bundle};
use std::collections::{BTreeMap, HashSet};
use std::ffi::CString;
use std::fs;
use std::io::Read;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::symlink;
use std::path::PathBuf;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

fn tmp_dir(tag: &str) -> PathBuf {
    let ts = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let dir = std::env::temp_dir().join(format!("mzd-diag-{tag}-{}-{ts}", std::process::id()));
    fs::create_dir_all(&dir).unwrap();
    dir
}

#[test]
fn hw_prefs_sanitization_preserves_all_hw_prefs_keys_and_drops_secrets() {
    let mut prefs = mzdd_core::prefs::HwPrefs {
        night_mode: mzd_protocol::NightModePolicy::Night,
        day_pct: 80,
        night_pct: 25,
        night_trim_step: Some(-2),
        screen_off_timeout_s: 30,
        wake_for_nav: true,
        media_vol: 24,
        nav_vol: 28,
        call_vol: 30,
        music_muted: true,
        camera_ever_detected: true,
        hud_equipped: Some(true),
        ieloop_equipped: Some(false),
        hud_active: Some(true),
        hud_auto_brightness: Some(false),
        hud_brightness: Some(-5),
        hud_calibration: Some(1),
        hud_height: Some(3),
        ..Default::default()
    };
    prefs.eq.insert(mzd_protocol::AudioEqParam::Balance, -2);
    let encoded = prefs.encode();
    let raw = format!(
        "{encoded}wifi_psk=SuperSecretPassword\nhomekit_key=0123456789abcdef\nday_pct=1;rm -rf /\n"
    );
    let clean = sanitize_hw_prefs(&raw);
    // Every single key emitted by `HwPrefs::encode()` must survive verbatim (prevents 0/N drift).
    assert_eq!(clean, encoded);
    assert!(!clean.contains("Secret"));
    assert!(!clean.contains("homekit"));
    assert!(!clean.contains("rm -rf"));
}

/// Verbatim Linux 7.3.7 `drivers/net/wireless/ti/wlcore/debugfs.c` `driver_state_read()` output.
const VERBATIM_WLCORE_DRIVER_STATE_NORMAL: &str = "\
channel = 11 (AP)
tx_blocks_available = 36
tx_allocated_blocks = 12
tx_allocated_pkts[0] = 0
tx_allocated_pkts[1] = 0
tx_allocated_pkts[2] = 1
tx_allocated_pkts[3] = 0
tx_frames_cnt = 1
tx_frames_map[0] = 0x1
tx_queue_count[0] = 0
tx_queue_count[1] = 3
tx_queue_count[2] = 7
tx_queue_count[3] = 2
tx_packets_count = 45678
tx_results_count = 45677
flags = 0x1
tx_blocks_freed = 123456
rx_counter = 23456
state = 2
band = 0
power_level = 25
sg_enabled = 0
enable_11a = 0
noise = -92
ap_fw_ps_map = 0x0
ap_ps_map = 0x0
quirks = 0x4
irq = 0x114
hw_pg_ver = 0x1
irq_flags = 0x2002
chip.id = 0x5030111
chip.fw_ver_str = Rev 7.3.10.0.142
chip.phy_fw_ver_str = 1.0
recovery_count = 0
";

/// Verbatim `iw dev wlan0 station dump` output on Linux 7.3.7 `wl12xx` SoftAP.
const VERBATIM_IW_STATION_DUMP: &str = "\
Station 02:00:5e:00:53:71 (on wlan0)
\tinactive time:\t40 ms
\trx bytes:\t1248592
\trx packets:\t9812
\ttx bytes:\t84920144
\ttx packets:\t61234
\ttx retries:\t142
\ttx failed:\t3
\trx drop misc:\t7
\tsignal:  \t-46 dBm
\tsignal avg:\t-47 dBm
\ttx bitrate:\t65.0 MBit/s MCS 7
\trx bitrate:\t72.2 MBit/s MCS 7 short GI
\tauthorized:\tyes
\tauthenticated:\tyes
\tassociated:\tyes
\tpreamble:\tlong
\tWMM/WME:\tyes
\tMFP:\t\tno
\tTDLS peer:\tno
\tDTIM period:\t1
\tbeacon interval:40
\tshort slot time:yes
\tconnected time:\t312 seconds
";

#[test]
fn iw_station_dump_parser_uses_verbatim_format() {
    let mut s = WifiSample {
        ts_s: 42,
        event: "tick",
        ..WifiSample::default()
    };
    parse_iw_station_dump(VERBATIM_IW_STATION_DUMP, &mut s);

    assert_eq!(s.stations, 1);
    assert_eq!(s.tx_packets, 61_234);
    assert_eq!(s.rx_packets, 9_812);
    assert_eq!(s.rx_drop, 7);
    assert_eq!(s.inactive_ms, Some(40));
    assert_eq!(s.tx_retries, 142);
    assert_eq!(s.tx_failed, 3);
    assert_eq!(s.signal_dbm, Some(-46));
    assert_eq!(s.tx_bitrate.as_deref(), Some("65.0 MBit/s MCS 7"));
    assert_eq!(s.rx_bitrate.as_deref(), Some("72.2 MBit/s MCS 7 short GI"));

    // Real wlcore AP dump often omits `tx bitrate:` while reporting `rx bitrate:` and `signal avg:`.
    let mut rx_only = WifiSample {
        ts_s: 43,
        event: "tick",
        ..WifiSample::default()
    };
    parse_iw_station_dump(
        "Station 02:00:5e:00:53:72 (on wlan0)\n\tsignal avg:\t-47 dBm\n\trx bitrate:\t54.0 MBit/s\n",
        &mut rx_only,
    );
    assert_eq!(rx_only.signal_dbm, Some(-47));
    assert_eq!(rx_only.tx_bitrate, None);
    assert_eq!(rx_only.rx_bitrate.as_deref(), Some("54.0 MBit/s"));
    let rx_json = serde_json::to_string(&rx_only).unwrap();
    assert!(rx_json.contains("\"tx_bitrate\":null"));
    assert!(rx_json.contains("\"rx_bitrate\":\"54.0 MBit/s\""));
}

#[test]
fn iw_station_dump_ignores_zero_signal_and_falls_back_to_negative_signal_avg() {
    // Live WL1285Q SR (Rev 7.3.10.0.142) emits `signal: 0 dBm` followed by `signal avg: -36 dBm`.
    let sr_dump = "\
Station 02:00:5e:00:53:71 (on wlan0)
\tinactive time:\t20 ms
\trx bytes:\t16384
\trx packets:\t120
\ttx bytes:\t65536
\ttx packets:\t410
\ttx retries:\t2
\ttx failed:\t0
\trx drop misc:\t0
\tsignal:  \t0 dBm
\tsignal avg:\t-36 dBm
\trx bitrate:\t65.0 MBit/s MCS 7
";
    let mut s = WifiSample::default();
    parse_iw_station_dump(sr_dump, &mut s);
    assert_eq!(s.signal_dbm, Some(-36));

    // If both `signal:` and `signal avg:` are non-negative (0 dBm), signal_dbm stays None.
    let mut invalid = WifiSample::default();
    parse_iw_station_dump(
        "Station 02:00:5e:00:53:71 (on wlan0)\n\tsignal:  \t0 dBm\n\tsignal avg:\t0 dBm\n",
        &mut invalid,
    );
    assert_eq!(invalid.signal_dbm, None);
}

#[test]
fn wlcore_driver_state_parser_uses_verbatim_format() {
    let mut s = WifiSample {
        ts_s: 42,
        event: "tick",
        ..WifiSample::default()
    };
    parse_wlcore_driver_state(VERBATIM_WLCORE_DRIVER_STATE_NORMAL, &mut s);

    assert_eq!(s.flags.as_deref(), Some("0x1"));
    assert!(!s.tx_queue_stopped);
    assert!(!s.fw_tx_busy);
    assert_eq!(s.tx_frames_cnt, Some(1));
    assert_eq!(s.tx_blocks_available, Some(36));
    assert_eq!(s.tx_allocated_blocks, Some(12));
    assert_eq!(s.tx_queue_count, [Some(0), Some(3), Some(7), Some(2)]);
    assert_eq!(s.tx_packets_count, Some(45_678));
    assert_eq!(s.tx_results_count, Some(45_677));
    assert_eq!(s.ap_ps_map.as_deref(), Some("0x0"));
    assert_eq!(s.ap_fw_ps_map.as_deref(), Some("0x0"));
    assert_eq!(s.wlcore_recovery, 0);

    let json = serde_json::to_string(&s).unwrap();
    assert!(json.contains("\"flags\":\"0x1\""));
    assert!(json.contains("\"tx_queue_stopped\":false"));
    assert!(json.contains("\"fw_tx_busy\":false"));
    assert!(json.contains("\"tx_queue_count\":[0,3,7,2]"));
}

#[test]
fn wlcore_flag_decoding_rejects_invented_keys_and_reads_dir_fields() {
    // Real wlcore stalled driver_state: flags = 0x23 sets WL1271_FLAG_GPIO_POWER (0x01),
    // WL1271_FLAG_TX_QUEUE_STOPPED (bit 1 = 0x02), and WL1271_FLAG_FW_TX_BUSY (bit 5 = 0x20).
    let stalled_state = VERBATIM_WLCORE_DRIVER_STATE_NORMAL
        .replace("flags = 0x1", "flags = 0x23")
        .replace("ap_ps_map = 0x0", "ap_ps_map = 0x4")
        .replace("ap_fw_ps_map = 0x0", "ap_fw_ps_map = 0xc")
        .replace("recovery_count = 0", "recovery_count = 2");
    let mut stalled = WifiSample::default();
    parse_wlcore_driver_state(&stalled_state, &mut stalled);
    assert_eq!(stalled.flags.as_deref(), Some("0x23"));
    assert!(stalled.tx_queue_stopped && stalled.fw_tx_busy);
    assert_eq!(stalled.ap_ps_map.as_deref(), Some("0x4"));
    assert_eq!(stalled.ap_fw_ps_map.as_deref(), Some("0xc"));
    assert_eq!(stalled.wlcore_recovery, 2);

    let mut busy_only = WifiSample::default();
    parse_wlcore_driver_state(
        &VERBATIM_WLCORE_DRIVER_STATE_NORMAL.replace("flags = 0x1", "flags = 0x21"),
        &mut busy_only,
    );
    assert!(!busy_only.tx_queue_stopped && busy_only.fw_tx_busy);

    let mut stopped_only = WifiSample::default();
    parse_wlcore_driver_state(
        &VERBATIM_WLCORE_DRIVER_STATE_NORMAL.replace("flags = 0x1", "flags = 0x3"),
        &mut stopped_only,
    );
    assert!(stopped_only.tx_queue_stopped && !stopped_only.fw_tx_busy);

    // Nonexistent `tx_queue_stopped = 1` line and torn hex values must be ignored cleanly.
    let mut bogus = WifiSample::default();
    parse_wlcore_driver_state(
        "tx_queue_stopped = 1\nflags = 00x\nap_fw_ps_map = 0x\ntx_queue_count[0] = None\n",
        &mut bogus,
    );
    assert!(!bogus.tx_queue_stopped && !bogus.fw_tx_busy);
    assert_eq!(bogus.flags, None);
    assert_eq!(bogus.ap_fw_ps_map, None);
    assert_eq!(bogus.tx_queue_count, [None, None, None, None]);

    // Reading a full phy*/wlcore directory populates retry_count, excessive_retries, sleep_auth.
    let d = tmp_dir("wlcore-dir");
    fs::write(d.join("driver_state"), VERBATIM_WLCORE_DRIVER_STATE_NORMAL).unwrap();
    fs::write(d.join("retry_count"), "842\n").unwrap();
    fs::write(d.join("excessive_retries"), "5\n").unwrap();
    fs::write(d.join("sleep_auth"), "0\n").unwrap();
    let mut from_dir = WifiSample::default();
    read_wlcore_dir_fields(&d, &mut from_dir);
    assert_eq!(from_dir.wlcore_retry_count, Some(842));
    assert_eq!(from_dir.wlcore_excessive_retries, Some(5));
    assert_eq!(from_dir.wlcore_sleep_auth.as_deref(), Some("0"));
    assert_eq!(from_dir.tx_blocks_available, Some(36));
    let _ = fs::remove_dir_all(&d);
}

#[test]
fn usb_probe_cache_retry_and_invalidation() {
    let mut cache = UsbProbeCache::default();
    let sda1 = PathBuf::from("/dev/sda1");
    assert!(cache.should_probe(&sda1, 1024));
    assert!(cache.should_probe(&sda1, 1024));
    cache.mark_non_diag(sda1.clone(), 1024);
    assert!(!cache.should_probe(&sda1, 1024));
    assert!(cache.should_probe(&sda1, 2048));
    cache.forget(&sda1);
    assert!(cache.should_probe(&sda1, 1024));
    cache.mark_non_diag(sda1.clone(), 1024);
    cache.retain_present(&[]);
    assert!(cache.should_probe(&sda1, 1024));
}

#[test]
fn wifi_stall_detector_triggers_rate_limits_and_resets_properly() {
    let mut det = WifiStallDetector::new(60);

    // 0 stations never triggers even with tx_queue_stopped + fw_tx_busy.
    let no_sta = WifiSample {
        ts_s: 10,
        stations: 0,
        tx_queue_stopped: true,
        fw_tx_busy: true,
        ..WifiSample::default()
    };
    assert_eq!(det.observe(&no_sta), None);

    // 1. tx_queue_stopped with stations > 0 triggers immediately, then rate-limits for 60 s.
    let stopped = WifiSample {
        ts_s: 20,
        stations: 1,
        tx_packets: 100,
        rx_packets: 50,
        tx_queue_stopped: true,
        ..WifiSample::default()
    };
    assert_eq!(det.observe(&stopped), Some("tx_queue_stopped"));
    assert_eq!(
        det.observe(&WifiSample {
            ts_s: 79,
            ..stopped
        }),
        None,
        "must suppress within cooldown"
    );
    assert_eq!(
        det.observe(&WifiSample {
            ts_s: 80,
            stations: 1,
            tx_packets: 101,
            rx_packets: 51,
            tx_queue_stopped: true,
            ..WifiSample::default()
        }),
        Some("tx_queue_stopped")
    );

    // 2. fw_tx_busy requires >= 3 consecutive ticks; reset on clean tick.
    let mut det2 = WifiStallDetector::new(60);
    let busy = |ts_s| WifiSample {
        ts_s,
        stations: 1,
        tx_packets: ts_s,
        rx_packets: ts_s,
        fw_tx_busy: true,
        ..WifiSample::default()
    };
    assert_eq!(det2.observe(&busy(100)), None);
    assert_eq!(det2.observe(&busy(101)), None);
    // Clean tick breaks the streak.
    assert_eq!(
        det2.observe(&WifiSample {
            ts_s: 102,
            stations: 1,
            tx_packets: 102,
            rx_packets: 102,
            fw_tx_busy: false,
            ..WifiSample::default()
        }),
        None
    );
    assert_eq!(det2.observe(&busy(103)), None);
    assert_eq!(det2.observe(&busy(104)), None);
    assert_eq!(det2.observe(&busy(105)), Some("fw_tx_busy_streak"));

    // 3. tx_packets frozen while rx_packets advances for >= 5 consecutive ticks.
    let mut det3 = WifiStallDetector::new(60);
    let mk = |ts_s, tx, rx| WifiSample {
        ts_s,
        stations: 1,
        tx_packets: tx,
        rx_packets: rx,
        ..WifiSample::default()
    };
    // Baseline tick at t=200.
    assert_eq!(det3.observe(&mk(200, 500, 100)), None);
    for i in 1..=4 {
        assert_eq!(
            det3.observe(&mk(200 + i, 500, 100 + i * 10)),
            None,
            "tick {i} must not trigger before 5 consecutive stalled ticks"
        );
    }
    // Reverse pause resets streaks so pre/post-Reverse never bridge.
    det3.reset_streaks();
    assert_eq!(det3.observe(&mk(210, 500, 200)), None);
    for i in 1..=4 {
        assert_eq!(det3.observe(&mk(210 + i, 500, 200 + i * 10)), None);
    }
    assert_eq!(
        det3.observe(&mk(215, 500, 250)),
        Some("tx_frozen_rx_advancing")
    );
}

#[test]
fn wifi_anomaly_snapshot_captures_full_wlcore_iw_and_dmesg() {
    let d = tmp_dir("anomaly");
    let phy = d.join("phy0/wlcore");
    let fw_dir = phy.join("wl12xx/fw_stats");
    fs::create_dir_all(&fw_dir).unwrap();
    fs::write(
        phy.join("driver_state"),
        VERBATIM_WLCORE_DRIVER_STATE_NORMAL,
    )
    .unwrap();
    fs::write(
        phy.join("vifs_state"),
        "role_id = 0\nbss_type = 2\nflags = 0x15\nap.sta_hlid_map[0] = 0x4\n",
    )
    .unwrap();
    fs::write(phy.join("tx_queue_len"), "12\n").unwrap();
    fs::write(phy.join("sleep_auth"), "0\n").unwrap();
    fs::write(phy.join("retry_count"), "150\n").unwrap();
    fs::write(phy.join("excessive_retries"), "2\n").unwrap();
    fs::write(fw_dir.join("event_tx_stuck"), "3\n").unwrap();
    fs::write(fw_dir.join("tx_internal_desc_overflow"), "1\n").unwrap();
    fs::write(fw_dir.join("fw_stats_raw"), b"\x00\xff\xfe").unwrap();

    let dmesg_sample = b"<6>[  310.123456] wlcore: tx watchdog timeout\n<4>[  310.200000] wlcore: Hardware recovery in progress.\n";
    let snap = format_wifi_anomaly_snapshot(
        310,
        "tx_queue_stopped",
        Some(&phy),
        Some(VERBATIM_IW_STATION_DUMP),
        Some(dmesg_sample),
    );
    for expected in [
        "=== wifi_anomaly ts_s=310 reason=tx_queue_stopped ===",
        "=== driver_state ===",
        "tx_blocks_available = 36",
        "=== vifs_state ===",
        "ap.sta_hlid_map[0] = 0x4",
        "=== tx_queue_len ===",
        "=== wl12xx/fw_stats ===",
        "event_tx_stuck = 3",
        "=== iw dev wlan0 station dump ===",
        "rx drop misc:\t7",
        "=== dmesg tail ===",
        "wlcore: Hardware recovery in progress.",
    ] {
        assert!(snap.contains(expected), "missing {expected:?} in snapshot");
    }
    assert!(!snap.contains("fw_stats_raw"));

    let anom_path = d.join("drive-diag-wifi-anomaly.txt");
    append_capped_stage_text(&anom_path, &snap, 64 * 1024).unwrap();
    assert!(
        fs::read_to_string(&anom_path)
            .unwrap()
            .contains("tx_queue_stopped")
    );
    let sym_anom = d.join("sym-anom.txt");
    symlink(&anom_path, &sym_anom).unwrap();
    assert!(append_capped_stage_text(&sym_anom, "blocked\n", 1024).is_err());
    let _ = fs::remove_dir_all(&d);
}

#[test]
fn kernel_proc_dmesg_and_anomaly_files_flush_to_boot_and_latest() {
    assert_eq!(
        tail_bytes_line_aligned(b"line1\nline2\nline3\n", 12),
        b"line2\nline3\n"
    );
    assert_eq!(
        tail_bytes_line_aligned(b"line1\nline2\nline3\n", 14),
        b"line2\nline3\n"
    );

    let d = tmp_dir("kernel-flush");
    let stage = d.join("stage");
    let usb = d.join("usb");
    let prev = d.join("prev");
    let svcs = d.join("svcs");
    fs::create_dir_all(&stage).unwrap();
    fs::create_dir_all(&prev).unwrap();
    fs::create_dir_all(&svcs).unwrap();

    let fake_cmdline = d.join("proc-cmdline");
    let fake_irqs = d.join("proc-interrupts");
    fs::write(&fake_cmdline, "console=ttymxc0,115200 root=/dev/ram0\n").unwrap();
    fs::write(&fake_irqs, " 55:      12345  GIC-0  55 Level     mmc1\n").unwrap();
    assert!(capture_proc_snapshot(
        &fake_cmdline,
        &stage.join("cmdline.txt"),
        64 * 1024
    ));
    assert!(capture_proc_snapshot(
        &fake_irqs,
        &stage.join("interrupts.txt"),
        256 * 1024
    ));
    fs::write(
        stage.join("dmesg.txt"),
        b"<4>[  310.200000] wlcore: Hardware recovery in progress.\n",
    )
    .unwrap();
    fs::write(
        stage.join("drive-diag-wifi-anomaly.txt"),
        "=== wifi_anomaly ts_s=310 reason=tx_queue_stopped ===\n",
    )
    .unwrap();

    let mut st = FlushState::default();
    let boot1 = st.flush_to_root(&usb, &stage, &prev, &svcs, false).unwrap();
    let latest = usb.join("mzd-drive-logs/latest");
    for name in [
        "dmesg.txt",
        "cmdline.txt",
        "interrupts.txt",
        "drive-diag-wifi-anomaly.txt",
    ] {
        assert!(boot1.join(name).is_file(), "missing {name} in boot-001");
        assert!(latest.join(name).is_file(), "missing {name} in latest");
    }
    assert_eq!(
        fs::read_to_string(boot1.join("cmdline.txt")).unwrap(),
        "console=ttymxc0,115200 root=/dev/ram0\n"
    );
    assert!(
        fs::read_to_string(boot1.join("interrupts.txt"))
            .unwrap()
            .contains("mmc1")
    );
    assert!(
        fs::read_to_string(boot1.join("dmesg.txt"))
            .unwrap()
            .contains("Hardware recovery")
    );
    let _ = fs::remove_dir_all(&d);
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
    fs::write(stage.join("drive-diag-heavy-cam.txt"), "signal=locked\n").unwrap();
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

#[test]
fn flush_cadence_fires_immediately_on_detect_on_events_and_every_5s() {
    let t0 = Instant::now();
    // Initial USB target detection (or hotplug reset) flushes immediately regardless of uptime.
    assert!(should_flush_now(false, false, false, None, t0));
    // Immediately after a flush, idle ticks wait until PERIODIC_FLUSH_INTERVAL (5 s).
    assert_eq!(PERIODIC_FLUSH_INTERVAL, Duration::from_secs(5));
    assert!(!should_flush_now(
        false,
        false,
        false,
        Some(t0),
        t0 + Duration::from_secs(4)
    ));
    assert!(should_flush_now(
        false,
        false,
        false,
        Some(t0),
        t0 + Duration::from_secs(5)
    ));
    // Lifecycle event snapshots (e.g. REV_EXIT) and urgent signals bypass the 5 s wait.
    assert!(should_flush_now(
        false,
        false,
        true,
        Some(t0),
        t0 + Duration::from_millis(500)
    ));
    assert!(should_flush_now(
        false,
        true,
        false,
        Some(t0),
        t0 + Duration::from_millis(100)
    ));
    assert!(should_flush_now(true, false, false, Some(t0), t0));
}

fn read_tar_entries(tar_path: &std::path::Path) -> BTreeMap<String, String> {
    let mut archive = tar::Archive::new(fs::File::open(tar_path).unwrap());
    let mut contents = BTreeMap::new();
    for entry in archive.entries().unwrap() {
        let mut e = entry.unwrap();
        let path = e.path().unwrap().to_string_lossy().into_owned();
        let mut s = String::new();
        e.read_to_string(&mut s).unwrap();
        contents.insert(path, s);
    }
    contents
}

#[test]
fn raw_bundle_tar_collects_allowlisted_sidecars_dmesg_and_shutdown() {
    let d = tmp_dir("raw-bundle-ok");
    let (tmp, svcs, shutdown) = (d.join("tmp"), d.join("services.d"), d.join("last-shutdown"));
    for dir in [&tmp, &svcs, &shutdown] {
        fs::create_dir_all(dir).unwrap();
    }
    fs::write(tmp.join("mzdd.log"), "mzdd line 1\nmzdd line 2\n").unwrap();
    fs::write(tmp.join("mzdd.log.prev"), "mzdd prev\n").unwrap();
    fs::write(tmp.join("mzdd-flight-recorder.txt"), "FR entry 1\n").unwrap();
    fs::write(tmp.join("crash-001.txt"), "backtrace\n").unwrap();
    let long_guest = format!(
        "OLD_HEADER_LINE\n{}",
        (0..20)
            .map(|i| format!("guest_line_{i:02}\n"))
            .collect::<String>()
    );
    fs::write(tmp.join("mzd-guest.log"), &long_guest).unwrap();

    fs::write(
        svcs.join("cprxd.toml"),
        "[service]\nlog_file = \"/tmp/cprxd.log\"\n",
    )
    .unwrap();
    fs::write(tmp.join("cprxd.log"), "cprxd ok\n").unwrap();
    fs::write(shutdown.join("meta.txt"), "reason=acc_off\n").unwrap();
    fs::write(shutdown.join("cprxd.log"), "cprxd shutdown\n").unwrap();

    let dmesg = d.join("dmesg.raw");
    fs::write(&dmesg, "[  1.000] imx-drm ready\n").unwrap();

    let out_tar = d.join("out.tar");
    let cfg = RawBundleConfig {
        tmp_dir: tmp,
        services_dir: svcs,
        last_shutdown_dir: shutdown,
        max_file_bytes: 120,
        mzdctl_bin: d.join("missing-mzdctl"),
        dmesg_file: Some(dmesg),
        include_live: false,
    };
    let rep = write_raw_bundle(&out_tar, &cfg).unwrap();
    assert!(!rep.entries.is_empty());

    let contents = read_tar_entries(&out_tar);
    for (k, v) in [
        ("logs/mzdd.log", "mzdd line 1\nmzdd line 2\n"),
        ("logs/mzdd.log.prev", "mzdd prev\n"),
        ("logs/mzdd-flight-recorder.txt", "FR entry 1\n"),
        ("logs/cprxd.log", "cprxd ok\n"),
        ("logs/crash-001.txt", "backtrace\n"),
        ("prev-shutdown/meta.txt", "reason=acc_off\n"),
        ("prev-shutdown/cprxd.log", "cprxd shutdown\n"),
        ("snapshots/dmesg.txt", "[  1.000] imx-drm ready\n"),
    ] {
        assert_eq!(contents.get(k).map(String::as_str), Some(v), "key={k}");
    }
    let guest_out = contents.get("logs/mzd-guest.log").unwrap();
    assert!(guest_out.len() <= 120);
    assert!(guest_out.contains("guest_line_19\n"));
    assert!(!guest_out.contains("OLD_HEADER_LINE"));
    let _ = fs::remove_dir_all(&d);
}

#[test]
fn raw_bundle_tar_blocks_secrets_symlinks_fifos_and_symlink_dest() {
    let d = tmp_dir("raw-bundle-sec");
    let (tmp, svcs, shutdown) = (d.join("tmp"), d.join("services.d"), d.join("last-shutdown"));
    for dir in [&tmp, &svcs, &shutdown] {
        fs::create_dir_all(dir).unwrap();
    }
    fs::write(
        svcs.join("evil.toml"),
        "[service]\nlog_file = \"/tmp/wifi-psk.log\"\n",
    )
    .unwrap();
    fs::write(
        svcs.join("escape.toml"),
        "[service]\nlog_file = \"/etc/shadow\"\n",
    )
    .unwrap();
    fs::write(tmp.join("wifi-psk.log"), "SUPER_SECRET_PSK\n").unwrap();
    fs::write(tmp.join("id_ed25519"), "PRIVATE_SSH_KEY\n").unwrap();
    fs::write(tmp.join("homekit.bin"), "HAP_PAIRING_SECRET\n").unwrap();
    fs::write(shutdown.join("homekit-secret.key"), "NOPE\n").unwrap();

    // Plant a symlink and a FIFO at allowlisted log names: both must be skipped non-blockingly!
    let outside_secret = d.join("secret.txt");
    fs::write(&outside_secret, "DO_NOT_LEAK\n").unwrap();
    symlink(&outside_secret, tmp.join("init.log")).unwrap();
    let fifo_path = tmp.join("hostapd.log");
    let c_fifo = CString::new(fifo_path.as_os_str().as_bytes()).unwrap();
    // SAFETY: Valid NUL-terminated path for mkfifo.
    assert_eq!(unsafe { libc::mkfifo(c_fifo.as_ptr(), 0o600) }, 0);

    let out_tar = d.join("out.tar");
    let cfg = RawBundleConfig {
        tmp_dir: tmp,
        services_dir: svcs,
        last_shutdown_dir: shutdown,
        max_file_bytes: 4096,
        mzdctl_bin: d.join("missing-mzdctl"),
        dmesg_file: None,
        include_live: false,
    };
    write_raw_bundle(&out_tar, &cfg).unwrap();
    let contents = read_tar_entries(&out_tar);
    for forbidden in [
        "logs/init.log",
        "logs/hostapd.log",
        "logs/wifi-psk.log",
        "logs/id_ed25519",
        "logs/homekit.bin",
        "prev-shutdown/homekit-secret.key",
    ] {
        assert!(
            !contents.contains_key(forbidden),
            "forbidden entry `{forbidden}` leaked into raw tar bundle"
        );
    }

    // Refuse symlinked out.tar destination without overwriting target.
    let sym_out = d.join("sym.tar");
    symlink(&outside_secret, &sym_out).unwrap();
    assert!(write_raw_bundle(&sym_out, &cfg).is_err());
    assert_eq!(
        fs::read_to_string(&outside_secret).unwrap(),
        "DO_NOT_LEAK\n"
    );
    let _ = fs::remove_dir_all(&d);
}

#[test]
fn bounded_snapshot_cmd_captures_output_caps_bytes_and_reaps_timeouts() {
    let out = run_bounded_snapshot_cmd(
        std::path::Path::new("echo"),
        &["hello-flight-recorder"],
        Duration::from_secs(2),
        10,
    )
    .expect("echo succeeds");
    assert_eq!(out, b"hello-flig");

    let missing = run_bounded_snapshot_cmd(
        std::path::Path::new("/nonexistent/mzdctl"),
        &["diag"],
        Duration::from_secs(1),
        1024,
    );
    assert_eq!(missing, None);

    let t0 = Instant::now();
    let timed_out = run_bounded_snapshot_cmd(
        std::path::Path::new("sleep"),
        &["5"],
        Duration::from_millis(80),
        1024,
    );
    assert_eq!(timed_out, None);
    assert!(t0.elapsed() < Duration::from_secs(2));
}
