// SPDX-License-Identifier: GPL-3.0-or-later
//! Single-page ISO 15008 dashboard renderer (`800×480` `XRGB8888`).

use super::draw::{
    fill_circle_aa_i32, fill_rect, fill_rect_i32, fill_rounded_rect_i32, stroke_circle_aa_i32,
    stroke_rounded_rect_i32, RectI32,
};
use super::font::{draw_text_centered, draw_text_i32, draw_text_right_i32, TextStyle};
use super::state::{perceptual_volume_fill, ActiveGesture, DashboardState};
use super::{BL_BAR_Y, MUTED_SLATE_XRGB, SLIDER_H, SLIDER_W, SLIDER_X, VOL_BAR_Y};
use mzd_protocol::{MzdFlags, MzdStateShm, RadioBand, DISPLAY_SHM_WIDTH};

#[derive(Clone, Copy)]
struct DashPalette {
    card: u32,
    track: u32,
    border: u32,
    divider: u32,
    accent: u32,
    fg: u32,
    muted: u32,
    night: bool,
    rev: bool,
}

#[derive(Clone, Copy)]
struct RowSpan {
    left_x: i32,
    split_x: i32,
    right_x: i32,
}

impl RowSpan {
    const fn new(left_x: i32, split_x: i32, right_x: i32) -> Self {
        Self {
            left_x,
            split_x,
            right_x,
        }
    }
}

struct SliderSpec<'a> {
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

fn gear_label(gear: u8) -> &'static str {
    match gear {
        1 => "Park",
        2 => "Reverse",
        3 => "Neutral",
        4 => "Drive",
        5 => "Low",
        _ => "Unknown",
    }
}

fn draw_card(pixels: &mut [u32], rect: RectI32, pal: DashPalette) {
    fill_rounded_rect_i32(pixels, rect, 14.0, pal.card);
    stroke_rounded_rect_i32(pixels, rect, 14.0, 1.5, pal.border);
}

fn draw_kv_row(
    pixels: &mut [u32],
    span: RowSpan,
    y: i32,
    label: &str,
    value: &str,
    value_style: TextStyle,
    muted: u32,
) {
    draw_text_i32(
        pixels,
        span.left_x,
        y,
        span.split_x,
        label,
        TextStyle::regular(22.0, muted),
    );
    draw_text_right_i32(pixels, span.split_x, span.right_x, y, value, value_style);
}

fn draw_slider_row(pixels: &mut [u32], spec: SliderSpec<'_>, pal: DashPalette) {
    draw_text_i32(
        pixels,
        428,
        spec.label_y,
        spec.label_max_x,
        spec.label,
        TextStyle::regular(22.0, pal.fg),
    );
    draw_text_right_i32(
        pixels,
        spec.val_min_x,
        760,
        spec.label_y,
        spec.value,
        TextStyle::bold(22.0, spec.value_color),
    );

    let bar_rect = RectI32::new(SLIDER_X, spec.bar_y, SLIDER_W, SLIDER_H);
    fill_rounded_rect_i32(pixels, bar_rect, 12.0, pal.track);
    let fill_w = (spec.frac * SLIDER_W as f32).round() as i32;
    if fill_w > 0 {
        let fill_rect = RectI32::new(
            SLIDER_X,
            spec.bar_y,
            fill_w.clamp(SLIDER_H, SLIDER_W),
            SLIDER_H,
        );
        fill_rounded_rect_i32(pixels, fill_rect, 12.0, spec.fill_color);
    }
    let thumb_x =
        SLIDER_X as f32 + (spec.frac * SLIDER_W as f32).clamp(12.0, (SLIDER_W - 12) as f32);
    let thumb_y = spec.bar_y as f32 + SLIDER_H as f32 * 0.5;
    if spec.dragging {
        fill_circle_aa_i32(pixels, thumb_x, thumb_y, 17.5, spec.fill_color);
    }
    let thumb_r = if spec.dragging { 14.0 } else { 12.5 };
    fill_circle_aa_i32(pixels, thumb_x, thumb_y, thumb_r, 0xF8FAFC);
    stroke_circle_aa_i32(pixels, thumb_x, thumb_y, thumb_r, 1.5, spec.fill_color);
}

fn render_top_status_bar(
    pixels: &mut [u32],
    snap: &MzdStateShm,
    ui: &DashboardState,
    pal: DashPalette,
) {
    const W: usize = DISPLAY_SHM_WIDTH as usize;
    let bar = if pal.night { 0x0C1320 } else { 0x131E32 };
    fill_rect(pixels, 0, 0, W, 62, bar);
    fill_rect(pixels, 0, 62, W, 2, pal.border);

    draw_text_i32(
        pixels,
        20,
        20,
        212,
        "Hello CMU",
        TextStyle::bold(22.0, pal.fg),
    );

    let secs = ui.started.elapsed().as_secs();
    let clock = format!("{:02}:{:02}", (secs / 60) % 100, secs % 60);
    draw_text_i32(
        pixels,
        218,
        20,
        336,
        &clock,
        TextStyle::bold(22.0, pal.accent),
    );

    let batt = format!("{:.1} V", f32::from(snap.battery_mv) / 1000.0);
    draw_text_i32(
        pixels,
        348,
        20,
        480,
        &batt,
        TextStyle::regular(22.0, pal.fg),
    );

    let mode_rect = RectI32::new(494, 11, 134, 40);
    fill_rounded_rect_i32(
        pixels,
        mode_rect,
        10.0,
        if pal.night { 0x253352 } else { 0x1D4472 },
    );
    draw_text_centered(
        pixels,
        mode_rect,
        if pal.night { "Night" } else { "Day" },
        TextStyle::bold(22.0, pal.fg),
    );

    let rev_rect = RectI32::new(642, 11, 138, 40);
    fill_rounded_rect_i32(
        pixels,
        rev_rect,
        10.0,
        if pal.rev { 0xDC2626 } else { 0x166534 },
    );
    draw_text_centered(
        pixels,
        rev_rect,
        if pal.rev { "Reverse" } else { "Safe" },
        TextStyle::bold(22.0, pal.fg),
    );
}

fn render_tuner_card(
    pixels: &mut [u32],
    snap: &MzdStateShm,
    ui: &DashboardState,
    pal: DashPalette,
) {
    draw_card(pixels, RectI32::new(20, 76, 372, 300), pal);
    draw_text_i32(
        pixels,
        40,
        94,
        372,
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
        40,
        132,
        290,
        &freq_num,
        TextStyle::bold(50.0, pal.fg),
    );
    let unit_x = 40 + num_w.round() as i32 + 10;
    draw_text_i32(
        pixels,
        unit_x,
        132 + 50 - 24,
        372,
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
        40,
        204,
        372,
        &band_line,
        TextStyle::bold(22.0, pal.accent),
    );

    fill_rect_i32(pixels, RectI32::new(40, 246, 332, 1), pal.divider);

    draw_kv_row(
        pixels,
        RowSpan::new(40, 200, 372),
        262,
        "Reverse",
        if pal.rev { "Active" } else { "Off" },
        TextStyle::bold(22.0, if pal.rev { 0xF87171 } else { 0x6EE7B7 }),
        pal.muted,
    );
    draw_kv_row(
        pixels,
        RowSpan::new(40, 200, 372),
        300,
        "Gear",
        gear_label(snap.gear),
        TextStyle::regular(22.0, pal.fg),
        pal.muted,
    );
    let speed_str = format!("{:.1} km/h", snap.speed_kph());
    draw_kv_row(
        pixels,
        RowSpan::new(40, 180, 372),
        338,
        "Speed",
        &speed_str,
        TextStyle::regular(22.0, pal.fg),
        pal.muted,
    );
}

fn render_controls_card(
    pixels: &mut [u32],
    snap: &MzdStateShm,
    ui: &DashboardState,
    pal: DashPalette,
) {
    draw_card(pixels, RectI32::new(408, 76, 372, 300), pal);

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

    fill_rect_i32(pixels, RectI32::new(428, 246, 332, 1), pal.divider);

    let amp_val = if snap.has_flag(MzdFlags::BOSE_AMP) {
        "Bose (0–63)"
    } else {
        "Std (0–100)"
    };
    let state_val = format!("#{}", snap.seq);
    let frame_val = format!("#{}", ui.frame_count);
    let rhs = RowSpan::new(428, 540, 760);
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

pub(super) fn render_dashboard_pixels(
    pixels: &mut [u32],
    snap: &MzdStateShm,
    ui: &mut DashboardState,
) {
    let night = snap.is_night_mode();
    let rev = snap.is_reverse();

    // Semantic palette per `docs/mazda-ux-invariants.md` §§4-5:
    // - Dark obsidian ground with >= 0.62 Night / >= 0.72 Day off-axis TN-LVDS text contrast.
    // - Sapphire for interactive/focus states; Red reserved strictly for faults & Reverse interlock.
    // - Muted volume bar uses Quiescent Neutral Slate (0x94A3B8), never red.
    let bg = if night { 0x05080F } else { 0x0B1220 };
    let pal = DashPalette {
        card: if night { 0x0F1726 } else { 0x152238 },
        track: if night { 0x070B13 } else { 0x0A111F },
        border: if rev {
            0xDC2626
        } else if night {
            0x223854
        } else {
            0x2A476E
        },
        divider: if night { 0x1B2B42 } else { 0x223858 },
        accent: if night { 0x7DD3FC } else { 0x58A6FF },
        fg: 0xF3F6FA,
        muted: if night { 0xA6B8CE } else { 0xB8C8DC },
        night,
        rev,
    };

    ui.frame_count = ui.frame_count.wrapping_add(1);
    pixels.fill(bg);
    render_top_status_bar(pixels, snap, ui, pal);
    render_tuner_card(pixels, snap, ui, pal);
    render_controls_card(pixels, snap, ui, pal);

    // Bottom Input Activity Banner (x = 20..780, y = 394..460, 14 px rounded card)
    draw_card(pixels, RectI32::new(20, 394, 760, 66), pal);
    draw_text_i32(
        pixels,
        40,
        416,
        130,
        "Input",
        TextStyle::bold(22.0, pal.muted),
    );
    draw_text_i32(
        pixels,
        134,
        416,
        760,
        &ui.last_input,
        TextStyle::regular(22.0, pal.fg),
    );
}
