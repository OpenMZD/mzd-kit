// SPDX-License-Identifier: GPL-3.0-or-later
//! Unit tests for the opt-in procedural parking / 360° camera preview fixture.
#![forbid(unsafe_code)]

use super::parking_preview::{
    CameraPreview, CameraProfile, Layout, PreviewConfig, Trigger, Vehicle,
};
use super::parking_scenes;
use super::{CamShmDriverState, SimLoopDriver};
use crate::cam_shm::{CAM_SHM_SIM_FRAME_BYTES, CAM_SHM_SIM_W, CameraShmPublisher};
use mzd_protocol::{
    AckStatus, CAM_SHM_FILE, HalCommand, HalEvent, IgnitionState, PARKING_STATUS_ACTIVE,
    PARKING_STATUS_DISP_REQ, PARKING_VALID_SONAR_0114, PARKING_VALID_VIEW_0102,
    ParkingSensorsEvent, ReverseSource, SafetyAdasEvent, SimInject, VEH_CAP_FEAT_REAR_WIDE_VIEW,
    VEH_CAP_FEAT_TOP_VIEW, VehicleCapabilitiesEvent, VehicleGear, endpoint_path,
};
use mzdd_core::engine::{EngineStepOutput, MzdCoreEngine};
use mzdd_core::server::{PreInjectSnapshot, SimCommandHook};
use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

static PARKING_TEST_SEQ: AtomicU64 = AtomicU64::new(0);

fn build_preview_driver(tag: &str, cfg: PreviewConfig) -> (PathBuf, MzdCoreEngine, SimLoopDriver) {
    let seq = PARKING_TEST_SEQ.fetch_add(1, Ordering::Relaxed);
    let dir = PathBuf::from(format!("/tmp/mzd-park-{tag}-{}-{seq}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).expect("mkdir test dir");

    let mut engine = MzdCoreEngine::new_virtual_cmu(&dir.join("guest"), true);
    let mut caps = engine.vehicle_capabilities();
    let mut parking = engine.parking_sensors();
    let preview = CameraPreview::from_config(cfg, &mut caps, &mut parking);
    engine.sim_set_vehicle_capabilities(caps);
    engine.sim_set_parking_sensors(parking);
    engine.sim_set_lock_gear_in_reverse(true);

    let cam_shm =
        CameraShmPublisher::create(&endpoint_path(&dir, CAM_SHM_FILE)).expect("create camera.shm");
    let cam_driver = CamShmDriverState::new(&engine);
    let driver = SimLoopDriver {
        cam_driver,
        cam_shm,
        preview: Some(preview),
    };
    (dir, engine, driver)
}

fn run_sim_inject(
    engine: &mut MzdCoreEngine,
    driver: &mut SimLoopDriver,
    inj: SimInject,
    now_ms: u64,
) -> Result<EngineStepOutput, AckStatus> {
    if let Err(err) = driver.pre_sim_inject(engine, &inj) {
        return Err(err.status);
    }
    let pre = PreInjectSnapshot {
        was_run: engine.power.acc_on() && engine.power.ignition == IgnitionState::Run,
        prev_gear: engine.vehicle_gear(),
        prev_parking_disp_req: engine.parking_sensors().is_display_requested(),
    };
    let (ack, mut step) =
        engine.handle_command_from_peer(HalCommand::SimInject(inj.clone()), None, 1, now_ms);
    if ack.status != AckStatus::Ok {
        return Err(ack.status);
    }
    driver.post_sim_inject(engine, &inj, &pre, now_ms, &mut step);
    Ok(step)
}

fn view_inject(view_sys: u8, cam_view: u8) -> SimInject {
    SimInject::ParkingSensors(ParkingSensorsEvent {
        valid_mask: PARKING_VALID_VIEW_0102,
        view_system_status: view_sys,
        camera_view_status: cam_view,
        ..ParkingSensorsEvent::default()
    })
}

#[test]
fn parking_scenes_render_eight_distinct_rgb565_frames_with_rhd_pane_swap() {
    let frames = parking_scenes::render_all_frames();
    for (idx, frame) in frames.iter().enumerate() {
        assert_eq!(
            frame.len(),
            CAM_SHM_SIM_FRAME_BYTES,
            "layout {idx} must match 720x480 RGB565 frame size"
        );
    }
    for i in 0..frames.len() {
        for j in (i + 1)..frames.len() {
            assert_ne!(
                frames[i], frames[j],
                "layouts {i} and {j} must be visually distinct"
            );
        }
    }

    // Verify RHD swaps panes cleanly without mirroring camera pixels:
    // TopRear (0) lens [0..472] == TopRearRhd (6) lens [248..720],
    // TopRear (0) overhead [476..720] == TopRearRhd (6) overhead [0..244].
    let row_bytes = (CAM_SHM_SIM_W as usize) * 2;
    let lens_bytes = 472 * 2;
    let top_bytes = 244 * 2;
    let rhd_lens_off = (720 - 472) * 2;
    let lhd_top_off = 476 * 2;
    for y in [80usize, 240, 400] {
        let row = y * row_bytes;
        assert_eq!(
            &frames[Layout::TopRear as usize][row..row + lens_bytes],
            &frames[Layout::TopRearRhd as usize]
                [row + rhd_lens_off..row + rhd_lens_off + lens_bytes],
            "RHD must swap perspective pane without mirroring pixels at row {y}"
        );
        assert_eq!(
            &frames[Layout::TopRear as usize][row + lhd_top_off..row + lhd_top_off + top_bytes],
            &frames[Layout::TopRearRhd as usize][row..row + top_bytes],
            "RHD must swap overhead pane without mirroring pixels at row {y}"
        );
    }
}

#[test]
fn camera_preview_forward_session_timers_after_reverse_and_obstacles() {
    let mut caps = VehicleCapabilitiesEvent::default();
    let mut parking = ParkingSensorsEvent::default();
    let mut preview = CameraPreview::from_config(
        PreviewConfig {
            profile: CameraProfile::Surround,
            startup: false,
            after_reverse: true,
            obstacle_popup: true,
        },
        &mut caps,
        &mut parking,
    );
    assert!(caps.has_feature(VEH_CAP_FEAT_TOP_VIEW | VEH_CAP_FEAT_REAR_WIDE_VIEW));
    assert_eq!(
        (parking.view_system_status, parking.camera_view_status),
        (0, 0)
    );

    let drive_slow = Vehicle {
        reverse: false,
        ignition_on: true,
        gear: VehicleGear::Drive,
        speed: 50,
        parking_brake: false,
    };
    preview.update(drive_slow, &mut parking, 1_000, Trigger::ReverseEdge);
    assert_eq!(
        (parking.view_system_status, parking.camera_view_status),
        (1, 3)
    );

    // Switching to FrontWide (4) is remembered and preserves the 270 s deadline.
    parking.camera_view_status = 4;
    preview.update(drive_slow, &mut parking, 100_000, Trigger::Selection);
    preview.update(drive_slow, &mut parking, 270_999, Trigger::Tick);
    assert_eq!(
        (parking.view_system_status, parking.camera_view_status),
        (1, 4)
    );
    preview.update(drive_slow, &mut parking, 271_000, Trigger::Tick);
    assert_eq!(
        (parking.view_system_status, parking.camera_view_status),
        (0, 0)
    );

    // Manual VIEW toggle at >= 15 km/h allows 8 s look and recalls remembered view (4);
    // slowing below 15 km/h within 8 s keeps the rest of the 270 s session alive.
    let drive_fast = Vehicle {
        speed: 180,
        ..drive_slow
    };
    preview.selector.press_view();
    preview.update(drive_fast, &mut parking, 300_000, Trigger::Tick);
    assert_eq!(
        (parking.view_system_status, parking.camera_view_status),
        (1, 4)
    );
    preview.update(drive_fast, &mut parking, 307_999, Trigger::Tick);
    assert_eq!(parking.view_system_status, 1);
    preview.update(drive_slow, &mut parking, 308_000, Trigger::Tick);
    assert_eq!(parking.view_system_status, 1);
    preview.update(drive_fast, &mut parking, 309_000, Trigger::Tick);
    assert_eq!(
        (parking.view_system_status, parking.camera_view_status),
        (0, 0)
    );

    // Obstruction popup opens TopFront only when parking brake is released in Drive < 15 km/h.
    let drive_braked = Vehicle {
        parking_brake: true,
        ..drive_slow
    };
    preview.update(drive_braked, &mut parking, 320_000, Trigger::Obstruction);
    assert_eq!(parking.view_system_status, 0);
    preview.update(drive_slow, &mut parking, 321_000, Trigger::Obstruction);
    assert_eq!(
        (parking.view_system_status, parking.camera_view_status),
        (1, 3)
    );

    // Shifting into Park cancels active forward view; VIEW press while already in Park is allowed.
    let parked = Vehicle {
        gear: VehicleGear::Park,
        speed: 0,
        parking_brake: true,
        ..drive_slow
    };
    preview.update(parked, &mut parking, 322_000, Trigger::GearChange);
    assert_eq!(parking.view_system_status, 0);
    preview.selector.press_view();
    preview.update(parked, &mut parking, 323_000, Trigger::Tick);
    assert_eq!(
        (parking.view_system_status, parking.camera_view_status),
        (1, 3)
    );
}

#[test]
fn sim_loop_driver_view_interlocks_and_rear_profile() {
    let (dir, mut engine, mut driver) = build_preview_driver(
        "interlocks",
        PreviewConfig {
            profile: CameraProfile::Surround,
            startup: false,
            after_reverse: true,
            obstacle_popup: true,
        },
    );

    assert_eq!(
        run_sim_inject(&mut engine, &mut driver, view_inject(1, 2), 100).unwrap_err(),
        AckStatus::BlockedByInterlock
    );
    assert_eq!(
        run_sim_inject(&mut engine, &mut driver, view_inject(1, 9), 110).unwrap_err(),
        AckStatus::InvalidValue
    );

    let opaque_step = run_sim_inject(
        &mut engine,
        &mut driver,
        SimInject::ParkingSensors(ParkingSensorsEvent {
            valid_mask: PARKING_VALID_SONAR_0114 | PARKING_VALID_VIEW_0102,
            status_flags: PARKING_STATUS_ACTIVE | PARKING_STATUS_DISP_REQ,
            view_system_status: 2,
            camera_view_status: 7,
            ..ParkingSensorsEvent::default()
        }),
        120,
    )
    .expect("opaque telemetry replay");
    assert!(opaque_step.hal_events.iter().any(|ev| matches!(
        ev,
        HalEvent::ParkingSensors(p) if p.view_system_status == 2 && p.camera_view_status == 7
    )));

    driver
        .preview
        .as_ref()
        .unwrap()
        .selector
        .select(CameraProfile::Rear);
    let mut tick_out = EngineStepOutput::default();
    driver.tick_preview(&mut engine, 300, &mut tick_out);
    assert_eq!(
        run_sim_inject(&mut engine, &mut driver, view_inject(1, 3), 310).unwrap_err(),
        AckStatus::Unsupported
    );

    drop(driver);
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn sim_loop_driver_reverse_gear_staging_and_preview_resets() {
    let (dir, mut engine, mut driver) = build_preview_driver(
        "staging-reset",
        PreviewConfig {
            profile: CameraProfile::Surround,
            startup: false,
            after_reverse: true,
            obstacle_popup: true,
        },
    );

    let _ = run_sim_inject(
        &mut engine,
        &mut driver,
        SimInject::Reverse {
            engaged: true,
            source: ReverseSource::Sim,
        },
        200,
    )
    .expect("enter reverse");
    assert_eq!(
        run_sim_inject(&mut engine, &mut driver, view_inject(1, 3), 210).unwrap_err(),
        AckStatus::BlockedByInterlock
    );
    let _ = run_sim_inject(
        &mut engine,
        &mut driver,
        SimInject::Vehicle {
            speed_kph_x10: 0,
            steering_deg_x10: 0,
            gear: VehicleGear::Drive,
            parking_brake: false,
        },
        220,
    )
    .expect("stage drive while in reverse");
    assert_eq!(engine.vehicle_gear(), VehicleGear::Reverse);
    let _ = run_sim_inject(
        &mut engine,
        &mut driver,
        SimInject::Reverse {
            engaged: false,
            source: ReverseSource::Sim,
        },
        230,
    )
    .expect("exit reverse to staged drive");
    assert_eq!(engine.vehicle_gear(), VehicleGear::Drive);
    assert_eq!(
        (
            engine.parking_sensors().view_system_status,
            engine.parking_sensors().camera_view_status
        ),
        (1, 3)
    );

    let reset_safety = run_sim_inject(
        &mut engine,
        &mut driver,
        SimInject::SafetyAndAdas(SafetyAdasEvent::default()),
        240,
    )
    .expect("reset safety");
    assert!(
        reset_safety
            .hal_events
            .iter()
            .any(|ev| matches!(ev, HalEvent::SafetyAndAdas(s) if s.is_empty()))
    );
    let reset_caps = run_sim_inject(
        &mut engine,
        &mut driver,
        SimInject::VehicleCapabilities(VehicleCapabilitiesEvent::default()),
        250,
    )
    .expect("reset caps");
    assert!(
        reset_caps.hal_events.iter().any(
            |ev| matches!(ev, HalEvent::VehicleCapabilities(c) if c.observed_blocks_mask == 0)
        )
    );
    let reset_parking = run_sim_inject(
        &mut engine,
        &mut driver,
        SimInject::ParkingSensors(ParkingSensorsEvent::default()),
        260,
    )
    .expect("reset parking");
    assert!(
        reset_parking
            .hal_events
            .iter()
            .any(|ev| matches!(ev, HalEvent::ParkingSensors(p) if p.valid_mask == 0))
    );

    drop(driver);
    let _ = fs::remove_dir_all(&dir);
}
