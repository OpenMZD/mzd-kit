// SPDX-License-Identifier: GPL-3.0-or-later
//! Async worker cancellation, timeout, and Reverse/motion preemption tests for `ApplyStaged`.

use super::staged_fs_tests::{setup_p4_src, unique_dir, write_mock_ok_helper};
use super::*;
use crate::inbox::{HwEvent, PriorityHwInbox};
use mzd_protocol::{
    AckStatus, HalClient, HalCommand, HalFrame, InterlockBlock, SimInject, UsbUpdateMode,
    VehicleGear, HAL_SOCK_FILE,
};
use mzdd_core::engine::{EngineConfig, LifecycleRequest, MzdCoreEngine};
use mzdd_core::reverse::DualSourceReverse;
use mzdd_core::server::{MzdRuntimeServer, WakeupSignal};
use std::os::unix::fs::PermissionsExt;
use std::sync::atomic::AtomicBool;
use std::sync::Arc;
use std::time::{Duration, Instant};

#[test]
fn staged_update_worker_cancels_slow_verify_promptly_and_restores_quarantine() {
    let base = unique_dir("worker-cancel");
    let p4 = base.join("p4");
    let src = setup_p4_src(&p4, "async-v1");
    let wake_sig = WakeupSignal::new().unwrap();
    let wake_closed = Arc::new(AtomicBool::new(false));
    let wake = wake_sig.handle(Arc::clone(&wake_closed));

    let pid_file = base.join("slow.pid");
    let pid_tmp = base.join("slow.pid.tmp");
    let mock_slow = base.join("mock-slow");
    std::fs::write(
        &mock_slow,
        format!(
            "#!/bin/sh\necho $$ > '{}' && mv '{}' '{}'\nexec sleep 10\n",
            pid_tmp.display(),
            pid_tmp.display(),
            pid_file.display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&mock_slow, std::fs::Permissions::from_mode(0o755)).unwrap();

    let q1 = quarantine_staged_update_atomic(&p4).unwrap();
    let mut worker = StagedUpdateWorker::default();
    let t_start = Instant::now();
    worker
        .start_with(q1, mock_slow, false, Duration::from_secs(10), wake)
        .unwrap();
    assert!(
        t_start.elapsed() < Duration::from_millis(200),
        "start_with must never block reactor"
    );
    assert!(worker.is_running());

    let pid_deadline = Instant::now() + Duration::from_millis(2_000);
    let mut child_pid: libc::pid_t = 0;
    while Instant::now() < pid_deadline {
        if let Some(pid) = std::fs::read_to_string(&pid_file)
            .ok()
            .and_then(|s| s.trim().parse::<libc::pid_t>().ok())
            .filter(|&pid| pid > 1)
        {
            child_pid = pid;
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(child_pid > 1, "expected slow verify child pid");

    let t_cancel = Instant::now();
    assert!(worker.cancel_and_restore());
    assert!(
        t_cancel.elapsed() < Duration::from_millis(800),
        "cancel_and_restore must SIGKILL+reap promptly, took {:?}",
        t_cancel.elapsed()
    );
    assert!(!worker.is_running());
    assert!(
        is_pid_gone_or_zombie(child_pid),
        "slow child must be reaped"
    );
    assert!(!p4.join(STAGED_UPDATE_VERIFYING_REL).exists());
    assert_eq!(std::fs::read(&src).unwrap(), b"PK\x03\x04async-v1");

    let _ = std::fs::remove_dir_all(&base);
}

#[test]
fn staged_update_worker_handles_timeout_and_happy_path_verification() {
    let base = unique_dir("worker-timeout-ok");
    let p4 = base.join("p4");
    let src = setup_p4_src(&p4, "async-v2");
    let wake_sig = WakeupSignal::new().unwrap();
    let wake_closed = Arc::new(AtomicBool::new(false));
    let wake = wake_sig.handle(Arc::clone(&wake_closed));

    let mock_slow = base.join("mock-slow");
    std::fs::write(&mock_slow, "#!/bin/sh\nexec sleep 5\n").unwrap();
    std::fs::set_permissions(&mock_slow, std::fs::Permissions::from_mode(0o755)).unwrap();

    let mut worker = StagedUpdateWorker::default();
    let q1 = quarantine_staged_update_atomic(&p4).unwrap();
    worker
        .start_with(
            q1,
            mock_slow,
            false,
            Duration::from_millis(80),
            wake.clone(),
        )
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(2);
    let timeout_out = loop {
        if let Some(o) = worker.poll_completed() {
            break o;
        }
        assert!(Instant::now() < deadline, "timeout worker did not finish");
        std::thread::sleep(Duration::from_millis(10));
    };
    let err_to = timeout_out.result.unwrap_err();
    assert_eq!(err_to.status, AckStatus::BadRequest);
    assert!(err_to.detail.contains("timed out"));
    restore_staged_update_file_to_src(&timeout_out.p4_root, &timeout_out.verifying_file);
    assert!(src.is_file());

    let mock_ok = base.join("mock-ok");
    write_mock_ok_helper(&mock_ok);
    let q2 = quarantine_staged_update_atomic(&p4).unwrap();
    worker
        .start_with(q2, mock_ok, true, Duration::from_secs(5), wake)
        .unwrap();
    let ok_deadline = Instant::now() + Duration::from_secs(2);
    let ok_out = loop {
        if let Some(o) = worker.poll_completed() {
            break o;
        }
        assert!(Instant::now() < ok_deadline, "ok worker did not finish");
        std::thread::sleep(Duration::from_millis(10));
    };
    let verified = ok_out.result.expect("worker verification succeeds");
    assert_eq!(verified.info.name, "DemoOS");
    assert_eq!(ok_out.verifying_file, p4.join(STAGED_UPDATE_VERIFYING_REL));
    assert!(!src.exists(), "quarantine stays isolated until commit");

    let _ = std::fs::remove_dir_all(&base);
}

fn make_two_stage_server(base: &std::path::Path) -> (MzdRuntimeServer, HalClient) {
    let run_dir = base.join("run");
    let guest_dir = base.join("guest");
    let dual_rev = Arc::new(DualSourceReverse::new());
    let mut cfg = EngineConfig {
        allow_sim_inject: true,
        ..Default::default()
    };
    cfg.boot.two_stage_installed = Some(true);
    cfg.boot.live_usb = false;
    let mut eng = MzdCoreEngine::new(cfg, dual_rev);
    eng.set_stock_backup_verified(true);
    let _ = eng.handle_command(
        HalCommand::SimInject(SimInject::BatteryMv { mv: 13_200 }),
        100,
    );
    let mut srv = MzdRuntimeServer::bind(&run_dir, guest_dir, eng).expect("bind");
    srv.set_defer_apply_staged_ack(true);
    let mut client = HalClient::connect(&run_dir.join(HAL_SOCK_FILE)).unwrap();
    client.set_nonblocking(true).unwrap();
    let _ = srv.poll_sockets();
    while client.try_recv().ok().flatten().is_some() {}
    (srv, client)
}

#[test]
fn staged_update_same_tick_reverse_preempts_before_worker_launch() {
    let base = unique_dir("preempt-before");
    let p4 = base.join("p4");
    let src = setup_p4_src(&p4, "preempt-v1");
    let (mut srv, mut client) = make_two_stage_server(&base);
    let hw_inbox = PriorityHwInbox::new();

    client
        .send_cmd(
            90,
            true,
            HalCommand::UsbUpdate {
                mode: UsbUpdateMode::ApplyStaged,
            },
        )
        .unwrap();
    let out = srv.poll_sockets();
    assert!(matches!(
        out.lifecycle_request,
        Some(LifecycleRequest::UsbUpdate(ref r)) if r.mode == UsbUpdateMode::ApplyStaged
    ));
    assert!(srv.has_pending_apply_staged_ack());

    hw_inbox.push(HwEvent::Gpio43Reverse(true));
    assert!(hw_inbox.reverse_pending());
    srv.complete_apply_staged_ack(
        StagedUpdateError::blocked("staged update blocked by safety interlock").into_ack(),
    );
    let mut got_blocked = false;
    while let Ok(Some(f)) = client.try_recv() {
        if matches!(f, HalFrame::Ack { id: 90, ack } if ack.status == AckStatus::BlockedByInterlock)
        {
            got_blocked = true;
        }
    }
    assert!(got_blocked, "client must receive BlockedByInterlock");
    assert!(src.is_file(), "src untouched");
    assert!(!p4.join("mzd-boot/next-action").exists());

    drop(srv);
    let _ = std::fs::remove_dir_all(&base);
}

#[test]
fn staged_update_motion_after_verify_blocks_commit_and_restores_src() {
    let base = unique_dir("preempt-after");
    let p4 = base.join("p4");
    let src = setup_p4_src(&p4, "preempt-v2");
    let mock_ok = base.join("mock-ok");
    write_mock_ok_helper(&mock_ok);
    let (mut srv, mut client) = make_two_stage_server(&base);

    client
        .send_cmd(
            91,
            true,
            HalCommand::UsbUpdate {
                mode: UsbUpdateMode::ApplyStaged,
            },
        )
        .unwrap();
    let _ = srv.poll_sockets();
    let q = quarantine_staged_update_atomic(&p4).unwrap();
    let mut worker = StagedUpdateWorker::default();
    worker
        .start_with(
            q,
            mock_ok,
            true,
            Duration::from_secs(5),
            srv.wakeup_handle(),
        )
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(2);
    let outcome = loop {
        if let Some(o) = worker.poll_completed() {
            break o;
        }
        assert!(Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(10));
    };
    assert!(outcome.result.is_ok());

    let _ = srv.engine.handle_command(
        HalCommand::SimInject(SimInject::Vehicle {
            speed_kph_x10: 50,
            gear: VehicleGear::Drive,
            steering_deg_x10: 0,
            parking_brake: false,
        }),
        srv.monotonic_ms(),
    );
    assert_ne!(
        srv.engine.flash_interlock_block(srv.monotonic_ms()),
        InterlockBlock::None
    );
    restore_staged_update_file_to_src(&outcome.p4_root, &outcome.verifying_file);
    srv.complete_apply_staged_ack(
        StagedUpdateError::blocked("staged update preempted by safety interlock").into_ack(),
    );

    let mut got_blocked = false;
    while let Ok(Some(f)) = client.try_recv() {
        if matches!(f, HalFrame::Ack { id: 91, ack } if ack.status == AckStatus::BlockedByInterlock)
        {
            got_blocked = true;
        }
    }
    assert!(got_blocked, "client must receive BlockedByInterlock");
    assert!(!p4.join("mzd-boot/next-action").exists());
    assert!(!p4.join(STAGED_UPDATE_DST_REL).exists());
    assert_eq!(std::fs::read(&src).unwrap(), b"PK\x03\x04preempt-v2");

    drop(srv);
    let _ = std::fs::remove_dir_all(&base);
}
