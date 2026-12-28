// SPDX-License-Identifier: GPL-3.0-or-later
//! Anti-aliased 2D software raster primitives (`XRGB8888`, zero `f32::hypot`).

use mzd_protocol::{DISPLAY_SHM_HEIGHT, DISPLAY_SHM_WIDTH};

#[derive(Debug, Clone, Copy)]
pub(super) struct RectI32 {
    pub(super) x: i32,
    pub(super) y: i32,
    pub(super) w: i32,
    pub(super) h: i32,
}

impl RectI32 {
    pub(super) const fn new(x: i32, y: i32, w: i32, h: i32) -> Self {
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

pub(super) fn lerp_xrgb(a: u32, b: u32, t: f32) -> u32 {
    let t = t.clamp(0.0, 1.0);
    let alpha = (t * 255.0 + 0.5) as u8;
    blend_xrgb(a, b, alpha)
}

pub(super) fn fill_rect(pixels: &mut [u32], x: usize, y: usize, rw: usize, rh: usize, col: u32) {
    const W: usize = DISPLAY_SHM_WIDTH as usize;
    const H: usize = DISPLAY_SHM_HEIGHT as usize;
    let x0 = x.min(W);
    let y0 = y.min(H);
    let x1 = x.saturating_add(rw).min(W);
    let y1 = y.saturating_add(rh).min(H);
    for row in y0..y1 {
        pixels[row * W + x0..row * W + x1].fill(col);
    }
}

pub(super) fn fill_rect_i32(pixels: &mut [u32], rect: RectI32, col: u32) {
    const W: i32 = DISPLAY_SHM_WIDTH as i32;
    const H: i32 = DISPLAY_SHM_HEIGHT as i32;
    if rect.w <= 0 || rect.h <= 0 {
        return;
    }
    let x0 = rect.x.clamp(0, W);
    let y0 = rect.y.clamp(0, H);
    let x1 = rect.x.saturating_add(rect.w).clamp(0, W);
    let y1 = rect.y.saturating_add(rect.h).clamp(0, H);
    if x0 >= x1 || y0 >= y1 {
        return;
    }
    fill_rect(
        pixels,
        x0 as usize,
        y0 as usize,
        (x1 - x0) as usize,
        (y1 - y0) as usize,
        col,
    );
}

#[inline]
fn rounded_rect_sdf(px: f32, py: f32, cx: f32, cy: f32, hx: f32, hy: f32, r: f32) -> f32 {
    let qx = (px - cx).abs() - hx;
    let qy = (py - cy).abs() - hy;
    let ox = qx.max(0.0);
    let oy = qy.max(0.0);
    // Avoid `f32::hypot` (`hypotf@GLIBC_2.35` on Bookworm+): coordinates are bounded to 800x480
    // so `(ox*ox + oy*oy).sqrt()` lowers directly to ARMv7 VFPv3 `vsqrt.f32` with zero overflow.
    let out_dist = (ox * ox + oy * oy).sqrt();
    let in_dist = qx.max(qy).min(0.0);
    out_dist + in_dist - r
}

pub(super) fn fill_rounded_rect_i32(pixels: &mut [u32], rect: RectI32, radius: f32, col: u32) {
    const W: i32 = DISPLAY_SHM_WIDTH as i32;
    const H: i32 = DISPLAY_SHM_HEIGHT as i32;
    if rect.w <= 0 || rect.h <= 0 {
        return;
    }
    let x0 = rect.x.clamp(0, W);
    let y0 = rect.y.clamp(0, H);
    let x1 = rect.x.saturating_add(rect.w).clamp(0, W);
    let y1 = rect.y.saturating_add(rect.h).clamp(0, H);
    if x0 >= x1 || y0 >= y1 {
        return;
    }
    let r = radius
        .min(rect.w as f32 * 0.5)
        .min(rect.h as f32 * 0.5)
        .max(0.0);
    if r <= 0.5 {
        fill_rect_i32(pixels, rect, col);
        return;
    }
    let cx = rect.x as f32 + rect.w as f32 * 0.5;
    let cy = rect.y as f32 + rect.h as f32 * 0.5;
    let hx = rect.w as f32 * 0.5 - r;
    let hy = rect.h as f32 * 0.5 - r;
    let r_ceil = (r.ceil() as i32).saturating_add(1);
    let mid_y0 = (rect.y + r_ceil).clamp(y0, y1);
    let mid_y1 = (rect.y + rect.h - r_ceil).clamp(mid_y0, y1);
    let mid_x0 = (rect.x + r_ceil).clamp(x0, x1);
    let mid_x1 = (rect.x + rect.w - r_ceil).clamp(mid_x0, x1);

    for py in y0..y1 {
        let row_off = (py as usize) * (W as usize);
        if py >= mid_y0 && py < mid_y1 {
            pixels[row_off + x0 as usize..row_off + x1 as usize].fill(col);
            continue;
        }
        let fy = py as f32 + 0.5;
        if mid_x0 < mid_x1 {
            pixels[row_off + mid_x0 as usize..row_off + mid_x1 as usize].fill(col);
        }
        for px in (x0..mid_x0).chain(mid_x1..x1) {
            let d = rounded_rect_sdf(px as f32 + 0.5, fy, cx, cy, hx, hy, r);
            let cov = (0.5 - d).clamp(0.0, 1.0);
            if cov >= 1.0 {
                pixels[row_off + px as usize] = col;
            } else if cov > 0.0 {
                let a = (cov * 255.0 + 0.5) as u8;
                pixels[row_off + px as usize] = blend_xrgb(pixels[row_off + px as usize], col, a);
            }
        }
    }
}

pub(super) fn stroke_rounded_rect_i32(
    pixels: &mut [u32],
    rect: RectI32,
    radius: f32,
    stroke_w: f32,
    col: u32,
) {
    const W: i32 = DISPLAY_SHM_WIDTH as i32;
    const H: i32 = DISPLAY_SHM_HEIGHT as i32;
    if rect.w <= 0 || rect.h <= 0 || stroke_w <= 0.0 {
        return;
    }
    let x0 = rect.x.clamp(0, W);
    let y0 = rect.y.clamp(0, H);
    let x1 = rect.x.saturating_add(rect.w).clamp(0, W);
    let y1 = rect.y.saturating_add(rect.h).clamp(0, H);
    if x0 >= x1 || y0 >= y1 {
        return;
    }
    let r = radius
        .min(rect.w as f32 * 0.5)
        .min(rect.h as f32 * 0.5)
        .max(0.0);
    let cx = rect.x as f32 + rect.w as f32 * 0.5;
    let cy = rect.y as f32 + rect.h as f32 * 0.5;
    let hx = rect.w as f32 * 0.5 - r;
    let hy = rect.h as f32 * 0.5 - r;
    let band = (r.max(stroke_w).ceil() as i32).saturating_add(2);
    let edge = (stroke_w.ceil() as i32).saturating_add(2);

    let top_end = (rect.y + band).clamp(y0, y1);
    let bot_start = (rect.y + rect.h - band).clamp(top_end, y1);
    let left_end = (rect.x + edge).clamp(x0, x1);
    let right_start = (rect.x + rect.w - edge).clamp(left_end, x1);

    let mut plot = |px: i32, py: i32| {
        let d = rounded_rect_sdf(px as f32 + 0.5, py as f32 + 0.5, cx, cy, hx, hy, r);
        let outer = (0.5 - d).clamp(0.0, 1.0);
        let inner = (0.5 - (d + stroke_w)).clamp(0.0, 1.0);
        let cov = (outer - inner).clamp(0.0, 1.0);
        if cov > 0.0 {
            let idx = (py as usize) * (W as usize) + (px as usize);
            pixels[idx] = if cov >= 1.0 {
                col
            } else {
                blend_xrgb(pixels[idx], col, (cov * 255.0 + 0.5) as u8)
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

pub(super) fn fill_circle_aa_i32(pixels: &mut [u32], cx: f32, cy: f32, radius: f32, col: u32) {
    const W: i32 = DISPLAY_SHM_WIDTH as i32;
    const H: i32 = DISPLAY_SHM_HEIGHT as i32;
    let x0 = ((cx - radius - 1.5).floor() as i32).clamp(0, W);
    let y0 = ((cy - radius - 1.5).floor() as i32).clamp(0, H);
    let x1 = ((cx + radius + 1.5).ceil() as i32).clamp(0, W);
    let y1 = ((cy + radius + 1.5).ceil() as i32).clamp(0, H);
    for py in y0..y1 {
        let dy = py as f32 + 0.5 - cy;
        let row_off = (py as usize) * (W as usize);
        for px in x0..x1 {
            let dx = px as f32 + 0.5 - cx;
            // Avoid `f32::hypot` (`hypotf@GLIBC_2.35` on Bookworm+).
            let dist = (dx * dx + dy * dy).sqrt();
            let cov = (radius + 0.5 - dist).clamp(0.0, 1.0);
            if cov >= 1.0 {
                pixels[row_off + px as usize] = col;
            } else if cov > 0.0 {
                pixels[row_off + px as usize] = blend_xrgb(
                    pixels[row_off + px as usize],
                    col,
                    (cov * 255.0 + 0.5) as u8,
                );
            }
        }
    }
}

pub(super) fn stroke_circle_aa_i32(
    pixels: &mut [u32],
    cx: f32,
    cy: f32,
    radius: f32,
    stroke_w: f32,
    col: u32,
) {
    const W: i32 = DISPLAY_SHM_WIDTH as i32;
    const H: i32 = DISPLAY_SHM_HEIGHT as i32;
    let half_w = stroke_w * 0.5;
    let x0 = ((cx - radius - half_w - 1.5).floor() as i32).clamp(0, W);
    let y0 = ((cy - radius - half_w - 1.5).floor() as i32).clamp(0, H);
    let x1 = ((cx + radius + half_w + 1.5).ceil() as i32).clamp(0, W);
    let y1 = ((cy + radius + half_w + 1.5).ceil() as i32).clamp(0, H);
    for py in y0..y1 {
        let dy = py as f32 + 0.5 - cy;
        let row_off = (py as usize) * (W as usize);
        for px in x0..x1 {
            let dx = px as f32 + 0.5 - cx;
            let dist = (dx * dx + dy * dy).sqrt();
            let cov = (half_w + 0.5 - (dist - radius).abs()).clamp(0.0, 1.0);
            if cov >= 1.0 {
                pixels[row_off + px as usize] = col;
            } else if cov > 0.0 {
                pixels[row_off + px as usize] = blend_xrgb(
                    pixels[row_off + px as usize],
                    col,
                    (cov * 255.0 + 0.5) as u8,
                );
            }
        }
    }
}
