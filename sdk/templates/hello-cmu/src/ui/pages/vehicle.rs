// SPDX-License-Identifier: GPL-3.0-or-later
//! Page 1: Vehicle Telemetry (speed/powertrain + center-zero steering gauge and chassis).

use super::{draw_card, draw_kv_row, gear_label, DashPalette, RowSpan};
use crate::ui::draw::{fill_circle_aa_i32, fill_rect_i32, fill_rounded_rect_i32, RectI32};
use crate::ui::font::{draw_text_centered_i32, draw_text_i32, draw_text_right_i32, TextStyle};
use mzd_protocol::{CameraSignalState, MzdFlags, MzdStateShm};

fn render_page_vehicle_powertrain(
    pixels: &mut [u32],
    ox: i32,
    snap: &MzdStateShm,
    pal: DashPalette,
) {
    draw_card(pixels, RectI32::new(ox + 20, 76, 372, 300), pal);
    draw_text_i32(
        pixels,
        ox + 40,
        94,
        ox + 372,
        "Vehicle Telemetry",
        TextStyle::regular(22.0, pal.muted),
    );

    let speed_num = format!("{:.1}", snap.speed_kph());
    let num_w = draw_text_i32(
        pixels,
        ox + 40,
        132,
        ox + 280,
        &speed_num,
        TextStyle::bold(50.0, pal.fg),
    );
    draw_text_i32(
        pixels,
        ox + 40 + num_w.round() as i32 + 10,
        132 + 50 - 24,
        ox + 372,
        "km/h",
        TextStyle::regular(24.0, pal.muted),
    );

    let gear_str = gear_label(snap.gear);
    let mode_line = format!(
        "{gear_str} · {}",
        if snap.is_acc_on() {
            "ACC On"
        } else {
            "Standby"
        }
    );
    draw_text_i32(
        pixels,
        ox + 40,
        204,
        ox + 372,
        &mode_line,
        TextStyle::bold(22.0, if snap.is_acc_on() { 0x6EE7B7 } else { 0xF59E0B }),
    );
    fill_rect_i32(pixels, RectI32::new(ox + 40, 246, 332, 1), pal.divider);

    let lhs = RowSpan::new(ox + 40, ox + 210, ox + 372);
    draw_kv_row(
        pixels,
        lhs,
        262,
        "Gear",
        gear_str,
        TextStyle::bold(22.0, pal.fg),
        pal.muted,
    );
    draw_kv_row(
        pixels,
        lhs,
        300,
        "Ignition",
        if snap.is_acc_on() { "Run" } else { "Off" },
        TextStyle::regular(22.0, pal.fg),
        pal.muted,
    );
    draw_kv_row(
        pixels,
        lhs,
        338,
        "Parking",
        if snap.has_flag(MzdFlags::PARKING_BRAKE) {
            "Engaged"
        } else {
            "Released"
        },
        TextStyle::regular(22.0, pal.fg),
        pal.muted,
    );
}

pub(super) fn render_page_vehicle(
    pixels: &mut [u32],
    ox: i32,
    snap: &MzdStateShm,
    pal: DashPalette,
) {
    render_page_vehicle_powertrain(pixels, ox, snap, pal);

    // Right Card: Live Center-Zero Steering Gauge & Chassis (x = 408..780, y = 76..376)
    draw_card(pixels, RectI32::new(ox + 408, 76, 372, 300), pal);

    let steer_deg = (f32::from(snap.steering_deg_x10) * 0.1)
        .round()
        .clamp(-45.0, 45.0) as i32;
    let steer_txt = if steer_deg == 0 {
        "0°".to_string()
    } else {
        format!("{steer_deg:+}°")
    };
    draw_text_i32(
        pixels,
        ox + 428,
        94,
        ox + 600,
        "Steering",
        TextStyle::regular(22.0, pal.fg),
    );
    draw_text_right_i32(
        pixels,
        ox + 600,
        ox + 760,
        94,
        &steer_txt,
        TextStyle::bold(22.0, if steer_deg == 0 { pal.fg } else { pal.accent }),
    );

    // Center-zero steering angle gauge (x = 428..760, y = 132..156)
    fill_rounded_rect_i32(
        pixels,
        RectI32::new(ox + 428, 132, 332, 24),
        12.0,
        pal.track,
    );
    let mid_x = ox + 428 + 166;
    let steer_norm = (f32::from(snap.steering_deg_x10) / 450.0).clamp(-1.0, 1.0);
    let bar_dx = (steer_norm * 154.0).round() as i32;
    if bar_dx > 0 {
        fill_rounded_rect_i32(
            pixels,
            RectI32::new(mid_x, 132, bar_dx.max(12), 24),
            10.0,
            pal.accent,
        );
    } else if bar_dx < 0 {
        let w = (-bar_dx).max(12);
        fill_rounded_rect_i32(
            pixels,
            RectI32::new(mid_x - w, 132, w, 24),
            10.0,
            pal.accent,
        );
    }
    fill_rect_i32(pixels, RectI32::new(mid_x - 1, 128, 3, 32), pal.muted);
    fill_circle_aa_i32(pixels, (mid_x + bar_dx) as f32, 144.0, 12.0, 0xF8FAFC);

    draw_text_i32(
        pixels,
        ox + 428,
        168,
        ox + 510,
        "-45°",
        TextStyle::regular(22.0, pal.muted),
    );
    draw_text_centered_i32(
        pixels,
        RectI32::new(ox + 550, 168, 88, 24),
        "0°",
        TextStyle::regular(22.0, pal.muted),
    );
    draw_text_right_i32(
        pixels,
        ox + 670,
        ox + 760,
        168,
        "+45°",
        TextStyle::regular(22.0, pal.muted),
    );
    fill_rect_i32(pixels, RectI32::new(ox + 428, 212, 332, 1), pal.divider);

    let batt_str = format!("{:.1} V", f32::from(snap.battery_mv) / 1000.0);
    let cam_str = match CameraSignalState::from(snap.camera_sig_state) {
        CameraSignalState::Locked => "Locked",
        CameraSignalState::NoSignal => "No Signal",
        _ => "Auto",
    };
    let illum_str = format!(
        "{} · {}%",
        if pal.night { "Night" } else { "Day" },
        snap.backlight_pct
    );
    draw_kv_row(
        pixels,
        RowSpan::new(ox + 428, ox + 570, ox + 760),
        230,
        "Battery",
        &batt_str,
        TextStyle::regular(22.0, pal.fg),
        pal.muted,
    );
    draw_kv_row(
        pixels,
        RowSpan::new(ox + 428, ox + 570, ox + 760),
        274,
        "Camera",
        cam_str,
        TextStyle::regular(22.0, pal.fg),
        pal.muted,
    );
    draw_kv_row(
        pixels,
        RowSpan::new(ox + 428, ox + 560, ox + 760),
        318,
        "Display",
        &illum_str,
        TextStyle::regular(22.0, pal.fg),
        pal.muted,
    );
}
