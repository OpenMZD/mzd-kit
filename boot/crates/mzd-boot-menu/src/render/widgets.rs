// SPDX-License-Identifier: GPL-3.0-or-later
//! Shared monochrome chrome widgets: header, footer, selectable rows, inline version labels, notices.

#![forbid(unsafe_code)]

use super::canvas::{wrap_lines, Canvas, Rect};
use super::{
    COL_AMBER, COL_BG, COL_BORDER, COL_DANGER_BG, COL_DANGER_TEXT, COL_DANGER_VER_FOCUS,
    COL_DISABLED, COL_FG, COL_MUTED, COL_STAR_IDLE, COL_VER, COL_WHITE, FOOTER_Y, HEADER_H,
    INLINE_VER_GAP, PAD_X, ROW_TEXT_PAD, ROW_W, SCREEN_H, SCREEN_W,
};
use crate::font_inter::{
    FontStrike, INTER_BOLD_24, INTER_BOLD_26, INTER_REG_22, INTER_REG_24, INTER_REG_26,
};

const FOOTER_TEXT: &str = "Rotate  \u{00b7}  OK  \u{00b7}  Back";
const FOOTER_FAV_LEFT: &str = "Rotate  \u{00b7}  OK  \u{00b7}  ";
const FOOTER_FAV_RIGHT: &str = " Default  \u{00b7}  Back";

#[derive(Clone, Copy)]
pub(super) struct InlineOsLabel<'a> {
    pub(super) font: &'static FontStrike,
    pub(super) primary_col: u32,
    pub(super) ver_col: u32,
    pub(super) head: &'a str,
    pub(super) version: Option<&'a str>,
    pub(super) suffix: Option<&'a str>,
}

#[derive(Clone, Copy)]
pub(super) struct OsTransitionLabel<'a> {
    pub(super) font: &'static FontStrike,
    pub(super) primary_col: u32,
    pub(super) ver_col: u32,
    pub(super) head: &'a str,
    pub(super) left: &'a str,
    pub(super) right: &'a str,
}

#[derive(Clone, Copy)]
pub(super) enum RowKind {
    Normal,
    Subtle,
    Danger,
    Disabled,
}

#[derive(Clone, Copy)]
pub(super) enum RowDensity {
    Regular, // h=68, 26px, star=28
    Compact, // h=58, 24px, star=26
    Dense,   // h=52, 24px, star=26
}

impl RowDensity {
    pub(super) const fn height(self) -> i32 {
        match self {
            Self::Regular => 68,
            Self::Compact => 58,
            Self::Dense => 52,
        }
    }

    const fn star_size(self) -> i32 {
        match self {
            Self::Regular => 28,
            Self::Compact | Self::Dense => 26,
        }
    }

    const fn font(self, focused: bool) -> &'static FontStrike {
        match (self, focused) {
            (Self::Regular, false) => &INTER_REG_26,
            (Self::Regular, true) => &INTER_BOLD_26,
            (Self::Compact | Self::Dense, false) => &INTER_REG_24,
            (Self::Compact | Self::Dense, true) => &INTER_BOLD_24,
        }
    }
}

#[derive(Clone, Copy)]
pub(super) struct RowSpec<'a> {
    pub(super) x: i32,
    pub(super) y: i32,
    pub(super) w: i32,
    pub(super) density: RowDensity,
    pub(super) kind: RowKind,
    pub(super) focused: bool,
    pub(super) starred: bool,
    pub(super) label: &'a str,
    pub(super) version: Option<&'a str>,
}

fn fit_os_inline_parts(
    label: InlineOsLabel<'_>,
    max_w: i32,
) -> (String, Option<String>, Option<String>) {
    let ver = label.version.map(str::trim).filter(|s| !s.is_empty());
    let suf = label.suffix.map(str::trim).filter(|s| !s.is_empty());
    let suf_reserve = suf
        .map(|s| INLINE_VER_GAP + Canvas::measure_text(label.font, s))
        .unwrap_or(0);
    let ver_fit = ver.map(|v| {
        let ver_budget = (max_w - suf_reserve - 60).max(40);
        Canvas::fit_text(&INTER_REG_22, v, ver_budget)
    });
    let ver_reserve = ver_fit
        .as_deref()
        .map(|v| INLINE_VER_GAP + Canvas::measure_text(&INTER_REG_22, v))
        .unwrap_or(0);
    let head_budget = (max_w - ver_reserve - suf_reserve).max(40);
    let head_fit = Canvas::fit_text(label.font, label.head, head_budget);
    (head_fit, ver_fit, suf.map(ToString::to_string))
}

fn measure_os_inline_parts(
    primary_font: &FontStrike,
    head: &str,
    version: Option<&str>,
    suffix: Option<&str>,
) -> i32 {
    let mut w = Canvas::measure_text(primary_font, head);
    if let Some(v) = version {
        w += INLINE_VER_GAP + Canvas::measure_text(&INTER_REG_22, v);
    }
    if let Some(s) = suffix {
        w += INLINE_VER_GAP + Canvas::measure_text(primary_font, s);
    }
    w
}

fn draw_os_inline_baseline(c: &mut Canvas, x: i32, baseline_y: i32, label: InlineOsLabel<'_>) {
    let mut pen_x = x;
    c.draw_text_baseline(label.font, pen_x, baseline_y, label.primary_col, label.head);
    pen_x += Canvas::measure_text(label.font, label.head);
    if let Some(v) = label.version {
        pen_x += INLINE_VER_GAP;
        c.draw_text_baseline(&INTER_REG_22, pen_x, baseline_y, label.ver_col, v);
        pen_x += Canvas::measure_text(&INTER_REG_22, v);
    }
    if let Some(s) = label.suffix {
        pen_x += INLINE_VER_GAP;
        c.draw_text_baseline(label.font, pen_x, baseline_y, label.primary_col, s);
    }
}

pub(super) fn draw_os_inline_vcenter(c: &mut Canvas, rect: Rect, label: InlineOsLabel<'_>) {
    let (head_fit, ver_fit, suf_fit) = fit_os_inline_parts(label, rect.w);
    let cap_h = ((i32::from(label.font.px) * 73) + 50) / 100;
    let baseline = rect.y + (rect.h + cap_h) / 2;
    draw_os_inline_baseline(
        c,
        rect.x,
        baseline,
        InlineOsLabel {
            head: &head_fit,
            version: ver_fit.as_deref(),
            suffix: suf_fit.as_deref(),
            ..label
        },
    );
}

pub(super) fn draw_os_inline_center(c: &mut Canvas, rect: Rect, label: InlineOsLabel<'_>) {
    let (head_fit, ver_fit, suf_fit) = fit_os_inline_parts(label, (rect.w - 16).max(60));
    let tw = measure_os_inline_parts(
        label.font,
        &head_fit,
        ver_fit.as_deref(),
        suf_fit.as_deref(),
    );
    let tx = rect.x + (rect.w - tw) / 2;
    let cap_h = ((i32::from(label.font.px) * 73) + 50) / 100;
    let baseline = rect.y + (rect.h + cap_h) / 2;
    draw_os_inline_baseline(
        c,
        tx,
        baseline,
        InlineOsLabel {
            head: &head_fit,
            version: ver_fit.as_deref(),
            suffix: suf_fit.as_deref(),
            ..label
        },
    );
}

pub(super) fn draw_os_transition_center(c: &mut Canvas, rect: Rect, label: OsTransitionLabel<'_>) {
    let max_w = (rect.w - 2 * PAD_X).max(160);
    let left_fit = Canvas::fit_text(&INTER_REG_22, label.left, 160);
    let right_fit = Canvas::fit_text(&INTER_REG_22, label.right, 160);
    let arrow_gap = 8;
    let arrow_w = 16;
    let left_w = Canvas::measure_text(&INTER_REG_22, &left_fit);
    let right_w = Canvas::measure_text(&INTER_REG_22, &right_fit);
    let trans_w = left_w + arrow_gap + arrow_w + arrow_gap + right_w;
    let head_budget = (max_w - INLINE_VER_GAP - trans_w).max(80);
    let head_fit = Canvas::fit_text(label.font, label.head, head_budget);
    let head_w = Canvas::measure_text(label.font, &head_fit);
    let total_w = head_w + INLINE_VER_GAP + trans_w;
    let cap_h = ((i32::from(label.font.px) * 73) + 50) / 100;
    let baseline = rect.y + (rect.h + cap_h) / 2;
    let mut pen_x = rect.x + (rect.w - total_w) / 2;
    c.draw_text_baseline(label.font, pen_x, baseline, label.primary_col, &head_fit);
    pen_x += head_w + INLINE_VER_GAP;
    c.draw_text_baseline(&INTER_REG_22, pen_x, baseline, label.ver_col, &left_fit);
    pen_x += left_w + arrow_gap;
    pen_x += c.draw_right_arrow(pen_x, baseline, label.ver_col) + arrow_gap;
    c.draw_text_baseline(&INTER_REG_22, pen_x, baseline, label.ver_col, &right_fit);
}

pub(super) fn draw_header(c: &mut Canvas, version: &str) {
    c.draw_text_vcenter(&INTER_REG_22, PAD_X, 0, HEADER_H - 1, COL_MUTED, "mzd-boot");
    let vw = Canvas::measure_text(&INTER_REG_22, version);
    c.draw_text_vcenter(
        &INTER_REG_22,
        SCREEN_W as i32 - PAD_X - vw,
        0,
        HEADER_H - 1,
        COL_VER,
        version,
    );
    c.fill_rect(0, HEADER_H - 1, SCREEN_W as i32, 1, COL_BORDER);
}

pub(super) fn draw_footer(c: &mut Canvas, show: bool, show_favorite_hint: bool) {
    if !show {
        return;
    }
    c.fill_rect(0, FOOTER_Y, SCREEN_W as i32, 1, COL_BORDER);
    let fy = FOOTER_Y + 1;
    let fh = SCREEN_H as i32 - fy;
    if !show_favorite_hint {
        c.draw_text_center(
            &INTER_REG_22,
            Rect::new(0, fy, SCREEN_W as i32, fh),
            COL_MUTED,
            FOOTER_TEXT,
        );
        return;
    }
    // Contextual footer: `Rotate  ·  OK  ·  [21px ★] Default  ·  Back`
    let star_px = 21;
    let left_w = Canvas::measure_text(&INTER_REG_22, FOOTER_FAV_LEFT);
    let right_w = Canvas::measure_text(&INTER_REG_22, FOOTER_FAV_RIGHT);
    let total_w = left_w + star_px + right_w;
    let x0 = (SCREEN_W as i32 - total_w) / 2;
    c.draw_text_vcenter(&INTER_REG_22, x0, fy, fh, COL_MUTED, FOOTER_FAV_LEFT);
    let star_y = fy + (fh - star_px) / 2 - 1;
    c.draw_star(x0 + left_w, star_y, star_px, COL_MUTED);
    c.draw_text_vcenter(
        &INTER_REG_22,
        x0 + left_w + star_px,
        fy,
        fh,
        COL_MUTED,
        FOOTER_FAV_RIGHT,
    );
}

pub(super) fn draw_footer_custom(c: &mut Canvas, text: &str) {
    c.fill_rect(0, FOOTER_Y, SCREEN_W as i32, 1, COL_BORDER);
    let fy = FOOTER_Y + 1;
    let fh = SCREEN_H as i32 - fy;
    c.draw_text_center(
        &INTER_REG_22,
        Rect::new(0, fy, SCREEN_W as i32, fh),
        COL_MUTED,
        text,
    );
}

pub(super) fn draw_status_notice_if_any(c: &mut Canvas, notice: Option<&str>) {
    if let Some(msg) = notice {
        let fitted = Canvas::fit_text(&INTER_REG_22, msg, ROW_W - 2 * ROW_TEXT_PAD);
        c.draw_text_center(
            &INTER_REG_22,
            Rect::new(0, FOOTER_Y - 36, SCREEN_W as i32, 28),
            COL_AMBER,
            &fitted,
        );
    }
}

pub(super) fn draw_row(c: &mut Canvas, spec: RowSpec<'_>) {
    let h = spec.density.height();
    let effective_focus = spec.focused && !matches!(spec.kind, RowKind::Disabled);
    let (bg, fg) = match (spec.kind, effective_focus) {
        (RowKind::Disabled, _) => (None, COL_DISABLED),
        (RowKind::Danger, true) => (Some(COL_DANGER_BG), COL_WHITE),
        (RowKind::Danger, false) => (None, COL_DANGER_TEXT),
        (RowKind::Normal | RowKind::Subtle, true) => (Some(COL_FG), COL_BG),
        (RowKind::Normal, false) => (None, COL_FG),
        (RowKind::Subtle, false) => (None, COL_MUTED),
    };
    if let Some(bg_col) = bg {
        c.fill_rounded_rect(spec.x, spec.y, spec.w, h, 6, bg_col);
    }
    let font = spec.density.font(effective_focus);
    let star_sz = spec.density.star_size();
    let right_reserve = if spec.starred { star_sz + 16 } else { 0 };
    let text_max_w = spec.w - 2 * ROW_TEXT_PAD - right_reserve;
    let ver_col = match (spec.kind, effective_focus) {
        (RowKind::Disabled, _) => COL_DISABLED,
        (RowKind::Danger, true) => COL_DANGER_VER_FOCUS,
        (RowKind::Danger, false) => COL_MUTED,
        (_, true) => COL_DISABLED,
        (_, false) => COL_MUTED,
    };
    draw_os_inline_vcenter(
        c,
        Rect::new(spec.x + ROW_TEXT_PAD, spec.y, text_max_w, h),
        InlineOsLabel {
            font,
            primary_col: fg,
            ver_col,
            head: spec.label,
            version: spec.version,
            suffix: None,
        },
    );
    if spec.starred {
        let star_col = if effective_focus {
            COL_BG
        } else {
            COL_STAR_IDLE
        };
        let sx = spec.x + spec.w - ROW_TEXT_PAD - star_sz;
        let sy = spec.y + (h - star_sz) / 2;
        c.draw_star(sx, sy, star_sz, star_col);
    }
}

pub(super) fn draw_notice_lines(
    c: &mut Canvas,
    x: i32,
    y: i32,
    max_w: i32,
    text_col: u32,
    msg: &str,
) -> i32 {
    let lines = wrap_lines(&INTER_REG_22, msg, max_w.max(120));
    let line_step = 29;
    let box_h = (lines.len() as i32 * line_step).max(line_step);
    for (idx, ln) in lines.iter().enumerate() {
        c.draw_text_vcenter(
            &INTER_REG_22,
            x,
            y + (idx as i32) * line_step,
            line_step,
            text_col,
            ln,
        );
    }
    box_h
}
