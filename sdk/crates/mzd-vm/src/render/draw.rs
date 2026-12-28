// SPDX-License-Identifier: GPL-3.0-or-later
//! Anti-aliased software `XRGB8888` geometry primitives (`Rect`, rounded rects, circles).
#![forbid(unsafe_code)]

use super::{CMU_H, CMU_W};

/// Integer pixel rectangle on the `800×480` virtual CMU framebuffer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Rect {
    pub(super) x: usize,
    pub(super) y: usize,
    pub(super) w: usize,
    pub(super) h: usize,
}

impl Rect {
    pub(super) const fn new(x: usize, y: usize, w: usize, h: usize) -> Self {
        Self { x, y, w, h }
    }
}

#[inline]
pub(super) fn blend_xrgb(dst: u32, src: u32, alpha: u8) -> u32 {
    let a = u32::from(alpha);
    let inv = 255 - a;
    let sr = (src >> 16) & 0xFF;
    let sg = (src >> 8) & 0xFF;
    let sb = src & 0xFF;
    let dr = (dst >> 16) & 0xFF;
    let dg = (dst >> 8) & 0xFF;
    let db = dst & 0xFF;
    let r = (sr * a + dr * inv + 127) / 255;
    let g = (sg * a + dg * inv + 127) / 255;
    let b = (sb * a + db * inv + 127) / 255;
    (r << 16) | (g << 8) | b
}

pub(super) fn fill_rect(fb: &mut [u32], rect: Rect, color: u32) {
    let c = color & 0x00FF_FFFF;
    let x0 = rect.x.min(CMU_W);
    let y0 = rect.y.min(CMU_H);
    let x1 = rect.x.saturating_add(rect.w).min(CMU_W);
    let y1 = rect.y.saturating_add(rect.h).min(CMU_H);
    for row in y0..y1 {
        fb[row * CMU_W + x0..row * CMU_W + x1].fill(c);
    }
}

#[inline]
fn rounded_rect_sdf(px: f32, py: f32, cx: f32, cy: f32, hx: f32, hy: f32, r: f32) -> f32 {
    let qx = (px - cx).abs() - hx;
    let qy = (py - cy).abs() - hy;
    let ox = qx.max(0.0);
    let oy = qy.max(0.0);
    let out_dist = (ox * ox + oy * oy).sqrt();
    let in_dist = qx.max(qy).min(0.0);
    out_dist + in_dist - r
}

pub(super) fn fill_rounded_rect(fb: &mut [u32], rect: Rect, radius: f32, color: u32) {
    if rect.w == 0 || rect.h == 0 {
        return;
    }
    let col = color & 0x00FF_FFFF;
    let r = radius
        .min(rect.w as f32 * 0.5)
        .min(rect.h as f32 * 0.5)
        .max(0.0);
    let x0 = rect.x.min(CMU_W);
    let y0 = rect.y.min(CMU_H);
    let x1 = rect.x.saturating_add(rect.w).min(CMU_W);
    let y1 = rect.y.saturating_add(rect.h).min(CMU_H);
    if x0 >= x1 || y0 >= y1 {
        return;
    }
    if r <= 0.5 {
        fill_rect(fb, rect, col);
        return;
    }

    let cx = rect.x as f32 + rect.w as f32 * 0.5;
    let cy = rect.y as f32 + rect.h as f32 * 0.5;
    let hx = rect.w as f32 * 0.5 - r;
    let hy = rect.h as f32 * 0.5 - r;
    let r_ceil = (r.ceil() as usize).saturating_add(1);
    let mid_y0 = rect.y.saturating_add(r_ceil).min(y1);
    let mid_y1 = rect
        .y
        .saturating_add(rect.h)
        .saturating_sub(r_ceil)
        .max(mid_y0)
        .min(y1);
    let mid_x0 = rect.x.saturating_add(r_ceil).min(x1);
    let mid_x1 = rect
        .x
        .saturating_add(rect.w)
        .saturating_sub(r_ceil)
        .max(mid_x0)
        .min(x1);

    for py in y0..y1 {
        let row_off = py * CMU_W;
        if py >= mid_y0 && py < mid_y1 {
            fb[row_off + x0..row_off + x1].fill(col);
            continue;
        }
        let fy = py as f32 + 0.5;
        if mid_x0 < mid_x1 {
            fb[row_off + mid_x0..row_off + mid_x1].fill(col);
        }
        for px in (x0..mid_x0).chain(mid_x1..x1) {
            let d = rounded_rect_sdf(px as f32 + 0.5, fy, cx, cy, hx, hy, r);
            let cov = (0.5 - d).clamp(0.0, 1.0);
            if cov >= 1.0 {
                fb[row_off + px] = col;
            } else if cov > 0.0 {
                fb[row_off + px] = blend_xrgb(fb[row_off + px], col, (cov * 255.0 + 0.5) as u8);
            }
        }
    }
}

pub(super) fn stroke_rounded_rect(
    fb: &mut [u32],
    rect: Rect,
    radius: f32,
    stroke_w: f32,
    color: u32,
) {
    if rect.w == 0 || rect.h == 0 || stroke_w <= 0.0 {
        return;
    }
    let col = color & 0x00FF_FFFF;
    let r = radius
        .min(rect.w as f32 * 0.5)
        .min(rect.h as f32 * 0.5)
        .max(0.0);
    let x0 = rect.x.min(CMU_W);
    let y0 = rect.y.min(CMU_H);
    let x1 = rect.x.saturating_add(rect.w).min(CMU_W);
    let y1 = rect.y.saturating_add(rect.h).min(CMU_H);
    if x0 >= x1 || y0 >= y1 {
        return;
    }

    let cx = rect.x as f32 + rect.w as f32 * 0.5;
    let cy = rect.y as f32 + rect.h as f32 * 0.5;
    let hx = rect.w as f32 * 0.5 - r;
    let hy = rect.h as f32 * 0.5 - r;
    let band = (r.max(stroke_w).ceil() as usize).saturating_add(2);
    let edge = (stroke_w.ceil() as usize).saturating_add(2);

    let top_end = rect.y.saturating_add(band).min(y1);
    let bot_start = rect
        .y
        .saturating_add(rect.h)
        .saturating_sub(band)
        .max(top_end)
        .min(y1);
    let left_end = rect.x.saturating_add(edge).min(x1);
    let right_start = rect
        .x
        .saturating_add(rect.w)
        .saturating_sub(edge)
        .max(left_end)
        .min(x1);

    let mut plot = |px: usize, py: usize| {
        let d = rounded_rect_sdf(px as f32 + 0.5, py as f32 + 0.5, cx, cy, hx, hy, r);
        let outer = (0.5 - d).clamp(0.0, 1.0);
        let inner = (0.5 - (d + stroke_w)).clamp(0.0, 1.0);
        let cov = (outer - inner).clamp(0.0, 1.0);
        if cov > 0.0 {
            let idx = py * CMU_W + px;
            fb[idx] = if cov >= 1.0 {
                col
            } else {
                blend_xrgb(fb[idx], col, (cov * 255.0 + 0.5) as u8)
            };
        }
    };

    for py in y0..top_end {
        for px in x0..x1 {
            plot(px, py);
        }
    }
    for py in top_end..bot_start {
        for px in x0..left_end {
            plot(px, py);
        }
        for px in right_start..x1 {
            plot(px, py);
        }
    }
    for py in bot_start..y1 {
        for px in x0..x1 {
            plot(px, py);
        }
    }
}

pub(super) fn fill_circle_aa(fb: &mut [u32], cx: f32, cy: f32, r: f32, color: u32) {
    let col = color & 0x00FF_FFFF;
    let x0 = (cx - r - 1.5).floor().max(0.0) as usize;
    let y0 = (cy - r - 1.5).floor().max(0.0) as usize;
    let x1 = ((cx + r + 1.5).ceil() as usize).min(CMU_W);
    let y1 = ((cy + r + 1.5).ceil() as usize).min(CMU_H);
    for py in y0..y1 {
        let dy = py as f32 + 0.5 - cy;
        let row_off = py * CMU_W;
        for px in x0..x1 {
            let dx = px as f32 + 0.5 - cx;
            let dist = (dx * dx + dy * dy).sqrt();
            let cov = (r + 0.5 - dist).clamp(0.0, 1.0);
            if cov >= 1.0 {
                fb[row_off + px] = col;
            } else if cov > 0.0 {
                fb[row_off + px] = blend_xrgb(fb[row_off + px], col, (cov * 255.0 + 0.5) as u8);
            }
        }
    }
}
