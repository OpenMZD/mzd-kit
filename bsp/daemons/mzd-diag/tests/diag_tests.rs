// SPDX-License-Identifier: GPL-3.0-or-later
//! Focused unit and integration tests for `mzd-diag`: unified RO-first USB mount/remount RAII
//! lifecycle, already-RW superblock handling, stale-mount recovery, cross-process flock/symlink
//! safety, non-caching of transient probe errors, edge-deduplicated discovery/skip/error logging,
//! ACC-OFF `SIGUSR1` quiesce budgets, sysfs/FAT inspection, `rx_bitrate` + `iw survey dump`,
//! `hw-prefs.cfg` sanitization, declarative sidecar logs, monotonic `boot-NNN` pruning,
//! incremental append, SHA-256 skip, and allowlisted `prev-shutdown` export.

use mzd_diag::collector::{
    EdgeLogger, FlushState, MarkerCheck, UsbProbeCache, allocate_boot_dir, check_diag_marker,
    flush_lock_timeout, probe_usb_entries_with,
};
use mzd_diag::mount::{
    DEFAULT_LOCK_TIMEOUT, MountFailure, MountMode, MountOps, SHUTDOWN_LOCK_TIMEOUT, USB_MOUNT_DIR,
    acquire_usb_lock, ensure_mount_dir_nofollow, is_dev_mounted_ro, is_dev_mounted_rw,
    is_mountpoint_active, unescape_proc_mount_field, with_mount_ops,
};
use mzd_diag::probes::{
    FatBootSector, SdSysfsEntry, WifiSample, capture_wlcore_post90_with,
    discover_sidecar_log_files, filter_sd_device_names, inspect_fat_boot_sector,
    inspect_sd_sysfs_entry, parse_iw_station_dump, parse_wlcore_driver_state, sanitize_hw_prefs,
};
use std::collections::VecDeque;
use std::fs::{self, OpenOptions};
use std::io;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::os::unix::io::AsRawFd;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

static TEST_SEQ: AtomicU64 = AtomicU64::new(1);

fn tmp_dir(tag: &str) -> PathBuf {
    let ts = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let seq = TEST_SEQ.fetch_add(1, Ordering::Relaxed);
    let dir =
        std::env::temp_dir().join(format!("mzd-diag-{tag}-{}-{ts}-{seq}", std::process::id()));
    fs::create_dir_all(&dir).unwrap();
    dir
}

#[derive(Default)]
struct RecordingMountOps {
    proc_mounts_reads: VecDeque<String>,
    mount_results: VecDeque<Result<(), MountFailure>>,
    remount_rw_results: VecDeque<Result<(), MountFailure>>,
    remount_ro_results: VecDeque<Result<(), MountFailure>>,
    sync_fs_results: VecDeque<Result<(), MountFailure>>,
    umount_results: VecDeque<Result<(), MountFailure>>,
    events: Vec<String>,
}

impl RecordingMountOps {
    fn with_proc_mounts(proc_mounts: &str) -> Self {
        let mut s = Self::default();
        s.proc_mounts_reads.push_back(proc_mounts.to_owned());
        s
    }
}

impl MountOps for RecordingMountOps {
    fn read_proc_mounts(&self) -> io::Result<String> {
        Ok(self.proc_mounts_reads.front().cloned().unwrap_or_default())
    }

    fn mount_vfat(&mut self, dev: &Path, mnt: &Path, mode: MountMode) -> Result<(), MountFailure> {
        let tag = match mode {
            MountMode::ReadOnly => "ro",
            MountMode::ReadWrite => "rw",
        };
        self.events
            .push(format!("mount({},{},{tag})", dev.display(), mnt.display()));
        self.mount_results.pop_front().unwrap_or(Ok(()))
    }

    fn remount_rw(&mut self, mnt: &Path) -> Result<(), MountFailure> {
        self.events.push(format!("remount_rw({})", mnt.display()));
        self.remount_rw_results.pop_front().unwrap_or(Ok(()))
    }

    fn remount_ro(&mut self, mnt: &Path) -> Result<(), MountFailure> {
        self.events.push(format!("remount_ro({})", mnt.display()));
        self.remount_ro_results.pop_front().unwrap_or(Ok(()))
    }

    fn sync_fs(&mut self, mnt: &Path) -> Result<(), MountFailure> {
        self.events.push(format!("sync_fs({})", mnt.display()));
        self.sync_fs_results.pop_front().unwrap_or(Ok(()))
    }

    fn global_sync(&mut self) {
        self.events.push("global_sync".into());
    }

    fn umount(&mut self, mnt: &Path, detach: bool) -> Result<(), MountFailure> {
        self.events
            .push(format!("umount({},detach={detach})", mnt.display()));
        if self.proc_mounts_reads.len() > 1 {
            self.proc_mounts_reads.pop_front();
        }
        self.umount_results.pop_front().unwrap_or(Ok(()))
    }

    fn retry_pause(&mut self) {
        self.events.push("retry_pause".into());
    }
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
fn iw_wlcore_parsers_capture_rx_and_tx_bitrates_and_usb_probe_cache() {
    // Realistic iw station dump where `tx bitrate:` is absent and `rx bitrate:` is present.
    let dump = "\
Station aa:bb:cc:dd:ee:ff (on wlan0)
\tinactive time:\t6 ms
\trx bytes:\t12027390
\ttx retries:\t649
\ttx failed:\t39
\tsignal:  \t-47 dBm
\tsignal avg:\t-46 dBm
\ttx duration:\t0 us
\trx bitrate:\t65.0 MBit/s MCS 7
\trx duration:\t0 us
";
    let mut s = WifiSample {
        ts_s: 87,
        event: "tick",
        ..WifiSample::default()
    };
    parse_iw_station_dump(dump, &mut s);
    parse_wlcore_driver_state("recovery_count = 2\ntx_queue_stopped = 1\n", &mut s);
    assert_eq!(s.stations, 1);
    assert_eq!(s.tx_retries, 649);
    assert_eq!(s.tx_failed, 39);
    assert_eq!(s.signal_dbm, Some(-47));
    assert_eq!(s.rx_bitrate.as_deref(), Some("65.0 MBit/s MCS 7"));
    assert_eq!(s.tx_bitrate, None);
    assert_eq!(s.wlcore_recovery, 2);
    assert!(s.tx_queue_stopped);
    let json = serde_json::to_string(&s).unwrap();
    assert!(json.contains("\"rx_bitrate\":\"65.0 MBit/s MCS 7\""));
    assert!(json.contains("\"tx_bitrate\":null"));

    // Both rx_bitrate and tx_bitrate populated when present.
    let mut both = WifiSample {
        ts_s: 31,
        event: "tick",
        ..WifiSample::default()
    };
    parse_iw_station_dump(
        "Station aa:bb:cc:dd:ee:ff (on wlan0)\n\trx bitrate:\t52.0 MBit/s MCS 5\n\ttx bitrate:\t65.0 MBit/s MCS 7\n",
        &mut both,
    );
    assert_eq!(both.rx_bitrate.as_deref(), Some("52.0 MBit/s MCS 5"));
    assert_eq!(both.tx_bitrate.as_deref(), Some("65.0 MBit/s MCS 7"));

    let mut cache = UsbProbeCache::default();
    let sda1 = PathBuf::from("/dev/sda1");
    assert!(cache.should_probe(&sda1, 1024));
    cache.mark_non_diag(sda1.clone(), 1024);
    assert!(!cache.should_probe(&sda1, 1024));
    // Changed sector count re-probes immediately.
    assert!(cache.should_probe(&sda1, 2048));
    // Hotplug detach clears cache so re-insertion re-probes.
    cache.retain_present(&[]);
    assert!(cache.should_probe(&sda1, 1024));
}

#[test]
fn wlcore_post90_appends_iw_survey_dump_and_reports_errors_loudly() {
    let d = tmp_dir("post90");
    let phy = d.join("wlcore");
    fs::create_dir_all(&phy).unwrap();
    fs::write(phy.join("driver_state"), "channel = 11 (AP)\nnoise = -97\n").unwrap();
    fs::write(phy.join("sleep_auth"), "0\n").unwrap();

    // Fake `iw` binary responding to `station dump` and `survey dump`.
    let iw_ok = d.join("iw-ok");
    fs::write(
        &iw_ok,
        "#!/bin/sh\nif [ \"$3\" = \"station\" ]; then\n  echo 'Station aa:bb:cc:dd:ee:ff (on wlan0)'\n  echo '\trx bitrate:\t65.0 MBit/s MCS 7'\nelif [ \"$3\" = \"survey\" ]; then\n  echo 'Survey data from wlan0'\n  echo '\tfrequency:\t2462 MHz [in use]'\n  echo '\tnoise:\t-95 dBm'\n  echo '\tchannel active time:\t12000 ms'\n  echo '\tchannel busy time:\t3400 ms'\nfi\n",
    )
    .unwrap();
    fs::set_permissions(&iw_ok, fs::Permissions::from_mode(0o755)).unwrap();

    let out_path = d.join("drive-diag-wlcore-post90.txt");
    capture_wlcore_post90_with(&out_path, Some(&phy), &iw_ok);
    let body = fs::read_to_string(&out_path).unwrap();
    assert!(body.contains("=== driver_state ==="));
    assert!(body.contains("=== sleep_auth ==="));
    assert!(body.contains("=== station_dump ==="));
    assert!(body.contains("rx bitrate:\t65.0 MBit/s MCS 7"));
    assert!(body.contains("=== survey_dump ==="));
    assert!(body.contains("channel busy time:\t3400 ms"));
    // Verify zero leftover atomic temp files.
    let leftovers: Vec<_> = fs::read_dir(&d)
        .unwrap()
        .flatten()
        .filter(|e| e.file_name().to_string_lossy().contains(".tmp."))
        .collect();
    assert!(leftovers.is_empty());

    // Non-zero exit from `survey dump` must be reported loudly rather than silently omitted.
    let iw_err = d.join("iw-err");
    fs::write(
        &iw_err,
        "#!/bin/sh\nif [ \"$3\" = \"survey\" ]; then\n  echo 'command failed: Operation not supported (-95)' >&2\n  exit 161\nfi\n",
    )
    .unwrap();
    fs::set_permissions(&iw_err, fs::Permissions::from_mode(0o755)).unwrap();
    let err_out = d.join("post90-err.txt");
    capture_wlcore_post90_with(&err_out, None, &iw_err);
    let err_body = fs::read_to_string(&err_out).unwrap();
    assert!(err_body.contains("=== station_dump ===\n(empty)"));
    assert!(err_body.contains(
        "=== survey_dump ===\n(exit=161 err=command failed: Operation not supported (-95))"
    ));

    let _ = fs::remove_dir_all(&d);
}

#[test]
fn ro_mounted_bundle_verifies_ro_then_promotes_rw_syncs_remounts_ro_umounts() {
    let mut ops = RecordingMountOps::with_proc_mounts(
        "/dev/sda1 /run/mzd/usb-bundle/sda1 vfat ro,nosuid,nodev,noexec,relatime 0 0\n",
    );
    let mut warnings = Vec::new();
    let shared_ro: Result<bool, MountFailure> = with_mount_ops(
        &mut ops,
        Path::new("/dev/sda1"),
        Path::new(USB_MOUNT_DIR),
        &mut |w| warnings.push(w.to_owned()),
        |session| {
            let shared = session.shared_ro_mount();
            session.promote_rw()?;
            Ok(shared)
        },
    );
    assert!(shared_ro.unwrap());
    assert!(warnings.is_empty());
    assert_eq!(
        ops.events,
        vec![
            "mount(/dev/sda1,/tmp/mzd-diag-usb,ro)",
            "remount_rw(/tmp/mzd-diag-usb)",
            "sync_fs(/tmp/mzd-diag-usb)",
            "remount_ro(/tmp/mzd-diag-usb)",
            "umount(/tmp/mzd-diag-usb,detach=false)",
        ]
    );
}

#[test]
fn unarmed_swapped_card_never_promotes_rw_and_performs_zero_writes() {
    let mut ops = RecordingMountOps::with_proc_mounts("");
    let mut warnings = Vec::new();
    let err: MountFailure = with_mount_ops::<(), MountFailure>(
        &mut ops,
        Path::new("/dev/sda1"),
        Path::new(USB_MOUNT_DIR),
        &mut |w| warnings.push(w.to_owned()),
        |_session| Err(MountFailure::new("marker_missing", "MZD_DRIVE_DIAG absent")),
    )
    .unwrap_err();
    assert_eq!(err.step, "marker_missing");
    assert!(warnings.is_empty());
    assert_eq!(
        ops.events,
        vec![
            "mount(/dev/sda1,/tmp/mzd-diag-usb,ro)",
            "umount(/tmp/mzd-diag-usb,detach=false)",
        ]
    );
}

#[test]
fn read_only_probe_handles_already_rw_superblock_and_ebusy_without_wedging() {
    // Subcase A: `/proc/mounts` already lists `/dev/sda1` RW -> attaches RW with mounted_rw=false,
    // probes with zero writes, and unmounts without touching `remount_ro` on external mount.
    let mut ops_rw =
        RecordingMountOps::with_proc_mounts("/dev/sda1 /mnt/operator vfat rw,noatime 0 0\n");
    let mut warnings = Vec::new();
    let res: Result<(), MountFailure> = with_mount_ops(
        &mut ops_rw,
        Path::new("/dev/sda1"),
        Path::new(USB_MOUNT_DIR),
        &mut |w| warnings.push(w.to_owned()),
        |_session| Ok(()),
    );
    assert!(res.is_ok());
    assert!(warnings.is_empty());
    assert_eq!(
        ops_rw.events,
        vec![
            "mount(/dev/sda1,/tmp/mzd-diag-usb,rw)",
            "umount(/tmp/mzd-diag-usb,detach=false)",
        ]
    );

    // Subcase B: Race where superblock becomes RW after `/proc/mounts` check -> `mount_ro` hits
    // EBUSY -> falls back to `mount_rw` cleanly without wedging probe.
    let mut ops_race = RecordingMountOps::with_proc_mounts("");
    ops_race.mount_results.push_back(Err(MountFailure {
        step: "mount_ro",
        errno: Some(libc::EBUSY),
        detail: "Device or resource busy".into(),
    }));
    ops_race.mount_results.push_back(Ok(()));
    let res_race: Result<(), MountFailure> = with_mount_ops(
        &mut ops_race,
        Path::new("/dev/sda1"),
        Path::new(USB_MOUNT_DIR),
        &mut |w| warnings.push(w.to_owned()),
        |_session| Ok(()),
    );
    assert!(res_race.is_ok());
    assert_eq!(
        ops_race.events,
        vec![
            "mount(/dev/sda1,/tmp/mzd-diag-usb,ro)",
            "mount(/dev/sda1,/tmp/mzd-diag-usb,rw)",
            "umount(/tmp/mzd-diag-usb,detach=false)",
        ]
    );

    // Subcase C: Flush on a leaked-RW bundle superblock skips redundant `remount_rw` and
    // self-heals the superblock back to RO on drop (`sync_fs -> remount_ro -> umount`).
    let mut ops_heal = RecordingMountOps::with_proc_mounts(
        "/dev/sda1 /run/mzd/usb-bundle/sda1 vfat rw,nosuid,nodev,noexec 0 0\n",
    );
    let res_heal: Result<(), MountFailure> = with_mount_ops(
        &mut ops_heal,
        Path::new("/dev/sda1"),
        Path::new(USB_MOUNT_DIR),
        &mut |w| warnings.push(w.to_owned()),
        |session| session.promote_rw(),
    );
    assert!(res_heal.is_ok());
    assert_eq!(
        ops_heal.events,
        vec![
            "mount(/dev/sda1,/tmp/mzd-diag-usb,rw)",
            "sync_fs(/tmp/mzd-diag-usb)",
            "remount_ro(/tmp/mzd-diag-usb)",
            "umount(/tmp/mzd-diag-usb,detach=false)",
        ]
    );
}

#[test]
fn stale_rw_mount_on_unified_mountpoint_recovers_on_restart_probe() {
    // Simulates crash mid-flush leaving `/dev/sda1` RW at `/tmp/mzd-diag-usb`.
    // Fresh restart probe shares `/tmp/mzd-diag-usb`, clears the stale RW mount (`remount_ro ->
    // umount`), re-reads `/proc/mounts`, and mounts RO cleanly.
    let mut ops = RecordingMountOps::default();
    ops.proc_mounts_reads
        .push_back("/dev/sda1 /tmp/mzd-diag-usb vfat rw,noatime 0 0\n".into());
    ops.proc_mounts_reads.push_back(String::new());
    let mut warnings = Vec::new();
    let res: Result<(), MountFailure> = with_mount_ops(
        &mut ops,
        Path::new("/dev/sda1"),
        Path::new(USB_MOUNT_DIR),
        &mut |w| warnings.push(w.to_owned()),
        |_session| Ok(()),
    );
    assert!(res.is_ok());
    assert!(warnings.is_empty());
    assert_eq!(
        ops.events,
        vec![
            "remount_ro(/tmp/mzd-diag-usb)",
            "umount(/tmp/mzd-diag-usb,detach=false)",
            "mount(/dev/sda1,/tmp/mzd-diag-usb,ro)",
            "umount(/tmp/mzd-diag-usb,detach=false)",
        ]
    );
}

#[test]
fn remount_rw_failure_and_panic_unwinding_always_run_raii_cleanup() {
    let mut ops = RecordingMountOps::with_proc_mounts(
        "/dev/sda1 /run/mzd/usb-bundle/sda1 vfat ro,nosuid,nodev,noexec 0 0\n",
    );
    ops.remount_rw_results.push_back(Err(MountFailure {
        step: "remount_rw",
        errno: Some(libc::EROFS),
        detail: "Read-only file system".into(),
    }));
    let mut warnings = Vec::new();
    let err = with_mount_ops::<(), MountFailure>(
        &mut ops,
        Path::new("/dev/sda1"),
        Path::new(USB_MOUNT_DIR),
        &mut |w| warnings.push(w.to_owned()),
        |session| session.promote_rw(),
    )
    .unwrap_err();
    assert_eq!(err.step, "remount_rw");
    assert_eq!(err.errno, Some(libc::EROFS));
    assert_eq!(
        ops.events,
        vec![
            "mount(/dev/sda1,/tmp/mzd-diag-usb,ro)",
            "remount_rw(/tmp/mzd-diag-usb)",
            "umount(/tmp/mzd-diag-usb,detach=false)",
        ]
    );

    // Unwinding panic after promote_rw must STILL flush, remount_ro, and unmount via Drop.
    let mut panic_ops = RecordingMountOps::with_proc_mounts("");
    let mut panic_warns = Vec::new();
    let caught = catch_unwind(AssertUnwindSafe(|| {
        let _ = with_mount_ops::<(), MountFailure>(
            &mut panic_ops,
            Path::new("/dev/sda1"),
            Path::new(USB_MOUNT_DIR),
            &mut |w| panic_warns.push(w.to_owned()),
            |session| {
                session.promote_rw()?;
                panic!("simulated mid-flush panic");
            },
        );
    }));
    assert!(caught.is_err());
    assert!(panic_warns.is_empty());
    assert_eq!(
        panic_ops.events,
        vec![
            "mount(/dev/sda1,/tmp/mzd-diag-usb,ro)",
            "remount_rw(/tmp/mzd-diag-usb)",
            "sync_fs(/tmp/mzd-diag-usb)",
            "remount_ro(/tmp/mzd-diag-usb)",
            "umount(/tmp/mzd-diag-usb,detach=false)",
        ]
    );
}

#[test]
fn cleanup_retries_only_transient_errnos_and_emits_fallback_warnings() {
    // Retryable EBUSY retries 3x with 2 pauses before falling back.
    let mut busy_ops = RecordingMountOps::with_proc_mounts("");
    for _ in 0..3 {
        busy_ops.remount_ro_results.push_back(Err(MountFailure {
            step: "remount_ro",
            errno: Some(libc::EBUSY),
            detail: "busy".into(),
        }));
    }
    for _ in 0..3 {
        busy_ops.umount_results.push_back(Err(MountFailure {
            step: "umount",
            errno: Some(libc::EBUSY),
            detail: "busy".into(),
        }));
    }
    busy_ops.umount_results.push_back(Ok(())); // MNT_DETACH succeeds
    let mut busy_warns = Vec::new();
    let _ = with_mount_ops::<(), MountFailure>(
        &mut busy_ops,
        Path::new("/dev/sda1"),
        Path::new(USB_MOUNT_DIR),
        &mut |w| busy_warns.push(w.to_owned()),
        |session| session.promote_rw(),
    );
    assert_eq!(
        busy_ops
            .events
            .iter()
            .filter(|e| e.as_str() == "retry_pause")
            .count(),
        4
    );
    assert!(busy_ops.events.contains(&"global_sync".to_owned()));
    assert!(
        busy_ops
            .events
            .contains(&"umount(/tmp/mzd-diag-usb,detach=true)".to_owned())
    );
    assert!(busy_warns.iter().any(|w| w.contains("step=remount_ro")));
    assert!(busy_warns.iter().any(|w| w.contains("fallback=MNT_DETACH")));

    // Terminal EIO / EINVAL must NOT waste 100 ms sleeping on retries.
    let mut term_ops = RecordingMountOps::with_proc_mounts("");
    term_ops.remount_ro_results.push_back(Err(MountFailure {
        step: "remount_ro",
        errno: Some(libc::EIO),
        detail: "I/O error".into(),
    }));
    term_ops.umount_results.push_back(Err(MountFailure {
        step: "umount",
        errno: Some(libc::EINVAL),
        detail: "Invalid argument".into(),
    }));
    term_ops.umount_results.push_back(Ok(()));
    let mut term_warns = Vec::new();
    let _ = with_mount_ops::<(), MountFailure>(
        &mut term_ops,
        Path::new("/dev/sda1"),
        Path::new(USB_MOUNT_DIR),
        &mut |w| term_warns.push(w.to_owned()),
        |session| session.promote_rw(),
    );
    assert_eq!(
        term_ops
            .events
            .iter()
            .filter(|e| e.as_str() == "retry_pause")
            .count(),
        0,
        "terminal errors must fail fast without sleeping"
    );
    assert!(term_ops.events.contains(&"global_sync".to_owned()));
    assert!(
        term_ops
            .events
            .contains(&"umount(/tmp/mzd-diag-usb,detach=true)".to_owned())
    );
}

#[test]
fn proc_mounts_parsing_handles_ro_rw_utf8_and_high_octal_without_overflow() {
    let table = "\
/dev/mmcblk0p4 /mnt/p3-persist ext4 rw,noatime,errors=remount-ro 0 0
/dev/sda10 /run/mzd/usb-bundle/sda10 vfat ro,nosuid,nodev,noexec 0 0
/dev/sda1 /run/mzd/usb-bundle/my\\040caf\\303\\251 vfat ro,nosuid,nodev,noexec 0 0
/dev/sdb1 /tmp/mzd-diag-usb vfat rw,noatime 0 0
";
    assert_eq!(
        unescape_proc_mount_field("/run/mzd/usb-bundle/my\\040caf\\303\\251"),
        "/run/mzd/usb-bundle/my café"
    );
    // Raw UTF-8 passes through unchanged; out-of-range octal (> \377) does not overflow u8.
    assert_eq!(unescape_proc_mount_field("/mnt/café"), "/mnt/café");
    assert_eq!(unescape_proc_mount_field("/mnt/\\777"), "/mnt/\\777");

    assert!(is_dev_mounted_ro(table, Path::new("/dev/sda1")));
    assert!(is_dev_mounted_ro(table, Path::new("/dev/sda10")));
    assert!(!is_dev_mounted_ro(table, Path::new("/dev/sdb1")));
    assert!(is_dev_mounted_rw(table, Path::new("/dev/sdb1")));
    assert!(!is_dev_mounted_rw(table, Path::new("/dev/sda1")));
    assert!(!is_dev_mounted_ro(table, Path::new("/dev/mmcblk0p4")));
    assert!(is_mountpoint_active(
        table,
        Path::new("/run/mzd/usb-bundle/my café")
    ));
    assert!(is_mountpoint_active(table, Path::new(USB_MOUNT_DIR)));
    assert!(!is_mountpoint_active(
        table,
        Path::new("/tmp/mzd-diag-probe")
    ));

    // Both SIGUSR1 ACC-OFF quiesce and SIGTERM shutdown enforce SHUTDOWN_LOCK_TIMEOUT (250 ms).
    assert_eq!(flush_lock_timeout(true, false), SHUTDOWN_LOCK_TIMEOUT);
    assert_eq!(flush_lock_timeout(false, true), SHUTDOWN_LOCK_TIMEOUT);
    assert_eq!(flush_lock_timeout(true, true), SHUTDOWN_LOCK_TIMEOUT);
    assert_eq!(flush_lock_timeout(false, false), DEFAULT_LOCK_TIMEOUT);
}

#[test]
fn usb_lock_enforces_flock_timeout_and_rejects_symlinks() {
    let d = tmp_dir("lock");
    let lock_path = d.join("usb-fat32.lock");

    let held = OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(&lock_path)
        .unwrap();
    // SAFETY: Valid open fd owned by `held`.
    assert_eq!(unsafe { libc::flock(held.as_raw_fd(), libc::LOCK_EX) }, 0);

    let busy = acquire_usb_lock(&lock_path, Duration::from_millis(60))
        .err()
        .expect("must fail when another fd holds LOCK_EX");
    assert_eq!(busy.step, "flock");
    assert!(matches!(
        busy.errno,
        Some(e) if e == libc::EWOULDBLOCK || e == libc::EAGAIN
    ));

    drop(held);
    let guard = acquire_usb_lock(&lock_path, Duration::from_millis(100)).unwrap();
    drop(guard);

    // Symlink lock path must be rejected fail-closed.
    let link_lock = d.join("link.lock");
    symlink(&lock_path, &link_lock).unwrap();
    assert!(acquire_usb_lock(&link_lock, Duration::from_millis(50)).is_err());

    // Symlink mountpoint and regular-file mountpoint must be rejected fail-closed.
    let real_mnt = d.join("real-mnt");
    fs::create_dir_all(&real_mnt).unwrap();
    let link_mnt = d.join("link-mnt");
    symlink(&real_mnt, &link_mnt).unwrap();
    assert!(ensure_mount_dir_nofollow(&link_mnt).is_err());
    assert!(ensure_mount_dir_nofollow(&lock_path).is_err());
    assert!(ensure_mount_dir_nofollow(&d.join("new-mnt")).is_ok());

    let _ = fs::remove_dir_all(&d);
}

#[test]
fn transient_probe_errors_are_never_negative_cached_and_logs_are_edge_deduped() {
    let entry = SdSysfsEntry {
        dev: PathBuf::from("/dev/sda1"),
        sectors: 62_914_560,
        write_protected: false,
    };
    let mut cache = UsbProbeCache::default();
    let mut log = EdgeLogger::buffered();

    // Scan 1 & 2: transient boot-sector read error -> logged ONCE, NOT cached.
    for t in [5, 10] {
        let found = probe_usb_entries_with(
            std::slice::from_ref(&entry),
            &mut cache,
            &mut log,
            t,
            "usb",
            |_| FatBootSector::ReadError {
                errno: Some(libc::EIO),
                detail: "I/O error".into(),
            },
            |_| unreachable!("must not mount on boot sector read error"),
        );
        assert!(found.is_none());
        assert!(cache.should_probe(&entry.dev, entry.sectors));
    }
    assert_eq!(log.lines().len(), 1);
    assert!(log.lines()[0].contains("DRIVE_DIAG_ERR:"));
    assert!(log.lines()[0].contains("step=boot_sector"));

    // Scan 3 & 4: transient mount EBUSY -> logged ONCE, NOT cached.
    let mut mount_calls = 0usize;
    for t in [15, 20] {
        let found = probe_usb_entries_with(
            std::slice::from_ref(&entry),
            &mut cache,
            &mut log,
            t,
            "usb",
            |_| FatBootSector::Fat,
            |_| {
                mount_calls += 1;
                Err(MountFailure {
                    step: "mount_ro",
                    errno: Some(libc::EBUSY),
                    detail: "Device or resource busy".into(),
                })
            },
        );
        assert!(found.is_none());
        assert!(cache.should_probe(&entry.dev, entry.sectors));
    }
    assert_eq!(
        mount_calls, 2,
        "must retry on next scan after transient error"
    );
    assert_eq!(log.lines().len(), 2);
    assert!(log.lines()[1].contains("DRIVE_DIAG_ERR:"));
    assert!(log.lines()[1].contains("step=probe"));
    assert!(log.lines()[1].contains(&format!("errno={}", libc::EBUSY)));

    // Scan 5: mount succeeds and finds MZD_DRIVE_DIAG -> ARMS!
    let found = probe_usb_entries_with(
        std::slice::from_ref(&entry),
        &mut cache,
        &mut log,
        25,
        "usb",
        |_| FatBootSector::Fat,
        |_| Ok(MarkerCheck::Present),
    );
    assert_eq!(found, Some((entry.dev.clone(), entry.sectors)));
    assert_eq!(log.lines().len(), 3);
    assert!(log.lines()[2].contains("DRIVE_DIAG_ARMED: t=25s target=/dev/sda1 mode=usb"));
}

#[test]
fn confirmed_non_diag_non_fat_and_write_protected_cards_cached_and_deduped() {
    let ro_card = SdSysfsEntry {
        dev: PathBuf::from("/dev/sda1"),
        sectors: 500_692_992,
        write_protected: true,
    };
    let non_fat = SdSysfsEntry {
        dev: PathBuf::from("/dev/sdb1"),
        sectors: 125_000_000,
        write_protected: false,
    };
    let no_marker = SdSysfsEntry {
        dev: PathBuf::from("/dev/sdc1"),
        sectors: 31_000_000,
        write_protected: false,
    };
    let mut cache = UsbProbeCache::default();
    let mut log = EdgeLogger::buffered();
    let mut fat_reads = Vec::new();
    let mut mount_probes = Vec::new();

    for t in [7, 12, 17] {
        let found = probe_usb_entries_with(
            &[ro_card.clone(), non_fat.clone(), no_marker.clone()],
            &mut cache,
            &mut log,
            t,
            "usb",
            |dev| {
                fat_reads.push(dev.to_path_buf());
                if dev == Path::new("/dev/sdb1") {
                    FatBootSector::NonFat("exfat")
                } else {
                    FatBootSector::Fat
                }
            },
            |dev| {
                mount_probes.push(dev.to_path_buf());
                Ok(MarkerCheck::Absent)
            },
        );
        assert!(found.is_none());
    }

    // ro=1 card NEVER touched via boot-sector read or mount; non_fat and no_marker each probed ONCE!
    assert_eq!(
        fat_reads,
        vec![PathBuf::from("/dev/sdb1"), PathBuf::from("/dev/sdc1")]
    );
    assert_eq!(mount_probes, vec![PathBuf::from("/dev/sdc1")]);
    assert_eq!(log.lines().len(), 3);
    assert!(log.lines()[0].contains("dev=/dev/sda1 reason=write_protected ro=1 sectors=500692992"));
    assert!(log.lines()[1].contains("dev=/dev/sdb1 reason=non_fat fs=exfat"));
    assert!(log.lines()[2].contains("dev=/dev/sdc1 reason=no_marker"));

    // Unplug all cards, then re-insert sda1 with write-protect switch OFF -> arms immediately!
    let _ = probe_usb_entries_with(
        &[],
        &mut cache,
        &mut log,
        22,
        "usb",
        |_| unreachable!(),
        |_| unreachable!(),
    );
    let rw_card = SdSysfsEntry {
        write_protected: false,
        ..ro_card
    };
    let armed = probe_usb_entries_with(
        &[rw_card],
        &mut cache,
        &mut log,
        27,
        "hotplug",
        |_| FatBootSector::Fat,
        |_| Ok(MarkerCheck::Present),
    );
    assert_eq!(armed, Some((PathBuf::from("/dev/sda1"), 500_692_992)));
    assert!(
        log.lines()
            .last()
            .unwrap()
            .contains("DRIVE_DIAG_ARMED: t=27s target=/dev/sda1 mode=hotplug")
    );
}

#[test]
fn sd_sysfs_filtering_boot_sector_detection_and_marker_checks() {
    let names = vec![
        "mmcblk0".into(),
        "mmcblk0p1".into(),
        "mtd0".into(),
        "ffx00".into(),
        "loop0".into(),
        "sda".into(),
        "sda1".into(),
        "sdb".into(),
    ];
    let filtered = filter_sd_device_names(&names);
    assert_eq!(
        filtered,
        vec![
            ("sda1".to_owned(), "sda".to_owned()),
            ("sdb".to_owned(), "sdb".to_owned()),
        ]
    );

    let d = tmp_dir("sysfs");
    let sys = d.join("sys_block");
    // Removable write-protected partitioned SD card (matches real-car sda/sda1).
    fs::create_dir_all(sys.join("sda/sda1")).unwrap();
    fs::write(sys.join("sda/removable"), "1\n").unwrap();
    fs::write(sys.join("sda/ro"), "1\n").unwrap();
    fs::write(sys.join("sda/sda1/size"), "500692992\n").unwrap();
    let sda1 = inspect_sd_sysfs_entry(PathBuf::from("/dev/sda1"), "sda1", "sda", &sys).unwrap();
    assert!(sda1.write_protected);
    assert_eq!(sda1.sectors, 500_692_992);

    // Partition-level ro=1 is also honored even when disk ro=0.
    fs::create_dir_all(sys.join("sdb/sdb1")).unwrap();
    fs::write(sys.join("sdb/removable"), "1\n").unwrap();
    fs::write(sys.join("sdb/ro"), "0\n").unwrap();
    fs::write(sys.join("sdb/sdb1/ro"), "1\n").unwrap();
    fs::write(sys.join("sdb/sdb1/size"), "2048\n").unwrap();
    let sdb1 = inspect_sd_sysfs_entry(PathBuf::from("/dev/sdb1"), "sdb1", "sdb", &sys).unwrap();
    assert!(sdb1.write_protected);

    // Non-removable and zero-sector empty readers are ignored.
    fs::create_dir_all(sys.join("sdc")).unwrap();
    fs::write(sys.join("sdc/removable"), "0\n").unwrap();
    fs::write(sys.join("sdc/size"), "10000\n").unwrap();
    assert!(inspect_sd_sysfs_entry(PathBuf::from("/dev/sdc"), "sdc", "sdc", &sys).is_none());

    fs::create_dir_all(sys.join("sdd")).unwrap();
    fs::write(sys.join("sdd/removable"), "1\n").unwrap();
    fs::write(sys.join("sdd/size"), "0\n").unwrap();
    assert!(inspect_sd_sysfs_entry(PathBuf::from("/dev/sdd"), "sdd", "sdd", &sys).is_none());

    // Boot sector classification: FAT32, exFAT, ext4, missing file ReadError.
    let mut exfat = vec![0u8; 512];
    exfat[3..11].copy_from_slice(b"EXFAT   ");
    exfat[510] = 0x55;
    exfat[511] = 0xAA;
    let exfat_img = d.join("exfat.img");
    fs::write(&exfat_img, &exfat).unwrap();
    assert_eq!(
        inspect_fat_boot_sector(&exfat_img),
        FatBootSector::NonFat("exfat")
    );

    let mut ext4 = vec![0u8; 2048];
    ext4[1080] = 0x53;
    ext4[1081] = 0xEF;
    let ext4_img = d.join("ext4.img");
    fs::write(&ext4_img, &ext4).unwrap();
    assert_eq!(
        inspect_fat_boot_sector(&ext4_img),
        FatBootSector::NonFat("extfs")
    );

    assert!(matches!(
        inspect_fat_boot_sector(&d.join("missing.img")),
        FatBootSector::ReadError { .. }
    ));

    // Marker checks: absent, regular file, symlink, directory.
    let mnt = d.join("mnt");
    fs::create_dir_all(&mnt).unwrap();
    assert_eq!(check_diag_marker(&mnt).unwrap(), MarkerCheck::Absent);
    fs::write(mnt.join("MZD_DRIVE_DIAG"), b"").unwrap();
    assert_eq!(check_diag_marker(&mnt).unwrap(), MarkerCheck::Present);
    fs::remove_file(mnt.join("MZD_DRIVE_DIAG")).unwrap();
    fs::create_dir_all(mnt.join("MZD_DRIVE_DIAG")).unwrap();
    assert_eq!(check_diag_marker(&mnt).unwrap(), MarkerCheck::NotRegular);
    fs::remove_dir(mnt.join("MZD_DRIVE_DIAG")).unwrap();
    symlink("/etc/passwd", mnt.join("MZD_DRIVE_DIAG")).unwrap();
    assert_eq!(check_diag_marker(&mnt).unwrap(), MarkerCheck::NotRegular);

    // EdgeLogger flush OK / error dedup / recovery lines.
    let mut log = EdgeLogger::buffered();
    log.note_flush_ok("/dev/sda1", 10, "boot-001", true);
    log.note_flush_ok("/dev/sda1", 40, "boot-001", true); // steady-state silent
    log.note_flush_err("/dev/sda1", 70, "mount:flock:errno=11".into(), "busy");
    log.note_flush_err("/dev/sda1", 100, "mount:flock:errno=11".into(), "busy"); // deduped
    log.note_flush_ok("/dev/sda1", 130, "boot-001", true); // recovery logged
    assert_eq!(log.lines().len(), 3);
    assert!(
        log.lines()[0]
            .contains("DRIVE_DIAG_FLUSH_OK: t=10s target=/dev/sda1 dir=boot-001 ro_remount=true")
    );
    assert!(log.lines()[1].contains("DRIVE_DIAG_ERR: t=70s target=/dev/sda1 step=flush err=busy"));
    assert!(log.lines()[2].contains("recovered=true"));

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

    // Verify failed primary boot_dir write propagates Err without advancing delta offset.
    let ro_usb = d.join("ro-usb");
    let mut ro_st = FlushState::default();
    let ro_stage = d.join("ro-stage");
    fs::create_dir_all(&ro_stage).unwrap();
    fs::write(ro_stage.join("wifi-1hz.jsonl"), "{\"ts_s\":1}\n").unwrap();
    let ro_boot = ro_st
        .flush_to_root(&ro_usb, &ro_stage, &d.join("no-prev"), &svcs, false)
        .unwrap();
    fs::write(
        ro_stage.join("wifi-1hz.jsonl"),
        "{\"ts_s\":1}\n{\"ts_s\":2}\n",
    )
    .unwrap();
    fs::set_permissions(
        ro_boot.join("wifi-1hz.jsonl"),
        fs::Permissions::from_mode(0o444),
    )
    .unwrap();
    assert!(
        ro_st
            .flush_to_root(&ro_usb, &ro_stage, &d.join("no-prev"), &svcs, false)
            .is_err()
    );
    fs::set_permissions(
        ro_boot.join("wifi-1hz.jsonl"),
        fs::Permissions::from_mode(0o644),
    )
    .unwrap();
    ro_st
        .flush_to_root(&ro_usb, &ro_stage, &d.join("no-prev"), &svcs, false)
        .unwrap();
    assert_eq!(
        fs::read_to_string(ro_boot.join("wifi-1hz.jsonl")).unwrap(),
        "{\"ts_s\":1}\n{\"ts_s\":2}\n",
        "offset must not advance when primary write fails"
    );

    let mut fat = vec![0u8; 512];
    fat[82..87].copy_from_slice(b"FAT32");
    fat[510] = 0x55;
    fat[511] = 0xAA;
    let img = d.join("fat.img");
    fs::write(&img, &fat).unwrap();
    assert_eq!(inspect_fat_boot_sector(&img), FatBootSector::Fat);
    let _ = fs::remove_dir_all(&d);
}
