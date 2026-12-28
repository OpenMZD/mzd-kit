// SPDX-License-Identifier: GPL-3.0-or-later
//! Cached anti-aliased proportional Inter typography (`ab_glyph`, zero C deps).
#![forbid(unsafe_code)]

use super::draw::{Rect, blend_xrgb};
use super::{CMU_H, CMU_W};
use ab_glyph::{Font, FontRef, PxScale, ScaleFont};
use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};

/// Hard cap on cached anti-aliased glyph bitmaps.
const MAX_CACHED_GLYPHS: usize = 512;

/// Embedded SIL OFL-1.1 Inter proportional sans-serif faces (pure-Rust `ab_glyph`, zero C deps).
const INTER_REGULAR_TTF: &[u8] = include_bytes!("../../assets/Inter-Regular.ttf");
const INTER_BOLD_TTF: &[u8] = include_bytes!("../../assets/Inter-Bold.ttf");

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(super) enum FontWeight {
    Regular,
    Bold,
}

#[derive(Debug, Clone, Copy)]
pub(super) struct TextStyle {
    pub(super) cap_px: f32,
    pub(super) weight: FontWeight,
    pub(super) color: u32,
}

impl TextStyle {
    pub(super) const fn regular(cap_px: f32, color: u32) -> Self {
        Self {
            cap_px,
            weight: FontWeight::Regular,
            color,
        }
    }

    pub(super) const fn bold(cap_px: f32, color: u32) -> Self {
        Self {
            cap_px,
            weight: FontWeight::Bold,
            color,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
struct GlyphKey {
    weight: FontWeight,
    cap_px_x10: u16,
    ch: char,
}

struct CachedGlyph {
    offset_x: i32,
    offset_y: i32,
    width: usize,
    height: usize,
    advance: f32,
    alpha: Vec<u8>,
}

pub(super) struct FontEngine {
    regular: FontRef<'static>,
    bold: FontRef<'static>,
    regular_h_at_100: f32,
    bold_h_at_100: f32,
    cache: Mutex<HashMap<GlyphKey, CachedGlyph>>,
}

impl FontEngine {
    pub(super) fn global() -> &'static Self {
        static ENGINE: OnceLock<FontEngine> = OnceLock::new();
        ENGINE.get_or_init(|| {
            let regular = FontRef::try_from_slice(INTER_REGULAR_TTF)
                .expect("embedded Inter-Regular.ttf must be valid");
            let bold = FontRef::try_from_slice(INTER_BOLD_TTF)
                .expect("embedded Inter-Bold.ttf must be valid");
            let regular_h_at_100 = measure_cap_h_at_100(&regular);
            let bold_h_at_100 = measure_cap_h_at_100(&bold);
            Self {
                regular,
                bold,
                regular_h_at_100,
                bold_h_at_100,
                cache: Mutex::new(HashMap::with_capacity(256)),
            }
        })
    }

    fn face(&self, weight: FontWeight) -> (&FontRef<'static>, f32) {
        match weight {
            FontWeight::Regular => (&self.regular, self.regular_h_at_100),
            FontWeight::Bold => (&self.bold, self.bold_h_at_100),
        }
    }

    fn px_scale_for_cap(&self, weight: FontWeight, cap_px: f32) -> (f32, PxScale) {
        let clamped_cap = cap_px.max(10.0);
        let (_, h_at_100) = self.face(weight);
        let scale = (clamped_cap + 0.4) * (100.0 / h_at_100);
        (clamped_cap, PxScale::from(scale))
    }

    pub(super) fn measure_width(&self, text: &str, cap_px: f32, weight: FontWeight) -> f32 {
        let (font, _) = self.face(weight);
        let (_, scale) = self.px_scale_for_cap(weight, cap_px);
        let scaled = font.as_scaled(scale);
        let mut width = 0.0f32;
        let mut prev = None;
        for ch in text.chars() {
            let gid = font.glyph_id(ch);
            if let Some(p) = prev {
                width += scaled.kern(p, gid);
            }
            width += scaled.h_advance(gid);
            prev = Some(gid);
        }
        width
    }

    pub(super) fn draw_text(
        &self,
        fb: &mut [u32],
        x: usize,
        top_y: usize,
        max_x: usize,
        text: &str,
        style: TextStyle,
    ) -> f32 {
        if x >= max_x || max_x == 0 {
            return 0.0;
        }
        let (font, _) = self.face(style.weight);
        let (clamped_cap, scale) = self.px_scale_for_cap(style.weight, style.cap_px);
        let cap_px_x10 = (clamped_cap * 10.0).round() as u16;
        let scaled = font.as_scaled(scale);
        let baseline_y = top_y as f32 + clamped_cap;
        let max_x_clamped = max_x.min(CMU_W);
        let max_x_f = max_x_clamped as f32;

        let mut cache = self.cache.lock().expect("mzd-vm font cache poisoned");
        let mut pen_x = x as f32;
        let mut prev_gid = None;

        for ch in text.chars() {
            let gid = font.glyph_id(ch);
            if let Some(p) = prev_gid {
                pen_x += scaled.kern(p, gid);
            }
            let key = GlyphKey {
                weight: style.weight,
                cap_px_x10,
                ch,
            };
            if !cache.contains_key(&key) && cache.len() >= MAX_CACHED_GLYPHS {
                cache.clear();
            }
            let glyph = cache
                .entry(key)
                .or_insert_with(|| rasterize_glyph(font, scale, ch));
            if pen_x + glyph.advance > max_x_f && pen_x > x as f32 {
                break;
            }
            blit_glyph(
                fb,
                glyph,
                pen_x.round() as i32 + glyph.offset_x,
                baseline_y.round() as i32 + glyph.offset_y,
                max_x_clamped as i32,
                style.color,
            );
            pen_x += glyph.advance;
            prev_gid = Some(gid);
        }
        (pen_x - x as f32).max(0.0)
    }
}

fn blit_glyph(fb: &mut [u32], glyph: &CachedGlyph, gx0: i32, gy0: i32, max_x: i32, color: u32) {
    if glyph.width == 0 || glyph.height == 0 {
        return;
    }
    for row in 0..glyph.height {
        let dy = gy0 + row as i32;
        if dy < 0 || dy >= CMU_H as i32 {
            continue;
        }
        let row_off = (dy as usize) * CMU_W;
        let src_row = row * glyph.width;
        for col_i in 0..glyph.width {
            let a = glyph.alpha[src_row + col_i];
            if a == 0 {
                continue;
            }
            let dx = gx0 + col_i as i32;
            if dx < 0 || dx >= max_x {
                continue;
            }
            let idx = row_off + dx as usize;
            fb[idx] = if a == 255 {
                color
            } else {
                blend_xrgb(fb[idx], color, a)
            };
        }
    }
}

fn measure_cap_h_at_100(font: &FontRef<'_>) -> f32 {
    let g = font
        .glyph_id('H')
        .with_scale_and_position(PxScale::from(100.0), ab_glyph::point(0.0, 0.0));
    font.outline_glyph(g)
        .map_or(60.0, |o| o.px_bounds().height().max(1.0))
}

fn rasterize_glyph(font: &FontRef<'_>, scale: PxScale, ch: char) -> CachedGlyph {
    let scaled = font.as_scaled(scale);
    let gid = font.glyph_id(ch);
    let advance = scaled.h_advance(gid);
    let glyph = gid.with_scale_and_position(scale, ab_glyph::point(0.0, 0.0));
    if let Some(outlined) = font.outline_glyph(glyph) {
        let bounds = outlined.px_bounds();
        let width = bounds.width().ceil().max(0.0) as usize;
        let height = bounds.height().ceil().max(0.0) as usize;
        let mut alpha = vec![0u8; width.saturating_mul(height)];
        outlined.draw(|gx, gy, cov| {
            let ix = gx as usize;
            let iy = gy as usize;
            if ix < width && iy < height {
                alpha[iy * width + ix] = (cov.clamp(0.0, 1.0) * 255.0 + 0.5) as u8;
            }
        });
        CachedGlyph {
            offset_x: bounds.min.x.floor() as i32,
            offset_y: bounds.min.y.floor() as i32,
            width,
            height,
            advance,
            alpha,
        }
    } else {
        CachedGlyph {
            offset_x: 0,
            offset_y: 0,
            width: 0,
            height: 0,
            advance,
            alpha: Vec::new(),
        }
    }
}

pub(super) fn draw_text_left(
    fb: &mut [u32],
    x: usize,
    top_y: usize,
    max_x: usize,
    text: &str,
    style: TextStyle,
) -> f32 {
    FontEngine::global().draw_text(fb, x, top_y, max_x, text, style)
}

pub(super) fn draw_text_right(
    fb: &mut [u32],
    min_x: usize,
    right_x: usize,
    top_y: usize,
    text: &str,
    style: TextStyle,
) {
    let eng = FontEngine::global();
    let w = eng.measure_width(text, style.cap_px, style.weight).ceil() as usize;
    let x = right_x.saturating_sub(w).max(min_x);
    eng.draw_text(fb, x, top_y, right_x, text, style);
}

pub(super) fn draw_text_centered(fb: &mut [u32], rect: Rect, text: &str, style: TextStyle) {
    let eng = FontEngine::global();
    let tw = eng.measure_width(text, style.cap_px, style.weight).round() as usize;
    let tx = rect.x + rect.w.saturating_sub(tw) / 2;
    let ty = rect.y + rect.h.saturating_sub(style.cap_px.round() as usize) / 2;
    eng.draw_text(fb, tx, ty, rect.x + rect.w, text, style);
}
