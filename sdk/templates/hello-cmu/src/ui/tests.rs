// SPDX-License-Identifier: GPL-3.0-or-later
//! Unit tests for `hello-cmu` UI invariants, typography, gestures, and carousel spring physics.

use super::font::{draw_text_clipped, FontEngine, FontWeight, TextStyle};
use super::input::apply_touch_event;
use super::pages::render_dashboard_pixels;
use super::state::{
    perceptual_volume_fill, volume_from_bar_frac, ActiveGesture, DashboardState, RenderFingerprint,
};
use super::{
    BL_BAR_Y, ISO15008_MIN_TEXT_PX, MUTED_SLATE_XRGB, SLIDER_W, SLIDER_X, STAGE_CENTER_BTN_X,
    STAGE_CENTER_BTN_Y, STAGE_PAD_X, STAGE_PAD_Y, VOL_BAR_Y,
};
use mzd_protocol::{
    AudioStream, HalCommand, InputPhase, MzdFlags, MzdInputEvent, MzdStateShm, DISPLAY_SHM_HEIGHT,
    DISPLAY_SHM_PIXEL_COUNT, DISPLAY_SHM_WIDTH,
};
use std::time::{Duration, Instant};

#[test]
fn ux_invariants_iso15008_floor_and_muted_quiescent_slate() {
    // Even if called with cap_px < 22, draw_text_clipped must clamp to >= 22 px cap-height
    // and produce smooth anti-aliased intermediate shades.
    let mut probe = vec![0u32; DISPLAY_SHM_PIXEL_COUNT];
    draw_text_clipped(
        &mut probe,
        16,
        16,
        200,
        "HO",
        TextStyle::bold(10.0, 0xFFFFFF),
    );
    let w = DISPLAY_SHM_WIDTH as usize;
    let h = DISPLAY_SHM_HEIGHT as usize;
    let mut min_y = h;
    let mut max_y = 0usize;
    let mut aa_shades = 0usize;
    for y in 0..h {
        for &px in &probe[y * w..(y + 1) * w] {
            if px != 0 && px != 0xFFFFFF {
                aa_shades += 1;
            }
            if (px & 0xFF) >= 0x80 {
                min_y = min_y.min(y);
                max_y = max_y.max(y);
            }
        }
    }
    let rendered_h = max_y.saturating_sub(min_y) + 1;
    assert!(
        rendered_h >= ISO15008_MIN_TEXT_PX,
        "rendered glyph height {rendered_h} px < ISO 15008 floor {ISO15008_MIN_TEXT_PX} px"
    );
    assert!(
        aa_shades >= 20,
        "expected smooth anti-aliased intermediate pixels on curved glyph 'O', got {aa_shades}"
    );

    // Muted volume bar MUST use Quiescent Neutral Slate (0x94A3B8), never red (0x9C3636).
    for night_flag in [0u32, MzdFlags::NIGHT_MODE] {
        let snap = MzdStateShm {
            flags: MzdFlags::ACC_ON | MzdFlags::HAL_READY | MzdFlags::MUTED | night_flag,
            volume: 32,
            max_volume: 63,
            backlight_pct: 70,
            battery_mv: 12_800,
            ..MzdStateShm::default()
        };

        let mut ui = DashboardState::default();
        let mut fb = vec![0u32; DISPLAY_SHM_PIXEL_COUNT];
        render_dashboard_pixels(&mut fb, &snap, &mut ui);

        // Sample inside the muted volume pill bar fill (x = 428..760, y = 128..152).
        let bar_px = fb[140 * w + 460];
        assert_eq!(
            bar_px, MUTED_SLATE_XRGB,
            "muted volume bar must render Quiescent Neutral Slate (0x94A3B8), got 0x{bar_px:06X}"
        );
        assert!(
            !fb.contains(&0x9C3636),
            "legacy red muted color 0x9C3636 must never appear"
        );
    }
}

#[test]
fn right_card_multi_digit_counters_never_clip() {
    let eng = FontEngine::global();
    let inner_w = (760 - 428) as f32; // 332 px
    for (label, value) in [
        ("Amp", "Bose (0–63)"),
        ("Amp", "Std (0–100)"),
        ("State", "#534"),
        ("State", "#1234567"),
        ("Frame", "#9876543"),
    ] {
        let lw = eng.measure_width(label, 22.0, FontWeight::Regular);
        let vw = eng.measure_width(value, 22.0, FontWeight::Regular);
        assert!(
            lw + vw + 24.0 <= inner_w,
            "right-card row '{label}' + '{value}' width ({:.1} + {:.1} + 24) exceeds {inner_w} px",
            lw,
            vw
        );
    }

    // Render an actual frame with 7-digit State & Frame counters and verify zero clipping.
    let snap = MzdStateShm {
        seq: 1_234_567,
        flags: MzdFlags::ACC_ON | MzdFlags::HAL_READY | MzdFlags::BOSE_AMP,
        volume: 32,
        max_volume: 63,
        backlight_pct: 75,
        battery_mv: 12_600,
        ..MzdStateShm::default()
    };
    let mut ui = DashboardState {
        frame_count: 9_876_542,
        ..DashboardState::default()
    };
    let mut fb = vec![0u32; DISPLAY_SHM_PIXEL_COUNT];
    render_dashboard_pixels(&mut fb, &snap, &mut ui);
    assert_eq!(ui.frame_count, 9_876_543);
}

#[test]
fn render_fingerprint_skips_idle_redraws_and_detects_state_or_input_changes() {
    let mut snap = MzdStateShm {
        seq: 10,
        flags: MzdFlags::ACC_ON | MzdFlags::HAL_READY,
        volume: 20,
        max_volume: 63,
        backlight_pct: 50,
        battery_mv: 12_600,
        ..MzdStateShm::default()
    };
    let mut ui = DashboardState::default();
    let fp1 = RenderFingerprint::capture(&snap, &ui);
    let fp2 = RenderFingerprint::capture(&snap, &ui);
    assert_eq!(fp1, fp2, "identical idle state must share fingerprint");

    snap.volume = 21;
    let fp3 = RenderFingerprint::capture(&snap, &ui);
    assert_ne!(fp2, fp3, "volume change must invalidate fingerprint");

    ui.last_input = "Touch (400, 240) · phase 1".to_string();
    let fp4 = RenderFingerprint::capture(&snap, &ui);
    assert_ne!(fp3, fp4, "input update must invalidate fingerprint");
}

#[test]
fn volume_and_backlight_bars_are_directly_touch_draggable_1_to_1() {
    let snap = MzdStateShm {
        flags: MzdFlags::ACC_ON | MzdFlags::HAL_READY | MzdFlags::BOSE_AMP,
        volume: 20,
        max_volume: 63,
        backlight_pct: 50,
        battery_mv: 12_600,
        ..MzdStateShm::default()
    };
    let mut brightness = 50u8;
    let mut ui = DashboardState::default();
    let t0 = Instant::now();

    // Touch down near right end of Volume bar -> locks to VolumeSlider & emits SetVolume.
    let down = MzdInputEvent::touch(
        1,
        0,
        InputPhase::Down,
        (SLIDER_X + SLIDER_W) as i16,
        (VOL_BAR_Y + 12) as i16,
        0,
    );
    let cmd = apply_touch_event(&down, &snap, &mut brightness, &mut ui, t0);
    assert_eq!(ui.gesture, ActiveGesture::VolumeSlider);
    assert_eq!(
        cmd,
        Some(HalCommand::SetVolume {
            level: 63,
            stream: Some(AudioStream::Media),
        })
    );

    // Drag to midpoint -> perceptual inverse keeps thumb glued under finger (~23/63 for 0.5^1.47).
    let mv = MzdInputEvent::touch(
        2,
        0,
        InputPhase::Move,
        (SLIDER_X + SLIDER_W / 2) as i16,
        (VOL_BAR_Y + 12) as i16,
        1,
    );
    let cmd2 = apply_touch_event(
        &mv,
        &snap,
        &mut brightness,
        &mut ui,
        t0 + Duration::from_millis(16),
    );
    let expected_mid = volume_from_bar_frac(0.5, 63);
    assert_eq!(
        cmd2,
        Some(HalCommand::SetVolume {
            level: expected_mid,
            stream: Some(AudioStream::Media),
        })
    );
    assert!((perceptual_volume_fill(expected_mid, 63) - 0.5).abs() < 0.03);

    // Release clears drag override cleanly.
    let up = MzdInputEvent::touch(
        3,
        0,
        InputPhase::Up,
        (SLIDER_X + SLIDER_W / 2) as i16,
        (VOL_BAR_Y + 12) as i16,
        2,
    );
    let _ = apply_touch_event(
        &up,
        &snap,
        &mut brightness,
        &mut ui,
        t0 + Duration::from_millis(32),
    );
    assert_eq!(ui.gesture, ActiveGesture::None);
    assert!(ui.vol_drag_frac.is_none());

    // Touch & drag Backlight bar to 80% -> emits SetBrightness { percent: 80 }.
    let bl_x = (SLIDER_X as f32 + SLIDER_W as f32 * 0.80).round() as i16;
    let bl_down = MzdInputEvent::touch(4, 0, InputPhase::Down, bl_x, (BL_BAR_Y + 12) as i16, 3);
    let bl_cmd = apply_touch_event(
        &bl_down,
        &snap,
        &mut brightness,
        &mut ui,
        t0 + Duration::from_millis(50),
    );
    assert_eq!(ui.gesture, ActiveGesture::BacklightSlider);
    assert_eq!(bl_cmd, Some(HalCommand::SetBrightness { percent: 80 }));
    assert_eq!(brightness, 80);
}

#[test]
fn carousel_swipe_follows_finger_1_to_1_and_springs_cleanly_to_idle() {
    let snap = MzdStateShm {
        flags: MzdFlags::ACC_ON | MzdFlags::HAL_READY | MzdFlags::BOSE_AMP,
        volume: 32,
        max_volume: 63,
        backlight_pct: 60,
        battery_mv: 12_600,
        steering_deg_x10: 180,
        speed_kph_x10: 480,
        gear: 4,
        ..MzdStateShm::default()
    };
    let mut brightness = 60u8;
    let mut ui = DashboardState::default();
    let t0 = Instant::now();

    // Start swipe in left card area (outside sliders), drag left 200 px (0.25 page) & release fast.
    let _ = apply_touch_event(
        &MzdInputEvent::touch(1, 0, InputPhase::Down, 260, 220, 0),
        &snap,
        &mut brightness,
        &mut ui,
        t0,
    );
    assert_eq!(ui.gesture, ActiveGesture::CarouselSwipe);

    let _ = apply_touch_event(
        &MzdInputEvent::touch(2, 0, InputPhase::Move, 60, 220, 1),
        &snap,
        &mut brightness,
        &mut ui,
        t0 + Duration::from_millis(32),
    );
    assert!(
        (ui.carousel_pos - 0.25).abs() < 0.01,
        "carousel must follow finger 1:1 (200px / 800px = 0.25), got {}",
        ui.carousel_pos
    );

    let _ = apply_touch_event(
        &MzdInputEvent::touch(3, 0, InputPhase::Up, 60, 220, 2),
        &snap,
        &mut brightness,
        &mut ui,
        t0 + Duration::from_millis(48),
    );
    assert_eq!(
        ui.target_page, 1,
        "fast leftward flick must advance to Page 1"
    );
    assert!(
        ui.is_animating(),
        "spring must animate smoothly after release"
    );

    // Step 60 fps spring frames until settled -> must settle strictly to 1.0 and stop animating!
    let mut fb = vec![0u32; DISPLAY_SHM_PIXEL_COUNT];
    for _ in 0..90 {
        ui.step_animations(1.0 / 60.0);
        render_dashboard_pixels(&mut fb, &snap, &mut ui);
    }
    assert_eq!(ui.carousel_pos, 1.0);
    assert!(
        !ui.is_animating(),
        "spring must snap cleanly to rest so idle CPU returns to ~0%"
    );

    // Page 2 Bose Balance/Fader 2D pad drag + Center Stage spring reset.
    ui.carousel_pos = 2.0;
    ui.target_page = 2;
    let _ = apply_touch_event(
        &MzdInputEvent::touch(
            4,
            0,
            InputPhase::Down,
            (STAGE_PAD_X + 320) as i16,
            (STAGE_PAD_Y + 60) as i16,
            3,
        ),
        &snap,
        &mut brightness,
        &mut ui,
        t0 + Duration::from_secs(2),
    );
    assert_eq!(ui.gesture, ActiveGesture::StagePad);
    assert!(ui.stage_x > 0.5 && ui.stage_y < -0.5);
    render_dashboard_pixels(&mut fb, &snap, &mut ui);
    let _ = apply_touch_event(
        &MzdInputEvent::touch(
            5,
            0,
            InputPhase::Up,
            (STAGE_PAD_X + 320) as i16,
            (STAGE_PAD_Y + 60) as i16,
            4,
        ),
        &snap,
        &mut brightness,
        &mut ui,
        t0 + Duration::from_secs(2),
    );
    // Tap Center Stage button -> springs smoothly back to (0, 0).
    let _ = apply_touch_event(
        &MzdInputEvent::touch(
            6,
            0,
            InputPhase::Down,
            (STAGE_CENTER_BTN_X + 80) as i16,
            (STAGE_CENTER_BTN_Y + 25) as i16,
            5,
        ),
        &snap,
        &mut brightness,
        &mut ui,
        t0 + Duration::from_secs(2),
    );
    assert!(ui.stage_centering && ui.is_animating());
    for _ in 0..90 {
        ui.step_animations(1.0 / 60.0);
    }
    assert_eq!((ui.stage_x, ui.stage_y), (0.0, 0.0));
    assert!(!ui.is_animating());
}
