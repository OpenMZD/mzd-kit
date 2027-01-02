// SPDX-License-Identifier: GPL-3.0-or-later
//! Async worker cancellation and timeout tests for `ApplyStaged`.

use super::staged_fs_tests::{setup_p4_src, unique_dir, write_mock_ok_helper};
use super::*;
use mzd_protocol::AckStatus;
use mzdd_core::server::WakeupSignal;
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
