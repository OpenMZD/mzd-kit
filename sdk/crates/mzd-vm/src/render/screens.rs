// SPDX-License-Identifier: GPL-3.0-or-later
//! Simulated FMVSS 111 Backup Camera test card, Boot Prompt, Waiting, and Stopped screens.
#![forbid(unsafe_code)]

use super::draw::{
    Rect, blend_xrgb, fill_circle_aa, fill_rect, fill_rounded_rect, stroke_rounded_rect,
};
use super::font::{TextStyle, draw_text_centered, draw_text_left, draw_text_right};
use super::{CMU_H, CMU_W};
use crate::cam_shm::{CAM_SHM_SIM_H, CAM_SHM_SIM_W, encode_xrgb_to_rgb565_le};
use mzd_protocol::{CameraSignalState, MzdStateShm};
use std::sync::OnceLock;

/// Render the raw simulated Backup Camera scene (7-bar SMPTE color calibration strip, rear-view
/// pavement gradient, road distance ticks, anti-aliased OEM Gen-1 straight perspective guidelines,
/// and distance crossbars) with ZERO overlaid HUD text.
fn render_raw_camera_scene(fb: &mut [u32], width: usize, height: usize) {
    let fill_box = |buf: &mut [u32], x: usize, y: usize, rw: usize, rh: usize, color: u32| {
        let c = color & 0x00FF_FFFF;
        let x0 = x.min(width);
        let y0 = y.min(height);
        let x1 = x.saturating_add(rw).min(width);
        let y1 = y.saturating_add(rh).min(height);
        for row in y0..y1 {
            buf[row * width + x0..row * width + x1].fill(c);
        }
    };

    // Full-width 7-bar SMPTE color calibration strip (spans cleanly edge-to-edge 0..width)
    let bars: [u32; 7] = [
        0xC0C0C0, 0xC4B428, 0x26B4BC, 0x28A83C, 0xA830A8, 0xB82E2E, 0x2B48B8,
    ];
    for (i, &col) in bars.iter().enumerate() {
        let x0 = (i * width) / bars.len();
        let x1 = ((i + 1) * width) / bars.len();
        fill_box(fb, x0, 0, x1 - x0, 168.min(height), col);
    }

    // Lower simulated rear-view pavement gradient with subtle horizon divider
    fill_box(fb, 0, 168, width, 2, 0x10141C);
    for y in 170..height {
        let t = (y - 170) as u32;
        let denom = height.saturating_sub(170).max(1) as u32;
        let shade = 26 + (t * 34 / denom);
        let row_col = (shade << 16) | ((shade + 3) << 8) | (shade + 8);
        fill_box(fb, 0, y, width, 1, row_col);
    }

    // Subtle road distance ticks
    let tick_margin = (width * 120) / CMU_W;
    for &dy in &[220usize, 285, 365] {
        if dy + 2 <= height && width > tick_margin * 2 {
            fill_box(fb, tick_margin, dy, width - tick_margin * 2, 2, 0x454D5C);
        }
    }

    // Static straight OEM Gen-1 perspective guidelines (Red = close, Yellow = mid, Green = far),
    // smoothly anti-aliased along horizontal edges so rails have zero stair-stepping.
    let cx = (width as f32) * 0.5;
    let x_scale = (width as f32) / (CMU_W as f32);
    let rail_half_w = 3.5 * x_scale;
    for y in 211usize..=444.min(height.saturating_sub(1)) {
        let step = 445 - y;
        let frac = step as f32 / 234.0;
        let half_w = (275.0 - frac * 150.0) * x_scale;
        let col = if frac < 0.30 {
            0xE53935
        } else if frac < 0.65 {
            0xFBC02D
        } else {
            0x43A047
        };
        let row_off = y * width;
        for side in [-1.0f32, 1.0f32] {
            let center_x = cx + side * half_w;
            let px0 = (center_x - rail_half_w - 1.5).floor().max(0.0) as usize;
            let px1 = ((center_x + rail_half_w + 1.5).ceil() as usize).min(width);
            for px in px0..px1 {
                let d = (px as f32 + 0.5 - center_x).abs() - rail_half_w;
                let cov = (0.5 - d).clamp(0.0, 1.0);
                if cov >= 1.0 {
                    fb[row_off + px] = col;
                } else if cov > 0.0 {
                    fb[row_off + px] = blend_xrgb(fb[row_off + px], col, (cov * 255.0 + 0.5) as u8);
                }
            }
        }
    }

    // Static horizontal zone crossbars at 0.5 m (red) and 1.2 m (yellow)
    let draw_crossbar = |buf: &mut [u32], frac: f32, col: u32| {
        let y = (445.0 - frac * 234.0).round() as usize;
        let half_w = (275.0 - frac * 150.0) * x_scale;
        let x0 = (cx - half_w).round().clamp(0.0, (width - 1) as f32) as usize;
        let x1 = (cx + half_w).round().clamp(0.0, (width - 1) as f32) as usize;
        if x1 > x0 {
            fill_box(buf, x0, y, x1 - x0, 4, col);
        }
    };
    draw_crossbar(fb, 0.28, 0xE53935);
    draw_crossbar(fb, 0.63, 0xFBC02D);
}

/// Pre-rendered raw `720×480` little-endian `RGB565` simulated Backup Camera frame (`691,200 B`)
/// published into `/run/mzd/camera.shm` for `CAP_REVERSE_RENDER = 1` Guests (zero HUD text baked
/// in, matching real `mzd-cam` raw camera video + OEM static etched guidelines).
pub fn cached_camera_shm_rgb565() -> &'static [u8] {
    static CAM_RGB565: OnceLock<Vec<u8>> = OnceLock::new();
    CAM_RGB565.get_or_init(|| {
        let w = CAM_SHM_SIM_W as usize;
        let h = CAM_SHM_SIM_H as usize;
        let mut fb = vec![0u32; w * h];
        render_raw_camera_scene(&mut fb, w, h);
        encode_xrgb_to_rgb565_le(&fb)
    })
}

/// Static pre-rendered `800×480` Reverse Camera base frame.
fn cached_reverse_base_frame() -> &'static [u32] {
    static BASE: OnceLock<Vec<u32>> = OnceLock::new();
    BASE.get_or_init(|| {
        let mut fb = vec![0u32; CMU_W * CMU_H];
        render_raw_camera_scene(&mut fb, CMU_W, CMU_H);

        fill_rect(&mut fb, Rect::new(0, 0, CMU_W, 44), 0x10141C);
        fill_circle_aa(&mut fb, 22.0, 22.0, 5.5, 0xE53935);
        draw_text_left(
            &mut fb,
            36,
            14,
            360,
            "Backup Camera",
            TextStyle::bold(16.0, 0xF3F6FA),
        );

        fill_rect(&mut fb, Rect::new(0, CMU_H - 36, CMU_W, 36), 0x10141C);
        draw_text_centered(
            &mut fb,
            Rect::new(0, CMU_H - 36, CMU_W, 36),
            "Check surroundings for safety",
            TextStyle::bold(16.5, 0xF5D042),
        );

        fb
    })
}

/// Static pre-rendered `800×480` Backup Camera No-Signal screen.
fn cached_reverse_no_signal_frame() -> &'static [u32] {
    static NO_SIG: OnceLock<Vec<u32>> = OnceLock::new();
    NO_SIG.get_or_init(|| {
        let mut fb = vec![0x0B0E14u32; CMU_W * CMU_H];
        fill_rect(&mut fb, Rect::new(0, 0, CMU_W, 48), 0x8B1D24);
        fill_circle_aa(&mut fb, 26.0, 24.0, 5.5, 0xFFCDD2);
        draw_text_left(
            &mut fb,
            42,
            15,
            CMU_W - 20,
            "Backup Camera",
            TextStyle::bold(17.0, 0xFFFFFF),
        );

        let card = Rect::new(170, 156, 460, 160);
        fill_rounded_rect(&mut fb, card, 16.0, 0x161922);
        stroke_rounded_rect(&mut fb, card, 16.0, 1.5, 0xC02A33);
        draw_text_centered(
            &mut fb,
            Rect::new(170, 194, 460, 34),
            "No Camera Signal",
            TextStyle::bold(26.0, 0xFFCDD2),
        );
        draw_text_centered(
            &mut fb,
            Rect::new(170, 250, 460, 28),
            "Check surroundings for safety.",
            TextStyle::bold(16.5, 0xF5D042),
        );
        fb
    })
}

/// Render an authentic `800×480` simulated FMVSS 111 backup camera test card when `mzdd` owns
/// `DRM_FAILOVER`.
pub fn render_reverse_test_card(fb: &mut [u32], snap: &MzdStateShm) {
    if snap.camera_sig_state == CameraSignalState::NoSignal as u8 {
        fb[..CMU_W * CMU_H].copy_from_slice(cached_reverse_no_signal_frame());
        return;
    }

    fb[..CMU_W * CMU_H].copy_from_slice(cached_reverse_base_frame());

    let steer_deg = (f32::from(snap.steering_deg_x10) * 0.1)
        .round()
        .clamp(-45.0, 45.0) as i32;
    let sig_str = if snap.camera_sig_state == CameraSignalState::Locked as u8 {
        "Locked"
    } else {
        "Auto"
    };
    let steer_str = if steer_deg == 0 {
        "0°".to_string()
    } else {
        format!("{steer_deg:+}°")
    };
    let hud_right = format!("Camera: {sig_str} · Steering: {steer_str}");
    draw_text_right(
        fb,
        460,
        CMU_W - 16,
        15,
        &hud_right,
        TextStyle::regular(14.5, 0x9AD8FF),
    );
}

/// Render simulated Layer-1 `mzd-boot usb-prompt` overlay when `DRM_FAILOVER` is active
/// outside Reverse.
pub fn render_boot_prompt_overlay(fb: &mut [u32], snap: &MzdStateShm) {
    let night = snap.is_night_mode();
    let bg = if night { 0x090D14 } else { 0x0F1724 };
    let bar = if night { 0x101724 } else { 0x162235 };
    let card_col = if night { 0x121A28 } else { 0x1A283F };
    let border = if night { 0x2F486B } else { 0x3A5E8C };

    fb[..CMU_W * CMU_H].fill(bg);
    fill_rect(fb, Rect::new(0, 0, CMU_W, 56), bar);
    fill_rect(fb, Rect::new(0, 56, CMU_W, 2), border);
    draw_text_left(
        fb,
        24,
        19,
        540,
        "USB OS Bundle Detected  ·  Boot Prompt",
        TextStyle::bold(18.0, 0xF3F6FA),
    );
    draw_text_right(
        fb,
        540,
        CMU_W - 24,
        20,
        "DRM Failover",
        TextStyle::regular(15.0, 0xF5C25C),
    );

    let card = Rect::new(84, 108, 632, 272);
    fill_rounded_rect(fb, card, 16.0, card_col);
    stroke_rounded_rect(fb, card, 16.0, 1.5, border);

    draw_text_centered(
        fb,
        Rect::new(84, 138, 632, 34),
        "Verified USB OS Ready",
        TextStyle::bold(24.0, 0xFFFFFF),
    );
    draw_text_centered(
        fb,
        Rect::new(84, 186, 632, 24),
        "Hosted by mzdd after non-lethal Guest DRM yield",
        TextStyle::regular(15.5, 0xA8B8D0),
    );

    fill_rect(fb, Rect::new(128, 228, 544, 1), border);
    draw_text_centered(
        fb,
        Rect::new(84, 248, 632, 24),
        "Try Live  ·  Install Fast-Boot  ·  Dismiss",
        TextStyle::bold(17.0, 0x7DD3FC),
    );
    draw_text_centered(
        fb,
        Rect::new(84, 294, 632, 24),
        "Press Back to dismiss  ·  Reverse / motion / unplug preempts immediately",
        TextStyle::regular(14.5, 0xF5C25C),
    );
}

/// Render virtual CMU standby screen when `$MZD_SIM_DISPLAY_SHM` has `seq == 0`.
pub fn render_waiting_screen(fb: &mut [u32], snap: &MzdStateShm) {
    let night = snap.is_night_mode();
    let bg = if night { 0x090D14 } else { 0x0E1522 };
    let bar = if night { 0x101724 } else { 0x152033 };
    let card_col = if night { 0x121A28 } else { 0x18253A };
    let border = if night { 0x263A56 } else { 0x2D4B73 };
    let accent = if night { 0x7DD3FC } else { 0x58A6FF };

    fb[..CMU_W * CMU_H].fill(bg);
    fill_rect(fb, Rect::new(0, 0, CMU_W, 56), bar);
    fill_rect(fb, Rect::new(0, 56, CMU_W, 2), border);
    draw_text_left(
        fb,
        24,
        19,
        460,
        "Mazda Connect Gen-1  ·  Virtual CMU",
        TextStyle::bold(18.0, 0xF3F6FA),
    );
    draw_text_right(
        fb,
        480,
        CMU_W - 24,
        20,
        "800×480 @ 60 Hz",
        TextStyle::regular(16.0, 0x9EB0C8),
    );

    let card = Rect::new(68, 114, 664, 260);
    fill_rounded_rect(fb, card, 16.0, card_col);
    stroke_rounded_rect(fb, card, 16.0, 1.5, border);

    draw_text_centered(
        fb,
        Rect::new(68, 148, 664, 34),
        "Waiting for Guest Framebuffer",
        TextStyle::bold(24.0, 0xFFFFFF),
    );
    draw_text_centered(
        fb,
        Rect::new(68, 200, 664, 24),
        "Memory-map $MZD_SIM_DISPLAY_SHM to render at 800×480",
        TextStyle::regular(16.0, 0xA8B8D0),
    );

    fill_rect(fb, Rect::new(112, 244, 576, 1), border);

    let telemetry = format!(
        "Volume {}/{}  ·  Backlight {}%  ·  {:.1} V  ·  Night: {}  ·  ACC: {}",
        snap.volume,
        snap.max_volume,
        snap.backlight_pct,
        f32::from(snap.battery_mv) / 1000.0,
        if night { "On" } else { "Off" },
        if snap.is_acc_on() { "On" } else { "Off" }
    );
    draw_text_centered(
        fb,
        Rect::new(68, 264, 664, 24),
        &telemetry,
        TextStyle::regular(15.5, accent),
    );
    draw_text_centered(
        fb,
        Rect::new(68, 314, 664, 24),
        "Toggle Reverse to preview Backup Camera",
        TextStyle::regular(15.5, 0xF5C25C),
    );
}

/// Render calm dark standby screen when the managed Guest OS has exited (ACC Off or stopped/crashed),
/// preventing stale frozen Guest pixels from lingering in the virtual CMU viewport.
pub fn render_stopped_screen(fb: &mut [u32], snap: &MzdStateShm, exit_code: i32) {
    let night = snap.is_night_mode();
    let bg = if night { 0x070709 } else { 0x09090B };
    let card_col = if night { 0x101014 } else { 0x131317 };
    let border = if !snap.is_acc_on() || exit_code == 0 {
        0x27272A
    } else {
        0x7F1D1D
    };

    fb[..CMU_W * CMU_H].fill(bg);
    let card = Rect::new(150, 148, 500, 184);
    fill_rounded_rect(fb, card, 14.0, card_col);
    stroke_rounded_rect(fb, card, 14.0, 1.5, border);

    if !snap.is_acc_on() {
        draw_text_centered(
            fb,
            Rect::new(150, 186, 500, 34),
            "ACC Off",
            TextStyle::bold(28.0, 0xF4F4F5),
        );
        draw_text_centered(
            fb,
            Rect::new(150, 238, 500, 24),
            "Turn ACC On or click Restart OS to start",
            TextStyle::regular(16.0, 0x8E8E93),
        );
        draw_text_centered(
            fb,
            Rect::new(150, 276, 500, 22),
            "Reverse camera remains active",
            TextStyle::regular(14.5, 0x71717A),
        );
    } else {
        draw_text_centered(
            fb,
            Rect::new(150, 182, 500, 34),
            "OS Stopped",
            TextStyle::bold(28.0, 0xF4F4F5),
        );
        let status_line = if exit_code == 0 {
            "Guest process exited cleanly".to_string()
        } else {
            format!("Guest process exited with code {exit_code}")
        };
        let status_color = if exit_code == 0 { 0xA1A1AA } else { 0xF87171 };
        draw_text_centered(
            fb,
            Rect::new(150, 234, 500, 24),
            &status_line,
            TextStyle::regular(16.5, status_color),
        );
        draw_text_centered(
            fb,
            Rect::new(150, 274, 500, 22),
            "Click Restart OS to relaunch",
            TextStyle::regular(15.0, 0x8E8E93),
        );
    }
}
