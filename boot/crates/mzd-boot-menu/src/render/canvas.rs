// SPDX-License-Identifier: GPL-3.0-or-later
//! 800×480 `XRGB8888` software framebuffer, supersampled vector glyphs, and proportional Inter text.

#![forbid(unsafe_code)]

use super::{COL_BG, SCREEN_H, SCREEN_PIXELS, SCREEN_W};
use crate::font_inter::{glyph_index, FontStrike, ATLAS_ALPHA4};

/// Axis-aligned pixel rectangle on the 800×480 software framebuffer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Rect {
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
}

impl Rect {
    pub const fn new(x: i32, y: i32, w: i32, h: i32) -> Self {
        Self { x, y, w, h }
    }
}

/// Exact 10-vertex vector 5-point star polygon matching `mzd-boot-ui/index.html` `viewBox="0 0 24 24"`.
const STAR_POLY_24: [(f32, f32); 10] = [
    (12.00, 2.40),
    (14.92, 8.32),
    (21.45, 9.27),
    (16.73, 13.87),
    (17.84, 20.37),
    (12.00, 17.30),
    (6.16, 20.37),
    (7.27, 13.87),
    (2.55, 9.27),
    (9.08, 8.32),
];

/// 800×480 `XRGB8888` software framebuffer.
pub struct Canvas {
    pub pixels: Vec<u32>,
}

impl Default for Canvas {
    fn default() -> Self {
        Self::new()
    }
}

impl Canvas {
    pub fn new() -> Self {
        Self {
            pixels: vec![COL_BG; SCREEN_PIXELS],
        }
    }

    pub fn clear(&mut self, color: u32) {
        self.pixels.fill(color);
    }

    #[inline]
    fn blend_pixel(&mut self, x: i32, y: i32, fg: u32, alpha: u8) {
        if alpha == 0 || x < 0 || y < 0 || x >= SCREEN_W as i32 || y >= SCREEN_H as i32 {
            return;
        }
        let idx = (y as usize) * SCREEN_W + (x as usize);
        if alpha == 255 {
            self.pixels[idx] = fg;
            return;
        }
        let bg = self.pixels[idx];
        let a = u32::from(alpha);
        let inv = 255 - a;
        let r = (((fg >> 16) & 0xff) * a + ((bg >> 16) & 0xff) * inv + 127) / 255;
        let g = (((fg >> 8) & 0xff) * a + ((bg >> 8) & 0xff) * inv + 127) / 255;
        let b = ((fg & 0xff) * a + (bg & 0xff) * inv + 127) / 255;
        self.pixels[idx] = (r << 16) | (g << 8) | b;
    }

    pub fn fill_rect(&mut self, x: i32, y: i32, w: i32, h: i32, color: u32) {
        if w <= 0 || h <= 0 {
            return;
        }
        let x0 = x.max(0).min(SCREEN_W as i32) as usize;
        let y0 = y.max(0).min(SCREEN_H as i32) as usize;
        let x1 = (x + w).max(0).min(SCREEN_W as i32) as usize;
        let y1 = (y + h).max(0).min(SCREEN_H as i32) as usize;
        for py in y0..y1 {
            let row = &mut self.pixels[py * SCREEN_W + x0..py * SCREEN_W + x1];
            row.fill(color);
        }
    }

    /// Antialiased rounded rectangle using exact 4×4 supersampling strictly on corner tiles.
    pub fn fill_rounded_rect(&mut self, x: i32, y: i32, w: i32, h: i32, r: i32, color: u32) {
        if w <= 0 || h <= 0 {
            return;
        }
        let r = r.max(0).min(w / 2).min(h / 2);
        if r == 0 {
            self.fill_rect(x, y, w, h, color);
            return;
        }
        self.fill_rect(x, y + r, w, h - 2 * r, color);
        self.fill_rect(x + r, y, w - 2 * r, r, color);
        self.fill_rect(x + r, y + h - r, w - 2 * r, r, color);

        let rf = r as f32;
        let r2 = rf * rf;
        for dy in 0..r {
            for dx in 0..r {
                let mut hits = 0u32;
                for sy in 0..4 {
                    let cy = (r - dy) as f32 - (sy as f32 + 0.5) * 0.25;
                    for sx in 0..4 {
                        let cx = (r - dx) as f32 - (sx as f32 + 0.5) * 0.25;
                        if cx * cx + cy * cy <= r2 {
                            hits += 1;
                        }
                    }
                }
                if hits == 0 {
                    continue;
                }
                let alpha = ((hits * 255 + 8) / 16) as u8;
                self.blend_pixel(x + dx, y + dy, color, alpha);
                self.blend_pixel(x + w - 1 - dx, y + dy, color, alpha);
                self.blend_pixel(x + dx, y + h - 1 - dy, color, alpha);
                self.blend_pixel(x + w - 1 - dx, y + h - 1 - dy, color, alpha);
            }
        }
    }

    /// Crisp 4×4 supersampled vector 5-point `★` star (`size` px exact outer span at `(x, y)`).
    pub fn draw_star(&mut self, x: i32, y: i32, size: i32, color: u32) {
        if size <= 0 {
            return;
        }
        // `STAR_POLY_24` spans x in [2.55, 21.45] (width 18.90, center 12.00) and
        // y in [2.40, 20.37] (height 17.97, center 11.385). Map `[0..size)` cleanly onto that
        // outer span so rendered stars match exact 28x28 / 26x26 / 21x21 driver-seat dimensions!
        let span = 18.90f32;
        let inv_size = 1.0f32 / (size as f32);
        for py in 0..size {
            for px in 0..size {
                let mut hits = 0u32;
                for sy in 0..4 {
                    let ny = (py as f32 + (sy as f32 + 0.5) * 0.25) * inv_size - 0.5;
                    let vy = 11.385 + ny * span;
                    for sx in 0..4 {
                        let nx = (px as f32 + (sx as f32 + 0.5) * 0.25) * inv_size - 0.5;
                        let vx = 12.00 + nx * span;
                        if point_in_star_24(vx, vy) {
                            hits += 1;
                        }
                    }
                }
                if hits > 0 {
                    let alpha = ((hits * 255 + 8) / 16) as u8;
                    self.blend_pixel(x + px, y + py, color, alpha);
                }
            }
        }
    }

    /// Crisp 4×4 supersampled vector right arrow (`→`, `16 px` width) aligned to Inter 22px baseline.
    pub fn draw_right_arrow(&mut self, x: i32, baseline_y: i32, color: u32) -> i32 {
        let w = 16i32;
        let cy = baseline_y as f32 - 7.5;
        let hw = 0.90f32;
        let hw2 = hw * hw;
        let y_min = (cy - 6.0).floor() as i32;
        let y_max = (cy + 6.0).ceil() as i32;
        let shaft_ax = x as f32 + 0.9;
        let shaft_bx = x as f32 + 14.1;
        let tip_x = x as f32 + 14.6;
        let wing_x = x as f32 + 9.8;
        let wing_dy = 4.4f32;
        for py in y_min..=y_max {
            for px in x..(x + w) {
                let mut hits = 0u32;
                for sy in 0..4 {
                    let fy = py as f32 + (sy as f32 + 0.5) * 0.25;
                    for sx in 0..4 {
                        let fx = px as f32 + (sx as f32 + 0.5) * 0.25;
                        let d_shaft = dist2_point_seg(fx, fy, shaft_ax, cy, shaft_bx, cy);
                        let d_top = dist2_point_seg(fx, fy, wing_x, cy - wing_dy, tip_x, cy);
                        let d_bot = dist2_point_seg(fx, fy, wing_x, cy + wing_dy, tip_x, cy);
                        if d_shaft <= hw2 || d_top <= hw2 || d_bot <= hw2 {
                            hits += 1;
                        }
                    }
                }
                if hits > 0 {
                    let alpha = ((hits * 255 + 8) / 16) as u8;
                    self.blend_pixel(px, py, color, alpha);
                }
            }
        }
        w
    }

    /// Stroke a 1px rounded rectangle border on top of a filled background.
    pub fn stroke_rounded_rect_1px(&mut self, rect: Rect, r: i32, fill: u32, border: u32) {
        self.fill_rounded_rect(rect.x, rect.y, rect.w, rect.h, r, border);
        self.fill_rounded_rect(
            rect.x + 1,
            rect.y + 1,
            rect.w - 2,
            rect.h - 2,
            (r - 1).max(0),
            fill,
        );
    }

    /// Measure proportional Inter string width in pixels.
    pub fn measure_text(font: &FontStrike, text: &str) -> i32 {
        let mut w = 0i32;
        for ch in text.chars() {
            let g = &font.glyphs[glyph_index(ch)];
            w += i32::from(g.advance_x);
        }
        w
    }

    /// Truncate text with `"..."` if it exceeds `max_w` pixels.
    pub(super) fn fit_text(font: &FontStrike, text: &str, max_w: i32) -> String {
        if Self::measure_text(font, text) <= max_w {
            return text.to_string();
        }
        let dots_w = Self::measure_text(font, "...");
        let budget = (max_w - dots_w).max(0);
        let mut out = String::new();
        let mut acc = 0i32;
        for ch in text.chars() {
            let adv = i32::from(font.glyphs[glyph_index(ch)].advance_x);
            if acc + adv > budget {
                break;
            }
            out.push(ch);
            acc += adv;
        }
        out.push_str("...");
        out
    }

    /// Draw proportional Inter text with baseline at `baseline_y`.
    pub fn draw_text_baseline(
        &mut self,
        font: &FontStrike,
        x: i32,
        baseline_y: i32,
        color: u32,
        text: &str,
    ) {
        let mut pen_x = x;
        for ch in text.chars() {
            let g = &font.glyphs[glyph_index(ch)];
            let gw = usize::from(g.width);
            let gh = usize::from(g.height);
            let gx0 = pen_x + i32::from(g.bearing_x);
            let gy0 = baseline_y - i32::from(g.bearing_y);
            let base = g.data_offset as usize;
            let mut p_idx = 0usize;
            for py in 0..gh {
                for px in 0..gw {
                    let byte = ATLAS_ALPHA4[base + (p_idx >> 1)];
                    let a4 = if (p_idx & 1) == 0 {
                        byte >> 4
                    } else {
                        byte & 0x0f
                    };
                    if a4 > 0 {
                        let a8 = a4 * 17;
                        self.blend_pixel(gx0 + px as i32, gy0 + py as i32, color, a8);
                    }
                    p_idx += 1;
                }
            }
            pen_x += i32::from(g.advance_x);
        }
    }

    /// Draw text vertically centered inside `[y0, y0 + h)` using font cap/ascender metrics.
    pub fn draw_text_vcenter(
        &mut self,
        font: &FontStrike,
        x: i32,
        y0: i32,
        h: i32,
        color: u32,
        text: &str,
    ) {
        let cap_h = ((i32::from(font.px) * 73) + 50) / 100;
        let baseline = y0 + (h + cap_h) / 2;
        self.draw_text_baseline(font, x, baseline, color, text);
    }

    /// Draw text horizontally & vertically centered inside `rect`.
    pub fn draw_text_center(&mut self, font: &FontStrike, rect: Rect, color: u32, text: &str) {
        let fitted = Self::fit_text(font, text, rect.w - 16);
        let tw = Self::measure_text(font, &fitted);
        let tx = rect.x + (rect.w - tw) / 2;
        self.draw_text_vcenter(font, tx, rect.y, rect.h, color, &fitted);
    }
}

#[inline]
fn dist2_point_seg(px: f32, py: f32, ax: f32, ay: f32, bx: f32, by: f32) -> f32 {
    let abx = bx - ax;
    let aby = by - ay;
    let len2 = abx * abx + aby * aby;
    let t = if len2 > 0.0 {
        (((px - ax) * abx + (py - ay) * aby) / len2).clamp(0.0, 1.0)
    } else {
        0.0
    };
    let dx = px - (ax + t * abx);
    let dy = py - (ay + t * aby);
    dx * dx + dy * dy
}

#[inline]
fn point_in_star_24(x: f32, y: f32) -> bool {
    let mut inside = false;
    let mut j = STAR_POLY_24.len() - 1;
    for (i, &(xi, yi)) in STAR_POLY_24.iter().enumerate() {
        let (xj, yj) = STAR_POLY_24[j];
        let intersect = ((yi > y) != (yj > y)) && (x < (xj - xi) * (y - yi) / (yj - yi) + xi);
        if intersect {
            inside = !inside;
        }
        j = i;
    }
    inside
}

pub(super) fn wrap_lines(font: &FontStrike, text: &str, max_w: i32) -> Vec<String> {
    let mut lines = Vec::new();
    let mut cur = String::new();
    for word in text.split_whitespace() {
        let candidate = if cur.is_empty() {
            word.to_string()
        } else {
            format!("{cur} {word}")
        };
        if !cur.is_empty() && Canvas::measure_text(font, &candidate) > max_w {
            lines.push(cur);
            cur = word.to_string();
        } else {
            cur = candidate;
        }
    }
    if !cur.is_empty() {
        lines.push(cur);
    }
    lines
}
