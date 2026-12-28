// SPDX-License-Identifier: GPL-3.0-or-later
//! Unit tests for `mzdd` startup, CLI/path resolvers, runtime markers, teardown controller, and
//! LVDS sleep-dark synchronization.

use crate::cli::{
    build_vip_capture_config, resolve_gnss_dev_path, resolve_guest_storage_config,
    resolve_prewake_config, resolve_stock_backup_path, resolve_two_stage_lifecycle_caps,
    DEFAULT_GUEST_QUOTA_BYTES, P3_GUEST_QUOTA_CAP_BYTES, P3_GUEST_QUOTA_FALLBACK_BYTES,
};
use crate::lvds_sync::{
    clear_runtime_marker_if_regular, compute_lvds_sleep_dark, post_dispatch_lvds_sync,
    pre_dispatch_lvds_blank, write_runtime_marker_atomic, GUEST_READY_MARKER_NAME,
};
use crate::teardown::{PowerTeardownController, PowerTeardownOps};
use mzd_hal_mazda_gen1::vip_capture::DEFAULT_VIP_CAPTURE_MAX_BYTES;
use mzd_protocol::{
    AckStatus, GuestStorageBacking, HalClient, HalCommand, HalFrame, ReverseSource, SimInject,
    StateShmReader, HAL_SOCK_FILE, MAX_POWER_HOLD_MS, STATE_SHM_FILE,
};
use mzdd_core::engine::{EngineConfig, MzdCoreEngine};
use mzdd_core::power::PREWAKE_DEFAULT_HOLD_MS;
use mzdd_core::reverse::DualSourceReverse;
use mzdd_core::server::MzdRuntimeServer;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU16, AtomicU32, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

#[test]
fn mzdd_startup_to_socket_under_20ms_and_sim_inject_fails_closed() {
    let us = (SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_micros()
        % 1_000_000) as u32;
    let run_dir = PathBuf::from(format!("/tmp/mzdd-t-{}-{us}", std::process::id()));
    let guest_dir = run_dir.join("guest");

    let t0 = Instant::now();
    let dual_rev = Arc::new(DualSourceReverse::new());
    let cfg = EngineConfig {
        allow_sim_inject: false,
        guest_storage_path: guest_dir.to_string_lossy().into_owned(),
        ..Default::default()
    };
    let eng = MzdCoreEngine::new(cfg, dual_rev);
    let mut srv = MzdRuntimeServer::bind(&run_dir, guest_dir, eng).expect("bind mzdd");
    let startup_ms = t0.elapsed().as_millis();
    assert!(
        startup_ms < 20,
        "mzdd startup-to-socket exceeded 20 ms gate: {startup_ms} ms"
    );

    let shm = StateShmReader::open(&run_dir.join(STATE_SHM_FILE)).expect("shm");
    assert!(shm.try_read().is_some());

    let stop = Arc::new(AtomicBool::new(false));
    let stop_bg = Arc::clone(&stop);
    let h = std::thread::spawn(move || {
        while !stop_bg.load(Ordering::Relaxed) {
            srv.wait_readable(5);
            let _ = srv.poll_sockets();
        }
    });

    let mut cli = HalClient::connect(&run_dir.join(HAL_SOCK_FILE)).expect("connect");
    assert!(matches!(cli.recv().expect("hello"), HalFrame::Hello(_)));
    for _ in 0..9 {
        assert!(matches!(cli.recv().expect("evt"), HalFrame::Event(_)));
    }

    cli.send_cmd(
        99,
        true,
        HalCommand::SimInject(SimInject::Reverse {
            engaged: true,
            source: ReverseSource::Sim,
        }),
    )
    .expect("send");
    let ack = match cli.recv().expect("ack") {
        HalFrame::Ack { id: 99, ack } => ack,
        other => panic!("expected ack, got {other:?}"),
    };
    assert_eq!(ack.status, AckStatus::Unsupported);
    assert!(!shm.read().is_reverse());

    stop.store(true, Ordering::Relaxed);
    let _ = h.join();
    let _ = std::fs::remove_dir_all(&run_dir);
}

#[test]
fn vip_capture_cli_builder_handles_defaults_targeted_ids_and_invalid_specs() {
    assert!(build_vip_capture_config(None, Some("all"), None, None).is_none());

    let cfg = build_vip_capture_config(
        Some(PathBuf::from("/tmp/vip.jsonl")),
        Some("0x0176,0x0131,0x0123"),
        Some(2 * 1024 * 1024),
        Some(1_000),
    )
    .expect("capture config");
    assert!(cfg.unthrottled.is_unthrottled(0x0176));
    assert!(cfg.unthrottled.is_unthrottled(0x0131));
    assert!(cfg.unthrottled.is_unthrottled(0x0123));
    assert!(!cfg.unthrottled.is_unthrottled(0x0100));
    assert_eq!(cfg.effective_max_bytes(), 2 * 1024 * 1024);

    // Invalid unthrottled spec falls back cleanly to default throttled capture (fail-safe).
    let fallback = build_vip_capture_config(
        Some(PathBuf::from("/tmp/vip.jsonl")),
        Some("0x9999"),
        None,
        None,
    )
    .expect("fallback config");
    assert!(!fallback.unthrottled.all);
    assert!(fallback.unthrottled.ids.is_empty());
    assert_eq!(
        fallback.effective_max_bytes(),
        DEFAULT_VIP_CAPTURE_MAX_BYTES
    );
}

#[test]
fn resolve_stock_backup_path_prefers_explicit_then_default_then_runtime_fallback() {
    let base = std::env::temp_dir().join(format!(
        "mzdd-stock-backup-resolve-test-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&base).unwrap();
    let default_p = base.join("lib-stock.bin");
    let fallback_p = base.join("run-stock.bin");
    let explicit_p = base.join("custom-stock.bin");
    let link_p = base.join("symlink-stock.bin");

    // Neither exists -> returns default path cleanly.
    assert_eq!(
        resolve_stock_backup_path(None, &default_p, &fallback_p),
        default_p
    );

    // Runtime fallback exists (Path A switch_root case) -> selects fallback.
    std::fs::write(&fallback_p, b"TOOB").unwrap();
    assert_eq!(
        resolve_stock_backup_path(None, &default_p, &fallback_p),
        fallback_p
    );

    // Explicit --stock-backup always wins verbatim, even if non-existent.
    assert_eq!(
        resolve_stock_backup_path(Some(explicit_p.clone()), &default_p, &fallback_p),
        explicit_p
    );

    // Symlinked runtime fallback is rejected fail-closed.
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(&fallback_p, &link_p).unwrap();
        assert_eq!(
            resolve_stock_backup_path(None, &default_p, &link_p),
            default_p
        );
    }

    // Default exists -> default wins over runtime fallback.
    std::fs::write(&default_p, b"TOOB").unwrap();
    assert_eq!(
        resolve_stock_backup_path(None, &default_p, &fallback_p),
        default_p
    );

    let _ = std::fs::remove_dir_all(&base);
}

#[test]
fn resolve_guest_storage_config_distinguishes_two_stage_p4_and_volatile_memory() {
    // 1. Live-USB Try ALWAYS reports volatile Memory (even if p4 exists!).
    assert_eq!(
        resolve_guest_storage_config(true, true, Some(1024 * 1024 * 1024)),
        (GuestStorageBacking::Memory, DEFAULT_GUEST_QUOTA_BYTES)
    );
    // 2. Installed Two-Stage p4 persistence caps statvfs available bytes at 256 MiB.
    assert_eq!(
        resolve_guest_storage_config(false, true, Some(900 * 1024 * 1024)),
        (GuestStorageBacking::Boot1, P3_GUEST_QUOTA_CAP_BYTES)
    );
    // 3. Installed Two-Stage p4 persistence reports exact lower free space honestly.
    assert_eq!(
        resolve_guest_storage_config(false, true, Some(12 * 1024 * 1024)),
        (GuestStorageBacking::Boot1, 12 * 1024 * 1024)
    );
    // 4. Installed Two-Stage p4 persistence falls back to 64 MiB if statvfs unavailable.
    assert_eq!(
        resolve_guest_storage_config(false, true, None),
        (GuestStorageBacking::Boot1, P3_GUEST_QUOTA_FALLBACK_BYTES)
    );
    // 5. Missing Two-Stage p4 persistence reports volatile Memory (legacy boot1 vault retired).
    assert_eq!(
        resolve_guest_storage_config(false, false, None),
        (GuestStorageBacking::Memory, DEFAULT_GUEST_QUOTA_BYTES)
    );
}

#[test]
fn two_stage_lifecycle_caps_enables_install_and_uninstall_without_split_toob_backup() {
    // 1. Installed Two-Stage car without Split-TOOB `/lib/stock/ffx00-stock.bin`:
    //    factory Stock lives on kernel-RO p3:/mzd-boot/factory/ -> both caps enabled!
    assert_eq!(
        resolve_two_stage_lifecycle_caps(false, true, false),
        (true, true)
    );
    // 2. Live-USB Try on Bone-Stock car: zero-write Try (stock_backup_verified=false)
    //    with clean RebootStock enabled.
    assert_eq!(
        resolve_two_stage_lifecycle_caps(true, false, false),
        (false, true)
    );
    // 3. Live-USB Try on an already-installed Two-Stage car: keeps destructive
    //    stock_backup_verified=false in Try mode while RebootStock stays enabled.
    assert_eq!(
        resolve_two_stage_lifecycle_caps(true, true, false),
        (false, true)
    );
    // 4. Neither installed Two-Stage nor Live-USB nor backup file: fails closed.
    assert_eq!(
        resolve_two_stage_lifecycle_caps(false, false, false),
        (false, false)
    );
    // 5. Explicit verified stock backup file still satisfies both caps.
    assert_eq!(
        resolve_two_stage_lifecycle_caps(false, false, true),
        (true, true)
    );
}

#[test]
fn runtime_marker_atomic_creates_clears_and_rejects_symlinks() {
    let base = std::env::temp_dir().join(format!(
        "mzdd-marker-test-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos()
    ));
    std::fs::create_dir_all(&base).unwrap();

    write_runtime_marker_atomic(&base, GUEST_READY_MARKER_NAME).expect("write marker");
    assert!(base.join(GUEST_READY_MARKER_NAME).is_file());
    // Overwriting existing regular marker succeeds atomically.
    write_runtime_marker_atomic(&base, GUEST_READY_MARKER_NAME).expect("rewrite marker");

    clear_runtime_marker_if_regular(&base, GUEST_READY_MARKER_NAME);
    assert!(!base.join(GUEST_READY_MARKER_NAME).exists());

    #[cfg(unix)]
    {
        let decoy = base.join("decoy");
        std::fs::write(&decoy, b"keep").unwrap();
        let sym = base.join(GUEST_READY_MARKER_NAME);
        std::os::unix::fs::symlink(&decoy, &sym).unwrap();
        assert!(
            write_runtime_marker_atomic(&base, GUEST_READY_MARKER_NAME).is_err(),
            "must refuse symlink destination"
        );
        clear_runtime_marker_if_regular(&base, GUEST_READY_MARKER_NAME);
        assert!(
            std::fs::symlink_metadata(&sym).is_ok(),
            "must refuse to unlink symlink"
        );
        assert_eq!(std::fs::read(&decoy).unwrap(), b"keep");
    }

    let _ = std::fs::remove_dir_all(&base);
}

#[test]
fn prewake_config_defaults_on_45s_and_honors_env_cli_overrides_and_clamps() {
    // Default: Door-Open Stealth Pre-Wake enabled with 45 s timeout.
    assert_eq!(
        resolve_prewake_config(None, None, None, None),
        (true, PREWAKE_DEFAULT_HOLD_MS)
    );
    assert_eq!(PREWAKE_DEFAULT_HOLD_MS, 45_000);

    // MZD_ENABLE_PREWAKE=0 disables; any other value keeps enabled.
    assert_eq!(
        resolve_prewake_config(Some("0"), None, None, None),
        (false, 45_000)
    );
    assert_eq!(
        resolve_prewake_config(Some(" 0 "), None, None, None),
        (false, 45_000)
    );
    assert_eq!(
        resolve_prewake_config(Some("1"), None, None, None),
        (true, 45_000)
    );

    // CLI --disable-prewake / --enable-prewake overrides env var.
    assert_eq!(
        resolve_prewake_config(Some("1"), None, Some(false), None),
        (false, 45_000)
    );
    assert_eq!(
        resolve_prewake_config(Some("0"), None, Some(true), None),
        (true, 45_000)
    );

    // MZD_PREWAKE_TIMEOUT_MS & --prewake-timeout-ms parse positive ms, clamp > MAX_POWER_HOLD_MS,
    // and ignore invalid/zero values cleanly.
    assert_eq!(
        resolve_prewake_config(None, Some("35000"), None, None),
        (true, 35_000)
    );
    assert_eq!(
        resolve_prewake_config(None, Some("35000"), None, Some("20000")),
        (true, 20_000)
    );
    assert_eq!(
        resolve_prewake_config(None, Some("90000"), None, None),
        (true, u64::from(MAX_POWER_HOLD_MS))
    );
    assert_eq!(
        resolve_prewake_config(None, Some("0"), None, Some("not-a-number")),
        (true, 45_000)
    );
}

#[test]
fn resolve_gnss_dev_path_supports_default_explicit_and_disabled() {
    assert_eq!(resolve_gnss_dev_path(Some("none")), None);
    assert_eq!(resolve_gnss_dev_path(Some(" OFF ")), None);
    assert_eq!(resolve_gnss_dev_path(Some("disabled")), None);
    assert_eq!(resolve_gnss_dev_path(Some("0")), None);
    assert_eq!(
        resolve_gnss_dev_path(Some("/dev/pts/42")),
        Some(PathBuf::from("/dev/pts/42"))
    );
    #[cfg(target_os = "linux")]
    assert_eq!(
        resolve_gnss_dev_path(None),
        Some(PathBuf::from(mzd_hal_mazda_gen1::linux_hw::UART3_GNSS_DEV))
    );
    #[cfg(not(target_os = "linux"))]
    assert_eq!(resolve_gnss_dev_path(None), None);
}

#[derive(Default)]
struct MockPowerTeardownOps {
    hostapd_pid: Option<libc::pid_t>,
    wlan0_was_up: bool,
    diag_pid: Option<libc::pid_t>,
    dump_ok: bool,
    events: Vec<String>,
    last_recover_gen: Option<(Arc<AtomicU64>, u64)>,
    last_dump_contents: Option<String>,
}

impl PowerTeardownOps for MockPowerTeardownOps {
    fn stop_hostapd(&mut self) -> Option<libc::pid_t> {
        self.events
            .push(format!("stop_hostapd:{:?}", self.hostapd_pid));
        self.hostapd_pid
    }

    fn bring_wlan0_down(&mut self) -> Result<bool, String> {
        self.events
            .push(format!("wlan0_down:{}", self.wlan0_was_up));
        Ok(self.wlan0_was_up)
    }

    fn recover_wifi_ap_async(
        &mut self,
        prev_hostapd_pid: Option<libc::pid_t>,
        recover_gen: Arc<AtomicU64>,
        expected_gen: u64,
    ) -> bool {
        self.events.push(format!(
            "recover_ap:prev={prev_hostapd_pid:?}:gen={expected_gen}"
        ));
        self.last_recover_gen = Some((recover_gen, expected_gen));
        true
    }

    fn has_drive_diag_pid(&mut self) -> bool {
        self.diag_pid.is_some()
    }

    fn dump_flight_recorder(&mut self, flight: &mzdd_core::flight::FlightRecorder) -> bool {
        self.events.push(format!("dump_flight:{}", self.dump_ok));
        self.last_dump_contents = Some(flight.dump_text());
        self.dump_ok
    }

    fn signal_drive_diag_quiesce(&mut self) -> Option<libc::pid_t> {
        self.events
            .push(format!("diag_sigusr1:{:?}", self.diag_pid));
        self.diag_pid
    }

    fn wait_drive_diag_flushed(&mut self, pid: Option<libc::pid_t>) -> bool {
        self.events.push(format!("diag_wait:{pid:?}"));
        true
    }

    fn quiesce_p3_persist_ro(&mut self) -> bool {
        self.events.push("p3_ro".to_owned());
        true
    }

    fn resume_p3_persist_rw(&mut self) -> bool {
        self.events.push("p3_rw".to_owned());
        true
    }
}

#[test]
fn power_teardown_controller_recovers_wifi_ap_and_keeps_diag_alive_on_cancelled_acc_off() {
    let ops = MockPowerTeardownOps {
        hostapd_pid: Some(412),
        wlan0_was_up: true,
        diag_pid: Some(508),
        dump_ok: true,
        ..Default::default()
    };
    let mut ctrl = PowerTeardownController::with_ops(ops);
    let mut flight = mzdd_core::flight::FlightRecorder::default();

    // 1. Starter crank-sag > 3 s -> ShutdownRequested triggers AP teardown + non-exiting SIGUSR1.
    assert!(ctrl.enter_quiesce(&mut flight, 500));
    assert!(
        !ctrl.enter_quiesce(&mut flight, 600),
        "enter_quiesce must be idempotent"
    );
    assert_eq!(
        ctrl.ops.events,
        vec![
            "stop_hostapd:Some(412)",
            "wlan0_down:true",
            "dump_flight:true",
            "diag_sigusr1:Some(508)",
        ]
    );

    // 2. ACC returns ON at T=900 ms -> Wi-Fi AP recovers symmetrically; drive-diag stays alive!
    ctrl.ops.events.clear();
    ctrl.recover_on_acc_on(true, true, &mut flight, 900);
    assert_eq!(ctrl.ops.events, vec!["recover_ap:prev=Some(412):gen=2"]);
    let (gen_arc, expected_gen) = ctrl.ops.last_recover_gen.clone().unwrap();
    assert_eq!(gen_arc.load(Ordering::Acquire), expected_gen);

    // 3. Rapid double-bounce OFF again -> increments recover_gen, invalidating in-flight AP thread!
    ctrl.ops.events.clear();
    assert!(ctrl.enter_quiesce(&mut flight, 1_400));
    assert_ne!(
        gen_arc.load(Ordering::Acquire),
        expected_gen,
        "second ACC-OFF must invalidate prior in-flight AP recovery generation"
    );

    // 4. Guest emits shutdown log between T=1400 and T=2400 -> powerdown_pending re-dumps real
    //    flight recorder, triggers fresh SIGUSR1, waits, & quiesces p3 RO!
    flight.record(2_000, "guest", "guest_shutdown_ack");
    ctrl.ops.events.clear();
    ctrl.prepare_powerdown_diag(false, &mut flight, 2_400);
    ctrl.quiesce_p3_for_powerdown(false);
    assert_eq!(
        ctrl.ops.events,
        vec![
            "dump_flight:true",
            "diag_sigusr1:Some(508)",
            "diag_wait:Some(508)",
            "p3_ro",
        ]
    );
    assert!(
        ctrl.ops
            .last_dump_contents
            .as_deref()
            .unwrap_or("")
            .contains("guest_shutdown_ack"),
        "final pre-powerdown dump must contain real flight recorder events"
    );

    // 5. Late ACC-ON even AFTER PowerHold(false) restores BOTH Wi-Fi AP and p3 RW!
    ctrl.ops.events.clear();
    ctrl.recover_on_acc_on(true, true, &mut flight, 2_900);
    assert_eq!(
        ctrl.ops.events,
        vec!["recover_ap:prev=Some(412):gen=4", "p3_rw"]
    );
}

#[test]
fn power_teardown_controller_skips_ap_recovery_when_hostapd_never_started() {
    let ops = MockPowerTeardownOps {
        hostapd_pid: None,
        wlan0_was_up: false,
        diag_pid: None,
        dump_ok: true,
        ..Default::default()
    };
    let mut ctrl = PowerTeardownController::with_ops(ops);
    let mut flight = mzdd_core::flight::FlightRecorder::default();

    assert!(ctrl.enter_quiesce(&mut flight, 400));
    ctrl.ops.events.clear();
    ctrl.recover_on_acc_on(true, false, &mut flight, 800);
    assert!(
        ctrl.ops.events.is_empty(),
        "must not race /init to launch hostapd when AP was never up: {:?}",
        ctrl.ops.events
    );
}

#[test]
fn lvds_sleep_dark_preserves_quiescing_and_defers_wake_until_after_dispatch() {
    // 1. `compute_lvds_sleep_dark` holds Mode 6 SleepDark during stealth OR quiescing unless Reverse!
    assert!(!compute_lvds_sleep_dark(false, false, false));
    assert!(compute_lvds_sleep_dark(true, false, false));
    assert!(compute_lvds_sleep_dark(false, true, false));
    assert!(compute_lvds_sleep_dark(true, true, false));
    assert!(!compute_lvds_sleep_dark(true, false, true));
    assert!(!compute_lvds_sleep_dark(false, true, true));
    assert!(!compute_lvds_sleep_dark(true, true, true));

    // 2. ACC-OFF Quiescing: pre-dispatch blanks immediately, and post-dispatch preserves
    //    `stealth_dark = true` (never clobbering Mode 6 back to false!).
    let stealth = AtomicBool::new(false);
    let pwm = AtomicU16::new(2_500);
    let wake_gen = AtomicU32::new(1);
    let q_dark = compute_lvds_sleep_dark(false, true, false);
    assert!(q_dark);
    pre_dispatch_lvds_blank(&stealth, &pwm, q_dark, 0);
    assert!(stealth.load(Ordering::Acquire));
    assert_eq!(pwm.load(Ordering::Acquire), 0);
    post_dispatch_lvds_sync(&stealth, &pwm, &wake_gen, q_dark, 0, false);
    assert!(
        stealth.load(Ordering::Acquire),
        "post-dispatch sync must preserve stealth_dark=true while quiescing"
    );
    assert_eq!(pwm.load(Ordering::Acquire), 0);
    assert_eq!(wake_gen.load(Ordering::Acquire), 1);

    // 3. Post-quiesce ACC-ON recovery: pre-dispatch MUST NOT wake PWM or bump `lvds_wake_gen`
    //    before `server.dispatch_outputs()` delivers `EvtPower` / `EvtDisplay` to Guests;
    //    post-dispatch clears `stealth_dark`, restores PWM, and bumps `lvds_wake_gen`!
    let r_dark = compute_lvds_sleep_dark(false, false, false);
    assert!(!r_dark);
    pre_dispatch_lvds_blank(&stealth, &pwm, r_dark, 2_500);
    assert!(
        stealth.load(Ordering::Acquire),
        "pre-dispatch must not clear stealth_dark before EvtPower dispatch"
    );
    assert_eq!(
        pwm.load(Ordering::Acquire),
        0,
        "pre-dispatch must not raise non-zero PWM before EvtPower dispatch"
    );
    assert_eq!(wake_gen.load(Ordering::Acquire), 1);

    post_dispatch_lvds_sync(&stealth, &pwm, &wake_gen, r_dark, 2_500, true);
    assert!(!stealth.load(Ordering::Acquire));
    assert_eq!(pwm.load(Ordering::Acquire), 2_500);
    assert_eq!(wake_gen.load(Ordering::Acquire), 2);
}
