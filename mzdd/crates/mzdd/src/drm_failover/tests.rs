// SPDX-License-Identifier: GPL-3.0-or-later
//! Unit tests for DRM failover controller, RGB565 SHM blitter, and `CamDemandDriver`.

use super::fb::{
    blit_cam_shm_to_xrgb8888, render_crash_recovery_banner, rgb565_to_xrgb8888, SCREEN_H, SCREEN_W,
};
use super::*;
use mzd_protocol::{
    CAM_PIXFMT_RGB565_PINGPONG, CAM_SHM_SIGNAL_WARMING, CAM_SHM_SLOT0_OFFSET,
    CAM_SHM_SLOT_STRIDE_BYTES, CAM_SHM_TOTAL_BYTES,
};
use std::io::Write;
use std::time::Instant;

fn make_cam_demand_test_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "mzdd-cam-demand-{tag}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn read_shm_demand(p: &Path) -> u32 {
    let data = fs::read(p).unwrap();
    u32::from_le_bytes(data[28..32].try_into().unwrap())
}

fn write_valid_cam_shm_hdr(p: &Path) {
    let mut hdr = vec![0u8; CAM_SHM_HEADER_SIZE];
    hdr[0..4].copy_from_slice(&CAM_SHM_MAGIC.to_le_bytes());
    hdr[24..28].copy_from_slice(&3u32.to_le_bytes());
    let mut f = File::create(p).unwrap();
    f.write_all(&hdr).unwrap();
    f.sync_all().unwrap();
}

#[test]
fn condvar_stop_wakes_and_joins_promptly() {
    let mut ctrl = DrmFailoverController::default();
    ctrl.set_active(true);
    // Let the failover worker enter its Condvar wait cleanly.
    thread::sleep(Duration::from_millis(5));
    let t0 = Instant::now();
    ctrl.stop();
    assert!(
        t0.elapsed() < Duration::from_millis(20),
        "stop() took {:?}, expected prompt Condvar wake (< 20 ms)",
        t0.elapsed()
    );
}

#[test]
fn rgb565_to_xrgb8888_and_ping_pong_shm_blitter_match_cam_shm_header_abi() {
    // Exact bit-replication pixel conversion across primary colors & bounds
    assert_eq!(rgb565_to_xrgb8888(0x0000), 0x0000_0000);
    assert_eq!(rgb565_to_xrgb8888(0xFFFF), 0x00FF_FFFF);
    assert_eq!(rgb565_to_xrgb8888(0xF800), 0x00FF_0000); // pure red
    assert_eq!(rgb565_to_xrgb8888(0x07E0), 0x0000_FF00); // pure green
    assert_eq!(rgb565_to_xrgb8888(0x001F), 0x0000_00FF); // pure blue

    // Build a byte-exact `cam_shm_rgb565.h` 2-slot ping-pong SHM buffer (720x480, slot 1 active)
    let mut shm = vec![0u8; CAM_SHM_TOTAL_BYTES];
    let write_u32 = |buf: &mut [u8], off: usize, v: u32| {
        buf[off..off + 4].copy_from_slice(&v.to_le_bytes());
    };
    write_u32(&mut shm, 0, CAM_SHM_MAGIC);
    write_u32(&mut shm, 4, 1); // active = 1
    write_u32(&mut shm, 8, 42); // frame_seq = 42
    write_u32(&mut shm, 12, 720); // width = 720
    write_u32(&mut shm, 16, 480); // height = 480
    write_u32(&mut shm, 20, 600); // fps_x10 = 60.0 (VDIC 60p)
    write_u32(&mut shm, 24, 3); // provider_kind = 3 (mzd-cam)
    write_u32(&mut shm, 28, 1); // reserved[0] = demand
    write_u32(&mut shm, 36, 2); // reserved[2] = sig_state (2 = LOCKED)
    write_u32(&mut shm, 40, 1); // reserved[3] = active_slot (slot 1)
    write_u32(&mut shm, 44, CAM_PIXFMT_RGB565_PINGPONG); // reserved[4] = 1
    write_u32(&mut shm, 48, CAM_SHM_SLOT_STRIDE_BYTES as u32); // reserved[5] = 0xA9000

    // Paint slot 0 pure red (inactive) and slot 1 pure green at top-left, pure blue at bottom-right
    let slot0 = CAM_SHM_SLOT0_OFFSET;
    shm[slot0..slot0 + 2].copy_from_slice(&0xF800u16.to_le_bytes());
    let slot1 = CAM_SHM_SLOT0_OFFSET + CAM_SHM_SLOT_STRIDE_BYTES;
    shm[slot1..slot1 + 2].copy_from_slice(&0x07E0u16.to_le_bytes());
    let last_px = slot1 + (720 * 480 - 1) * 2;
    shm[last_px..last_px + 2].copy_from_slice(&0x001Fu16.to_le_bytes());

    let stride_px = 832; // padded stride > 800
    let mut dst = vec![0xDEAD_BEEFu32; stride_px * SCREEN_H];
    assert!(blit_cam_shm_to_xrgb8888(&shm, &mut dst, stride_px));
    assert_eq!(
        dst[0], 0x0000_FF00,
        "slot 1 top-left must decode pure green"
    );
    assert_eq!(
        dst[(SCREEN_H - 1) * stride_px + (SCREEN_W - 1)],
        0x0000_00FF,
        "slot 1 bottom-right must scale cleanly to 800x480 pure blue"
    );

    // Warming signal (`sig_state == 1`) MUST fail closed (paint black, never stale frames!)
    write_u32(&mut shm, 36, CAM_SHM_SIGNAL_WARMING);
    assert!(!blit_cam_shm_to_xrgb8888(&shm, &mut dst, stride_px));

    // Unreported/mock (`sig_state == 0`) with valid frame_seq > 0 blits cleanly
    write_u32(&mut shm, 36, 0);
    assert!(blit_cam_shm_to_xrgb8888(&shm, &mut dst, stride_px));

    // Unwritten frame (`frame_seq == 0`) or wrong pixfmt (`0`) MUST fail closed
    write_u32(&mut shm, 8, 0);
    assert!(!blit_cam_shm_to_xrgb8888(&shm, &mut dst, stride_px));
    write_u32(&mut shm, 8, 42);
    write_u32(&mut shm, 44, 0);
    assert!(!blit_cam_shm_to_xrgb8888(&shm, &mut dst, stride_px));

    // Crash-loop recovery banner paints top warning bar + crisp bitmap text without panic
    render_crash_recovery_banner(&mut dst, stride_px, 3);
    assert_eq!(dst[0], 0x00B8_3228);
    assert!(dst.contains(&0x00F2_F5F8));
    assert!(dst.contains(&0x00F5_B942));
}

#[test]
fn cam_demand_driver_rejects_symlink_truncated_and_bad_magic_shm() {
    use std::os::unix::fs::symlink;

    let dir = make_cam_demand_test_dir("harden");
    let shm_path = dir.join("camera.shm");

    // Rejects symlink, truncated file, and bad magic fail-closed.
    let decoy = dir.join("decoy.shm");
    write_valid_cam_shm_hdr(&decoy);
    symlink(&decoy, &shm_path).unwrap();
    let mut drv = CamDemandDriver::new(shm_path.clone());
    assert!(!drv.sync(true), "must reject symlink camera.shm");
    assert!(!drv.is_synced(true));
    assert_eq!(read_shm_demand(&decoy), 0);
    fs::remove_file(&shm_path).unwrap();

    fs::write(&shm_path, [0u8; 32]).unwrap();
    assert!(!drv.sync(true), "must reject truncated < 64 B camera.shm");
    fs::write(&shm_path, [0u8; CAM_SHM_HEADER_SIZE]).unwrap();
    assert!(!drv.sync(true), "must reject bad CAM_SHM_MAGIC");
    fs::remove_file(&shm_path).unwrap();

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn cam_demand_driver_tracks_reverse_restart_signal_state_and_drop() {
    use mzd_protocol::{HalCommand, GUEST_CAP_REVERSE_RENDER};
    use mzdd_core::engine::{EngineConfig, MzdCoreEngine};
    use mzdd_core::reverse::DualSourceReverse;
    use std::io::{Seek, SeekFrom};

    let dir = make_cam_demand_test_dir("reverse");
    let shm_path = dir.join("camera.shm");
    let mut drv = CamDemandDriver::new(shm_path.clone());

    // 1. Late mzd-cam start while CAP_REVERSE_RENDER=1 Guest holds DRM (drm_failover == Off!):
    //    demand MUST transition 0 -> 1 -> 0 strictly on fused REVERSE_ACTIVE!
    let rev = Arc::new(DualSourceReverse::new());
    let mut eng = MzdCoreEngine::new(EngineConfig::default(), Arc::clone(&rev));
    let _ = eng.on_guest_count_changed(1, 50);
    let (_, _) = eng.handle_command_from_peer(
        HalCommand::GuestReady {
            caps: GUEST_CAP_REVERSE_RENDER,
        },
        Some(unsafe { libc::getpid() } + 100),
        1,
        100,
    );
    let _ = eng.on_gpio43_edge(true, 200);
    assert_eq!(
        eng.drm_failover_mode(),
        DrmFailoverMode::Off,
        "CAP_REVERSE_RENDER=1 Guest owns DRM"
    );
    assert!(rev.is_effective_reverse());
    // camera.shm doesn't exist yet -> sync returns false so main loop retries promptly
    assert!(!drv.sync(rev.is_effective_reverse()));
    assert!(!drv.is_synced(true));

    // mzd-cam creates camera.shm -> next sync asserts demand = 1 even though drm_failover == Off!
    write_valid_cam_shm_hdr(&shm_path);
    assert!(drv.sync(rev.is_effective_reverse()));
    assert!(drv.is_synced(true));
    assert_eq!(read_shm_demand(&shm_path), 1);

    // mzd-cam restarts and replaces camera.shm with a fresh inode (demand = 0) -> re-opens & restores 1!
    let tmp_new = dir.join("camera.shm.new");
    write_valid_cam_shm_hdr(&tmp_new);
    fs::rename(&tmp_new, &shm_path).unwrap();
    assert_eq!(read_shm_demand(&shm_path), 0);
    assert!(drv.sync(rev.is_effective_reverse()));
    assert_eq!(read_shm_demand(&shm_path), 1);

    // Reverse disengages (still drm_failover == Off) -> demand clears cleanly to 0!
    let _ = eng.on_gpio43_edge(false, 400);
    assert!(!rev.is_effective_reverse());
    assert_eq!(eng.drm_failover_mode(), DrmFailoverMode::Off);
    assert!(drv.sync(rev.is_effective_reverse()));
    assert_eq!(read_shm_demand(&shm_path), 0);

    // 2. Live `camera_signal_state` readback from `camera.shm`:
    //    warming(1) -> Unknown, locked(2) -> Locked, idle warming(1) -> Unknown (deduplicated).
    let write_sig = |p: &Path, sig: u32| {
        let mut f = OpenOptions::new().write(true).open(p).unwrap();
        f.seek(SeekFrom::Start(CAM_SHM_SIGNAL_STATE_BYTE_OFFSET as u64))
            .unwrap();
        f.write_all(&sig.to_le_bytes()).unwrap();
    };
    write_sig(&shm_path, CAM_SHM_SIGNAL_WARMING);
    assert!(drv.sync(false));
    assert_eq!(drv.poll_signal_state(), Some(CameraSignalState::Unknown));
    assert_eq!(drv.poll_signal_state(), None);
    write_sig(&shm_path, CAM_SHM_SIGNAL_LOCKED);
    assert_eq!(drv.poll_signal_state(), Some(CameraSignalState::Locked));
    assert_eq!(drv.poll_signal_state(), None);
    write_sig(&shm_path, CAM_SHM_SIGNAL_WARMING);
    assert_eq!(drv.poll_signal_state(), Some(CameraSignalState::Unknown));

    // 3. Re-assert demand = 1 and verify Drop clears it back to 0 cleanly!
    assert!(drv.sync(true));
    assert_eq!(read_shm_demand(&shm_path), 1);
    drop(drv);
    assert_eq!(read_shm_demand(&shm_path), 0);

    let _ = fs::remove_dir_all(&dir);
}
