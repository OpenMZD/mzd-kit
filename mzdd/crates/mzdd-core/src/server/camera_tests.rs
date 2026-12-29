// SPDX-License-Identifier: GPL-3.0-or-later
//! Unit tests for `GUEST_CAP_CAMERA_MODE` event gating and async `hw-prefs.cfg` camera commit/rollback.

use super::*;
use crate::engine::EngineConfig;
use crate::prefs::HwPrefs;
use crate::reverse::DualSourceReverse;
use mzd_protocol::{
    AckStatus, CameraMode, CameraModeAccess, CameraModeStatus, HalAck, HalClient, HalCommand,
    HalEvent, HalFrame, GUEST_CAP_CAMERA_MODE, HAL_SOCK_FILE,
};
use std::os::unix::fs::symlink;
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

fn unique_cam_dir(tag: &str) -> PathBuf {
    let us = (SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_micros()
        % 1_000_000) as u32;
    PathBuf::from(format!(
        "/tmp/mzd-cam-srv-{tag}-{}-{us}",
        std::process::id()
    ))
}

fn drain_nonblocking(cli: &mut HalClient) -> Vec<HalFrame> {
    cli.set_nonblocking(true).expect("nb");
    let mut frames = Vec::new();
    while let Ok(Some(frame)) = cli.try_recv() {
        frames.push(frame);
    }
    frames
}

fn make_server(dir: &Path, prefs_path: PathBuf) -> MzdRuntimeServer {
    let guest_dir = dir.join("guest");
    let cfg = EngineConfig {
        allow_sim_inject: true,
        hw_prefs_path: Some(prefs_path),
        ..EngineConfig::default()
    };
    let mut eng = MzdCoreEngine::new(cfg, Arc::new(DualSourceReverse::new()));
    eng.set_camera_boot(CameraMode::Standard, CameraModeAccess::Persistent);
    MzdRuntimeServer::bind(dir, guest_dir, eng).expect("bind server")
}

#[test]
fn guest_cap_camera_mode_gates_ready_replay_and_live_broadcasts() {
    let dir = unique_cam_dir("cap");
    let _ = fs::remove_dir_all(&dir);
    let prefs_path = dir.join("system").join("hw-prefs.cfg");
    let mut srv = make_server(&dir, prefs_path);

    let mut sub = HalClient::connect(&dir.join(HAL_SOCK_FILE)).expect("connect sub");
    let mut nosub = HalClient::connect(&dir.join(HAL_SOCK_FILE)).expect("connect nosub");
    let _ = srv.poll_sockets_at(100);
    let _ = drain_nonblocking(&mut sub);
    let _ = drain_nonblocking(&mut nosub);

    // Subscriber declares GUEST_CAP_CAMERA_MODE -> gets EvtCameraMode unicast on GuestReady.
    sub.send_cmd(
        1,
        true,
        HalCommand::GuestReady {
            caps: GUEST_CAP_CAMERA_MODE,
        },
    )
    .expect("send sub ready");
    let _ = srv.poll_sockets_at(110);
    let sub_ready_frames = drain_nonblocking(&mut sub);
    assert!(
        sub_ready_frames.iter().any(|f| matches!(
            f,
            HalFrame::Event(HalEvent::CameraMode(CameraModeStatus {
                boot: CameraMode::Standard,
                next: CameraMode::Standard,
                actual: None,
                access: CameraModeAccess::Persistent,
            }))
        )),
        "subscriber must receive EvtCameraMode on GuestReady, got {sub_ready_frames:?}"
    );

    // Non-subscriber does NOT declare GUEST_CAP_CAMERA_MODE -> receives no EvtCameraMode.
    nosub
        .send_cmd(2, true, HalCommand::GuestReady { caps: 0 })
        .expect("send nosub ready");
    let _ = srv.poll_sockets_at(120);
    let nosub_ready_frames = drain_nonblocking(&mut nosub);
    assert!(
        !nosub_ready_frames
            .iter()
            .any(|f| matches!(f, HalFrame::Event(HalEvent::CameraMode(_)))),
        "non-subscriber must not receive EvtCameraMode on GuestReady"
    );

    // Capture update broadcast reaches subscriber only.
    let mut step = EngineStepOutput::default();
    srv.engine
        .update_camera_capture(Some(CameraMode::Progressive), &mut step);
    srv.dispatch_outputs_at(&mut step, 130);

    let sub_upd = drain_nonblocking(&mut sub);
    let nosub_upd = drain_nonblocking(&mut nosub);
    assert!(sub_upd.iter().any(|f| matches!(
        f,
        HalFrame::Event(HalEvent::CameraMode(CameraModeStatus {
            actual: Some(CameraMode::Progressive),
            ..
        }))
    )));
    assert!(!nosub_upd
        .iter()
        .any(|f| matches!(f, HalFrame::Event(HalEvent::CameraMode(_)))));

    drop(sub);
    drop(nosub);
    drop(srv);
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn async_camera_mode_commit_persists_acks_and_broadcasts() {
    let dir = unique_cam_dir("commit");
    let _ = fs::remove_dir_all(&dir);
    let prefs_path = dir.join("system").join("hw-prefs.cfg");
    let mut srv = make_server(&dir, prefs_path.clone());

    let mut sub = HalClient::connect(&dir.join(HAL_SOCK_FILE)).expect("connect sub");
    let mut nosub = HalClient::connect(&dir.join(HAL_SOCK_FILE)).expect("connect nosub");
    let _ = srv.poll_sockets_at(100);
    let _ = drain_nonblocking(&mut sub);
    let _ = drain_nonblocking(&mut nosub);

    sub.send_cmd(
        1,
        true,
        HalCommand::GuestReady {
            caps: GUEST_CAP_CAMERA_MODE,
        },
    )
    .expect("sub ready");
    let _ = srv.poll_sockets_at(110);
    let _ = drain_nonblocking(&mut sub);

    // Deferred hw-prefs rejects camera mode immediately as storage busy.
    srv.set_defer_hw_prefs(true);
    sub.send_cmd(
        10,
        true,
        HalCommand::SetCameraMode {
            mode: CameraMode::Progressive,
        },
    )
    .expect("send deferred");
    let _ = srv.poll_sockets_at(120);
    let deferred_frames = drain_nonblocking(&mut sub);
    assert!(deferred_frames.iter().any(|f| matches!(
        f,
        HalFrame::Ack {
            id: 10,
            ack: HalAck {
                status: AckStatus::Unsupported,
                persisted: false,
                ..
            }
        }
    )));
    srv.set_defer_hw_prefs(false);

    // Submit valid SetCameraMode -> background writer commits, then poll emits Ack(Ok, persisted=true) + EvtCameraMode.
    sub.send_cmd(
        11,
        true,
        HalCommand::SetCameraMode {
            mode: CameraMode::Progressive,
        },
    )
    .expect("send progressive");
    let _ = srv.poll_sockets_at(130);
    srv.flush_hw_prefs_blocking();
    let _ = srv.poll_sockets_at(140);

    let sub_frames = drain_nonblocking(&mut sub);
    assert!(
        sub_frames.iter().any(|f| matches!(
            f,
            HalFrame::Ack {
                id: 11,
                ack: HalAck {
                    status: AckStatus::Ok,
                    persisted: true,
                    ..
                }
            }
        )),
        "expected persisted Ok ack, got {sub_frames:?}"
    );
    assert!(
        sub_frames.iter().any(|f| matches!(
            f,
            HalFrame::Event(HalEvent::CameraMode(CameraModeStatus {
                boot: CameraMode::Standard,
                next: CameraMode::Progressive,
                actual: None,
                access: CameraModeAccess::Persistent,
            }))
        )),
        "expected broadcast EvtCameraMode(next=Progressive), got {sub_frames:?}"
    );
    assert!(
        !drain_nonblocking(&mut nosub)
            .iter()
            .any(|f| matches!(f, HalFrame::Event(HalEvent::CameraMode(_)))),
        "non-subscriber must not receive EvtCameraMode on commit"
    );
    assert_eq!(
        srv.engine.camera_mode_status().next,
        CameraMode::Progressive
    );
    let on_disk = HwPrefs::load_file(&prefs_path, 63).expect("load persisted hw-prefs");
    assert_eq!(on_disk.camera_mode, CameraMode::Progressive);

    drop(sub);
    drop(nosub);
    drop(srv);
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn async_camera_mode_write_failure_rolls_back_and_nacks() {
    let dir = unique_cam_dir("rollback");
    let _ = fs::remove_dir_all(&dir);
    let real_sys = dir.join("real-system");
    fs::create_dir_all(&real_sys).expect("mkdir real-system");
    let sym_sys = dir.join("sym-system");
    symlink(&real_sys, &sym_sys).expect("symlink parent");
    // Symlinked parent directory deterministically fails save_file_atomic()!
    let bad_prefs_path = sym_sys.join("hw-prefs.cfg");
    let mut srv = make_server(&dir, bad_prefs_path);

    let mut sub = HalClient::connect(&dir.join(HAL_SOCK_FILE)).expect("connect sub");
    let _ = srv.poll_sockets_at(100);
    let _ = drain_nonblocking(&mut sub);
    sub.send_cmd(
        1,
        true,
        HalCommand::GuestReady {
            caps: GUEST_CAP_CAMERA_MODE,
        },
    )
    .expect("sub ready");
    let _ = srv.poll_sockets_at(110);
    let _ = drain_nonblocking(&mut sub);

    sub.send_cmd(
        20,
        true,
        HalCommand::SetCameraMode {
            mode: CameraMode::Auto,
        },
    )
    .expect("send auto");
    let _ = srv.poll_sockets_at(120);
    // Wait deterministically for the background writer to finish the failed write.
    srv.flush_hw_prefs_blocking();
    let mut frames = Vec::new();
    for step_ms in [130u64, 140, 150] {
        let _ = srv.poll_sockets_at(step_ms);
        frames.extend(drain_nonblocking(&mut sub));
        if frames
            .iter()
            .any(|f| matches!(f, HalFrame::Ack { id: 20, .. }))
        {
            break;
        }
        thread::sleep(Duration::from_millis(2));
    }

    assert!(
        frames.iter().any(|f| matches!(
            f,
            HalFrame::Ack {
                id: 20,
                ack: HalAck {
                    status: AckStatus::Unsupported,
                    persisted: false,
                    ..
                }
            }
        )),
        "expected error ack on failed persistence, got {frames:?}"
    );
    assert!(
        !frames
            .iter()
            .any(|f| matches!(f, HalFrame::Event(HalEvent::CameraMode(_)))),
        "failed camera write must not broadcast EvtCameraMode"
    );
    assert_eq!(
        srv.engine.camera_mode_status().next,
        CameraMode::Standard,
        "engine next mode must remain rolled back to Standard"
    );

    drop(sub);
    drop(srv);
    let _ = fs::remove_dir_all(&dir);
}
