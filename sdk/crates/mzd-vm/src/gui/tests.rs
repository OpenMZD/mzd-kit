// SPDX-License-Identifier: GPL-3.0-or-later
//! Unit tests for `mzd-vm` GUI pixel pipeline, touch/scroll/key mapping, and zero-shadow styles.
#![forbid(unsafe_code)]

use super::media::{
    FpsMeter, FrameCacheKey, RgbaBufferPool, accumulate_scroll_steps, guest_frame_number,
    map_keyboard_shortcut, map_point_to_cmu, perceptual_volume_fill, rgba_to_xrgb, xrgb_to_rgba,
};
use super::theme::{
    NativeTokens, adw_button_style, adw_suggested_button_style, adw_tinted_button_style,
    adwaita_theme, group_card_style, headerbar_style, screen_frame_style, status_pill_style,
    window_canvas_style,
};
use super::{DISPLAY_FILTER, Message};
use crate::GuestProcessState;
use iced::keyboard::{self, key};
use iced::mouse::ScrollDelta;
use iced::widget::{button, image};
use iced::{Point, Size};
use mzd_protocol::{CarKey, MzdFlags, MzdStateShm};
use mzd_protocol::{DiscKind, SimDisc};
use std::time::{Duration, Instant};

#[test]
fn xrgb_to_rgba_converts_channels_with_opaque_alpha() {
    let src = [0x00AA_BBCC, 0xFF11_2233, 0x0000_0000, 0x00FF_FFFF];
    let rgba = xrgb_to_rgba(&src);
    assert_eq!(
        rgba,
        vec![
            0xAA, 0xBB, 0xCC, 0xFF, 0x11, 0x22, 0x33, 0xFF, 0x00, 0x00, 0x00, 0xFF, 0xFF, 0xFF,
            0xFF, 0xFF,
        ]
    );
}

#[test]
fn guest_frame_number_divides_seqlock_counter_by_two() {
    assert_eq!(guest_frame_number(0), 0);
    assert_eq!(guest_frame_number(2), 1);
    assert_eq!(guest_frame_number(36), 18);
    assert_eq!(guest_frame_number(120), 60);
}

#[test]
fn frame_cache_key_ignores_unrelated_state_changes_in_guest_mode() {
    let mut s1 = MzdStateShm {
        flags: MzdFlags::ACC_ON | MzdFlags::HAL_READY,
        seq: 10,
        volume: 20,
        backlight_pct: 50,
        steering_deg_x10: 0,
        ..MzdStateShm::default()
    };
    let running = GuestProcessState::Running { generation: 1 };
    let k1 = FrameCacheKey::from_state(42, &s1, running);

    s1.seq = 11;
    s1.volume = 35;
    s1.backlight_pct = 80;
    s1.steering_deg_x10 = 180;
    assert_eq!(FrameCacheKey::from_state(42, &s1, running), k1);

    assert_ne!(FrameCacheKey::from_state(44, &s1, running), k1);
    s1.scrim_alpha = 64;
    assert_ne!(FrameCacheKey::from_state(42, &s1, running), k1);
}

#[test]
fn frame_cache_key_switches_to_stopped_on_guest_exit_while_preserving_reverse_failover() {
    let exited = GuestProcessState::Exited {
        code: 0,
        generation: 1,
    };
    let acc_off = MzdStateShm {
        flags: MzdFlags::HAL_READY,
        ..MzdStateShm::default()
    };
    assert!(matches!(
        FrameCacheKey::from_state(42, &acc_off, exited),
        FrameCacheKey::Stopped {
            acc_on: false,
            exit_code: 0,
            ..
        }
    ));

    let reverse_on = MzdStateShm {
        flags: MzdFlags::HAL_READY | MzdFlags::REVERSE_ACTIVE | MzdFlags::DRM_FAILOVER,
        ..MzdStateShm::default()
    };
    assert!(matches!(
        FrameCacheKey::from_state(42, &reverse_on, exited),
        FrameCacheKey::ReverseFailover { .. }
    ));
}

#[test]
fn display_viewport_always_uses_linear_filter() {
    assert_eq!(DISPLAY_FILTER, image::FilterMethod::Linear);
}

#[test]
fn rgba_buffer_pool_reuses_released_buffers_without_reallocating() {
    let mut pool = RgbaBufferPool::new();
    let frame_a = vec![0x0011_2233u32; 64];
    let frame_b = vec![0x0044_5566u32; 64];

    let b1 = pool.encode_xrgb(&frame_a);
    let ptr1 = b1.as_ptr();
    drop(b1);

    let b2 = pool.encode_xrgb(&frame_b);
    assert_eq!(
        b2.as_ptr(),
        ptr1,
        "pool must recycle released Bytes buffer without allocating"
    );
    assert_eq!(&b2[0..4], &[0x44, 0x55, 0x66, 0xFF]);
}

#[test]
fn fps_meter_tracks_60fps_stream_and_decays_to_zero_after_window() {
    let mut meter = FpsMeter::new();
    let t0 = Instant::now();
    for i in 0..60u64 {
        let ts = t0 + Duration::from_micros(i * 16_667);
        let _ = meter.record(ts);
    }
    assert_eq!(meter.prune(t0 + Duration::from_millis(999)), 60);
    assert_eq!(meter.prune(t0 + Duration::from_millis(2_100)), 0);
}

#[test]
fn screen_touch_mapping_clamps_and_scales_across_hidpi_sizes() {
    let size = Size::new(800.0, 480.0);
    assert_eq!(map_point_to_cmu(Point::new(0.0, 0.0), size), (0, 0));
    assert_eq!(map_point_to_cmu(Point::new(400.0, 240.0), size), (400, 240));
    assert_eq!(map_point_to_cmu(Point::new(800.0, 480.0), size), (799, 479));
    assert_eq!(map_point_to_cmu(Point::new(-50.0, 999.0), size), (0, 479));

    let scaled = Size::new(400.0, 240.0);
    assert_eq!(
        map_point_to_cmu(Point::new(200.0, 120.0), scaled),
        (400, 240)
    );
}

#[test]
fn scroll_accumulator_handles_fractional_trackpad_and_detent_scroll() {
    let mut acc = 0.0f32;
    assert_eq!(
        accumulate_scroll_steps(&mut acc, ScrollDelta::Pixels { x: 0.0, y: 12.0 }),
        0
    );
    assert_eq!(
        accumulate_scroll_steps(&mut acc, ScrollDelta::Pixels { x: 0.0, y: 12.0 }),
        1
    );
    assert_eq!(
        accumulate_scroll_steps(&mut acc, ScrollDelta::Lines { x: 0.0, y: -2.0 }),
        -2
    );
}

#[test]
fn perceptual_volume_curve_preserves_endpoints_and_boosts_low_cruise_legibility() {
    assert_eq!(perceptual_volume_fill(0, 63), 0.0);
    assert_eq!(perceptual_volume_fill(63, 63), 1.0);
    let low_cruise = perceptual_volume_fill(16, 63);
    assert!(low_cruise > (16.0 / 63.0) && low_cruise < 0.5);
}

#[test]
fn rgba_xrgb_roundtrip_is_exact() {
    let orig = [0x0012_3456, 0x00AB_CDEF, 0x0000_0000, 0x00FF_FFFF];
    let rgba = xrgb_to_rgba(&orig);
    assert_eq!(rgba_to_xrgb(&rgba), orig);
}

#[test]
fn keyboard_shortcuts_preserve_os_chords_and_map_bench_keys() {
    let key_press = |code: key::Code, modifiers: keyboard::Modifiers| keyboard::Event::KeyPressed {
        key: keyboard::Key::Unidentified,
        modified_key: keyboard::Key::Unidentified,
        physical_key: key::Physical::Code(code),
        location: keyboard::Location::Standard,
        modifiers,
        text: None,
        repeat: false,
    };

    let shortcut = |code, modifiers| map_keyboard_shortcut(&key_press(code, modifiers), false);
    assert!(matches!(
        map_keyboard_shortcut(
            &key_press(key::Code::KeyC, keyboard::Modifiers::empty()),
            true
        ),
        Some(Message::CycleCameraProfile)
    ));
    assert!(matches!(
        shortcut(key::Code::Escape, keyboard::Modifiers::empty()),
        Some(Message::ButtonTap(CarKey::Back, _))
    ));
    assert!(matches!(
        shortcut(key::Code::KeyS, keyboard::Modifiers::empty()),
        Some(Message::SaveScreenshot)
    ));
    assert!(matches!(
        shortcut(key::Code::KeyS, keyboard::Modifiers::SHIFT),
        Some(Message::SaveBenchScreenshot)
    ));
    assert!(matches!(
        shortcut(key::Code::KeyX, keyboard::Modifiers::empty()),
        Some(Message::ToggleAux)
    ));
    for (code, modifiers, wanted) in [
        (
            key::Code::KeyC,
            keyboard::Modifiers::empty(),
            SimDisc::Insert(DiscKind::Audio),
        ),
        (
            key::Code::KeyC,
            keyboard::Modifiers::SHIFT,
            SimDisc::Insert(DiscKind::Data),
        ),
        (
            key::Code::KeyE,
            keyboard::Modifiers::empty(),
            SimDisc::Eject,
        ),
    ] {
        assert!(matches!(
            shortcut(code, modifiers),
            Some(Message::Disc(sim, _)) if sim == wanted
        ));
    }
    assert!(matches!(
        shortcut(key::Code::KeyL, keyboard::Modifiers::empty()),
        Some(Message::SaveLogs)
    ));
    assert!(matches!(
        shortcut(key::Code::KeyR, keyboard::Modifiers::empty()),
        Some(Message::ToggleReverse)
    ));
    assert!(matches!(
        shortcut(key::Code::BracketRight, keyboard::Modifiers::empty()),
        Some(Message::CommanderRotary(1))
    ));
    assert!(matches!(
        shortcut(key::Code::Minus, keyboard::Modifiers::empty()),
        Some(Message::VolumeRotary(-1))
    ));
    assert!(shortcut(key::Code::KeyH, keyboard::Modifiers::COMMAND).is_none());
    assert!(shortcut(key::Code::KeyS, keyboard::Modifiers::CTRL).is_none());
}

#[test]
fn all_adwaita_light_and_dark_styles_have_zero_shadow_for_wayland_damage_safety() {
    for light in [false, true] {
        let theme = adwaita_theme(light);
        let tok = NativeTokens::for_mode(light);
        for st in [
            window_canvas_style(tok)(&theme),
            headerbar_style(tok)(&theme),
            group_card_style(tok)(&theme),
            screen_frame_style(tok)(&theme),
            status_pill_style(tok.pill_neutral_bg)(&theme),
        ] {
            assert_eq!(st.shadow.color.a, 0.0);
        }
        for status in [
            button::Status::Active,
            button::Status::Hovered,
            button::Status::Pressed,
            button::Status::Disabled,
        ] {
            assert_eq!(adw_button_style(tok)(&theme, status).shadow.color.a, 0.0);
            assert_eq!(
                adw_suggested_button_style(tok)(&theme, status)
                    .shadow
                    .color
                    .a,
                0.0
            );
            assert_eq!(
                adw_tinted_button_style(tok.danger_btn_bg, tok.danger_btn_hover)(&theme, status)
                    .shadow
                    .color
                    .a,
                0.0
            );
        }
    }
}
