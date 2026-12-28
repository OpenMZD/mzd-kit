// SPDX-License-Identifier: GPL-3.0-or-later
//! Page 2: Interactive 2D Sound Stage balance/fader XY pad and spring-center action.

use super::{draw_card, draw_kv_row, DashPalette, RowSpan};
use crate::ui::draw::{
    fill_circle_aa_i32, fill_rect_i32, fill_rounded_rect_i32, stroke_circle_aa_i32,
    stroke_rounded_rect_i32, RectI32,
};
use crate::ui::font::{draw_text_centered_i32, draw_text_i32, draw_text_right_i32, TextStyle};
use crate::ui::state::{format_stage_axis, ActiveGesture, DashboardState};
use crate::ui::{
    STAGE_CENTER_BTN_H, STAGE_CENTER_BTN_W, STAGE_CENTER_BTN_X, STAGE_CENTER_BTN_Y, STAGE_PAD_H,
    STAGE_PAD_W, STAGE_PAD_X, STAGE_PAD_Y,
};
use mzd_protocol::{MzdFlags, MzdStateShm};

fn render_stage_pad_card(pixels: &mut [u32], ox: i32, ui: &DashboardState, pal: DashPalette) {
    draw_card(pixels, RectI32::new(ox + 20, 76, 444, 300), pal);

    let pad_x = ox + STAGE_PAD_X;
    let pad_y = STAGE_PAD_Y;
    let pad_rect = RectI32::new(pad_x, pad_y, STAGE_PAD_W, STAGE_PAD_H);
    fill_rounded_rect_i32(pixels, pad_rect, 12.0, pal.track);
    stroke_rounded_rect_i32(
        pixels,
        pad_rect,
        12.0,
        1.5,
        if ui.gesture == ActiveGesture::StagePad {
            pal.accent
        } else {
            pal.divider
        },
    );

    let cx = (pad_x + STAGE_PAD_W / 2) as f32;
    let cy = (pad_y + STAGE_PAD_H / 2) as f32;
    fill_rect_i32(
        pixels,
        RectI32::new(pad_x + 16, pad_y + STAGE_PAD_H / 2, STAGE_PAD_W - 32, 1),
        pal.divider,
    );
    fill_rect_i32(
        pixels,
        RectI32::new(pad_x + STAGE_PAD_W / 2, pad_y + 16, 1, STAGE_PAD_H - 32),
        pal.divider,
    );
    stroke_circle_aa_i32(pixels, cx, cy, 46.0, 1.5, pal.divider);
    stroke_circle_aa_i32(pixels, cx, cy, 92.0, 1.5, pal.divider);

    draw_text_centered_i32(
        pixels,
        RectI32::new(pad_x + STAGE_PAD_W / 2 - 20, pad_y + 6, 40, 24),
        "F",
        TextStyle::bold(22.0, pal.muted),
    );
    draw_text_centered_i32(
        pixels,
        RectI32::new(
            pad_x + STAGE_PAD_W / 2 - 20,
            pad_y + STAGE_PAD_H - 30,
            40,
            24,
        ),
        "R",
        TextStyle::bold(22.0, pal.muted),
    );
    draw_text_i32(
        pixels,
        pad_x + 12,
        pad_y + STAGE_PAD_H / 2 - 11,
        pad_x + 48,
        "L",
        TextStyle::bold(22.0, pal.muted),
    );
    draw_text_right_i32(
        pixels,
        pad_x + STAGE_PAD_W - 48,
        pad_x + STAGE_PAD_W - 12,
        pad_y + STAGE_PAD_H / 2 - 11,
        "R",
        TextStyle::bold(22.0, pal.muted),
    );

    let puck_x = cx + ui.stage_x.clamp(-1.0, 1.0) * 164.0;
    let puck_y = cy + ui.stage_y.clamp(-1.0, 1.0) * 94.0;
    let pad_drag = ui.gesture == ActiveGesture::StagePad;
    if pad_drag {
        stroke_circle_aa_i32(pixels, puck_x, puck_y, 26.0, 2.0, pal.accent);
    }
    fill_circle_aa_i32(
        pixels,
        puck_x,
        puck_y,
        if pad_drag { 20.0 } else { 17.5 },
        pal.accent,
    );
    fill_circle_aa_i32(pixels, puck_x, puck_y, 6.5, 0xF8FAFC);
}

pub(super) fn render_page_sound_stage(
    pixels: &mut [u32],
    ox: i32,
    snap: &MzdStateShm,
    ui: &DashboardState,
    pal: DashPalette,
) {
    render_stage_pad_card(pixels, ox, ui, pal);

    // Right Card: Live Balance/Fader Readout & Spring-Center Action (x = 480..780, y = 76..376)
    draw_card(pixels, RectI32::new(ox + 480, 76, 300, 300), pal);
    draw_text_i32(
        pixels,
        ox + 504,
        94,
        ox + 756,
        "Sound Stage",
        TextStyle::bold(22.0, pal.fg),
    );
    fill_rect_i32(pixels, RectI32::new(ox + 504, 130, 252, 1), pal.divider);

    let bal_str = format_stage_axis(ui.stage_x, 'L', 'R');
    let fad_str = format_stage_axis(-ui.stage_y, 'R', 'F');
    let amp_str = if snap.has_flag(MzdFlags::BOSE_AMP) {
        "Bose"
    } else {
        "Standard"
    };
    let rhs = RowSpan::new(ox + 504, ox + 630, ox + 756);
    draw_kv_row(
        pixels,
        rhs,
        148,
        "Balance",
        &bal_str,
        TextStyle::bold(22.0, pal.fg),
        pal.muted,
    );
    draw_kv_row(
        pixels,
        rhs,
        192,
        "Fader",
        &fad_str,
        TextStyle::bold(22.0, pal.fg),
        pal.muted,
    );
    draw_kv_row(
        pixels,
        rhs,
        236,
        "System",
        amp_str,
        TextStyle::regular(22.0, pal.fg),
        pal.muted,
    );

    let centered = ui.stage_x.abs() < 0.02 && ui.stage_y.abs() < 0.02;
    let btn_bg = if centered {
        if pal.night {
            0x1A2638
        } else {
            0x1F324D
        }
    } else {
        0x1D4ED8
    };
    let btn_rect = RectI32::new(
        ox + STAGE_CENTER_BTN_X,
        STAGE_CENTER_BTN_Y,
        STAGE_CENTER_BTN_W,
        STAGE_CENTER_BTN_H,
    );
    fill_rounded_rect_i32(pixels, btn_rect, 12.0, btn_bg);
    draw_text_centered_i32(
        pixels,
        btn_rect,
        "Center Stage",
        TextStyle::bold(22.0, if centered { pal.muted } else { pal.fg }),
    );
}
