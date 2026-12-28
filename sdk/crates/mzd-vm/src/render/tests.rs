// SPDX-License-Identifier: GPL-3.0-or-later
//! Unit tests for software `800×480` CMU display composer and Inter typography.
#![forbid(unsafe_code)]

use super::font::{FontEngine, FontWeight, TextStyle, draw_text_left};
use super::*;
use mzd_protocol::CameraSignalState;

#[test]
fn inter_font_renders_proportional_anti_aliased_glyphs() {
    let eng = FontEngine::global();
    for weight in [FontWeight::Regular, FontWeight::Bold] {
        let w_wide = eng.measure_width("W", 18.0, weight);
        let w_narrow = eng.measure_width("i", 18.0, weight);
        assert!(
            w_wide > w_narrow * 2.0,
            "Inter {weight:?} must be proportional (W={w_wide}, i={w_narrow})"
        );
    }

    let mut probe = vec![0u32; CMU_W * CMU_H];
    draw_text_left(
        &mut probe,
        20,
        20,
        400,
        "Reverse 18°",
        TextStyle::bold(18.0, 0xFFFFFF),
    );
    let aa_shades = probe
        .iter()
        .filter(|&&px| px != 0 && px != 0xFFFFFF)
        .count();
    assert!(
        aa_shades >= 30,
        "expected smooth anti-aliased pixels on Inter camera label, got {aa_shades}"
    );
}

#[test]
fn reverse_test_card_color_bars_span_full_width_edge_to_edge() {
    let snap = MzdStateShm {
        camera_sig_state: CameraSignalState::Locked as u8,
        ..MzdStateShm::default()
    };
    let mut fb = vec![0u32; CMU_W * CMU_H];
    render_reverse_test_card(&mut fb, &snap);

    let bar_y = 100;
    assert_eq!(fb[bar_y * CMU_W], 0xC0C0C0, "left edge must be silver bar");
    assert_eq!(
        fb[bar_y * CMU_W + (CMU_W - 1)],
        0x2B48B8,
        "right edge must be blue bar (no dark right gap)"
    );
}

#[test]
fn reverse_test_card_guidelines_are_static_and_symmetric_across_steering() {
    let mut snap0 = MzdStateShm {
        camera_sig_state: CameraSignalState::Locked as u8,
        steering_deg_x10: 0,
        ..MzdStateShm::default()
    };
    let mut fb0 = vec![0u32; CMU_W * CMU_H];
    render_reverse_test_card(&mut fb0, &snap0);

    snap0.steering_deg_x10 = 280; // +28.0 deg
    let mut fb28 = vec![0u32; CMU_W * CMU_H];
    render_reverse_test_card(&mut fb28, &snap0);

    // Lower OEM guideline zone (y = 200..445) must remain straight & static.
    assert_eq!(
        &fb0[200 * CMU_W..445 * CMU_W],
        &fb28[200 * CMU_W..445 * CMU_W],
        "OEM Gen-1 camera guidelines must stay static regardless of steering angle"
    );
    // Top HUD strip (y = 0..42) must still reflect live steering telemetry.
    assert_ne!(
        &fb0[0..42 * CMU_W],
        &fb28[0..42 * CMU_W],
        "HUD telemetry strip must still update with live steering angle"
    );
}

#[test]
fn reverse_hud_labels_have_generous_separation_at_widest_values() {
    let eng = FontEngine::global();
    let left_end = 36.0 + eng.measure_width("Backup Camera", 16.0, FontWeight::Bold);
    let right_w = eng.measure_width(
        "Camera: No Signal · Steering: -45°",
        14.5,
        FontWeight::Regular,
    );
    let right_start = (CMU_W - 16) as f32 - right_w;
    assert!(
        right_start - left_end >= 60.0,
        "Reverse HUD labels too close: left_end={left_end:.1}, right_start={right_start:.1}"
    );
}

#[test]
fn cached_camera_shm_rgb565_matches_720x480_smpte_and_guidelines() {
    use crate::cam_shm::{CAM_SHM_SIM_FRAME_BYTES, CAM_SHM_SIM_W, xrgb8888_to_rgb565};
    let bytes = cached_camera_shm_rgb565();
    assert_eq!(bytes.len(), CAM_SHM_SIM_FRAME_BYTES);
    let px_at = |x: usize, y: usize| -> u16 {
        let off = (y * (CAM_SHM_SIM_W as usize) + x) * 2;
        u16::from_le_bytes([bytes[off], bytes[off + 1]])
    };
    assert_eq!(px_at(0, 10), xrgb8888_to_rgb565(0xC0C0C0));
    assert_eq!(
        px_at((CAM_SHM_SIM_W as usize) - 1, 10),
        xrgb8888_to_rgb565(0x2B48B8)
    );
    assert_ne!(px_at(360, 470), xrgb8888_to_rgb565(0xF5D042));
}

#[test]
fn stopped_screen_distinguishes_acc_off_and_os_stopped() {
    let mut fb_acc_off = vec![0u32; CMU_W * CMU_H];
    let snap_off = MzdStateShm {
        flags: MzdFlags::HAL_READY,
        ..MzdStateShm::default()
    };
    render_stopped_screen(&mut fb_acc_off, &snap_off, 0);

    let mut fb_crashed = vec![0u32; CMU_W * CMU_H];
    let snap_on = MzdStateShm {
        flags: MzdFlags::HAL_READY | MzdFlags::ACC_ON,
        ..MzdStateShm::default()
    };
    render_stopped_screen(&mut fb_crashed, &snap_on, 137);

    assert_ne!(
        fb_acc_off, fb_crashed,
        "ACC Off and crashed OS Stopped screens must render distinct overlays"
    );
    assert!(
        fb_acc_off.contains(&0xF4F4F5),
        "stopped screen must render crisp Inter foreground typography"
    );
}

#[test]
fn compose_renders_boot_prompt_when_drm_failover_active_outside_reverse() {
    let snap = MzdStateShm {
        flags: MzdFlags::HAL_READY | MzdFlags::ACC_ON | MzdFlags::DRM_FAILOVER,
        ..MzdStateShm::default()
    };
    let mut fb = vec![0u32; CMU_W * CMU_H];
    let src = compose_from_snapshot(Path::new("/nonexistent"), None, &snap, &mut fb);
    assert_eq!(src, FrameSource::BootPrompt);
    assert_eq!(src.label(), "boot-prompt");
    assert!(
        fb.iter().any(|&px| px != 0 && px != 0x0F1724),
        "boot prompt overlay must render visible UI"
    );
}
