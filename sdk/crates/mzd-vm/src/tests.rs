// SPDX-License-Identifier: GPL-3.0-or-later
//! Library unit tests for `mzd-vm` Guest lifecycle, diagnostic dumps, and script finalization.

use crate::inject::ScriptRunSummary;
use crate::render::{self, FrameSource};
use crate::runner::finalize_exit_after_script;
use crate::sim_server::SimServerHandle;
use crate::{
    DiagnosticLogContext, GuestController, GuestProcessState, GuiLaunchPlan, dump_diagnostic_log,
};
use mzd_protocol::{
    DISPLAY_SHM_FILE, DISPLAY_SHM_PIXEL_COUNT, DisplayShmGuest, DisplayShmHost, endpoint_path,
};
use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};
use std::thread;
use std::time::{Duration, Instant};

fn unique_temp_dir(tag: &str) -> PathBuf {
    static NEXT_ID: AtomicU32 = AtomicU32::new(1);
    let seq = NEXT_ID.fetch_add(1, Ordering::Relaxed);
    let dir = PathBuf::from(format!("/tmp/mzd-vm-{tag}-{}-{seq}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).expect("create temp dir");
    dir
}

#[test]
fn guest_controller_detects_exit_clears_display_shm_and_restarts() {
    let dir = unique_temp_dir("lifecycle");
    let disp_path = endpoint_path(&dir, DISPLAY_SHM_FILE);
    let disp_host = DisplayShmHost::create(&disp_path).expect("create display.shm");

    let mut guest_disp = DisplayShmGuest::open(&disp_path).expect("open guest display.shm");
    let frame = vec![0x0012_3456u32; DISPLAY_SHM_PIXEL_COUNT];
    let _ = guest_disp.present_xrgb8888(&frame).expect("present frame");
    assert_eq!(disp_host.current_seq(), 2);

    let plan = GuiLaunchPlan::NativeGuest(vec![
        "/bin/sh".to_string(),
        "-c".to_string(),
        "exit 7".to_string(),
    ]);
    let mut ctrl = GuestController::start(
        plan,
        dir.clone(),
        dir.join("data"),
        "test-guest".to_string(),
        disp_path.clone(),
    )
    .expect("start guest");

    let deadline = Instant::now() + Duration::from_secs(3);
    let mut observed = ctrl.poll_state();
    while !matches!(observed, GuestProcessState::Exited { .. }) && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(10));
        observed = ctrl.poll_state();
    }
    assert_eq!(
        observed,
        GuestProcessState::Exited {
            code: 7,
            generation: 1
        }
    );
    assert_eq!(
        disp_host.current_seq(),
        0,
        "exiting Guest must clear stale display.shm sequence back to 0"
    );
    let mut probe = vec![0x00FF_FFFFu32; DISPLAY_SHM_PIXEL_COUNT];
    assert!(
        disp_host.read_latest_xrgb(&mut probe).is_none(),
        "stale pixels must not be readable once Guest exits"
    );

    let restarted = ctrl.restart().expect("restart guest");
    assert_eq!(restarted, GuestProcessState::Running { generation: 2 });
    let _ = ctrl.shutdown();
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn dump_diagnostic_log_writes_state_and_flight_recorder() {
    let dir = unique_temp_dir("diag");
    let _sim = SimServerHandle::start(&dir).expect("start built-in sim server");
    let snap = render::read_state_or_default(&dir);
    let ui_events = vec!["[     12ms] [gui] booted".to_string()];
    let ctx = DiagnosticLogContext {
        run_dir: &dir,
        guest_id: "hello-cmu",
        guest_state: GuestProcessState::Exited {
            code: 0,
            generation: 1,
        },
        healthy: false,
        frame_source: FrameSource::Stopped,
        display_seq: 0,
        measured_fps: 0,
        snap: &snap,
        ui_events: &ui_events,
    };
    let log_path = dump_diagnostic_log(&ctx, 1).expect("dump diagnostic log");
    let content = fs::read_to_string(&log_path).expect("read diagnostic log");
    assert!(content.contains("mzd-vm Diagnostic Report"));
    assert!(content.contains("guest_process : exited (code=0, generation 1)"));
    assert!(content.contains("ACC_ON"));
    assert!(content.contains("[gui] booted"));
    assert!(
        content.contains("mzd-vm virtual CMU ready"),
        "diagnostic log must include live hal.sock flight recorder entries:\n{content}"
    );
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn finalize_exit_after_script_fails_closed_on_premature_zero_exit() {
    let ok = finalize_exit_after_script(
        None,
        Ok(ScriptRunSummary {
            ready_ms: Some(15),
            script_steps: 3,
            screenshots: 1,
        }),
        3,
        1,
    )
    .expect("full script completion should succeed");
    assert_eq!(
        ok,
        (
            0,
            Some("MZD_VM_OK: ready_ms=15 script_steps=3 screenshots=2".to_string())
        )
    );

    let premature = finalize_exit_after_script(
        Some(0),
        Ok(ScriptRunSummary {
            ready_ms: None,
            script_steps: 0,
            screenshots: 0,
        }),
        3,
        0,
    );
    assert!(premature.is_err());

    let aborted_err = finalize_exit_after_script(
        Some(0),
        Err("aborted while waiting for guest readiness".to_string()),
        1,
        0,
    );
    assert!(aborted_err.is_err());

    let clean_shutdown = finalize_exit_after_script(
        Some(0),
        Ok(ScriptRunSummary {
            ready_ms: Some(10),
            script_steps: 2,
            screenshots: 0,
        }),
        2,
        1,
    )
    .expect("complete script followed by clean exit 0 should succeed");
    assert_eq!(
        clean_shutdown,
        (
            0,
            Some("MZD_VM_OK: ready_ms=10 script_steps=2 screenshots=1".to_string())
        )
    );

    let nonzero = finalize_exit_after_script(
        Some(42),
        Err("aborted while waiting for guest readiness".to_string()),
        1,
        0,
    )
    .expect("non-zero guest exit returns Ok(42)");
    assert_eq!(nonzero, (42, None));
}
