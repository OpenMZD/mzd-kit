// SPDX-License-Identifier: GPL-3.0-or-later
//! Integration and simulator tests for `hello-gles2`.

use super::*;
use crate::renderer::GlRenderer;
#[cfg(target_os = "linux")]
use mzd_display::DisplayError;
use mzd_display::GlConfig;
use mzd_protocol::{
    DisplayShmHost, DrmYieldReason, HalAck, HalConn, HalServer, InputServer, MzdFlags,
    ShutdownReason, StateShmWriter, StateSnapshot, DISPLAY_SHM_FILE, DISPLAY_SHM_PIXEL_COUNT,
};
use std::sync::atomic::AtomicUsize;
use std::thread;

static TEST_SEQ: AtomicUsize = AtomicUsize::new(0);

fn temp_dir(name: &str) -> PathBuf {
    let n = TEST_SEQ.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("hello-gles2-{name}-{}-{n}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// Open offscreen GL directly against `disp_path`.
/// On headless Linux CI containers without `libEGL.so.1`, `GlDisplay::open_sim_shm` returns
/// `DisplayError::LibraryLoad`; skip cleanly (matching `mzd-display` tests).
fn open_sim_gl_or_skip(disp_path: &Path, dir: &Path) -> Option<GlDisplay> {
    match GlDisplay::open_sim_shm(disp_path, GlConfig::default()) {
        Ok(disp) => Some(disp),
        #[cfg(target_os = "linux")]
        Err(DisplayError::LibraryLoad(msg)) => {
            assert!(!msg.is_empty());
            let _ = std::fs::remove_dir_all(dir);
            None
        }
        Err(e) => {
            let _ = std::fs::remove_dir_all(dir);
            panic!("GlDisplay::open_sim_shm failed unexpectedly: {e}");
        }
    }
}

struct MockMzddFixture {
    dir: PathBuf,
    disp_path: PathBuf,
    disp_host: DisplayShmHost,
    shm_writer: StateShmWriter,
    inp_srv: InputServer,
    hal_srv: HalServer,
    display: GlDisplay,
}

impl MockMzddFixture {
    fn open_or_skip(name: &str, initial: &StateSnapshot, drop_master: bool) -> Option<Self> {
        let dir = temp_dir(name);
        let disp_path = endpoint_path(&dir, DISPLAY_SHM_FILE);
        let disp_host = DisplayShmHost::create(&disp_path).unwrap();
        let mut display = open_sim_gl_or_skip(&disp_path, &dir)?;
        if drop_master {
            display.drop_master().unwrap();
            assert!(!display.is_master());
        }
        let shm_writer =
            StateShmWriter::create(&endpoint_path(&dir, STATE_SHM_FILE), initial).unwrap();
        let inp_srv = InputServer::bind(&endpoint_path(&dir, INPUT_SOCK_FILE)).unwrap();
        let hal_srv = HalServer::bind(&endpoint_path(&dir, HAL_SOCK_FILE)).unwrap();
        Some(Self {
            dir,
            disp_path,
            disp_host,
            shm_writer,
            inp_srv,
            hal_srv,
            display,
        })
    }
}

fn accept_guest_sockets(inp_srv: &mut InputServer, hal_srv: &HalServer) -> HalConn {
    while inp_srv.accept_ready() == 0 {
        thread::sleep(Duration::from_millis(2));
    }
    loop {
        if let Some(c) = hal_srv.accept_nonblocking().unwrap() {
            return c;
        }
        thread::sleep(Duration::from_millis(2));
    }
}

fn recv_cmd_with_hook<F>(hal_conn: &mut HalConn, send_ack: bool, before_ack: F) -> HalCommand
where
    F: FnOnce(),
{
    let ok = HalAck {
        status: AckStatus::Ok,
        detail: String::new(),
        persisted: false,
    };
    loop {
        if let Some(HalFrame::Command { id, want_ack, cmd }) = hal_conn.try_recv().unwrap() {
            before_ack();
            if send_ack && want_ack {
                hal_conn.send_ack(id, ok).unwrap();
            }
            return cmd;
        }
        thread::sleep(Duration::from_millis(2));
    }
}

fn recv_cmd_and_ack(hal_conn: &mut HalConn, send_ack: bool) -> HalCommand {
    recv_cmd_with_hook(hal_conn, send_ack, || {})
}

fn wait_for_frame(ro_disp: &DisplayShmHost, min_seq: u32, msg: &str) {
    let deadline = Instant::now() + Duration::from_secs(2);
    while ro_disp.current_seq() < min_seq && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(5));
    }
    assert!(ro_disp.current_seq() >= min_seq, "{msg}");
}

#[test]
fn send_cmd_checked_buffers_interleaved_yield_and_shutdown_events() {
    let dir = temp_dir("pending-ev");
    let hal_path = endpoint_path(&dir, HAL_SOCK_FILE);
    let srv = HalServer::bind(&hal_path).unwrap();
    let mut cli = HalClient::connect(&hal_path).unwrap();
    cli.set_nonblocking(true).unwrap();
    let peer = srv.accept_nonblocking().unwrap().expect("accepted peer");

    peer.send_event(HalEvent::YieldDrmMaster {
        reason: DrmYieldReason::Reverse,
        deadline_ms: 150,
    })
    .unwrap();
    peer.send_event(HalEvent::ShutdownRequested {
        reason: ShutdownReason::AccOff,
        deadline_ms: 250,
    })
    .unwrap();
    peer.send_ack(
        1,
        HalAck {
            status: AckStatus::Ok,
            detail: String::new(),
            persisted: false,
        },
    )
    .unwrap();

    let mut next_id = 1u32;
    let mut pending = Vec::new();
    let status = send_cmd_checked(
        &mut cli,
        &mut next_id,
        HalCommand::GuestReady { caps: 0 },
        Duration::from_secs(1),
        &mut pending,
    )
    .unwrap();
    assert_eq!(status, AckStatus::Ok);
    assert_eq!(pending.len(), 2);
    assert!(matches!(pending[0], HalEvent::YieldDrmMaster { .. }));
    assert!(matches!(pending[1], HalEvent::ShutdownRequested { .. }));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn gles2_shaders_compile_and_render_day_and_night_frames() {
    let dir = temp_dir("render");
    let disp_path = endpoint_path(&dir, DISPLAY_SHM_FILE);
    let disp_host = DisplayShmHost::create(&disp_path).unwrap();
    let Some(display) = open_sim_gl_or_skip(&disp_path, &dir) else {
        return;
    };
    let mut renderer = GlRenderer::new(display).expect("GL shader compile/link must succeed");

    let day = MzdStateShm {
        flags: MzdFlags::ACC_ON | MzdFlags::HAL_READY,
        volume: 32,
        max_volume: 63,
        ..MzdStateShm::default()
    };
    renderer.draw_frame(&day, 0.5);
    let mut day_px = vec![0u32; DISPLAY_SHM_PIXEL_COUNT];
    let seq1 = disp_host
        .read_latest_xrgb(&mut day_px)
        .expect("day frame must present");
    assert!(seq1 >= 2);
    assert!(
        day_px.iter().any(|&p| p != 0),
        "day frame must be non-black"
    );

    let night = MzdStateShm {
        flags: MzdFlags::ACC_ON | MzdFlags::HAL_READY | MzdFlags::NIGHT_MODE,
        volume: 16,
        max_volume: 63,
        ..MzdStateShm::default()
    };
    renderer.draw_frame(&night, 1.5);
    let mut night_px = vec![0u32; DISPLAY_SHM_PIXEL_COUNT];
    let seq2 = disp_host
        .read_latest_xrgb(&mut night_px)
        .expect("night frame must present");
    assert!(seq2 > seq1);
    assert_ne!(day_px, night_px, "day and night shader frames must differ");

    drop(renderer);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn gles2_starter_e2e_yield_reclaim_and_shutdown() {
    let initial = StateSnapshot {
        flags: MzdFlags::ACC_ON | MzdFlags::HAL_READY | MzdFlags::BOSE_AMP,
        backlight_pct: 70,
        volume: 24,
        max_volume: 63,
        ..StateSnapshot::default()
    };
    let Some(mut fx) = MockMzddFixture::open_or_skip("e2e", &initial, false) else {
        return;
    };

    let srv_handle = thread::spawn(move || {
        let mut hal_conn = accept_guest_sockets(&mut fx.inp_srv, &fx.hal_srv);
        assert_eq!(
            recv_cmd_and_ack(&mut hal_conn, true),
            HalCommand::GuestReady { caps: 0 }
        );

        let mut rev = initial;
        rev.flags |= MzdFlags::REVERSE_ACTIVE;
        fx.shm_writer.publish(&rev);
        hal_conn
            .send_event(HalEvent::YieldDrmMaster {
                reason: DrmYieldReason::Reverse,
                deadline_ms: 150,
            })
            .unwrap();
        let yielded = recv_cmd_with_hook(&mut hal_conn, true, || {
            rev.flags |= MzdFlags::DRM_FAILOVER;
            fx.shm_writer.publish(&rev);
        });
        assert_eq!(yielded, HalCommand::DrmYielded);

        fx.shm_writer.publish(&initial);
        assert_eq!(
            recv_cmd_and_ack(&mut hal_conn, true),
            HalCommand::ClaimDrmMaster
        );

        hal_conn
            .send_event(HalEvent::ShutdownRequested {
                reason: ShutdownReason::AccOff,
                deadline_ms: 250,
            })
            .unwrap();
        assert_eq!(
            recv_cmd_and_ack(&mut hal_conn, false),
            HalCommand::PowerdownReady
        );
    });

    run_guest_with_display(&fx.dir, fx.display).expect("hello-gles2 must exit cleanly");
    srv_handle.join().unwrap();

    let mut frame = vec![0u32; DISPLAY_SHM_PIXEL_COUNT];
    assert!(fx.disp_host.read_latest_xrgb(&mut frame).is_some());
    let _ = std::fs::remove_dir_all(&fx.dir);
}

#[test]
fn gles2_cold_boot_reverse_waits_and_reclaims_master_via_for_startup() {
    let rev_boot = StateSnapshot {
        flags: MzdFlags::ACC_ON
            | MzdFlags::HAL_READY
            | MzdFlags::REVERSE_ACTIVE
            | MzdFlags::DRM_FAILOVER,
        backlight_pct: 70,
        volume: 20,
        max_volume: 63,
        ..StateSnapshot::default()
    };
    let cleared = StateSnapshot {
        flags: MzdFlags::ACC_ON | MzdFlags::HAL_READY,
        backlight_pct: 70,
        volume: 20,
        max_volume: 63,
        ..StateSnapshot::default()
    };
    let Some(mut fx) = MockMzddFixture::open_or_skip("cold-boot-rev", &rev_boot, true) else {
        return;
    };

    let disp_path_srv = fx.disp_path.clone();
    let srv_handle = thread::spawn(move || {
        let ro_disp = DisplayShmHost::open_readonly(&disp_path_srv).unwrap();
        let mut hal_conn = accept_guest_sockets(&mut fx.inp_srv, &fx.hal_srv);

        assert_eq!(
            recv_cmd_and_ack(&mut hal_conn, true),
            HalCommand::GuestReady { caps: 0 }
        );
        thread::sleep(Duration::from_millis(40));
        assert_eq!(
            ro_disp.current_seq(),
            0,
            "hello-gles2 must not present frames while cold-boot Reverse failover holds"
        );

        fx.shm_writer.publish(&cleared);
        assert_eq!(
            recv_cmd_and_ack(&mut hal_conn, true),
            HalCommand::ClaimDrmMaster
        );
        wait_for_frame(
            &ro_disp,
            2,
            "hello-gles2 must render after reclaiming DRM master",
        );

        hal_conn
            .send_event(HalEvent::ShutdownRequested {
                reason: ShutdownReason::AccOff,
                deadline_ms: 250,
            })
            .unwrap();
        assert_eq!(
            recv_cmd_and_ack(&mut hal_conn, false),
            HalCommand::PowerdownReady
        );
    });

    run_guest_with_display(&fx.dir, fx.display)
        .expect("hello-gles2 cold-boot reverse lifecycle must succeed");
    srv_handle.join().unwrap();

    let mut frame = vec![0u32; DISPLAY_SHM_PIXEL_COUNT];
    assert!(fx.disp_host.read_latest_xrgb(&mut frame).is_some());
    assert!(frame.iter().any(|&p| p != 0));
    let _ = std::fs::remove_dir_all(&fx.dir);
}

#[test]
fn gles2_startup_non_reverse_failover_claims_and_reclaims_master() {
    let failover_boot = StateSnapshot {
        flags: MzdFlags::ACC_ON | MzdFlags::HAL_READY | MzdFlags::DRM_FAILOVER,
        backlight_pct: 70,
        volume: 20,
        max_volume: 63,
        ..StateSnapshot::default()
    };
    let cleared = StateSnapshot {
        flags: MzdFlags::ACC_ON | MzdFlags::HAL_READY,
        backlight_pct: 70,
        volume: 20,
        max_volume: 63,
        ..StateSnapshot::default()
    };
    let Some(mut fx) = MockMzddFixture::open_or_skip("startup-failover", &failover_boot, true)
    else {
        return;
    };

    let disp_path_srv = fx.disp_path.clone();
    let srv_handle = thread::spawn(move || {
        let ro_disp = DisplayShmHost::open_readonly(&disp_path_srv).unwrap();
        let mut hal_conn = accept_guest_sockets(&mut fx.inp_srv, &fx.hal_srv);

        assert_eq!(
            recv_cmd_and_ack(&mut hal_conn, true),
            HalCommand::GuestReady { caps: 0 }
        );
        let claim = recv_cmd_with_hook(&mut hal_conn, true, || fx.shm_writer.publish(&cleared));
        assert_eq!(claim, HalCommand::ClaimDrmMaster);
        wait_for_frame(
            &ro_disp,
            2,
            "hello-gles2 must render after reclaiming from non-Reverse failover",
        );

        hal_conn
            .send_event(HalEvent::ShutdownRequested {
                reason: ShutdownReason::AccOff,
                deadline_ms: 250,
            })
            .unwrap();
        assert_eq!(
            recv_cmd_and_ack(&mut hal_conn, false),
            HalCommand::PowerdownReady
        );
    });

    run_guest_with_display(&fx.dir, fx.display)
        .expect("hello-gles2 non-reverse startup failover claim must succeed");
    srv_handle.join().unwrap();

    let mut frame = vec![0u32; DISPLAY_SHM_PIXEL_COUNT];
    assert!(fx.disp_host.read_latest_xrgb(&mut frame).is_some());
    let _ = std::fs::remove_dir_all(&fx.dir);
}
