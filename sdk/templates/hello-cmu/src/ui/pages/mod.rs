// SPDX-License-Identifier: GPL-3.0-or-later
//! 3-page ISO 15008 dashboard shell (top status bar, carousel paging, shared card/row helpers).

mod media;
mod sound_stage;
mod vehicle;

use super::draw::{fill_rect, fill_rounded_rect_i32, lerp_xrgb, stroke_rounded_rect_i32, RectI32};
use super::font::{
    draw_text_centered, draw_text_clipped, draw_text_i32, draw_text_right_i32, TextStyle,
};
use super::state::DashboardState;
use super::CAROUSEL_PAGES;
use mzd_protocol::{MzdStateShm, DISPLAY_SHM_WIDTH};

#[derive(Clone, Copy)]
pub(super) struct DashPalette {
    pub(super) card: u32,
    pub(super) track: u32,
    pub(super) border: u32,
    pub(super) divider: u32,
    pub(super) accent: u32,
    pub(super) fg: u32,
    pub(super) muted: u32,
    pub(super) night: bool,
    pub(super) rev: bool,
}

#[derive(Clone, Copy)]
pub(super) struct RowSpan {
    pub(super) left_x: i32,
    pub(super) split_x: i32,
    pub(super) right_x: i32,
}

impl RowSpan {
    pub(super) const fn new(left_x: i32, split_x: i32, right_x: i32) -> Self {
        Self {
            left_x,
            split_x,
            right_x,
        }
    }
}

pub(super) fn gear_label(gear: u8) -> &'static str {
    match gear {
        1 => "Park",
        2 => "Reverse",
        3 => "Neutral",
        4 => "Drive",
        5 => "Low",
        _ => "Unknown",
    }
}

pub(super) fn draw_card(pixels: &mut [u32], rect: RectI32, pal: DashPalette) {
    fill_rounded_rect_i32(pixels, rect, 14.0, pal.card);
    stroke_rounded_rect_i32(pixels, rect, 14.0, 1.5, pal.border);
}

pub(super) fn draw_kv_row(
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

    draw_text_clipped(
        pixels,
        20,
        20,
        212,
        "Hello CMU",
        TextStyle::bold(22.0, pal.fg),
    );

    let secs = ui.started.elapsed().as_secs();
    let clock = format!("{:02}:{:02}", (secs / 60) % 100, secs % 60);
    draw_text_clipped(
        pixels,
        218,
        20,
        336,
        &clock,
        TextStyle::bold(22.0, pal.accent),
    );

    let batt = format!("{:.1} V", f32::from(snap.battery_mv) / 1000.0);
    draw_text_clipped(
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

pub(super) fn render_dashboard_pixels(
    pixels: &mut [u32],
    snap: &MzdStateShm,
    ui: &mut DashboardState,
) {
    const W: usize = DISPLAY_SHM_WIDTH as usize;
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

    // Horizontal 3-page swipeable carousel (only draws pages intersecting 0..800 px).
    let scroll_px = (ui.carousel_pos * W as f32).round() as i32;
    let ox0 = -scroll_px;
    if ox0 + W as i32 > 0 && ox0 < W as i32 {
        media::render_page_media(pixels, ox0, snap, ui, pal);
    }
    let ox1 = W as i32 - scroll_px;
    if ox1 + W as i32 > 0 && ox1 < W as i32 {
        vehicle::render_page_vehicle(pixels, ox1, snap, pal);
    }
    let ox2 = (W as i32) * 2 - scroll_px;
    if ox2 + W as i32 > 0 && ox2 < W as i32 {
        sound_stage::render_page_sound_stage(pixels, ox2, snap, ui, pal);
    }

    // Smoothly interpolated 3-page indicator dots/pills (y = 385..393)
    let mut dot_widths = [0i32; CAROUSEL_PAGES];
    let mut dot_weights = [0.0f32; CAROUSEL_PAGES];
    let mut total_dots_w = 0i32;
    let gap = 10i32;
    for p in 0..CAROUSEL_PAGES {
        let weight = (1.0 - (ui.carousel_pos - p as f32).abs()).clamp(0.0, 1.0);
        dot_weights[p] = weight;
        dot_widths[p] = (8.0 + weight * 22.0).round() as i32;
        total_dots_w += dot_widths[p];
    }
    total_dots_w += gap * (CAROUSEL_PAGES as i32 - 1);
    let mut dot_x = (W as i32 - total_dots_w) / 2;
    let dot_inactive = if night { 0x263A54 } else { 0x334E73 };
    for p in 0..CAROUSEL_PAGES {
        let col = lerp_xrgb(dot_inactive, pal.accent, dot_weights[p]);
        fill_rounded_rect_i32(pixels, RectI32::new(dot_x, 385, dot_widths[p], 8), 4.0, col);
        dot_x += dot_widths[p] + gap;
    }

    // Bottom Input Activity Banner (x = 20..780, y = 402..466, 14 px rounded card)
    draw_card(pixels, RectI32::new(20, 402, 760, 64), pal);
    draw_text_clipped(
        pixels,
        40,
        423,
        130,
        "Input",
        TextStyle::bold(22.0, pal.muted),
    );
    draw_text_clipped(
        pixels,
        134,
        423,
        760,
        &ui.last_input,
        TextStyle::regular(22.0, pal.fg),
    );
}
