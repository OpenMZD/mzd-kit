// SPDX-License-Identifier: GPL-3.0-or-later
//! Unit and integration tests for `mzd-cam` covering all legacy C test suites plus CLI, RAII,
//! `state.shm` inode refresh, and live Linux `SOCK_SEQPACKET` / `SCM_RIGHTS` IPC.

use mzd_cam::cli::{CliOutcome, parse_args};
use mzd_cam::dmabuf_ipc::{
    CAM_DMABUF_MAX_BUFS, CAM_DMABUF_MIN_V4L2_QUEUED, CAM_IPC_RECONNECT_INTERVAL_MS,
    CAM_WARMUP_GRACE_MS, CamBufOwner, CamDmabufRingState, downsample_rgb565_row,
    encode_present_signal, fill_register_rg16, should_retry_connect,
    should_suppress_warming_present,
};
use mzd_cam::pipeline::{
    CamPipelineConfig, CamPipelineMode, V4L2_CID_DEINTERLACING_MODE, V4L2_FIELD_ALTERNATE,
    V4L2_FIELD_ANY, V4L2_FIELD_INTERLACED, V4L2_FIELD_INTERLACED_BT, V4L2_FIELD_NONE,
    V4L2_FIELD_SEQ_BT, V4L2_FIELD_SEQ_TB, VDIC_MOTION_HIGH, capture_field_ok,
    capture_mode_shm_code, detect_from_prpvf_sink, should_vdic_fallback_on_err,
    vdic_frame_timed_out,
};
use mzd_cam::pixel::{CamYuvLut, compute_detail_metrics_rg16, compute_detail_metrics_yuv422};
use mzd_cam::resync::{
    CAM_FIM_DRAIN_MAX_EVENTS, CamResyncState, drain_events_nonblocking, should_poll_i2c_now,
};
use mzd_cam::shm::{
    CAM_RG16_HEIGHT, CAM_RG16_WIDTH, CAM_SHM_FALLBACK_H, CAM_SHM_FALLBACK_W, CAM_SHM_SLOT1_OFFSET,
    CamShmMap, ShmFrameFormat, ShmPublishMeta, ShmScratchRows, measure_fps_x10, next_slot,
    publish_slot_in_buffer, slot_offset,
};
use mzd_cam::stream_gate::{
    CAM_ACTIVE_POLL_MS, CAM_IDLE_POLL_MS, CAM_STREAM_COOLDOWN_MS, CamStreamGate,
    CamStreamGateAction, CamStreamGatePhase, LiveStateShm, fuse_reverse_demand,
    read_state_shm_reverse_from_words,
};
use mzd_protocol::dmabuf::{
    CAM_PIXFMT_RGB565_PINGPONG, CAM_SHM_HEADER_SIZE, CAM_SHM_MAGIC, CAM_SHM_PROVIDER_MZD_CAM,
    CAM_SHM_SLOT_STRIDE_BYTES, CAM_SHM_SLOT0_OFFSET, CAM_SHM_TOTAL_BYTES, CamShmHeader,
    DMABUF_CMD_REGISTER_V2, DmabufPresent, DmabufRegV2, DmabufRelease, FOURCC_RG16,
};
use mzd_protocol::shm::{
    MZD_STATE_MAGIC, MZD_STATE_SIZE, MZD_STATE_VERSION, MzdFlags, StateShmWriter, StateSnapshot,
};
use std::cell::Cell;
use std::mem::{offset_of, size_of};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};

fn unique_test_dir(tag: &str) -> PathBuf {
    static SEQ: AtomicU32 = AtomicU32::new(1);
    let id = SEQ.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("mzd-cam-test-{tag}-{}-{id}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

#[test]
fn test_wire_contract() {
    const {
        assert!(size_of::<DmabufRegV2>() == 40);
        assert!(size_of::<DmabufPresent>() == 20);
        assert!(size_of::<DmabufRelease>() == 8);
        assert!(CAM_SHM_FALLBACK_W * CAM_SHM_FALLBACK_H * 2 <= CAM_SHM_SLOT_STRIDE_BYTES);
    }
    let reg = fill_register_rg16(4, 800, 480, 1600, 768_000);
    assert_eq!(reg.cmd, DMABUF_CMD_REGISTER_V2);
    assert_eq!(
        (reg.count, reg.width, reg.height, reg.y_stride, reg.buf_size),
        (4, 800, 480, 1600, 768_000)
    );
    assert_eq!(
        (reg.u_offset, reg.v_offset, reg.uv_stride, reg.fourcc),
        (0, 0, 0, FOURCC_RG16)
    );
    assert_eq!(
        (
            encode_present_signal(0),
            encode_present_signal(1),
            encode_present_signal(2)
        ),
        (0x200, 0x201, 0x202)
    );
    assert_eq!(encode_present_signal(2) & 0x100, 0);
}

#[test]
fn test_ring_starvation_guard_and_normal_cycle() {
    let mut st = CamDmabufRingState::new(4);
    assert_eq!(
        (
            st.nbufs,
            st.max_daemon_held,
            st.held_count,
            st.in_v4l2_count()
        ),
        (4, 2, 0, 4)
    );
    for i in 0..2 {
        assert!(st.on_dqbuf(i) && st.can_present() && st.mark_presented(i));
    }
    assert_eq!((st.held_count, st.in_v4l2_count()), (2, 2));
    assert!(st.on_dqbuf(2) && !st.can_present() && !st.mark_presented(2));
    st.on_qbuf(2);
    assert_eq!((st.held_count, st.in_v4l2_count()), (2, 2));
    assert!(st.on_release(0));
    assert_eq!((st.held_count, st.in_v4l2_count()), (1, 3));
    assert!(!st.on_release(0) && !st.on_release(2) && !st.on_release(99));
}

#[test]
fn test_six_buffer_vdic_60p_vsync_headroom() {
    let mut st = CamDmabufRingState::new(6);
    assert_eq!(
        (st.nbufs, st.max_daemon_held, st.in_v4l2_count()),
        (6, 4, 6)
    );
    for i in 0..4 {
        assert!(st.on_dqbuf(i) && st.can_present() && st.mark_presented(i));
    }
    assert_eq!((st.held_count, st.in_v4l2_count()), (4, 2));
    assert!(st.on_dqbuf(4) && !st.can_present());
    st.on_qbuf(4);
    assert!(st.on_release(0));
    assert_eq!((st.held_count, st.in_v4l2_count()), (3, 3));
}

#[test]
fn test_disconnect_reclaim_restart_and_warmup_grace() {
    let mut st = CamDmabufRingState::new(4);
    assert!(st.on_dqbuf(0) && st.mark_presented(0));
    assert!(st.on_dqbuf(1) && st.mark_presented(1));
    assert!(st.on_dqbuf(2));
    let mut reclaim = [0u32; CAM_DMABUF_MAX_BUFS];
    assert_eq!(st.collect_reclaim(&mut reclaim), 2);
    assert_eq!(
        (reclaim[0], reclaim[1], st.held_count, st.state[2]),
        (0, 1, 0, CamBufOwner::Dequeued)
    );
    st.on_qbuf(2);
    assert_eq!(st.in_v4l2_count(), 4);

    assert!(st.on_dqbuf(3) && st.mark_presented(3));
    let mut last_try_ms = 12_345;
    assert!(st.prepare_restart(true, &mut last_try_ms) && last_try_ms == 0);
    assert!(should_retry_connect(100, 0, CAM_IPC_RECONNECT_INTERVAL_MS));
    assert!(!should_retry_connect(
        200,
        100,
        CAM_IPC_RECONNECT_INTERVAL_MS
    ));
    assert!(should_retry_connect(
        350,
        100,
        CAM_IPC_RECONNECT_INTERVAL_MS
    ));
    assert!(!st.prepare_restart(false, &mut last_try_ms) && !st.on_release(3));
    assert!(st.can_restart_inplace());
    assert!(st.on_dqbuf(0) && st.mark_presented(0) && !st.can_restart_inplace());
    assert!(st.on_release(0) && st.can_restart_inplace());

    assert_eq!(CamDmabufRingState::new(2).max_daemon_held, 0);
    assert!(should_suppress_warming_present(
        1,
        1,
        1_599,
        1_000,
        CAM_WARMUP_GRACE_MS
    ));
    assert!(!should_suppress_warming_present(
        1,
        1,
        1_600,
        1_000,
        CAM_WARMUP_GRACE_MS
    ));
    assert!(!should_suppress_warming_present(
        2,
        1,
        1_050,
        1_000,
        CAM_WARMUP_GRACE_MS
    ));
    assert!(!should_suppress_warming_present(
        1,
        1,
        900,
        1_000,
        CAM_WARMUP_GRACE_MS
    ));
    assert!(!should_suppress_warming_present(1, 1, 1_050, 1_000, 0));
}

#[test]
fn test_rgb565_800_to_720_shm_fallback_downsample() {
    let src: [u16; 800] = std::array::from_fn(|x| x as u16);
    let mut dst = [0u16; 720];
    downsample_rgb565_row(&src, &mut dst);
    assert_eq!((dst[0], dst[360], dst[719]), (0, 400, 798));
    assert!(dst.windows(2).all(|w| w[1] > w[0]));
    let mut same = [0u16; 720];
    downsample_rgb565_row(&dst, &mut same);
    assert_eq!(same, dst);
}

#[test]
fn test_pipeline_mode_detection_and_configs() {
    const {
        assert!(V4L2_CID_DEINTERLACING_MODE == 0x009f_0904);
        assert!(VDIC_MOTION_HIGH == 3);
    }
    assert_eq!(
        detect_from_prpvf_sink(true, V4L2_FIELD_NONE, false),
        CamPipelineMode::Vdic60p
    );
    assert_eq!(
        detect_from_prpvf_sink(true, V4L2_FIELD_NONE, true),
        CamPipelineMode::Weave30i
    );
    assert_eq!(
        detect_from_prpvf_sink(false, V4L2_FIELD_NONE, false),
        CamPipelineMode::Weave30i
    );
    for f in [
        V4L2_FIELD_SEQ_BT,
        V4L2_FIELD_SEQ_TB,
        V4L2_FIELD_INTERLACED_BT,
        V4L2_FIELD_ALTERNATE,
        V4L2_FIELD_ANY,
    ] {
        assert_eq!(
            detect_from_prpvf_sink(true, f, false),
            CamPipelineMode::Weave30i
        );
    }

    let vdic = CamPipelineConfig::for_mode(CamPipelineMode::Vdic60p);
    assert_eq!(
        (
            vdic.num_mmap_bufs,
            vdic.nominal_fps_x10,
            vdic.post_restart_drop_frames,
            vdic.mode_name
        ),
        (6, 600, 4, "vdic_60p")
    );
    let ring6 = CamDmabufRingState::new(vdic.num_mmap_bufs);
    assert!(
        ring6.max_daemon_held >= 3
            && ring6.nbufs - ring6.max_daemon_held == CAM_DMABUF_MIN_V4L2_QUEUED
    );

    let weave = CamPipelineConfig::for_mode(CamPipelineMode::Weave30i);
    assert_eq!(
        (
            weave.num_mmap_bufs,
            weave.nominal_fps_x10,
            weave.post_restart_drop_frames,
            weave.mode_name
        ),
        (4, 300, 2, "weave_30i")
    );
    assert_eq!(
        (weave.capture_field_primary, weave.capture_field_fallback),
        (V4L2_FIELD_INTERLACED_BT, V4L2_FIELD_INTERLACED)
    );
}

#[test]
fn test_pipeline_field_validation_and_vdic_watchdog() {
    assert!(capture_field_ok(CamPipelineMode::Vdic60p, V4L2_FIELD_NONE));
    assert!(!capture_field_ok(
        CamPipelineMode::Vdic60p,
        V4L2_FIELD_INTERLACED_BT
    ));
    assert!(!capture_field_ok(
        CamPipelineMode::Vdic60p,
        V4L2_FIELD_SEQ_BT
    ));
    assert!(capture_field_ok(
        CamPipelineMode::Weave30i,
        V4L2_FIELD_INTERLACED_BT
    ));
    assert!(capture_field_ok(
        CamPipelineMode::Weave30i,
        V4L2_FIELD_SEQ_BT
    ));

    assert!(!vdic_frame_timed_out(
        CamPipelineMode::Vdic60p,
        true,
        1_000,
        3_499
    ));
    assert!(vdic_frame_timed_out(
        CamPipelineMode::Vdic60p,
        true,
        1_000,
        3_500
    ));
    assert!(!vdic_frame_timed_out(
        CamPipelineMode::Vdic60p,
        true,
        5_000,
        4_000
    ));
    assert!(!vdic_frame_timed_out(
        CamPipelineMode::Vdic60p,
        false,
        1_000,
        90_000
    ));
    assert!(!vdic_frame_timed_out(
        CamPipelineMode::Weave30i,
        true,
        1_000,
        90_000
    ));
    assert!(should_vdic_fallback_on_err(CamPipelineMode::Vdic60p, false));
    assert!(!should_vdic_fallback_on_err(CamPipelineMode::Vdic60p, true));
    assert!(!should_vdic_fallback_on_err(
        CamPipelineMode::Weave30i,
        false
    ));

    assert_eq!(
        capture_mode_shm_code(
            CamPipelineMode::Vdic60p,
            true,
            V4L2_FIELD_NONE,
            V4L2_FIELD_NONE
        ),
        2
    );
    assert_eq!(
        capture_mode_shm_code(
            CamPipelineMode::Weave30i,
            true,
            V4L2_FIELD_SEQ_BT,
            V4L2_FIELD_INTERLACED_BT
        ),
        1
    );
    assert_eq!(
        capture_mode_shm_code(
            CamPipelineMode::Weave30i,
            false,
            V4L2_FIELD_SEQ_BT,
            V4L2_FIELD_NONE
        ),
        0
    );
}

#[test]
fn test_resync_policy_in_lock_and_fim_cap() {
    let mut st = CamResyncState::new();
    assert!(!st.on_demand(false) && !st.should_fim(false, true, Some(false), 1_000));
    assert!(st.on_demand(true) && !st.on_demand(true));
    assert!(!st.should_fim(true, true, Some(true), 1_150));

    assert!(st.should_in_lock_snap(true, Some(true)));
    st.record_in_lock_snap(1_200);
    assert!(!st.should_in_lock_snap(true, Some(true)));
    assert!(!st.should_fim(true, true, Some(true), 4_199));
    assert!(st.should_fim(true, true, Some(true), 4_200));
    st.record_fim(4_200);
    assert!(st.should_fim(true, true, Some(true), 7_200));
    st.record_fim(7_200);
    assert!(st.fim_cap_reached() && !st.should_fim(true, true, Some(true), 90_000));
    assert!(!st.should_buf_err(true, 8_000) && st.should_buf_err(true, 10_200));
    st.record_buf_err(10_200);

    // Reverse exit resets snap and FIM cap; legacy (i2c_ok=false) still caps at 2.
    assert!(!st.on_demand(false) && st.fim_resyncs_this_reverse == 0 && !st.snap_done());
    let mut leg = CamResyncState::new();
    assert!(leg.on_demand(true) && leg.should_fim(true, false, None, 1_000));
    leg.record_fim(1_000);
    leg.record_fim(4_000);
    assert!(!leg.should_fim(true, false, None, 9_000));
}

#[test]
fn test_resync_nonblocking_drain_and_bg_prelock() {
    let (mut polls, mut dqs) = (0u32, 0u32);
    assert!(!drain_events_nonblocking(
        || {
            polls += 1;
            false
        },
        || {
            dqs += 1;
            Some((0x0800_0001, 0))
        },
        0x0800_0001
    ));
    assert_eq!((polls, dqs), (1, 0));

    let types = [0x1234_5678u32, 0x0800_0001u32];
    let idx = Cell::new(0usize);
    assert!(drain_events_nonblocking(
        || idx.get() < types.len(),
        || {
            let cur = idx.get();
            idx.set(cur + 1);
            Some((types[cur], (types.len() - (cur + 1)) as u32))
        },
        0x0800_0001,
    ));
    assert_eq!(idx.get(), 2);

    let mut storm = 0u32;
    assert!(drain_events_nonblocking(
        || true,
        || {
            storm += 1;
            Some((0x0800_0001, 1))
        },
        0x0800_0001
    ));
    assert_eq!(storm, CAM_FIM_DRAIN_MAX_EVENTS);

    let mut bg = CamResyncState::new();
    assert!(should_poll_i2c_now(false, None, false, 100, 0));
    assert!(!should_poll_i2c_now(false, Some(false), false, 200, 100));
    assert!(should_poll_i2c_now(false, Some(false), false, 250, 100));
    assert!(bg.on_bg_lock_sample(Some(true)));
    bg.record_bg_in_lock_snap(1_050);
    assert!(!should_poll_i2c_now(false, Some(true), true, 1_400, 1_050));
    assert!(should_poll_i2c_now(false, Some(true), true, 1_550, 1_050));
    assert!(bg.on_demand_preserve_bg_lock(true, Some(true)) && bg.snap_done());
    assert!(!bg.on_demand_preserve_bg_lock(false, Some(true)) && bg.bg_locked_snapped());
    assert!(!bg.on_bg_lock_sample(Some(false)) && !bg.bg_locked_snapped() && !bg.snap_done());
}

#[test]
fn test_yuv_to_rgb565_conversion_and_fps() {
    let lut = CamYuvLut::new();
    assert_eq!(
        (
            lut.yuv_to_rgb565(16, 128, 128),
            lut.yuv_to_rgb565(235, 128, 128)
        ),
        (0x0000, 0xFFFF)
    );
    assert_eq!(
        (
            lut.yuv_to_rgb565(0, 128, 128),
            lut.yuv_to_rgb565(255, 128, 128)
        ),
        (0x0000, 0xFFFF)
    );

    let red = lut.yuv_to_rgb565(81, 90, 240);
    let green = lut.yuv_to_rgb565(145, 54, 34);
    let blue = lut.yuv_to_rgb565(41, 240, 110);
    assert!((red >> 11) >= 30 && ((green >> 5) & 0x3F) >= 60 && (blue & 0x1F) >= 30);

    let mut out = [0u16; 4];
    lut.convert_yuv422_row_to_rgb565(&[128, 16, 128, 235, 90, 81, 240, 81], &mut out, false);
    assert_eq!(out, [0x0000, 0xFFFF, red, red]);
    lut.convert_yuv422_row_to_rgb565(&[235, 128, 16, 128, 41, 240, 41, 110], &mut out, true);
    assert_eq!(out, [0xFFFF, 0x0000, blue, blue]);

    let mut odd = [0u16; 3];
    lut.convert_yuv422_row_to_rgb565(&[128, 16, 128, 235, 128, 235], &mut odd, false);
    assert_eq!(odd, [0x0000, 0xFFFF, 0xFFFF]);

    assert_eq!((measure_fps_x10(0, 5_000), measure_fps_x10(150, 0)), (0, 0));
    assert_eq!(
        (
            measure_fps_x10(150, 5_005),
            measure_fps_x10(150, 4_949),
            measure_fps_x10(300, 10_010)
        ),
        (300, 303, 300)
    );
}

#[test]
fn test_shm_layout_and_ping_pong_isolation() {
    const {
        assert!(size_of::<CamShmHeader>() == CAM_SHM_HEADER_SIZE);
        assert!(offset_of!(CamShmHeader, demand) == 28);
        assert!(offset_of!(CamShmHeader, active_slot) == 40);
        assert!(offset_of!(CamShmHeader, slot_stride_bytes) == 48);
        assert!(CAM_SHM_SLOT0_OFFSET == 4_096 && CAM_SHM_SLOT1_OFFSET == 696_320);
        assert!(CAM_SHM_TOTAL_BYTES == 1_388_544);
    }
    assert_eq!(
        (slot_offset(0), slot_offset(1), next_slot(0), next_slot(1)),
        (4_096, 696_320, 1, 0)
    );

    let mut words = vec![0u32; CAM_SHM_TOTAL_BYTES / 4];
    let shm: &mut [u8] = unsafe {
        std::slice::from_raw_parts_mut(words.as_mut_ptr().cast::<u8>(), CAM_SHM_TOTAL_BYTES)
    };
    let (mut seq, mut cur) = (0u32, 1u32);
    cur = next_slot(cur);
    shm[slot_offset(cur)..slot_offset(cur) + 2].copy_from_slice(&0x1234u16.to_ne_bytes());
    publish_slot_in_buffer(shm, cur, 720, 480, 0, 2, &mut seq);
    let h1: CamShmHeader = unsafe { std::ptr::read(shm.as_ptr().cast()) };
    assert_eq!(
        (
            h1.magic,
            h1.active,
            h1.frame_seq,
            h1.fps_x10,
            h1.provider_kind
        ),
        (CAM_SHM_MAGIC, 1, 1, 300, CAM_SHM_PROVIDER_MZD_CAM)
    );
    assert_eq!(
        (h1.camera_signal_state, h1.active_slot, h1.pixel_format),
        (2, 0, CAM_PIXFMT_RGB565_PINGPONG)
    );

    cur = next_slot(cur);
    shm[slot_offset(cur)..slot_offset(cur) + 2].copy_from_slice(&0xABCDu16.to_ne_bytes());
    publish_slot_in_buffer(shm, cur, 720, 480, 599, 2, &mut seq);
    let h2: CamShmHeader = unsafe { std::ptr::read(shm.as_ptr().cast()) };
    assert_eq!((h2.frame_seq, h2.fps_x10, h2.active_slot), (2, 599, 1));
    assert_eq!(
        u16::from_ne_bytes([shm[slot_offset(0)], shm[slot_offset(0) + 1]]),
        0x1234
    );
    assert_eq!(
        u16::from_ne_bytes([shm[slot_offset(1)], shm[slot_offset(1) + 1]]),
        0xABCD
    );
}

#[test]
fn test_stream_gate_lifecycle_and_state_shm_seqlock() {
    let mut g = CamStreamGate::new(CAM_STREAM_COOLDOWN_MS, false);
    assert_eq!(
        (g.phase, g.poll_timeout_ms(100)),
        (CamStreamGatePhase::Idle, CAM_IDLE_POLL_MS)
    );
    assert_eq!(g.step(false, 60_000), CamStreamGateAction::None);
    assert_eq!(g.step(true, 60_020), CamStreamGateAction::StreamOn);
    g.commit_streamon();
    assert_eq!(
        (g.phase, g.poll_timeout_ms(60_020)),
        (CamStreamGatePhase::Streaming, CAM_ACTIVE_POLL_MS)
    );

    assert_eq!(g.step(false, 65_000), CamStreamGateAction::None);
    assert_eq!(
        (
            g.phase,
            g.poll_timeout_ms(67_950),
            g.poll_timeout_ms(67_999)
        ),
        (CamStreamGatePhase::Cooldown, 50, 1)
    );
    assert_eq!(g.step(true, 67_999), CamStreamGateAction::None);
    assert_eq!(
        (g.phase, g.streamoff_count),
        (CamStreamGatePhase::Streaming, 0)
    );

    assert_eq!(g.step(false, 70_000), CamStreamGateAction::None);
    assert_eq!(g.step(false, 73_000), CamStreamGateAction::StreamOff);
    g.commit_streamoff();
    assert_eq!((g.phase, g.streamoff_count), (CamStreamGatePhase::Idle, 1));

    let mut always = CamStreamGate::new(3_000, true);
    assert_eq!(always.step(false, 0), CamStreamGateAction::StreamOn);
    always.commit_streamon();
    assert_eq!(
        (always.step(false, 60_000), always.phase),
        (CamStreamGateAction::None, CamStreamGatePhase::Streaming)
    );

    let words: [AtomicU32; 16] = std::array::from_fn(|_| AtomicU32::new(0));
    words[0].store(u32::from_le_bytes(MZD_STATE_MAGIC), Ordering::Relaxed);
    words[1].store(
        u32::from(MZD_STATE_VERSION) | (u32::from(MZD_STATE_SIZE) << 16),
        Ordering::Relaxed,
    );
    words[2].store(4, Ordering::Relaxed);
    assert!(!read_state_shm_reverse_from_words(&words) && !fuse_reverse_demand(0, false));
    words[3].store(MzdFlags::REVERSE_ACTIVE, Ordering::Relaxed);
    assert!(
        read_state_shm_reverse_from_words(&words)
            && fuse_reverse_demand(0, true)
            && fuse_reverse_demand(1, false)
    );
    words[2].store(7, Ordering::Relaxed);
    assert!(!read_state_shm_reverse_from_words(&words));
    words[2].store(8, Ordering::Relaxed);
    words[0].store(0x1234_5678, Ordering::Relaxed);
    assert!(!read_state_shm_reverse_from_words(&words));
}

#[test]
fn test_cli_detail_metrics_and_live_state_shm_inode_refresh() {
    let env_none = |_: &str| None;
    let CliOutcome::Run(def) = parse_args(&[], env_none) else {
        panic!("expected default Run");
    };
    assert_eq!(
        (def.dev.as_str(), def.cam_sock_path.as_os_str()),
        ("/dev/video6", std::ffi::OsStr::new("/run/mzd/camera.sock"))
    );

    let args = vec![
        "--camera-sock".into(),
        "/tmp/cam.sock".into(),
        "/dev/video7".into(),
    ];
    let CliOutcome::Run(custom) = parse_args(&args, |k| {
        matches!(k, "MZD_CAM_NO_VDIC" | "MZD_CAM_ALWAYS_ON").then(|| "1".into())
    }) else {
        panic!("expected custom Run");
    };
    assert_eq!(
        (
            custom.dev.as_str(),
            custom.flags.no_vdic(),
            custom.flags.always_on()
        ),
        ("/dev/video7", true, true)
    );
    assert_eq!(parse_args(&["--help".into()], env_none), CliOutcome::Help);
    assert!(matches!(
        parse_args(&["--bogus".into()], env_none),
        CliOutcome::UsageError(_)
    ));

    let dir = unique_test_dir("state-shm");
    let shm_path = dir.join("state.shm");
    let mut live = LiveStateShm::new(&shm_path);
    assert!(!live.sync_and_read_reverse(1_000) && !live.is_open());

    let snap_rev = StateSnapshot {
        flags: MzdFlags::REVERSE_ACTIVE,
        ..Default::default()
    };
    let writer1 = StateShmWriter::create(&shm_path, &snap_rev).unwrap();
    assert!(live.sync_and_read_reverse(1_300) && live.is_open());

    drop(writer1);
    std::fs::remove_file(&shm_path).unwrap();
    let _writer2 = StateShmWriter::create(&shm_path, &StateSnapshot::default()).unwrap();
    assert!(!live.sync_and_read_reverse(2_000) && live.is_open());
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn test_detail_metrics_and_shm_bounds_safety() {
    // Sparse 25x20 (500-point) RGB565 comb detection + bounds safety
    let bpl = CAM_RG16_WIDTH * 2;
    let mut frame = vec![0u8; bpl * CAM_RG16_HEIGHT];
    for y in (0..CAM_RG16_HEIGHT).step_by(2) {
        frame[y * bpl..(y + 1) * bpl].fill(0xFF);
    }
    let m = compute_detail_metrics_rg16(&frame, bpl).expect("valid 800x480 RG16");
    assert_eq!(
        (m.samples, m.dx_x100, m.dy2_x100, m.alternating),
        (500, 0, 0, 500)
    );
    assert!(m.dy_x100 >= 25_000);
    assert!(compute_detail_metrics_rg16(&frame[..1024], bpl).is_none());
    assert!(compute_detail_metrics_rg16(&frame, CAM_RG16_WIDTH).is_none());

    // Sparse 25x20 YUV422 (720x480 UYVY) comb detection + bounds safety
    let yuv_bpl = CAM_SHM_FALLBACK_W * 2;
    let mut yuv = vec![128u8; yuv_bpl * CAM_SHM_FALLBACK_H];
    for y in 0..CAM_SHM_FALLBACK_H {
        let luma = if (y & 1) == 0 { 235u8 } else { 16u8 };
        for x in 0..CAM_SHM_FALLBACK_W {
            yuv[y * yuv_bpl + x * 2 + 1] = luma;
        }
    }
    let ym =
        compute_detail_metrics_yuv422(&yuv, CAM_SHM_FALLBACK_W, CAM_SHM_FALLBACK_H, yuv_bpl, false)
            .expect("valid 720x480 UYVY");
    assert_eq!(
        (ym.samples, ym.dx_x100, ym.dy2_x100, ym.alternating),
        (500, 0, 0, 500)
    );
    assert!(
        compute_detail_metrics_yuv422(
            &yuv[..128],
            CAM_SHM_FALLBACK_W,
            CAM_SHM_FALLBACK_H,
            yuv_bpl,
            false
        )
        .is_none()
    );

    // CamShmMap safe bounds checks + slot-scoped write without UB
    let dir = unique_test_dir("cam-shm-bounds");
    let cam_shm_path = dir.join("camera.shm");
    let mut cam_shm = CamShmMap::open_or_create(&cam_shm_path).unwrap();
    let lut = CamYuvLut::new();
    let mut scratch = ShmScratchRows::new();
    let mut seq = 0u32;
    let bad_fmt = ShmFrameFormat {
        src_w: 9999,
        src_h: 480,
        bpl: 19998,
        shm_out_w: 720,
        field: V4L2_FIELD_NONE,
        rg16_capture: true,
        is_yuyv: false,
    };
    assert!(!cam_shm.write_and_publish_frame(
        &frame,
        bad_fmt,
        &lut,
        &mut scratch,
        ShmPublishMeta {
            slot: 0,
            fps_x10: 600,
            sig_state: 2
        },
        &mut seq,
    ));
    let good_fmt = ShmFrameFormat {
        src_w: CAM_RG16_WIDTH,
        src_h: CAM_RG16_HEIGHT,
        bpl,
        shm_out_w: CAM_SHM_FALLBACK_W,
        field: V4L2_FIELD_NONE,
        rg16_capture: true,
        is_yuyv: false,
    };
    assert!(cam_shm.write_and_publish_frame(
        &frame,
        good_fmt,
        &lut,
        &mut scratch,
        ShmPublishMeta {
            slot: 0,
            fps_x10: 600,
            sig_state: 2
        },
        &mut seq,
    ));
    assert_eq!(seq, 1);
    let _ = std::fs::remove_dir_all(&dir);
}

#[cfg(target_os = "linux")]
mod linux_ipc_tests {
    use super::*;
    use mzd_cam::ipc_server::{CamIpcServer, IpcStepResult, PresentOutcome};
    use mzd_protocol::dmabuf::{DMABUF_CMD_PRESENT, DMABUF_CMD_STOP, DmabufStop};
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
    use std::os::unix::ffi::OsStrExt;
    use std::path::Path;

    fn connect_seqpacket(path: &Path) -> OwnedFd {
        let raw =
            unsafe { libc::socket(libc::AF_UNIX, libc::SOCK_SEQPACKET | libc::SOCK_CLOEXEC, 0) };
        assert!(raw >= 0);
        let fd = unsafe { OwnedFd::from_raw_fd(raw) };
        let mut addr: libc::sockaddr_un = unsafe { std::mem::zeroed() };
        addr.sun_family = libc::AF_UNIX as libc::sa_family_t;
        let bytes = path.as_os_str().as_bytes();
        unsafe {
            std::ptr::copy_nonoverlapping(
                bytes.as_ptr().cast(),
                addr.sun_path.as_mut_ptr(),
                bytes.len(),
            );
            let len =
                (offset_of!(libc::sockaddr_un, sun_path) + bytes.len() + 1) as libc::socklen_t;
            assert_eq!(
                libc::connect(
                    fd.as_raw_fd(),
                    (&addr as *const libc::sockaddr_un).cast(),
                    len
                ),
                0
            );
        }
        fd
    }

    fn recv_register_v2(client: &OwnedFd) -> (DmabufRegV2, Vec<OwnedFd>) {
        let (mut rx_reg, mut cmsg_space) = (DmabufRegV2::default(), [0u64; 16]);
        let mut iov = libc::iovec {
            iov_base: (&mut rx_reg as *mut DmabufRegV2).cast(),
            iov_len: size_of::<DmabufRegV2>(),
        };
        let mut msg: libc::msghdr = unsafe { std::mem::zeroed() };
        msg.msg_iov = &mut iov;
        msg.msg_iovlen = 1;
        msg.msg_control = cmsg_space.as_mut_ptr().cast();
        msg.msg_controllen = std::mem::size_of_val(&cmsg_space) as _;
        assert_eq!(
            unsafe { libc::recvmsg(client.as_raw_fd(), &mut msg, libc::MSG_CMSG_CLOEXEC) },
            size_of::<DmabufRegV2>() as isize
        );
        let cmsg = unsafe { libc::CMSG_FIRSTHDR(&msg) };
        assert!(!cmsg.is_null());
        let mut rx_fds = [-1i32; 4];
        unsafe {
            std::ptr::copy_nonoverlapping(
                libc::CMSG_DATA(cmsg),
                rx_fds.as_mut_ptr().cast::<u8>(),
                4 * size_of::<libc::c_int>(),
            );
        }
        let owned = rx_fds
            .into_iter()
            .map(|f| {
                assert!(f >= 0);
                unsafe { OwnedFd::from_raw_fd(f) }
            })
            .collect();
        (rx_reg, owned)
    }

    fn make_dummy_dmabufs(count: usize) -> Vec<OwnedFd> {
        (0..count)
            .map(|_| {
                let mut fds = [-1i32; 2];
                assert_eq!(unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) }, 0);
                unsafe {
                    let _ = libc::close(fds[1]);
                    OwnedFd::from_raw_fd(fds[0])
                }
            })
            .collect()
    }

    fn recv_exact<T: Default>(fd: &OwnedFd) -> T {
        let mut val = T::default();
        let n = unsafe {
            libc::recv(
                fd.as_raw_fd(),
                (&mut val as *mut T).cast(),
                size_of::<T>(),
                0,
            )
        };
        assert_eq!(n, size_of::<T>() as isize);
        val
    }

    #[test]
    fn test_ipc_server_seqpacket_scm_rights_present_release_and_raii_cleanup() {
        let dir = unique_test_dir("ipc");
        let sock_path = dir.join("camera.sock");
        let mut server = CamIpcServer::new(sock_path.clone());
        assert!(server.listen_raw_fd().is_some() && sock_path.exists());

        let dmabufs = make_dummy_dmabufs(4);
        let client1 = connect_seqpacket(&sock_path);
        let mut ring = CamDmabufRingState::new(4);
        let reg = fill_register_rg16(4, 800, 480, 1600, 768_000);
        assert_eq!(
            server.accept_pending(&mut ring, true, &reg, &dmabufs, |_| Ok(())),
            IpcStepResult::Ok
        );
        let (rx_reg, rx_owned) = recv_register_v2(&client1);
        assert_eq!((rx_reg, rx_owned.len()), (reg, 4));

        // Extra consumer is rejected while active client1 is alive.
        let client2 = connect_seqpacket(&sock_path);
        assert_eq!(
            server.accept_pending(&mut ring, true, &reg, &dmabufs, |_| Ok(())),
            IpcStepResult::Ok
        );
        let mut dummy = [0u8; 4];
        assert_eq!(
            unsafe { libc::recv(client2.as_raw_fd(), dummy.as_mut_ptr().cast(), 4, 0) },
            0
        );

        // PRESENT -> client1 receives it -> RELEASE(0) -> server re-QBUFs 0.
        assert!(ring.on_dqbuf(0));
        let pres = DmabufPresent {
            cmd: DMABUF_CMD_PRESENT,
            buf_idx: 0,
            seq: 1,
            fps_x10: 600,
            meta_word: encode_present_signal(2),
        };
        assert_eq!(
            server.send_present(&mut ring, true, &pres, |_| Ok(())),
            PresentOutcome::Sent
        );
        assert!(ring.mark_presented(0));
        assert_eq!(recv_exact::<DmabufPresent>(&client1), pres);

        let rel = DmabufRelease::new(0);
        assert_eq!(
            unsafe {
                libc::send(
                    client1.as_raw_fd(),
                    (&rel as *const DmabufRelease).cast(),
                    size_of::<DmabufRelease>(),
                    libc::MSG_NOSIGNAL,
                )
            },
            size_of::<DmabufRelease>() as isize
        );
        let mut requeued = Vec::new();
        assert_eq!(
            server.drain_releases(&mut ring, true, |i| {
                requeued.push(i);
                Ok(())
            }),
            IpcStepResult::Ok
        );
        assert_eq!((requeued, ring.held_count), (vec![0], 0));

        // Drop sends STOP and unlinks socket cleanly.
        drop(server);
        assert_eq!(recv_exact::<DmabufStop>(&client1).cmd, DMABUF_CMD_STOP);
        assert!(!sock_path.exists());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
