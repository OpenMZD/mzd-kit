// SPDX-License-Identifier: GPL-3.0-or-later
//! Unit tests for `mzdd` startup, CLI/path resolvers, runtime markers, and LVDS sleep-dark sync.

use crate::cli::{
    build_vip_capture_config, resolve_gnss_dev_path, resolve_guest_storage_config,
    resolve_prewake_config, resolve_stock_backup_path, resolve_two_stage_lifecycle_caps,
    DEFAULT_GUEST_QUOTA_BYTES, P3_GUEST_QUOTA_CAP_BYTES, P3_GUEST_QUOTA_FALLBACK_BYTES,
};
use crate::inbox::{HwEvent, PriorityHwInbox, VIP_RX_QUEUE_CAP};
use crate::lifecycle::{is_power_release, sanitize_cancelled_quiesce_outputs};
use crate::lvds_sync::{
    clear_runtime_marker_if_regular, compute_lvds_sleep_dark, post_dispatch_lvds_sync,
    pre_dispatch_lvds_blank, write_runtime_marker_atomic, GUEST_READY_MARKER_NAME,
};
use mzd_hal_mazda_gen1::vip_capture::DEFAULT_VIP_CAPTURE_MAX_BYTES;
use mzd_protocol::{
    AckStatus, DisplayPowerMode, GuestStorageBacking, HalClient, HalCommand, HalEvent, HalFrame,
    IgnitionState, PowerPhase, ReverseSource, ShutdownReason, SimInject, StateShmReader,
    HAL_SOCK_FILE, MAX_POWER_HOLD_MS, STATE_SHM_FILE,
};
use mzdd_core::bus::HwBusCommand;
use mzdd_core::engine::{EngineConfig, EngineStepOutput, MzdCoreEngine};
use mzdd_core::power::PREWAKE_DEFAULT_HOLD_MS;
use mzdd_core::reverse::DualSourceReverse;
use mzdd_core::server::MzdRuntimeServer;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU16, AtomicU32, Ordering};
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

#[test]
fn lvds_sleep_dark_matrix_covers_stealth_power_hold_quiescing_and_reverse() {
    // `compute_lvds_sleep_dark` holds Mode 6 SleepDark for non-Awake DisplayPowerMode
    // (StealthDark PreWake, PowerHold, Quiescing) unless FMVSS 111 Reverse is engaged or a
    // graceful ACC-OFF / PowerHold fade-out is still actively descending toward 0.
    assert!(!compute_lvds_sleep_dark(
        DisplayPowerMode::Awake,
        false,
        false
    ));
    assert!(!compute_lvds_sleep_dark(
        DisplayPowerMode::Awake,
        true,
        false
    ));
    assert!(compute_lvds_sleep_dark(
        DisplayPowerMode::StealthDark,
        false,
        false
    ));
    assert!(compute_lvds_sleep_dark(
        DisplayPowerMode::Quiescing,
        false,
        false
    ));
    assert!(
        !compute_lvds_sleep_dark(DisplayPowerMode::Quiescing, false, true),
        "SleepMode(6) must hold off while graceful power-sleep fade-out is descending"
    );
    assert!(!compute_lvds_sleep_dark(
        DisplayPowerMode::StealthDark,
        true,
        false
    ));
    assert!(!compute_lvds_sleep_dark(
        DisplayPowerMode::Quiescing,
        true,
        false
    ));
}

#[test]
fn lvds_sleep_dark_preserves_quiescing_and_defers_wake_until_after_dispatch() {
    // 1. Post-drive PowerHold and ACC-OFF Quiescing: pre-dispatch blanks immediately, and
    //    post-dispatch preserves `stealth_dark = true` (never clobbering Mode 6 back to false).
    let stealth = AtomicBool::new(false);
    let pwm = AtomicU16::new(2_500);
    let wake_gen = AtomicU32::new(1);
    let q_dark = compute_lvds_sleep_dark(DisplayPowerMode::Quiescing, false, false);
    assert!(q_dark);
    pre_dispatch_lvds_blank(&stealth, &pwm, q_dark, 0);
    assert!(stealth.load(Ordering::Acquire));
    assert_eq!(pwm.load(Ordering::Acquire), 0);
    post_dispatch_lvds_sync(&stealth, &pwm, &wake_gen, q_dark, 0, false);
    assert!(
        stealth.load(Ordering::Acquire),
        "post-dispatch sync must preserve stealth_dark=true while in PowerHold or Quiescing"
    );
    assert_eq!(pwm.load(Ordering::Acquire), 0);
    assert_eq!(wake_gen.load(Ordering::Acquire), 1);

    // 2. FMVSS 111 Reverse override during PowerHold/Quiescing wakes post-dispatch cleanly,
    //    and re-entering PowerHold blanks immediately pre-dispatch.
    let rev_dark = compute_lvds_sleep_dark(DisplayPowerMode::Quiescing, true, false);
    assert!(!rev_dark);
    post_dispatch_lvds_sync(&stealth, &pwm, &wake_gen, rev_dark, 2_500, true);
    assert!(!stealth.load(Ordering::Acquire));
    assert_eq!(pwm.load(Ordering::Acquire), 2_500);
    assert_eq!(wake_gen.load(Ordering::Acquire), 2);
    pre_dispatch_lvds_blank(&stealth, &pwm, q_dark, 0);
    assert!(stealth.load(Ordering::Acquire));
    assert_eq!(pwm.load(Ordering::Acquire), 0);

    // 3. Post-PowerHold / post-quiesce ACC-ON recovery: pre-dispatch MUST NOT wake PWM or bump
    //    `lvds_wake_gen` before `server.dispatch_outputs()` delivers `EvtPower` / `EvtDisplay`
    //    to Guests; post-dispatch clears `stealth_dark`, restores PWM, and bumps `lvds_wake_gen`!
    let r_dark = compute_lvds_sleep_dark(DisplayPowerMode::Awake, false, false);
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
    assert_eq!(wake_gen.load(Ordering::Acquire), 2);

    post_dispatch_lvds_sync(&stealth, &pwm, &wake_gen, r_dark, 2_500, true);
    assert!(!stealth.load(Ordering::Acquire));
    assert_eq!(pwm.load(Ordering::Acquire), 2_500);
    assert_eq!(wake_gen.load(Ordering::Acquire), 3);
}

#[test]
fn sanitize_cancelled_quiesce_outputs_and_inbox_acc_on_pending_peek() {
    let mut agg = EngineStepOutput::default();
    agg.hal_events.push(HalEvent::ShutdownRequested {
        reason: ShutdownReason::AccOff,
        deadline_ms: 250,
    });
    agg.hal_events.push(HalEvent::Power {
        acc_on: false,
        ignition: IgnitionState::Off,
        battery_mv: Some(12_400),
        prewake_active: false,
        stealth_dark: false,
        quiescing: true,
        power_hold_active: false,
        battery_fresh: true,
        power_phase: PowerPhase::Quiescing,
        display_power_mode: DisplayPowerMode::Quiescing,
    });
    agg.hal_events.push(HalEvent::Power {
        acc_on: true,
        ignition: IgnitionState::Acc,
        battery_mv: Some(12_400),
        prewake_active: false,
        stealth_dark: false,
        quiescing: false,
        power_hold_active: true,
        battery_fresh: true,
        power_phase: PowerPhase::Running,
        display_power_mode: DisplayPowerMode::Awake,
    });
    agg.bus_tx.push(HwBusCommand::PowerdownReady);
    agg.bus_tx.push(HwBusCommand::PowerHold(false));
    agg.bus_tx.push(HwBusCommand::PowerHold(true));

    sanitize_cancelled_quiesce_outputs(false, &mut agg);
    assert!(!agg.bus_tx.iter().any(is_power_release));
    assert_eq!(agg.bus_tx, vec![HwBusCommand::PowerHold(true)]);
    assert_eq!(agg.hal_events.len(), 1);
    assert!(matches!(
        agg.hal_events[0],
        HalEvent::Power {
            quiescing: false,
            ..
        }
    ));

    let inbox = PriorityHwInbox::new();
    assert_eq!(VIP_RX_QUEUE_CAP, 512);
    assert!(!inbox.acc_on_pending());
    assert!(!inbox.reverse_pending());
    inbox.push(HwEvent::Gpio43Reverse(true));
    inbox.push(HwEvent::Gpio106Acc(true));
    assert!(inbox.acc_on_pending(), "peek must detect queued ACC-ON");
    assert!(inbox.reverse_pending(), "peek must detect queued Reverse");
    assert!(
        inbox.acc_on_pending(),
        "peek must not consume queued ACC-ON edge"
    );
    let mut drained = Vec::new();
    let drops = inbox.drain_prioritized(&mut drained);
    assert_eq!(drops, 0);
    assert!(!inbox.acc_on_pending());
    assert!(!inbox.reverse_pending());
    assert!(matches!(
        drained.as_slice(),
        [HwEvent::Gpio43Reverse(true), HwEvent::Gpio106Acc(true)]
    ));
}
