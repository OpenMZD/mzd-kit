// SPDX-License-Identifier: GPL-3.0-or-later
//! Unit and integration tests for [`MzdRuntimeServer`], atomic persistence barriers, capability
//! gating, and `hal.sock` bounded FIFO backpressure / `POLLOUT` draining.

use super::*;
use crate::bus::{EcoBusDelta, HwBusEvent, MaintBusDelta, VehicleSettingsBusDelta};
use crate::engine::EngineConfig;
use crate::reverse::DualSourceReverse;
use mzd_protocol::{
    AckStatus, AudioStream, BodyLightingWipersEvent, HalClient, HalCommand, HalEvent, HalFrame,
    InputClient, KeylessDriverEvent, MzdFlags, MzdInputEvent, NightModePolicy, ParkingSensorsEvent,
    ReverseSource, RotaryId, SafetyAdasEvent, SimInject, StateShmReader, VehicleCapabilitiesEvent,
    VehicleClockEvent, VehicleDynamicsEvent, VehicleSettingKey, VehicleSettingValue,
    VehicleWarningsEvent, BODY_VALID_DOORS, DOOR_AJAR_DRIVER, DYNAMICS_VALID_YAW,
    GUEST_CAP_BOOT_UI, GUEST_CAP_EXTENDED_TELEMETRY, GUEST_CAP_REVERSE_RENDER,
    HUD_TYPE_COLOR_COMBINER, KEYLESS_VALID_STATUS, KEY_FLAG_GREEN, OCCUPANT_BUCKLE_DRIVER,
    PARKING_STATUS_ACTIVE, PARKING_VALID_SONAR_0114, SAFETY_VALID_RCM, VEHICLE_CLOCK_FLAG_HAS_GRT,
    VEHICLE_CLOCK_FLAG_HAS_IG_TIMER, VEHICLE_CLOCK_FLAG_HAS_POWER_MODE, VEH_CAP_BLK_BF10,
    VEH_CAP_FEAT_BOSE, WARN_MIL, WARN_SRC_0157,
};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::io::RawFd;
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

fn unique_tmp_dir(tag: &str) -> PathBuf {
    let us = (SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_micros()
        % 1_000_000) as u32;
    PathBuf::from(format!("/tmp/mzdh-{tag}-{}-{us}", std::process::id()))
}

fn shrink_sock_buffers_for_backpressure(fd: RawFd, bytes: libc::c_int) {
    for opt in [libc::SO_SNDBUF, libc::SO_RCVBUF] {
        unsafe {
            let _ = libc::setsockopt(
                fd,
                libc::SOL_SOCKET,
                opt,
                (&bytes as *const libc::c_int).cast::<libc::c_void>(),
                std::mem::size_of::<libc::c_int>() as libc::socklen_t,
            );
        }
    }
}

fn assert_single_brightness_ack_and_display(hal: &mut HalClient) {
    // Regression check: 1 SetBrightness command must emit EXACTLY 1 Ack + 1 Display event.
    hal.send_cmd(10, true, HalCommand::SetBrightness { percent: 75 })
        .expect("send brightness");
    hal.set_nonblocking(true).expect("nb");
    let mut acks = 0usize;
    let mut display_events = 0usize;
    let deadline = Instant::now() + Duration::from_millis(80);
    while Instant::now() < deadline {
        match hal.try_recv() {
            Ok(Some(HalFrame::Ack { id: 10, ack })) => {
                assert_eq!(ack.status, AckStatus::Ok);
                acks += 1;
            }
            Ok(Some(HalFrame::Event(HalEvent::Display { backlight_pct, .. }))) => {
                assert_eq!(backlight_pct, 75);
                display_events += 1;
            }
            Ok(Some(_)) => {}
            Ok(None) => thread::sleep(Duration::from_millis(5)),
            Err(e) => panic!("unexpected err: {e}"),
        }
    }
    assert_eq!(acks, 1, "expected exactly 1 Ack");
    assert_eq!(display_events, 1, "must NOT double-broadcast Display event");
    hal.set_nonblocking(false).expect("blocking");
}

#[test]
fn end_to_end_binary_state_shm_input_sock_and_hal_sock_roundtrip() {
    let dir = unique_tmp_dir("e2e");
    let guest_dir = dir.join("guest");
    let rev = Arc::new(DualSourceReverse::new());
    let cfg = EngineConfig {
        allow_sim_inject: true,
        ..Default::default()
    };
    let eng = MzdCoreEngine::new(cfg, rev);

    let mut srv = MzdRuntimeServer::bind(&dir, guest_dir, eng).expect("bind server");
    let mode = fs::metadata(dir.join(STATE_SHM_FILE))
        .expect("stat shm")
        .permissions()
        .mode()
        & 0o777;
    assert_eq!(mode, 0o640, "state.shm must stay 0640 (never 0644)");

    let stop = Arc::new(AtomicBool::new(false));
    let stop_bg = Arc::clone(&stop);
    let handle = thread::spawn(move || {
        while !stop_bg.load(Ordering::Relaxed) {
            srv.wait_readable(10);
            let mut agg = srv.poll_sockets();
            let now = srv.monotonic_ms();
            merge_step(&mut agg, srv.engine.tick(now));
            srv.dispatch_outputs(&mut agg);
        }
    });

    let shm = StateShmReader::open(&dir.join(STATE_SHM_FILE)).expect("open state.shm");
    assert!(shm.try_read().is_some());

    let mut hal = HalClient::connect(&dir.join(HAL_SOCK_FILE)).expect("connect hal.sock");
    let mut inp = InputClient::connect(&dir.join(INPUT_SOCK_FILE)).expect("connect input.sock");

    match hal.recv().expect("hello") {
        HalFrame::Hello(h) => assert_eq!(h.display, [800, 480]),
        other => panic!("expected hello, got {other:?}"),
    }
    for _ in 0..9 {
        assert!(matches!(hal.recv().expect("init evt"), HalFrame::Event(_)));
    }
    assert_single_brightness_ack_and_display(&mut hal);

    // Inject Reverse via SimInject -> verify < 50 ns state.shm updates!
    hal.send_cmd(
        1,
        true,
        HalCommand::SimInject(SimInject::Reverse {
            engaged: true,
            source: ReverseSource::Gpio,
        }),
    )
    .expect("send reverse");
    let mut got_ack = false;
    for _ in 0..10 {
        if let HalFrame::Ack { id: 1, ack } = hal.recv().expect("recv") {
            assert_eq!(ack.status, AckStatus::Ok);
            got_ack = true;
            break;
        }
    }
    assert!(got_ack);
    let snap = shm.read();
    assert!(snap.is_reverse());
    assert!(snap.has_flag(MzdFlags::REVERSE_GPIO));

    // Inject Commander rotary -> verify 16-byte binary receipt on input.sock!
    hal.send_cmd(
        2,
        true,
        HalCommand::SimInject(SimInject::Input(MzdInputEvent::rotary(
            100,
            RotaryId::Commander,
            3,
            0,
        ))),
    )
    .expect("send input");
    let mut got_inp = None;
    for _ in 0..40 {
        if let Ok(Some(ev)) = inp.try_recv() {
            got_inp = Some(ev);
            break;
        }
        thread::sleep(Duration::from_millis(5));
    }
    let ev = got_inp.expect("16B input event on input.sock");
    assert_eq!(ev.x, 3);
    assert_eq!(ev.code, RotaryId::Commander as u8);

    drop(hal);
    drop(inp);
    let mut failover_seen = false;
    for _ in 0..40 {
        if shm.read().is_drm_failover() {
            failover_seen = true;
            break;
        }
        thread::sleep(Duration::from_millis(5));
    }
    assert!(
        failover_seen,
        "DRM failover must arm when Guest dies in Reverse"
    );

    stop.store(true, Ordering::Relaxed);
    let _ = handle.join();
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn broadcast_eviction_of_crashed_guest_arms_drm_failover_immediately() {
    let dir = unique_tmp_dir("p12");
    let guest_dir = dir.join("guest");
    let rev = Arc::new(DualSourceReverse::new());
    let eng = MzdCoreEngine::new(EngineConfig::default(), rev);
    let mut srv = MzdRuntimeServer::bind(&dir, guest_dir, eng).expect("bind");

    let client = HalClient::connect(&dir.join(HAL_SOCK_FILE)).expect("connect");
    let _ = srv.poll_sockets();
    assert_eq!(srv.clients.len(), 1);
    assert_eq!(srv.engine.guest_connected_count(), 1);

    // Crash the Guest WITHOUT calling poll_sockets() afterwards!
    drop(client);
    thread::sleep(Duration::from_millis(10));

    // Hardware GPIO43 Reverse engages and broadcasts EvtReverse -> dead client evicted inside
    // broadcast_event() -> engine guest count drops to 0 -> DRM failover arms immediately!
    let now = srv.monotonic_ms();
    let mut out = srv.engine.on_gpio43_edge(true, now);
    srv.dispatch_outputs(&mut out);

    assert_eq!(srv.clients.len(), 0);
    assert_eq!(srv.engine.guest_connected_count(), 0);
    assert!(
        srv.engine.is_drm_failover_active(),
        "DRM failover MUST arm when dead Guest is evicted during broadcast_event()"
    );
    let shm = StateShmReader::open(&dir.join(STATE_SHM_FILE)).expect("shm");
    assert!(shm.read().is_drm_failover());

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn claim_drm_master_yields_drm_strictly_before_shm_clear_and_ack() {
    let dir = unique_tmp_dir("drmy");
    let guest_dir = dir.join("guest");
    let rev = Arc::new(DualSourceReverse::new());
    let eng = MzdCoreEngine::new(EngineConfig::default(), rev);
    let mut srv = MzdRuntimeServer::bind(&dir, guest_dir, eng).expect("bind");

    let now = srv.monotonic_ms();
    let mut out = srv.engine.on_gpio43_edge(true, now);
    srv.dispatch_outputs(&mut out);
    let shm = StateShmReader::open(&dir.join(STATE_SHM_FILE)).expect("shm");
    assert!(shm.read().is_drm_failover());

    let mut client = HalClient::connect(&dir.join(HAL_SOCK_FILE)).expect("connect");
    let _ = srv.poll_sockets();
    while matches!(client.try_recv(), Ok(Some(_))) {}
    assert!(shm.read().is_drm_failover());

    client
        .send_cmd(77, true, HalCommand::ClaimDrmMaster)
        .expect("send ClaimDrmMaster");

    let mut yield_calls = 0usize;
    let _ = srv.poll_sockets_with(|| {
        yield_calls += 1;
        assert!(
            shm.read().is_drm_failover(),
            "DRM_FAILOVER cleared in state.shm BEFORE DRM_IOCTL_DROP_MASTER!"
        );
        assert!(
            matches!(client.try_recv(), Ok(None)),
            "Ack::Ok sent to Guest BEFORE DRM_IOCTL_DROP_MASTER!"
        );
    });

    assert_eq!(yield_calls, 1, "on_yield_drm must run exactly once");
    assert!(
        !shm.read().is_drm_failover(),
        "state.shm must clear DRM_FAILOVER immediately after DRM drop"
    );
    let mut got_ack = false;
    while let Ok(Some(frame)) = client.try_recv() {
        if let HalFrame::Ack { id: 77, ack } = frame {
            assert_eq!(ack.status, AckStatus::Ok);
            got_ack = true;
        }
    }
    assert!(got_ack, "Guest must receive Ack::Ok after DRM drop");

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn fork_a_mzdd_owns_healthy_sentinel_and_flight_recorder_dumps_unicast() {
    let dir = unique_tmp_dir("forka");
    let guest_dir = dir.join("guest");
    let rev = Arc::new(DualSourceReverse::new());
    let eng = MzdCoreEngine::new(EngineConfig::default(), rev);
    let mut srv = MzdRuntimeServer::bind(&dir, guest_dir, eng).expect("bind");

    let healthy_path = dir.join(HEALTHY_FILE);
    assert!(
        !healthy_path.exists(),
        "healthy sentinel must NOT exist before CmdGuestReady"
    );
    let shm = StateShmReader::open(&dir.join(STATE_SHM_FILE)).expect("shm");
    assert!(!shm.read().is_guest_ready());

    let mut guest = HalClient::connect(&dir.join(HAL_SOCK_FILE)).expect("connect guest");
    let _ = srv.poll_sockets();
    while matches!(guest.try_recv(), Ok(Some(_))) {}

    guest
        .send_cmd(1, true, HalCommand::GuestReady { caps: 0 })
        .expect("send GuestReady");
    let _ = srv.poll_sockets();
    assert!(
        healthy_path.is_file(),
        "mzdd must create healthy atomically"
    );
    let mode = fs::metadata(&healthy_path).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o644);
    assert!(shm.read().is_guest_ready());
    while matches!(guest.try_recv(), Ok(Some(_))) {}

    let mut diag = HalClient::connect(&dir.join(HAL_SOCK_FILE)).expect("connect diag");
    let _ = srv.poll_sockets();
    while matches!(diag.try_recv(), Ok(Some(_))) {}

    diag.send_cmd(9, true, HalCommand::DumpFlightRecorder)
        .expect("send diag");
    let _ = srv.poll_sockets();

    let mut got_log = String::new();
    let mut got_ack = false;
    while let Ok(Some(frame)) = diag.try_recv() {
        match frame {
            HalFrame::Event(HalEvent::FlightRecorder { text, .. }) => {
                assert!(!got_ack, "EvtFlightRecorder must arrive BEFORE Ack::Ok");
                got_log.push_str(&text);
            }
            HalFrame::Ack { id: 9, ack } => {
                assert_eq!(ack.status, AckStatus::Ok);
                got_ack = true;
            }
            _ => {}
        }
    }
    assert!(got_ack);
    assert!(got_log.contains("CmdGuestReady"), "flight log:\n{got_log}");
    assert_eq!(guest.try_recv().unwrap(), None);

    drop(diag);
    thread::sleep(Duration::from_millis(5));
    let _ = srv.poll_sockets();
    assert!(
        healthy_path.is_file(),
        "transient CLI disconnect must NOT remove /run/mzd/healthy"
    );
    assert!(shm.read().is_guest_ready());

    drop(guest);
    thread::sleep(Duration::from_millis(5));
    let _ = srv.poll_sockets();
    assert!(
        !healthy_path.exists(),
        "primary Guest disconnect must unlink /run/mzd/healthy"
    );
    assert!(!shm.read().is_guest_ready());

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn bind_rejects_symlink_run_dir_healthy_unlink_checks_regular_and_reap_before_accept() {
    use std::os::unix::fs::symlink;

    let base = unique_tmp_dir("hardening");
    let real_dir = base.join("real");
    fs::create_dir_all(&real_dir).unwrap();
    let sym_run_dir = base.join("run-link");
    symlink(&real_dir, &sym_run_dir).unwrap();

    let rev = Arc::new(DualSourceReverse::new());
    let eng = MzdCoreEngine::new(EngineConfig::default(), rev);
    let err = match MzdRuntimeServer::bind(&sym_run_dir, base.join("guest"), eng) {
        Ok(_) => panic!("bind must reject symlink run_dir"),
        Err(e) => e,
    };
    assert_eq!(err.kind(), io::ErrorKind::InvalidInput);

    let decoy = base.join("decoy.txt");
    fs::write(&decoy, b"keep").unwrap();
    let healthy_link = real_dir.join(HEALTHY_FILE);
    symlink(&decoy, &healthy_link).unwrap();
    let err = sync_healthy_sentinel(&real_dir, false).unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
    assert!(decoy.exists());
    fs::remove_file(&healthy_link).unwrap();

    let rev2 = Arc::new(DualSourceReverse::new());
    let eng2 = MzdCoreEngine::new(EngineConfig::default(), rev2);
    let mut srv = MzdRuntimeServer::bind(&real_dir, base.join("guest2"), eng2).unwrap();
    let hal_path = real_dir.join(HAL_SOCK_FILE);

    let mut clients: Vec<HalClient> = (0..MAX_HAL_CLIENTS)
        .map(|_| HalClient::connect(&hal_path).unwrap())
        .collect();
    let _ = srv.poll_sockets();
    assert_eq!(srv.clients.len(), MAX_HAL_CLIENTS);
    for c in &mut clients {
        while matches!(c.try_recv(), Ok(Some(_))) {}
    }

    drop(clients.pop());
    let mut newcomer = HalClient::connect(&hal_path).unwrap();
    thread::sleep(Duration::from_millis(5));
    let _ = srv.poll_sockets();
    assert_eq!(srv.clients.len(), MAX_HAL_CLIENTS);

    let mut saw_hello = false;
    while let Ok(Some(frame)) = newcomer.try_recv() {
        if matches!(frame, HalFrame::Hello(_)) {
            saw_hello = true;
        }
    }
    assert!(
        saw_hello,
        "newcomer connecting in same wakeup tick as disconnect must receive Hello"
    );

    drop(newcomer);
    drop(clients);
    let _ = fs::remove_dir_all(&base);
}

#[test]
fn sync_guest_directory_flushes_nested_subdirs_rejects_symlinks_and_flush_persistence_is_idempotent(
) {
    use std::os::unix::fs::symlink;

    let base = unique_tmp_dir("sync-p3");
    let guest_dir = base.join("guest");
    let nested = guest_dir.join("db").join("v1");
    fs::create_dir_all(&nested).unwrap();
    fs::write(guest_dir.join("settings.json"), b"{\"theme\":\"dark\"}\n").unwrap();
    fs::write(nested.join("state.bin"), b"123456").unwrap();

    let outside = base.join("outside.txt");
    fs::write(&outside, b"do-not-follow").unwrap();
    symlink(&outside, guest_dir.join("link-file")).unwrap();
    sync_guest_directory(&guest_dir).expect("nested guest dir sync succeeds");

    let sym_root = base.join("sym-guest");
    symlink(&guest_dir, &sym_root).unwrap();
    let err = sync_guest_directory(&sym_root).unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::InvalidInput);

    let run_dir = base.join("run");
    let prefs_path = base.join("system").join("hw-prefs.cfg");
    let rev = Arc::new(DualSourceReverse::new());
    let cfg = EngineConfig {
        guest_storage_path: guest_dir.to_string_lossy().into_owned(),
        hw_prefs_path: Some(prefs_path.clone()),
        ..Default::default()
    };
    let eng = MzdCoreEngine::new(cfg, rev);
    let mut srv = MzdRuntimeServer::bind(&run_dir, guest_dir.clone(), eng).unwrap();
    let mut out = EngineStepOutput::default();
    out.persistence.hw_prefs = true;
    out.persistence.guest_storage_sync = true;
    srv.flush_persistence(&mut out);
    assert!(!out.persistence.hw_prefs);
    assert!(!out.persistence.guest_storage_sync);
    assert!(
        prefs_path.is_file(),
        "hw-prefs.cfg must be persisted on flush"
    );

    let _ = fs::remove_dir_all(&base);
}

#[test]
fn sync_guest_storage_command_flushes_before_ack_fails_loudly_on_symlink_and_honors_volatile_memory(
) {
    use mzd_protocol::GuestStorageBacking;
    use std::os::unix::fs::symlink;

    let base = unique_tmp_dir("sync-cmd-ack");
    let drain_initial = |cli: &mut HalClient| {
        assert!(matches!(cli.recv().expect("hello"), HalFrame::Hello(_)));
        for _ in 0..9 {
            assert!(matches!(cli.recv().expect("init evt"), HalFrame::Event(_)));
        }
    };

    let run1 = base.join("run-ok");
    let guest1 = base.join("guest-ok");
    let cfg1 = EngineConfig {
        guest_storage_backing: GuestStorageBacking::Boot1,
        guest_storage_path: guest1.to_string_lossy().into_owned(),
        ..Default::default()
    };
    let mut srv1 = MzdRuntimeServer::bind(
        &run1,
        guest1.clone(),
        MzdCoreEngine::new(cfg1, Arc::new(DualSourceReverse::new())),
    )
    .unwrap();
    let mut cli1 = HalClient::connect(&run1.join(HAL_SOCK_FILE)).unwrap();
    let _ = srv1.poll_sockets();
    drain_initial(&mut cli1);
    fs::remove_dir(&guest1).unwrap();
    assert!(!guest1.exists());
    cli1.send_cmd(101, true, HalCommand::SyncGuestStorage)
        .unwrap();
    let _ = srv1.poll_sockets();
    match cli1.recv().expect("ack1") {
        HalFrame::Ack { id: 101, ack } => {
            assert_eq!(ack.status, AckStatus::Ok);
            assert!(ack.persisted, "durable sync must report persisted=true");
            assert!(
                guest1.is_dir(),
                "sync_guest_directory must complete strictly BEFORE sending Ack"
            );
        }
        other => panic!("expected ack 101, got {other:?}"),
    }

    let run2 = base.join("run-fail");
    let real_target = base.join("real-target");
    fs::create_dir_all(&real_target).unwrap();
    let sym_guest = base.join("guest-symlink");
    symlink(&real_target, &sym_guest).unwrap();
    let cfg2 = EngineConfig {
        guest_storage_backing: GuestStorageBacking::Boot1,
        guest_storage_path: sym_guest.to_string_lossy().into_owned(),
        ..Default::default()
    };
    let mut srv2 = MzdRuntimeServer::bind(
        &run2,
        sym_guest.clone(),
        MzdCoreEngine::new(cfg2, Arc::new(DualSourceReverse::new())),
    )
    .unwrap();
    let mut cli2 = HalClient::connect(&run2.join(HAL_SOCK_FILE)).unwrap();
    let _ = srv2.poll_sockets();
    drain_initial(&mut cli2);
    cli2.send_cmd(102, true, HalCommand::SyncGuestStorage)
        .unwrap();
    let _ = srv2.poll_sockets();
    match cli2.recv().expect("ack2") {
        HalFrame::Ack { id: 102, ack } => {
            assert_ne!(
                ack.status,
                AckStatus::Ok,
                "failed guest storage sync must NEVER return AckStatus::Ok"
            );
            assert!(!ack.persisted);
            assert!(
                ack.detail.contains("sync failed"),
                "expected loud error detail, got '{}'",
                ack.detail
            );
        }
        other => panic!("expected ack 102, got {other:?}"),
    }

    let run3 = base.join("run-try");
    let guest3 = base.join("guest-try-untouched");
    let mut cfg3 = EngineConfig {
        guest_storage_backing: GuestStorageBacking::Memory,
        guest_storage_path: guest3.to_string_lossy().into_owned(),
        ..Default::default()
    };
    cfg3.boot.live_usb = true;
    let mut srv3 = MzdRuntimeServer::bind(
        &run3,
        guest3.clone(),
        MzdCoreEngine::new(cfg3, Arc::new(DualSourceReverse::new())),
    )
    .unwrap();
    let mut cli3 = HalClient::connect(&run3.join(HAL_SOCK_FILE)).unwrap();
    let _ = srv3.poll_sockets();
    drain_initial(&mut cli3);
    fs::remove_dir(&guest3).unwrap();
    assert!(!guest3.exists());
    cli3.send_cmd(103, true, HalCommand::SyncGuestStorage)
        .unwrap();
    let _ = srv3.poll_sockets();
    match cli3.recv().expect("ack3") {
        HalFrame::Ack { id: 103, ack } => {
            assert_eq!(ack.status, AckStatus::Ok);
            assert!(
                !ack.persisted,
                "Live-USB Try / volatile Memory must honestly report persisted=false"
            );
            assert!(
                !guest3.exists(),
                "Live-USB Try must not create or touch guest_dir on disk"
            );
        }
        other => panic!("expected ack 103, got {other:?}"),
    }

    let _ = fs::remove_dir_all(&base);
}

#[test]
fn defer_hw_prefs_suppresses_socket_and_bus_writes_until_p4_rw_ready_then_flushes_coalesced() {
    let base = unique_tmp_dir("defer-prefs");
    let run = base.join("run");
    let guest = base.join("guest");
    let prefs_path = base.join("system").join("hw-prefs.cfg");
    fs::create_dir_all(&guest).unwrap();
    fs::create_dir_all(prefs_path.parent().unwrap()).unwrap();

    let cfg = EngineConfig {
        guest_storage_backing: mzd_protocol::GuestStorageBacking::Boot1,
        guest_storage_path: guest.to_string_lossy().into_owned(),
        hw_prefs_path: Some(prefs_path.clone()),
        ..Default::default()
    };
    let mut srv = MzdRuntimeServer::bind(
        &run,
        guest.clone(),
        MzdCoreEngine::new(cfg, Arc::new(DualSourceReverse::new())),
    )
    .unwrap();
    srv.set_defer_hw_prefs(true);

    let mut cli = HalClient::connect(&run.join(HAL_SOCK_FILE)).unwrap();
    let _ = srv.poll_sockets();
    assert!(matches!(cli.recv().expect("hello"), HalFrame::Hello(_)));
    for _ in 0..9 {
        assert!(matches!(cli.recv().expect("init evt"), HalFrame::Event(_)));
    }

    cli.send_cmd(
        201,
        true,
        HalCommand::SetNightMode {
            mode: NightModePolicy::Night,
        },
    )
    .unwrap();
    cli.send_cmd(
        202,
        true,
        HalCommand::SetVolume {
            stream: Some(AudioStream::Media),
            level: 28,
        },
    )
    .unwrap();
    let _ = srv.poll_sockets();
    let mut saw_201 = false;
    let mut saw_202 = false;
    while !(saw_201 && saw_202) {
        match cli.recv().expect("frame") {
            HalFrame::Ack { id: 201, ack } => {
                assert_eq!(ack.status, AckStatus::Ok);
                saw_201 = true;
            }
            HalFrame::Ack { id: 202, ack } => {
                assert_eq!(ack.status, AckStatus::Ok);
                saw_202 = true;
            }
            HalFrame::Event(_) => {}
            other => panic!("unexpected frame: {other:?}"),
        }
    }

    srv.flush_hw_prefs_blocking();
    assert!(srv.has_deferred_hw_prefs());
    assert!(!prefs_path.exists());

    // `CmdSyncGuestStorage` while `defer_hw_prefs == true` (e.g. RO p3 during boot or powerdown)
    // MUST preserve `pending_deferred_hw_prefs` without issuing an `-EROFS` write!
    cli.send_cmd(203, true, HalCommand::SyncGuestStorage)
        .unwrap();
    let _ = srv.poll_sockets();
    let mut saw_203 = false;
    while !saw_203 {
        match cli.recv().expect("sync ack frame") {
            HalFrame::Ack { id: 203, ack } => {
                assert_eq!(ack.status, AckStatus::Ok);
                assert!(ack.persisted);
                saw_203 = true;
            }
            HalFrame::Event(_) => {}
            other => panic!("unexpected frame: {other:?}"),
        }
    }
    srv.flush_hw_prefs_blocking();
    assert!(srv.has_deferred_hw_prefs());
    assert!(!prefs_path.exists());

    srv.set_defer_hw_prefs(false);
    assert!(!srv.has_deferred_hw_prefs());
    srv.flush_hw_prefs_blocking();
    let loaded = crate::prefs::HwPrefs::load_file(&prefs_path, 63)
        .expect("coalesced hw-prefs.cfg must exist after clearing deferral");
    assert_eq!(loaded.night_mode, NightModePolicy::Night);
    assert_eq!(loaded.media_vol, 28);

    let _ = fs::remove_dir_all(&base);
}

#[test]
fn guest_ready_marker_is_stamped_strictly_before_healthy_sentinel_on_cmd_guest_ready() {
    use std::os::unix::fs::symlink;
    let base = std::env::temp_dir().join(format!(
        "mzdd-guest-ready-before-healthy-{}",
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&base);
    let run_dir = base.join("run");
    fs::create_dir_all(&run_dir).unwrap();
    fs::write(run_dir.join(GUEST_READY_FILE), b"stale\n").unwrap();
    fs::write(run_dir.join(HEALTHY_FILE), b"stale\n").unwrap();

    let rev = Arc::new(DualSourceReverse::new());
    let eng = MzdCoreEngine::new(EngineConfig::default(), rev);
    let mut srv = MzdRuntimeServer::bind(&run_dir, base.join("guest"), eng).unwrap();
    assert!(!run_dir.join(GUEST_READY_FILE).exists());
    assert!(!run_dir.join(HEALTHY_FILE).exists());

    let healthy_blocker = run_dir.join(HEALTHY_FILE);
    fs::create_dir_all(healthy_blocker.join("keep")).unwrap();

    let mut cli = HalClient::connect(&run_dir.join(HAL_SOCK_FILE)).unwrap();
    let _ = srv.poll_sockets();
    while matches!(cli.try_recv(), Ok(Some(_))) {}

    cli.send_cmd(301, true, HalCommand::GuestReady { caps: 0 })
        .unwrap();
    let _ = srv.poll_sockets();
    assert!(run_dir.join(GUEST_READY_FILE).is_file());
    assert!(healthy_blocker.is_dir());
    fs::remove_dir_all(&healthy_blocker).unwrap();

    drop(cli);
    drop(srv);
    let rev2 = Arc::new(DualSourceReverse::new());
    let eng2 = MzdCoreEngine::new(EngineConfig::default(), rev2);
    let mut srv2 = MzdRuntimeServer::bind(&run_dir, base.join("guest2"), eng2).unwrap();
    let mut cli2 = HalClient::connect(&run_dir.join(HAL_SOCK_FILE)).unwrap();
    let _ = srv2.poll_sockets();
    while matches!(cli2.try_recv(), Ok(Some(_))) {}

    cli2.send_cmd(302, true, HalCommand::GuestReady { caps: 0 })
        .unwrap();
    let _ = srv2.poll_sockets();

    let mut saw_ack = false;
    while let Ok(Some(frame)) = cli2.try_recv() {
        if let HalFrame::Ack { id: 302, ack } = frame {
            assert_eq!(ack.status, AckStatus::Ok);
            assert!(run_dir.join(GUEST_READY_FILE).is_file());
            assert!(run_dir.join(HEALTHY_FILE).is_file());
            saw_ack = true;
        }
    }
    assert!(saw_ack);

    let decoy = base.join("decoy.txt");
    fs::write(&decoy, b"keep").unwrap();
    fs::remove_file(run_dir.join(GUEST_READY_FILE)).unwrap();
    symlink(&decoy, run_dir.join(GUEST_READY_FILE)).unwrap();
    assert!(sync_guest_ready_marker(&run_dir, true).is_err());
    assert!(sync_guest_ready_marker(&run_dir, false).is_err());
    assert_eq!(fs::read_to_string(&decoy).unwrap(), "keep");

    drop(cli2);
    drop(srv2);
    let _ = fs::remove_dir_all(&base);
}

#[test]
fn runtime_server_syncs_input_client_count_into_first_commander_rx() {
    let base = unique_tmp_dir("cmd-rx-input-cnt");
    let run_dir = base.join("run");
    fs::create_dir_all(&run_dir).unwrap();

    let rev = Arc::new(DualSourceReverse::new());
    let eng = MzdCoreEngine::new(EngineConfig::default(), rev);
    let mut srv = MzdRuntimeServer::bind(&run_dir, base.join("guest"), eng).unwrap();
    assert_eq!(srv.engine.input_client_count(), 0);

    let inp_cli = InputClient::connect(&run_dir.join(INPUT_SOCK_FILE)).unwrap();
    srv.sync_input_clients();
    assert_eq!(srv.engine.input_client_count(), 1);

    let out = srv.engine.on_bus_events(
        &[HwBusEvent::Input(MzdInputEvent::rotary(
            2_100,
            RotaryId::Commander,
            -1,
            1,
        ))],
        2_100,
    );
    let rec = out
        .first_commander_rx
        .expect("first Commander RX must latch");
    assert!(rec.input_client_connected);
    assert_eq!(
        rec.kind,
        crate::engine::FirstCommanderKind::Rotary { delta: -1 }
    );

    drop(inp_cli);
    drop(srv);
    let _ = fs::remove_dir_all(&base);
}

fn assert_legacy_and_optin_eco_maint_gating(
    srv: &mut MzdRuntimeServer,
    legacy: &mut HalClient,
    optin: &mut HalClient,
) {
    let _ = srv.poll_sockets();
    while let Ok(Some(frame)) = legacy.try_recv() {
        assert!(!matches!(
            frame,
            HalFrame::Event(HalEvent::EnergyEconomy(_) | HalEvent::Maintenance(_))
        ));
    }
    legacy
        .send_cmd(
            1,
            true,
            HalCommand::GuestReady {
                caps: GUEST_CAP_REVERSE_RENDER | GUEST_CAP_BOOT_UI,
            },
        )
        .unwrap();
    let _ = srv.poll_sockets();
    let mut legacy_ack = false;
    while let Ok(Some(frame)) = legacy.try_recv() {
        assert!(!matches!(
            frame,
            HalFrame::Event(HalEvent::EnergyEconomy(_) | HalEvent::Maintenance(_))
        ));
        if matches!(frame, HalFrame::Ack { id: 1, .. }) {
            legacy_ack = true;
        }
    }
    assert!(legacy_ack);

    while let Ok(Some(frame)) = optin.try_recv() {
        assert!(!matches!(
            frame,
            HalFrame::Event(HalEvent::EnergyEconomy(_) | HalEvent::Maintenance(_))
        ));
    }
    optin
        .send_cmd(
            2,
            true,
            HalCommand::GuestReady {
                caps: GUEST_CAP_REVERSE_RENDER | GUEST_CAP_BOOT_UI | GUEST_CAP_EXTENDED_TELEMETRY,
            },
        )
        .unwrap();
    let _ = srv.poll_sockets();
    let (mut saw_eco, mut saw_maint, mut saw_ack) = (false, false, false);
    while let Ok(Some(frame)) = optin.try_recv() {
        match frame {
            HalFrame::Event(HalEvent::EnergyEconomy(e)) => {
                assert!(!saw_ack && e.cluster_avg_fuel_raw == 793 && e.regen_type == 1);
                saw_eco = true;
            }
            HalFrame::Event(HalEvent::Maintenance(m)) => {
                assert!(!saw_ack && m.oil_deterioration_pct == 80 && m.maint_wrench_active == 1);
                saw_maint = true;
            }
            HalFrame::Ack { id: 2, ack } => {
                assert_eq!(ack.status, AckStatus::Ok);
                saw_ack = true;
            }
            _ => {}
        }
    }
    assert!(saw_eco && saw_maint && saw_ack);
    while let Ok(Some(frame)) = legacy.try_recv() {
        assert!(!matches!(
            frame,
            HalFrame::Event(HalEvent::EnergyEconomy(_) | HalEvent::Maintenance(_))
        ));
    }
}

fn seed_all_nine_extended_telemetry_snapshots(srv: &mut MzdRuntimeServer) {
    let mut seed = srv.engine.on_bus_events(
        &[
            HwBusEvent::VehicleCapabilitiesUpdate(VehicleCapabilitiesEvent {
                observed_blocks_mask: VEH_CAP_BLK_BF10,
                feature_flags: VEH_CAP_FEAT_BOSE,
                amp_type: 2,
                ..VehicleCapabilitiesEvent::default()
            }),
            HwBusEvent::KeylessDriverUpdate(KeylessDriverEvent {
                valid_mask: KEYLESS_VALID_STATUS,
                key_flags: KEY_FLAG_GREEN,
                ..KeylessDriverEvent::default()
            }),
            HwBusEvent::BodyLightingWipersUpdate(BodyLightingWipersEvent {
                valid_mask: BODY_VALID_DOORS,
                doors_ajar_mask: DOOR_AJAR_DRIVER,
                ..BodyLightingWipersEvent::default()
            }),
            HwBusEvent::SafetyAdasUpdate(SafetyAdasEvent {
                valid_mask: SAFETY_VALID_RCM,
                occupant_flags: OCCUPANT_BUCKLE_DRIVER,
                ..SafetyAdasEvent::default()
            }),
            HwBusEvent::ParkingSensorsUpdate(ParkingSensorsEvent {
                valid_mask: PARKING_VALID_SONAR_0114,
                status_flags: PARKING_STATUS_ACTIVE,
                zones: [1, 2, 3, 4, 5, 6],
                ..ParkingSensorsEvent::default()
            }),
            HwBusEvent::VehicleDynamicsUpdate {
                delta: VehicleDynamicsEvent {
                    valid_mask: DYNAMICS_VALID_YAW,
                    yaw_rate_sum_raw: 10_500,
                    yaw_sample_count: 5,
                    yaw_rate_deg_s_x10: 20,
                    ..VehicleDynamicsEvent::default()
                },
                source_mask: DYNAMICS_VALID_YAW,
            },
            HwBusEvent::HudEquipment {
                equipped: Some(true),
                active: Some(true),
                hud_type: Some(1),
                version_status: Some(1),
                dist_unit_cfg: Some(2),
            },
            HwBusEvent::TsrStatus {
                tsr_mode: 1,
                tsr_status: 2,
            },
            HwBusEvent::IgnitionTimer5SecRaw(5),
            HwBusEvent::VehicleWarningsUpdate(VehicleWarningsEvent {
                valid_mask: WARN_SRC_0157,
                warning_bits_lo: WARN_MIL,
                ..VehicleWarningsEvent::default()
            }),
            HwBusEvent::VehicleClockUpdate(VehicleClockEvent {
                observed_mono_ms: 1_000,
                global_real_time_ds: 0xc060_bc3b,
                ig_on_timer_s: 42,
                flags: VEHICLE_CLOCK_FLAG_HAS_GRT
                    | VEHICLE_CLOCK_FLAG_HAS_IG_TIMER
                    | VEHICLE_CLOCK_FLAG_HAS_POWER_MODE,
                power_mode_raw: 7,
            }),
        ],
        1_000,
    );
    srv.dispatch_outputs(&mut seed);
    let mut settle_warn = srv
        .engine
        .tick(1_000 + crate::engine::WARNING_SET_DEBOUNCE_DEFAULT_MS);
    srv.dispatch_outputs(&mut settle_warn);
}

fn assert_all_nine_extended_snapshots_replay_before_ack(optin: &mut HalClient) {
    let mut mask = 0u16;
    let mut saw_ack4 = false;
    while let Ok(Some(frame)) = optin.try_recv() {
        match frame {
            HalFrame::Event(HalEvent::VehicleCapabilities(c)) => {
                assert!(!saw_ack4 && c.has_bose_amp() == Some(true));
                mask |= 1 << 0;
            }
            HalFrame::Event(HalEvent::KeylessAndDriver(k)) => {
                assert!(!saw_ack4 && k.is_key_green());
                mask |= 1 << 1;
            }
            HalFrame::Event(HalEvent::BodyLightingWipers(b)) => {
                assert!(!saw_ack4 && b.driver_door_ajar());
                mask |= 1 << 2;
            }
            HalFrame::Event(HalEvent::SafetyAndAdas(s)) => {
                assert!(!saw_ack4 && s.driver_seatbelt_buckled() == Some(true));
                mask |= 1 << 3;
            }
            HalFrame::Event(HalEvent::ParkingSensors(p)) => {
                assert!(!saw_ack4 && p.zones == [1, 2, 3, 4, 5, 6]);
                mask |= 1 << 4;
            }
            HalFrame::Event(HalEvent::VehicleDynamics(d)) => {
                assert!(!saw_ack4 && d.yaw_rate_deg_s_x10() == Some(20));
                mask |= 1 << 5;
            }
            HalFrame::Event(HalEvent::HudStatus(h)) => {
                assert!(
                    !saw_ack4
                        && h.is_equipped() == Some(true)
                        && h.hud_type == HUD_TYPE_COLOR_COMBINER
                        && h.tsr() == Some((1, 2))
                );
                mask |= 1 << 6;
            }
            HalFrame::Event(HalEvent::VehicleWarnings(w)) => {
                assert!(!saw_ack4 && w.has_warning(WARN_MIL));
                mask |= 1 << 7;
            }
            HalFrame::Event(HalEvent::VehicleClock(vc)) => {
                assert!(
                    !saw_ack4
                        && vc.global_real_time_ds() == Some(0xc060_bc3b)
                        && vc.ig_on_timer_s() == Some(42)
                        && vc.power_mode_raw() == Some(7)
                );
                mask |= 1 << 8;
            }
            HalFrame::Ack { id: 4, ack } => {
                assert_eq!(ack.status, AckStatus::Ok);
                saw_ack4 = true;
            }
            _ => {}
        }
    }
    assert_eq!(
        mask, 0x01ff,
        "all 9 extended snapshots must replay before Ack::Ok"
    );
    assert!(saw_ack4);
}

#[test]
fn extended_telemetry_capability_gating_shields_legacy_clients_and_replays_opt_in() {
    let base = unique_tmp_dir("cap-gate");
    let run_dir = base.join("run");
    fs::create_dir_all(&run_dir).unwrap();

    let mut eng = MzdCoreEngine::new(EngineConfig::default(), Arc::new(DualSourceReverse::new()));
    let _ = eng.on_bus_events(
        &[
            HwBusEvent::EcoUpdate(EcoBusDelta {
                regen_type: Some(1),
                cluster_avg_fuel_raw: Some(793),
                dist_unit_cfg: Some(2),
                ..EcoBusDelta::default()
            }),
            HwBusEvent::MaintUpdate(MaintBusDelta {
                oil_deteriorate_raw: Some(9),
                maint_wrench_active: Some(1),
                ..MaintBusDelta::default()
            }),
        ],
        100,
    );

    let mut srv = MzdRuntimeServer::bind(&run_dir, base.join("guest"), eng).unwrap();
    let hal_path = run_dir.join(HAL_SOCK_FILE);
    let mut legacy = HalClient::connect(&hal_path).unwrap();
    let mut optin = HalClient::connect(&hal_path).unwrap();
    assert_legacy_and_optin_eco_maint_gating(&mut srv, &mut legacy, &mut optin);

    // Live broadcast reaches ONLY opt-in client and NEVER leaks to legacy client.
    let mut live_out = srv.engine.on_bus_events(
        &[
            HwBusEvent::EcoUpdate(EcoBusDelta {
                regen_bar_lvl: Some(7),
                ..EcoBusDelta::default()
            }),
            HwBusEvent::MaintUpdate(MaintBusDelta {
                maint_wrench_active: Some(0),
                ..MaintBusDelta::default()
            }),
        ],
        500,
    );
    srv.dispatch_outputs(&mut live_out);
    assert_eq!(legacy.try_recv().unwrap(), None);
    let (mut live_eco, mut live_maint) = (false, false);
    while let Ok(Some(frame)) = optin.try_recv() {
        match frame {
            HalFrame::Event(HalEvent::EnergyEconomy(e)) if e.regen_bar_lvl == 7 => live_eco = true,
            HalFrame::Event(HalEvent::Maintenance(m)) if m.maint_wrench_active == 0 => {
                live_maint = true
            }
            _ => {}
        }
    }
    assert!(live_eco && live_maint);

    // Re-sending CmdGuestReady without bit 2 revokes extended telemetry delivery cleanly.
    optin
        .send_cmd(3, true, HalCommand::GuestReady { caps: 0x0003 })
        .unwrap();
    let _ = srv.poll_sockets();
    while matches!(optin.try_recv(), Ok(Some(_))) {}
    let mut post_opt_out = srv.engine.on_bus_events(
        &[HwBusEvent::EcoUpdate(EcoBusDelta {
            regen_bar_lvl: Some(9),
            ..EcoBusDelta::default()
        })],
        900,
    );
    srv.dispatch_outputs(&mut post_opt_out);
    assert_eq!(optin.try_recv().unwrap(), None);

    // Seed all 9 extended telemetry snapshots and prove zero leakage pre-opt-in + full replay.
    seed_all_nine_extended_telemetry_snapshots(&mut srv);
    for cli in [&mut legacy, &mut optin] {
        while let Ok(Some(frame)) = cli.try_recv() {
            if let HalFrame::Event(ref ev) = frame {
                assert!(!ev.requires_extended_telemetry());
            }
        }
    }
    optin
        .send_cmd(
            4,
            true,
            HalCommand::GuestReady {
                caps: GUEST_CAP_EXTENDED_TELEMETRY,
            },
        )
        .unwrap();
    let _ = srv.poll_sockets();
    assert_all_nine_extended_snapshots_replay_before_ack(&mut optin);

    drop(optin);
    drop(legacy);
    drop(srv);
    let _ = fs::remove_dir_all(&base);
}

#[test]
fn dynamic_hello_rebroadcast_and_initial_vehicle_settings_replay() {
    let base = unique_tmp_dir("dyn-hello");
    let run_dir = base.join("run");
    let guest_dir = base.join("guest");
    fs::create_dir_all(&guest_dir).unwrap();
    let eng = MzdCoreEngine::new(
        EngineConfig {
            guest_storage_path: guest_dir.to_string_lossy().into_owned(),
            ..EngineConfig::default()
        },
        Arc::new(DualSourceReverse::new()),
    );
    let mut srv = MzdRuntimeServer::bind(&run_dir, guest_dir, eng).unwrap();

    let mut c1 = HalClient::connect(&run_dir.join(HAL_SOCK_FILE)).unwrap();
    let _ = srv.poll_sockets();
    let hello1 = match c1.try_recv().unwrap() {
        Some(HalFrame::Hello(h)) => h,
        other => panic!("expected initial Hello, got {other:?}"),
    };
    assert_eq!(hello1.verified_bcm_mask, 0);
    assert!(hello1.vehicle_settings.is_empty());
    while matches!(c1.try_recv(), Ok(Some(_))) {}

    let mut out = srv.engine.on_bus_events(
        &[HwBusEvent::VehicleSettingsRx(VehicleSettingsBusDelta {
            ssu_walk_away_lock: Some(2),
            ssu_auto_relock_time: Some(2),
            ..VehicleSettingsBusDelta::default()
        })],
        1_000,
    );
    assert!(out.broadcast_hello);
    srv.dispatch_outputs(&mut out);

    let mut frames_c1 = Vec::new();
    while let Ok(Some(f)) = c1.try_recv() {
        frames_c1.push(f);
    }
    assert!(matches!(
        frames_c1.first(),
        Some(HalFrame::Hello(h))
            if (h.verified_bcm_mask & VehicleSettingKey::WalkAwayLock.mask_bit()) != 0
                && (h.verified_bcm_mask & VehicleSettingKey::AutoRelockTimeSec.mask_bit()) != 0
    ));
    assert!(frames_c1.iter().skip(1).any(|f| matches!(
        f,
        HalFrame::Event(HalEvent::VehicleSetting {
            key_id: VehicleSettingKey::WalkAwayLock,
            value: VehicleSettingValue::Bool(true),
            ..
        })
    )));

    let mut c2 = HalClient::connect(&run_dir.join(HAL_SOCK_FILE)).unwrap();
    let _ = srv.poll_sockets();
    let hello2 = match c2.try_recv().unwrap() {
        Some(HalFrame::Hello(h)) => h,
        other => panic!("expected Hello for c2, got {other:?}"),
    };
    assert_ne!(
        hello2.verified_bcm_mask & VehicleSettingKey::WalkAwayLock.mask_bit(),
        0
    );
    let (mut c2_wal, mut c2_relock) = (false, false);
    while let Ok(Some(f)) = c2.try_recv() {
        match f {
            HalFrame::Event(HalEvent::VehicleSetting {
                key_id: VehicleSettingKey::WalkAwayLock,
                value: VehicleSettingValue::Bool(true),
                ..
            }) => c2_wal = true,
            HalFrame::Event(HalEvent::VehicleSetting {
                key_id: VehicleSettingKey::AutoRelockTimeSec,
                value: VehicleSettingValue::Int(60),
                ..
            }) => c2_relock = true,
            _ => {}
        }
    }
    assert!(c2_wal && c2_relock);

    drop(c2);
    drop(c1);
    drop(srv);
    let _ = fs::remove_dir_all(&base);
}

#[test]
fn hal_sock_backpressure_preserves_client_and_delivers_40_plus_frames_in_exact_fifo_order() {
    let base = unique_tmp_dir("bp-fifo");
    let run_dir = base.join("run");
    let guest_dir = base.join("guest");
    let eng = MzdCoreEngine::new(EngineConfig::default(), Arc::new(DualSourceReverse::new()));
    let mut srv = MzdRuntimeServer::bind(&run_dir, guest_dir, eng).unwrap();
    // Shrink server & client socket buffers so real OS WouldBlock triggers deterministically on
    // BOTH macOS (SOCK_STREAM) and Linux (SOCK_SEQPACKET) during a 45-frame burst.
    srv.hal_sock_buf_bytes = 2048;

    let mut cli = HalClient::connect(&run_dir.join(HAL_SOCK_FILE)).unwrap();
    shrink_sock_buffers_for_backpressure(cli.raw_fd(), 2048);
    let _ = srv.poll_sockets();
    assert_eq!(srv.clients.len(), 1);
    // Opt into extended telemetry so EnergyEconomy is delivered alongside VolumeUi.
    cli.send_cmd(
        1,
        true,
        HalCommand::GuestReady {
            caps: GUEST_CAP_EXTENDED_TELEMETRY,
        },
    )
    .unwrap();
    let _ = srv.poll_sockets();
    // Drain setup frames (on Linux kernels with default max_dgram_qlen=10, Hello + initial_events
    // + GuestReady Ack already exceed 11 packets and exercise OutboundQueue during handshake).
    for _ in 0..64 {
        while matches!(cli.try_recv(), Ok(Some(_))) {}
        if !srv.has_pending_writes() {
            break;
        }
        let _ = srv.flush_pending_writes();
    }
    assert!(!srv.has_pending_writes());

    // Burst 44 large FlightRecorder frames + VolumeUi + EnergyEconomy WITHOUT draining client.
    let pad = "X".repeat(900);
    for seq in 0..44u16 {
        srv.broadcast_event(&HalEvent::FlightRecorder {
            chunk_index: seq,
            total_chunks: 44,
            total_entries: 44,
            dropped_entries: 0,
            text: format!("seq={seq:03}:{pad}"),
        });
    }
    assert_eq!(
        srv.clients.len(),
        1,
        "WouldBlock backpressure must NEVER evict a connected client"
    );
    assert!(
        srv.has_pending_writes(),
        "44 x ~900 B burst into 2 KiB socket buffer must queue in OutboundQueue"
    );

    // Broadcast VolumeUi and EnergyEconomy WHILE frames are still queued: strict FIFO guarantees
    // they append AFTER seq=0..43 and NEVER reorder ahead of queued frames!
    srv.broadcast_event(&HalEvent::VolumeUi(mzd_protocol::VolumeUiEvent {
        display_stream: AudioStream::Media,
        latched_stream: AudioStream::Media,
        level: 31,
        max_level: 63,
        music_muted: false,
        user_initiated: true,
        event_origin: mzd_protocol::VolumeEventOrigin::UserKnob,
    }));
    srv.broadcast_event(&HalEvent::EnergyEconomy(mzd_protocol::EnergyEconomyEvent {
        valid_mask: 0x0001,
        regen_bar_lvl: 6,
        ..Default::default()
    }));
    assert_eq!(srv.clients.len(), 1);

    // Drain concurrently using wait_readable (POLLOUT / EPOLLOUT wakeup) + poll_sockets().
    let mut received_seqs = Vec::new();
    let mut saw_vol_at: Option<usize> = None;
    let mut saw_eco_at: Option<usize> = None;
    let mut total_after_burst = 0usize;
    let deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < deadline
        && (received_seqs.len() < 44 || saw_vol_at.is_none() || saw_eco_at.is_none())
    {
        if srv.has_pending_writes() {
            srv.wait_readable(20);
            let _ = srv.poll_sockets();
        }
        while let Ok(Some(frame)) = cli.try_recv() {
            match frame {
                HalFrame::Event(HalEvent::FlightRecorder { chunk_index, .. }) => {
                    received_seqs.push(chunk_index);
                    total_after_burst += 1;
                }
                HalFrame::Event(HalEvent::VolumeUi(v)) if v.level == 31 && v.user_initiated => {
                    saw_vol_at = Some(total_after_burst);
                    total_after_burst += 1;
                }
                HalFrame::Event(HalEvent::EnergyEconomy(e)) if e.regen_bar_lvl == 6 => {
                    saw_eco_at = Some(total_after_burst);
                    total_after_burst += 1;
                }
                _ => {}
            }
        }
    }

    assert_eq!(received_seqs, (0..44u16).collect::<Vec<_>>());
    assert_eq!(
        saw_vol_at,
        Some(44),
        "VolumeUi must arrive strictly AFTER all 44 earlier queued frames (FIFO)"
    );
    assert_eq!(
        saw_eco_at,
        Some(45),
        "EnergyEconomy must arrive strictly AFTER VolumeUi (FIFO)"
    );
    assert!(!srv.has_pending_writes());
    assert_eq!(srv.clients.len(), 1);

    drop(cli);
    drop(srv);
    let _ = fs::remove_dir_all(&base);
}

#[test]
fn hal_sock_accept_wouldblock_registers_client_and_preserves_initial_burst_fifo() {
    let base = unique_tmp_dir("bp-accept");
    let run_dir = base.join("run");
    let guest_dir = base.join("guest");
    let mut eng = MzdCoreEngine::new(EngineConfig::default(), Arc::new(DualSourceReverse::new()));
    // Pre-populate cached BCM settings + paired BT devices so `Hello + initial_events()`
    // exceeds a small 2 KiB socket buffer right inside `accept_new_clients()`!
    let _ = eng.on_bus_events(
        &[HwBusEvent::VehicleSettingsRx(VehicleSettingsBusDelta {
            rbcm_at5_door_lock: Some(3),
            rbcm_int_light_timeout: Some(2),
            rbcm_int_light_door_open: Some(2),
            rbcm_headlight_off_timer: Some(3),
            rbcm_three_blink: Some(2),
            rbcm_rain_wipers: Some(2),
            rbcm_auto_headlight_sens: Some(3),
            rbcm_drl_enabled: Some(2),
            rbcm_coming_home_light: Some(2),
            rbcm_leaving_home_light: Some(2),
            ssu_walk_away_lock: Some(2),
            ssu_auto_relock_time: Some(2),
            ssu_keyless_unlock_mode: Some(2),
            ssu_keyless_beep_vol: Some(3),
            ..VehicleSettingsBusDelta::default()
        })],
        100,
    );
    let _ = eng.on_bt_backend_update(
        crate::engine::BtBackendUpdate::Devices(
            (0..12)
                .map(|i| mzd_protocol::BluetoothDevice {
                    address: format!("AA:BB:CC:DD:EE:{i:02X}"),
                    name: format!("Paired-Phone-{i:02}-{}", "Z".repeat(80)),
                    connected: i == 0,
                    connecting: false,
                })
                .collect(),
        ),
        120,
    );
    let expected_initial_count = eng.initial_events(200).len();
    assert!(
        expected_initial_count >= 20,
        "expected >= 20 initial_events, got {expected_initial_count}"
    );

    let mut srv = MzdRuntimeServer::bind(&run_dir, guest_dir, eng).unwrap();
    srv.hal_sock_buf_bytes = 2048;

    let mut cli = HalClient::connect(&run_dir.join(HAL_SOCK_FILE)).unwrap();
    shrink_sock_buffers_for_backpressure(cli.raw_fd(), 2048);

    // Accept while client hasn't drained a single byte -> MUST stay registered!
    let _ = srv.poll_sockets();
    assert_eq!(
        srv.clients.len(),
        1,
        "accept() hitting WouldBlock on initial_events burst must STILL register client"
    );
    assert_eq!(srv.engine.guest_connected_count(), 1);
    assert!(
        srv.has_pending_writes(),
        "accept() initial burst into 2 KiB buffer must queue overflow frames"
    );

    // Broadcast a live VolumeUi BEFORE the client drains anything -> must land strictly AFTER
    // Hello + every single initial_event!
    srv.broadcast_event(&HalEvent::VolumeUi(mzd_protocol::VolumeUiEvent {
        display_stream: AudioStream::Media,
        latched_stream: AudioStream::Media,
        level: 42,
        max_level: 63,
        music_muted: false,
        user_initiated: true,
        event_origin: mzd_protocol::VolumeEventOrigin::UserKnob,
    }));

    let mut frames = Vec::new();
    let expected_total = 1 + expected_initial_count + 1;
    let deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < deadline && frames.len() < expected_total {
        if srv.has_pending_writes() {
            srv.wait_readable(20);
            let _ = srv.poll_sockets();
        }
        while let Ok(Some(f)) = cli.try_recv() {
            frames.push(f);
        }
    }

    assert_eq!(frames.len(), expected_total);
    assert!(matches!(frames.first(), Some(HalFrame::Hello(_))));
    assert!(matches!(
        frames.last(),
        Some(HalFrame::Event(HalEvent::VolumeUi(v))) if v.level == 42 && v.user_initiated
    ));
    assert!(!srv.has_pending_writes());

    drop(cli);
    drop(srv);
    let _ = fs::remove_dir_all(&base);
}

#[test]
fn hal_sock_wedged_peer_overflow_and_broken_pipe_evict_cleanly() {
    let base = unique_tmp_dir("bp-evict");
    let run_dir = base.join("run");
    let guest_dir = base.join("guest");
    let eng = MzdCoreEngine::new(EngineConfig::default(), Arc::new(DualSourceReverse::new()));
    let mut srv = MzdRuntimeServer::bind(&run_dir, guest_dir, eng).unwrap();
    srv.hal_sock_buf_bytes = 2048;

    // 1. Wedged peer exceeding MAX_PENDING_FRAMES (256) is evicted cleanly with flight log!
    let wedged = HalClient::connect(&run_dir.join(HAL_SOCK_FILE)).unwrap();
    shrink_sock_buffers_for_backpressure(wedged.raw_fd(), 2048);
    let _ = srv.poll_sockets();
    assert_eq!(srv.clients.len(), 1);

    let pad = "W".repeat(1024);
    let total_wedge = (MAX_PENDING_FRAMES + 32) as u16;
    for seq in 0..total_wedge {
        if srv.clients.is_empty() {
            break;
        }
        srv.broadcast_event(&HalEvent::FlightRecorder {
            chunk_index: seq,
            total_chunks: total_wedge,
            total_entries: u32::from(total_wedge),
            dropped_entries: 0,
            text: format!("wedge-{seq:04}:{pad}"),
        });
    }
    assert_eq!(
        srv.clients.len(),
        0,
        "wedged peer exceeding MAX_PENDING_FRAMES must be evicted cleanly"
    );
    assert_eq!(srv.engine.guest_connected_count(), 0);
    assert!(
        srv.engine
            .flight
            .dump_text()
            .contains("hal_peer_tx_overflow"),
        "overflow eviction must record hal_peer_tx_overflow in FlightRecorder"
    );
    drop(wedged);

    // 2. Peer with queued frames that disconnects (BrokenPipe) is evicted IMMEDIATELY on next
    //    flush_pending_writes() without waiting to hit MAX_PENDING_FRAMES!
    let dying = HalClient::connect(&run_dir.join(HAL_SOCK_FILE)).unwrap();
    shrink_sock_buffers_for_backpressure(dying.raw_fd(), 2048);
    let _ = srv.poll_sockets();
    assert_eq!(srv.clients.len(), 1);
    for seq in 0..20u16 {
        srv.broadcast_event(&HalEvent::FlightRecorder {
            chunk_index: seq,
            total_chunks: 20,
            total_entries: 20,
            dropped_entries: 0,
            text: format!("die-{seq:03}:{pad}"),
        });
    }
    assert_eq!(srv.clients.len(), 1);
    assert!(srv.has_pending_writes());

    drop(dying);
    thread::sleep(Duration::from_millis(10));
    let _ = srv.flush_pending_writes();
    assert_eq!(
        srv.clients.len(),
        0,
        "peer close (BrokenPipe) must evict immediately even with queued outbound frames"
    );
    assert_eq!(srv.engine.guest_connected_count(), 0);

    drop(srv);
    let _ = fs::remove_dir_all(&base);
}

#[test]
fn bt_pairing_events_capability_gating_shields_legacy_clients_and_delivers_to_opt_in() {
    use mzd_protocol::{BluetoothDevice, BtPairingEndReason, GUEST_CAP_BT_PAIRING_EVENTS};

    let base = unique_tmp_dir("bt-cap-gate");
    let run_dir = base.join("run");
    fs::create_dir_all(&run_dir).unwrap();
    let eng = MzdCoreEngine::new(EngineConfig::default(), Arc::new(DualSourceReverse::new()));
    let mut srv = MzdRuntimeServer::bind(&run_dir, base.join("guest"), eng).expect("bind server");
    let _ = srv
        .engine
        .on_bt_backend_update(crate::engine::BtBackendUpdate::Ready(true), 100);

    let mut legacy = HalClient::connect(&run_dir.join(HAL_SOCK_FILE)).unwrap();
    let mut opt_in = HalClient::connect(&run_dir.join(HAL_SOCK_FILE)).unwrap();
    let _ = srv.poll_sockets();
    while matches!(legacy.try_recv(), Ok(Some(_))) {}
    while matches!(opt_in.try_recv(), Ok(Some(_))) {}

    // Legacy client opts into extended telemetry ONLY (no GUEST_CAP_BT_PAIRING_EVENTS).
    legacy
        .send_cmd(
            1,
            true,
            HalCommand::GuestReady {
                caps: GUEST_CAP_EXTENDED_TELEMETRY,
            },
        )
        .unwrap();
    // Opt-in client enables GUEST_CAP_BT_PAIRING_EVENTS (`1 << 3`).
    opt_in
        .send_cmd(
            2,
            true,
            HalCommand::GuestReady {
                caps: GUEST_CAP_EXTENDED_TELEMETRY | GUEST_CAP_BT_PAIRING_EVENTS,
            },
        )
        .unwrap();
    let _ = srv.poll_sockets();
    while matches!(legacy.try_recv(), Ok(Some(_))) {}
    while matches!(opt_in.try_recv(), Ok(Some(_))) {}

    // Start pairing, confirm, bond a phone, and close -> emit BtDeviceBonded + BtPairingEnded.
    let mut agg = EngineStepOutput::default();
    let (_, s1) = srv.engine.handle_command(HalCommand::BtStartPairing, 1_000);
    merge_step(&mut agg, s1);
    merge_step(
        &mut agg,
        srv.engine.on_bt_backend_update(
            crate::engine::BtBackendUpdate::AdapterState {
                discoverable: true,
                pairable: true,
            },
            1_050,
        ),
    );
    merge_step(
        &mut agg,
        srv.engine.on_bt_backend_update(
            crate::engine::BtBackendUpdate::Devices(vec![BluetoothDevice {
                address: "02:00:00:00:00:88".to_string(),
                name: "Cap Test Phone".to_string(),
                connected: true,
                connecting: false,
            }]),
            1_200,
        ),
    );
    merge_step(
        &mut agg,
        srv.engine.on_bt_backend_update(
            crate::engine::BtBackendUpdate::AdapterState {
                discoverable: false,
                pairable: false,
            },
            1_250,
        ),
    );
    srv.dispatch_outputs(&mut agg);

    let mut legacy_frames = Vec::new();
    while let Ok(Some(f)) = legacy.try_recv() {
        legacy_frames.push(f);
    }
    let mut opt_in_frames = Vec::new();
    while let Ok(Some(f)) = opt_in.try_recv() {
        opt_in_frames.push(f);
    }
    assert!(
        legacy_frames
            .iter()
            .any(|f| matches!(f, HalFrame::Event(HalEvent::Bluetooth { .. }))),
        "legacy client still receives HalEvent::Bluetooth"
    );
    assert!(
        !legacy_frames.iter().any(|f| matches!(
            f,
            HalFrame::Event(HalEvent::BtDeviceBonded { .. } | HalEvent::BtPairingEnded { .. })
        )),
        "legacy client without GUEST_CAP_BT_PAIRING_EVENTS must NEVER see 0x0023/0x0024"
    );
    assert!(
        opt_in_frames.iter().any(|f| matches!(
            f,
            HalFrame::Event(HalEvent::BtDeviceBonded {
                mac,
                repaired: false,
                ..
            }) if mac == "02:00:00:00:00:88"
        )),
        "opt-in client must receive EvtBtDeviceBonded"
    );
    assert!(
        opt_in_frames.iter().any(|f| matches!(
            f,
            HalFrame::Event(HalEvent::BtPairingEnded {
                reason: BtPairingEndReason::Bonded
            })
        )),
        "opt-in client must receive EvtBtPairingEnded(Bonded)"
    );

    drop(srv);
    let _ = fs::remove_dir_all(&base);
}

#[test]
fn utility_bt_info_handshake_never_arms_crash_loop_banner_with_zero_guests() {
    use crate::engine::DrmFailoverMode;

    let dir = unique_tmp_dir("bt-util-no-crash");
    let guest_dir = dir.join("guest");
    let rev = Arc::new(DualSourceReverse::new());
    let eng = MzdCoreEngine::new(EngineConfig::default(), rev);
    let mut srv = MzdRuntimeServer::bind(&dir, guest_dir, eng).expect("bind server");
    let shm = StateShmReader::open(&dir.join(STATE_SHM_FILE)).expect("open shm");

    for run in 0..5u32 {
        let mut cli = HalClient::connect(&dir.join(HAL_SOCK_FILE)).expect("connect utility");
        cli.set_nonblocking(true).unwrap();
        let _ = srv.poll_sockets();

        let want_ack = run % 2 == 0;
        let req_id = if want_ack { 1 } else { 0 };
        cli.send_cmd(req_id, want_ack, HalCommand::Ping)
            .expect("send utility Ping");
        let _ = srv.poll_sockets();

        let mut saw_bt = false;
        let mut saw_ack = false;
        while let Ok(Some(frame)) = cli.try_recv() {
            match frame {
                HalFrame::Event(HalEvent::Bluetooth { .. }) => saw_bt = true,
                HalFrame::Ack { id: 1, ack } if want_ack => {
                    assert_eq!(ack.status, AckStatus::Ok);
                    saw_ack = true;
                }
                HalFrame::Ack { .. } if !want_ack => {
                    panic!("run {run}: want_ack=false Ping must NOT emit Ack");
                }
                _ => {}
            }
        }
        assert!(saw_bt, "run {run}: connect burst must deliver EvtBluetooth");
        assert_eq!(
            saw_ack, want_ack,
            "run {run}: Ping ack presence must match want_ack"
        );

        drop(cli);
        thread::sleep(Duration::from_millis(5));
        let _ = srv.poll_sockets();

        assert_eq!(
            srv.engine.drm_failover_mode(),
            DrmFailoverMode::Off,
            "run {run}: transient utility peer must NEVER arm CrashLoopBanner"
        );
        let snap = shm.read();
        assert!(!snap.is_crash_recovery());
        assert!(!snap.is_drm_failover());
    }

    let (_, dump) = srv
        .engine
        .handle_command(HalCommand::DumpFlightRecorder, 10_000);
    let log: String = dump
        .unicast_events
        .into_iter()
        .filter_map(|ev| match ev {
            HalEvent::FlightRecorder { text, .. } => Some(text),
            _ => None,
        })
        .collect();
    assert!(
        !log.contains("guest exited before CmdGuestReady"),
        "utility peer disconnects must NOT log false guest crashes:\n{log}"
    );

    drop(srv);
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn tuner_state_capability_gating_shields_legacy_guest_on_replay_and_live_transitions() {
    use mzd_protocol::{RadioBand, TunerState, GUEST_CAP_TUNER_STATE};

    let drain = |cli: &mut HalClient| -> Vec<HalFrame> {
        let mut out = Vec::new();
        while let Ok(Some(f)) = cli.try_recv() {
            out.push(f);
        }
        out
    };
    let has_tuner_state = |frames: &[HalFrame]| {
        frames
            .iter()
            .any(|f| matches!(f, HalFrame::Event(HalEvent::TunerState { .. })))
    };

    let base = unique_tmp_dir("tuner-state-cap-gate");
    let run_dir = base.join("run");
    fs::create_dir_all(&run_dir).unwrap();
    let cfg = EngineConfig {
        allow_sim_inject: true,
        ..EngineConfig::default()
    };
    let eng = MzdCoreEngine::new(cfg, Arc::new(DualSourceReverse::new()));
    let mut srv = MzdRuntimeServer::bind(&run_dir, base.join("guest"), eng).expect("bind server");

    let mut legacy = HalClient::connect(&run_dir.join(HAL_SOCK_FILE)).unwrap();
    let mut opt_in = HalClient::connect(&run_dir.join(HAL_SOCK_FILE)).unwrap();
    let _ = srv.poll_sockets();
    assert!(!has_tuner_state(&drain(&mut legacy)));
    assert!(!has_tuner_state(&drain(&mut opt_in)));

    // Legacy guest announces caps = 0; opt-in guest enables GUEST_CAP_TUNER_STATE (`1 << 4`).
    legacy
        .send_cmd(1, true, HalCommand::GuestReady { caps: 0 })
        .unwrap();
    opt_in
        .send_cmd(
            2,
            true,
            HalCommand::GuestReady {
                caps: GUEST_CAP_TUNER_STATE,
            },
        )
        .unwrap();
    let _ = srv.poll_sockets();

    let legacy_replay = drain(&mut legacy);
    let opt_in_replay = drain(&mut opt_in);
    assert!(legacy_replay
        .iter()
        .any(|f| matches!(f, HalFrame::Ack { id: 1, ack } if ack.status == AckStatus::Ok)));
    assert!(
        !has_tuner_state(&legacy_replay),
        "legacy guest (caps=0) must receive ZERO EvtTunerState frames on replay"
    );
    assert!(opt_in_replay.iter().any(|f| matches!(
        f,
        HalFrame::Event(HalEvent::TunerState {
            state: TunerState::Released,
            freq_khz: 0,
        })
    )));

    // Trigger live tuner transitions: TuneRadio -> Tuned, ReleaseTuner -> Released.
    let mut agg = EngineStepOutput::default();
    let (_, s1) = srv.engine.handle_command(
        HalCommand::TuneRadio {
            band: RadioBand::Fm,
            freq_khz: 91_500,
        },
        1_000,
    );
    merge_step(&mut agg, s1);
    let (_, s2) = srv.engine.handle_command(HalCommand::ReleaseTuner, 1_100);
    merge_step(&mut agg, s2);
    srv.dispatch_outputs(&mut agg);

    let legacy_live = drain(&mut legacy);
    let opt_in_live = drain(&mut opt_in);
    assert!(legacy_live
        .iter()
        .any(|f| matches!(f, HalFrame::Event(HalEvent::Tuner { .. }))));
    assert!(
        !has_tuner_state(&legacy_live),
        "legacy guest (caps=0) must receive ZERO EvtTunerState frames on live transitions"
    );
    assert!(opt_in_live.iter().any(|f| matches!(
        f,
        HalFrame::Event(HalEvent::TunerState {
            state: TunerState::Tuned,
            freq_khz: 91_500,
        })
    )));
    assert!(opt_in_live.iter().any(|f| matches!(
        f,
        HalFrame::Event(HalEvent::TunerState {
            state: TunerState::Released,
            freq_khz: 0,
        })
    )));

    drop(srv);
    let _ = fs::remove_dir_all(&base);
}

#[test]
fn deferred_apply_staged_ack_delivers_honest_failure_and_success_and_rejects_duplicate() {
    use mzd_protocol::{HalAck, SimInject, UsbUpdateMode};

    let base = unique_tmp_dir("deferred-apply-staged");
    let run_dir = base.join("run");
    let guest_dir = base.join("guest");
    let mut cfg = EngineConfig {
        allow_sim_inject: true,
        ..Default::default()
    };
    cfg.boot.two_stage_installed = Some(true);
    cfg.boot.live_usb = false;
    let mut eng = MzdCoreEngine::new(cfg, Arc::new(DualSourceReverse::new()));
    eng.set_stock_backup_verified(true);
    let _ = eng.handle_command(
        HalCommand::SimInject(SimInject::BatteryMv { mv: 13_200 }),
        100,
    );
    let mut srv = MzdRuntimeServer::bind(&run_dir, guest_dir, eng).expect("bind");
    srv.set_defer_apply_staged_ack(true);

    let drain = |c: &mut HalClient| {
        let mut out = Vec::new();
        while let Ok(Some(f)) = c.try_recv() {
            out.push(f);
        }
        out
    };
    let mut c1 = HalClient::connect(&run_dir.join(HAL_SOCK_FILE)).unwrap();
    c1.set_nonblocking(true).unwrap();
    let mut c2 = HalClient::connect(&run_dir.join(HAL_SOCK_FILE)).unwrap();
    c2.set_nonblocking(true).unwrap();
    let _ = srv.poll_sockets();
    let _ = drain(&mut c1);
    let _ = drain(&mut c2);

    // First client requests ApplyStaged -> deferred (no premature Ack::Ok!).
    c1.send_cmd(
        71,
        true,
        HalCommand::UsbUpdate {
            mode: UsbUpdateMode::ApplyStaged,
        },
    )
    .unwrap();
    let out = srv.poll_sockets();
    assert!(matches!(
        out.lifecycle_request,
        Some(crate::engine::LifecycleRequest::UsbUpdate(ref req))
            if req.mode == UsbUpdateMode::ApplyStaged
    ));
    assert!(srv.has_pending_apply_staged_ack());
    assert!(
        drain(&mut c1).is_empty(),
        "ApplyStaged must NOT send Ack::Ok before host verification"
    );

    // Concurrent second ApplyStaged while first is pending fails closed immediately.
    c2.send_cmd(
        72,
        true,
        HalCommand::UsbUpdate {
            mode: UsbUpdateMode::ApplyStaged,
        },
    )
    .unwrap();
    let dup_out = srv.poll_sockets();
    assert!(dup_out.lifecycle_request.is_none());
    let dup_frames = drain(&mut c2);
    assert!(dup_frames.iter().any(|f| matches!(
        f,
        HalFrame::Ack { id: 72, ack } if ack.status == AckStatus::BlockedByInterlock
    )));

    // Completing with honest non-OK Ack delivers exact failure to c1 and clears pending state.
    srv.complete_apply_staged_ack(HalAck {
        status: AckStatus::BadRequest,
        detail: "staged bundle verification failed".to_owned(),
        persisted: false,
    });
    assert!(!srv.has_pending_apply_staged_ack());
    let c1_err = drain(&mut c1);
    assert!(c1_err.iter().any(|f| matches!(
        f,
        HalFrame::Ack { id: 71, ack }
            if ack.status == AckStatus::BadRequest
                && ack.detail == "staged bundle verification failed"
                && !ack.persisted
    )));

    // Second request succeeds and delivers honest Ok with persisted=true.
    c1.send_cmd(
        73,
        true,
        HalCommand::UsbUpdate {
            mode: UsbUpdateMode::ApplyStaged,
        },
    )
    .unwrap();
    let _ = srv.poll_sockets();
    assert!(srv.has_pending_apply_staged_ack());
    srv.complete_apply_staged_ack(HalAck {
        status: AckStatus::Ok,
        detail: "staged update verified and armed; rebooting".to_owned(),
        persisted: true,
    });
    assert!(!srv.has_pending_apply_staged_ack());
    let c1_ok = drain(&mut c1);
    assert!(c1_ok.iter().any(|f| matches!(
        f,
        HalFrame::Ack { id: 73, ack } if ack.status == AckStatus::Ok && ack.persisted
    )));

    drop(srv);
    let _ = fs::remove_dir_all(&base);
}

#[test]
fn socket_powerdown_ready_reanchors_before_same_step_tick_after_slow_syncfs() {
    use crate::bus::{HwBusCommand, HwBusEvent, VipPowerDiagEvent};
    use crate::power::{
        ACC_OFF_DEBOUNCE_MS, POWERDOWN_HOLD_RELEASE_DELAY_MS, PUBLIC_CAN_STATE_SLEEP,
    };
    use std::sync::atomic::Ordering;

    let base = unique_tmp_dir("pd-reanchor");
    let run = base.join("run");
    let guest = base.join("guest");
    fs::create_dir_all(&guest).unwrap();

    let cfg = EngineConfig {
        guest_storage_backing: mzd_protocol::GuestStorageBacking::Boot1,
        guest_storage_path: guest.to_string_lossy().into_owned(),
        ..Default::default()
    };
    let mut srv = MzdRuntimeServer::bind(
        &run,
        guest.clone(),
        MzdCoreEngine::new(cfg, Arc::new(DualSourceReverse::new())),
    )
    .unwrap();
    let clock = srv.clock_offset_handle();
    let mut cli = HalClient::connect(&run.join(HAL_SOCK_FILE)).unwrap();
    let _ = srv.poll_sockets();
    assert!(matches!(cli.recv().expect("hello"), HalFrame::Hello(_)));
    for _ in 0..9 {
        assert!(matches!(cli.recv().expect("init evt"), HalFrame::Event(_)));
    }

    // Enter Quiescing(AccOff) with PublicCanStatus == Sleep(2) using strictly monotonic clock.
    let t0 = srv.monotonic_ms();
    let _ = srv.engine.on_gpio106_acc(false, t0);
    clock.fetch_add(ACC_OFF_DEBOUNCE_MS, Ordering::AcqRel);
    let q0 = srv.monotonic_ms();
    let _ = srv.engine.tick(q0);
    clock.fetch_add(10, Ordering::AcqRel);
    let t_can = srv.monotonic_ms();
    let _ = srv.engine.on_bus_events(
        &[HwBusEvent::VipPowerDiag(
            VipPowerDiagEvent::PublicCanStatus {
                state: PUBLIC_CAN_STATE_SLEEP,
                aux: 0,
            },
        )],
        t_can,
    );

    // Guest sends CmdPowerdownReady over socket; simulate a >= 100 ms synchronous syncfs stall
    // inside `poll_sockets_with_hooks` and verify production code re-anchors before returning.
    cli.send_cmd(301, true, HalCommand::PowerdownReady).unwrap();
    let stall_ms = POWERDOWN_HOLD_RELEASE_DELAY_MS + 50;
    let t_before_poll = srv.monotonic_ms();
    let agg = srv.poll_sockets_with_hooks(
        || {},
        |_, _| {
            clock.fetch_add(stall_ms, Ordering::AcqRel);
        },
    );
    assert_eq!(agg.bus_tx, vec![HwBusCommand::PowerdownReady]);
    assert!(!agg.bus_tx.contains(&HwBusCommand::PowerHold(false)));

    let deadline = srv
        .engine
        .power
        .quiesce_deadline_ms()
        .expect("awaiting 100 ms hold release");
    assert!(
        deadline - POWERDOWN_HOLD_RELEASE_DELAY_MS >= t_before_poll + stall_ms,
        "poll_sockets_with_sim_hook must re-anchor post-syncfs (deadline={deadline}, before={t_before_poll}, stall={stall_ms})"
    );
    let same_step = srv.engine.tick(t_before_poll + stall_ms);
    assert!(
        !same_step.bus_tx.contains(&HwBusCommand::PowerHold(false)),
        "PowerHold(false) must not collapse into the same step as PowerdownReady"
    );
    assert!(srv.engine.tick(deadline - 1).bus_tx.is_empty());
    let release = srv.engine.tick(deadline);
    assert_eq!(release.bus_tx, vec![HwBusCommand::PowerHold(false)]);

    drop(srv);
    let _ = fs::remove_dir_all(&base);
}
