// SPDX-License-Identifier: GPL-3.0-or-later
//! Single-page ISO 15008 dashboard UI, embedded Inter font renderer, touch/Commander input
//! dispatch, and `Display` framebuffer adapter for `hello-cmu`.

mod draw;
mod font;
mod input;
mod render;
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

/// Direct touch-draggable Volume & Backlight slider geometry (`800×480` CMU logical coordinates).
const SLIDER_X: i32 = 428;
const SLIDER_W: i32 = 332;
const VOL_BAR_Y: i32 = 128;
const BL_BAR_Y: i32 = 206;
const SLIDER_H: i32 = 24;
