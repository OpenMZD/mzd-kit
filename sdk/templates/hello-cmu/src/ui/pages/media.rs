// SPDX-License-Identifier: GPL-3.0-or-later
//! Page 0: Tuner status and direct touch-draggable audio volume / display backlight controls.

use super::{draw_card, draw_kv_row, gear_label, DashPalette, RowSpan};
use crate::ui::draw::{
    fill_circle_aa_i32, fill_rect_i32, fill_rounded_rect_i32, stroke_circle_aa_i32, RectI32,
};
use crate::ui::font::{draw_text_i32, draw_text_right_i32, TextStyle};
use crate::ui::state::{perceptual_volume_fill, ActiveGesture, DashboardState};
use crate::ui::{BL_BAR_Y, MUTED_SLATE_XRGB, SLIDER_H, SLIDER_W, SLIDER_X, VOL_BAR_Y};
use mzd_protocol::{MzdFlags, MzdStateShm, RadioBand};

struct SliderSpec<'a> {
    ox: i32,
    label_y: i32,
    bar_y: i32,
    label_max_x: i32,
    val_min_x: i32,
    label: &'a str,
    value: &'a str,
    value_color: u32,
    frac: f32,
    fill_color: u32,
    dragging: bool,
}

fn draw_slider_row(pixels: &mut [u32], spec: SliderSpec<'_>, pal: DashPalette) {
    let ox = spec.ox;
    draw_text_i32(
        pixels,
        ox + 428,
        spec.label_y,
        ox + spec.label_max_x,
        spec.label,
        TextStyle::regular(22.0, pal.fg),
    );
    draw_text_right_i32(
        pixels,
        ox + spec.val_min_x,
        ox + 760,
        spec.label_y,
        spec.value,
        TextStyle::bold(22.0, spec.value_color),
    );

    let bar_rect = RectI32::new(ox + SLIDER_X, spec.bar_y, SLIDER_W, SLIDER_H);
    fill_rounded_rect_i32(pixels, bar_rect, 12.0, pal.track);
    let fill_w = (spec.frac * SLIDER_W as f32).round() as i32;
    if fill_w > 0 {
        let fill_rect = RectI32::new(
            ox + SLIDER_X,
            spec.bar_y,
            fill_w.clamp(SLIDER_H, SLIDER_W),
            SLIDER_H,
        );
        fill_rounded_rect_i32(pixels, fill_rect, 12.0, spec.fill_color);
    }
    let thumb_x =
        (ox + SLIDER_X) as f32 + (spec.frac * SLIDER_W as f32).clamp(12.0, (SLIDER_W - 12) as f32);
    let thumb_y = spec.bar_y as f32 + SLIDER_H as f32 * 0.5;
    if spec.dragging {
        fill_circle_aa_i32(pixels, thumb_x, thumb_y, 17.5, spec.fill_color);
    }
    let thumb_r = if spec.dragging { 14.0 } else { 12.5 };
    fill_circle_aa_i32(pixels, thumb_x, thumb_y, thumb_r, 0xF8FAFC);
    stroke_circle_aa_i32(pixels, thumb_x, thumb_y, thumb_r, 1.5, spec.fill_color);
}

fn render_page_media_tuner_card(
    pixels: &mut [u32],
    ox: i32,
    snap: &MzdStateShm,
    ui: &DashboardState,
    pal: DashPalette,
) {
    draw_card(pixels, RectI32::new(ox + 20, 76, 372, 300), pal);
    draw_text_i32(
        pixels,
        ox + 40,
        94,
        ox + 372,
        "Tuner",
        TextStyle::regular(22.0, pal.muted),
    );

    let (freq_num, freq_unit) = match ui.band {
        RadioBand::Fm => (
            format!("{}.{}", ui.freq_khz / 1000, (ui.freq_khz % 1000) / 100),
            "MHz",
        ),
        RadioBand::Am => (format!("{}", ui.freq_khz), "kHz"),
    };
    let num_w = draw_text_i32(
        pixels,
        ox + 40,
        132,
        ox + 290,
        &freq_num,
        TextStyle::bold(50.0, pal.fg),
    );
    let unit_x = ox + 40 + num_w.round() as i32 + 10;
    draw_text_i32(
        pixels,
        unit_x,
        132 + 50 - 24,
        ox + 372,
        freq_unit,
        TextStyle::regular(24.0, pal.muted),
    );

    let band_name = match ui.band {
        RadioBand::Fm => "FM Stereo",
        RadioBand::Am => "AM Mono",
    };
    let band_line = if ui.station.is_empty() {
        band_name.to_string()
    } else {
        format!("{band_name} · {}", ui.station)
    };
    draw_text_i32(
        pixels,
        ox + 40,
        204,
        ox + 372,
        &band_line,
        TextStyle::bold(22.0, pal.accent),
    );

    fill_rect_i32(pixels, RectI32::new(ox + 40, 246, 332, 1), pal.divider);

    draw_kv_row(
        pixels,
        RowSpan::new(ox + 40, ox + 200, ox + 372),
        262,
        "Reverse",
        if pal.rev { "Active" } else { "Off" },
        TextStyle::bold(22.0, if pal.rev { 0xF87171 } else { 0x6EE7B7 }),
        pal.muted,
    );
    draw_kv_row(
        pixels,
        RowSpan::new(ox + 40, ox + 200, ox + 372),
        300,
        "Gear",
        gear_label(snap.gear),
        TextStyle::regular(22.0, pal.fg),
        pal.muted,
    );
    let speed_str = format!("{:.1} km/h", snap.speed_kph());
    draw_kv_row(
        pixels,
        RowSpan::new(ox + 40, ox + 180, ox + 372),
        338,
        "Speed",
        &speed_str,
        TextStyle::regular(22.0, pal.fg),
        pal.muted,
    );
}

pub(super) fn render_page_media(
    pixels: &mut [u32],
    ox: i32,
    snap: &MzdStateShm,
    ui: &DashboardState,
    pal: DashPalette,
) {
    render_page_media_tuner_card(pixels, ox, snap, ui, pal);

    // Right Card: Touch-Draggable Audio Volume & Display Backlight (x = 408..780, y = 76..376)
    draw_card(pixels, RectI32::new(ox + 408, 76, 372, 300), pal);

    let is_muted = snap.has_flag(MzdFlags::MUTED);
    let shown_vol = ui.vol_drag_level.unwrap_or(snap.volume);
    let vol_val = if is_muted {
        format!("Muted ({shown_vol})")
    } else {
        format!("{shown_vol}/{}", snap.max_volume)
    };
    let vol_frac = ui
        .vol_drag_frac
        .unwrap_or_else(|| perceptual_volume_fill(snap.volume, snap.max_volume))
        .clamp(0.0, 1.0);
    let vol_fill_col = if is_muted {
        MUTED_SLATE_XRGB
    } else {
        pal.accent
    };
    draw_slider_row(
        pixels,
        SliderSpec {
            ox,
            label_y: 94,
            bar_y: VOL_BAR_Y,
            label_max_x: 560,
            val_min_x: 540,
            label: "Volume",
            value: &vol_val,
            value_color: if is_muted { MUTED_SLATE_XRGB } else { pal.fg },
            frac: vol_frac,
            fill_color: vol_fill_col,
            dragging: ui.gesture == ActiveGesture::VolumeSlider,
        },
        pal,
    );

    let shown_bl = ui.bl_drag_pct.unwrap_or(snap.backlight_pct);
    let bl_val = format!("{shown_bl}%");
    let bl_frac = ui
        .bl_drag_frac
        .unwrap_or_else(|| f32::from(snap.backlight_pct.min(100)) / 100.0)
        .clamp(0.0, 1.0);
    draw_slider_row(
        pixels,
        SliderSpec {
            ox,
            label_y: 172,
            bar_y: BL_BAR_Y,
            label_max_x: 620,
            val_min_x: 620,
            label: "Backlight",
            value: &bl_val,
            value_color: pal.fg,
            frac: bl_frac,
            fill_color: 0xF59E0B,
            dragging: ui.gesture == ActiveGesture::BacklightSlider,
        },
        pal,
    );

    fill_rect_i32(pixels, RectI32::new(ox + 428, 246, 332, 1), pal.divider);

    let amp_val = if snap.has_flag(MzdFlags::BOSE_AMP) {
        "Bose (0–63)"
    } else {
        "Std (0–100)"
    };
    let state_val = format!("#{}", snap.seq);
    let frame_val = format!("#{}", ui.frame_count);
    let rhs = RowSpan::new(ox + 428, ox + 540, ox + 760);
    draw_kv_row(
        pixels,
        rhs,
        262,
        "Amp",
        amp_val,
        TextStyle::regular(22.0, pal.fg),
        pal.muted,
    );
    draw_kv_row(
        pixels,
        rhs,
        300,
        "State",
        &state_val,
        TextStyle::regular(22.0, pal.fg),
        pal.muted,
    );
    draw_kv_row(
        pixels,
        rhs,
        338,
        "Frame",
        &frame_val,
        TextStyle::regular(22.0, pal.fg),
        pal.muted,
    );
}
