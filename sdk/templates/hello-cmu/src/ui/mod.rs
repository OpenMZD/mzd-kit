// SPDX-License-Identifier: GPL-3.0-or-later
//! 3-page ISO 15008 showcase UI, embedded Inter font renderer, touch/Commander gesture handling,
//! and `Display` framebuffer adapter for `hello-cmu`.

mod draw;
mod font;
mod input;
mod pages;
mod state;
#[cfg(test)]
mod tests;

#[cfg(test)]
pub(crate) use font::{FontEngine, FontWeight};
pub(crate) use input::handle_input;
pub(crate) use state::{
    render_if_changed, DashboardState, GuestDisplay, OptionalDisplay, RenderFingerprint,
};

/// ISO 15008 minimum cap-height on 7.0" 800x480 133-PPI TN-LVDS (`docs/mazda-ux-invariants.md`).
const ISO15008_MIN_TEXT_PX: usize = 22;
/// Quiescent Neutral Slate for benign muted audio (`docs/mazda-ux-invariants.md` §5 — never red).
pub(crate) const MUTED_SLATE_XRGB: u32 = 0x94A3B8;
/// Hard cap on cached anti-aliased glyph masks (`docs/HARDWARE_GUIDANCE.md` §3).
const MAX_CACHED_GLYPHS: usize = 512;
/// Swipeable horizontal carousel configuration (Page 0: Media & Sliders, Page 1: Vehicle, Page 2: Stage).
const CAROUSEL_PAGES: usize = 3;
const CAROUSEL_TOP_Y: i32 = 74;
const CAROUSEL_BOT_Y: i32 = 378;
const CAROUSEL_SPRING_K: f32 = 280.0;
const CAROUSEL_SPRING_DAMP: f32 = 33.5; // critically damped (~2 * sqrt(280))
const STAGE_SPRING_K: f32 = 260.0;
const STAGE_SPRING_DAMP: f32 = 32.0;

/// Page 0 slider & Page 2 cabin pad geometry (`800×480` CMU logical coordinates).
const SLIDER_X: i32 = 428;
const SLIDER_W: i32 = 332;
const VOL_BAR_Y: i32 = 128;
const BL_BAR_Y: i32 = 206;
const SLIDER_H: i32 = 24;
const STAGE_PAD_X: i32 = 44;
const STAGE_PAD_Y: i32 = 98;
const STAGE_PAD_W: i32 = 396;
const STAGE_PAD_H: i32 = 256;
const STAGE_CENTER_BTN_X: i32 = 504;
const STAGE_CENTER_BTN_Y: i32 = 294;
const STAGE_CENTER_BTN_W: i32 = 252;
const STAGE_CENTER_BTN_H: i32 = 58;
