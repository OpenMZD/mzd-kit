// SPDX-License-Identifier: GPL-3.0-or-later
//! Pixel-exact 800×480 `XRGB8888` minimalist monochrome renderer for `mzd-boot` (Path A).
//!
//! Strictly pure-safe Rust (`#![forbid(unsafe_code)]`), zero external dependencies, proportional
//! Inter typography (`>= 22 px`, zero monospace/bitmap fonts), 4×4 supersampled vector `★`
//! Favorites default icon, Option 2A live USB/SD scratch gate, real `%` + dynamic ETA progress
//! with Mazda ACC-shutoff guidance, and Commander-only chrome.

#![forbid(unsafe_code)]

mod canvas;
mod menu_screens;
mod modal_screens;
mod progress;
#[cfg(test)]
mod tests;
mod widgets;

pub use canvas::{Canvas, Rect};
pub use menu_screens::render_menu;
pub use progress::{
    render_standalone_complete, render_standalone_error, render_standalone_progress,
    render_standalone_status, StandaloneErrorFrame, StandaloneProgressFrame,
};

pub const SCREEN_W: usize = 800;
pub const SCREEN_H: usize = 480;
pub const SCREEN_PIXELS: usize = SCREEN_W * SCREEN_H;

// Exact approved monochrome + semantic palette (`mzd-boot-ui/index.html`)
pub const COL_BG: u32 = 0x0009_090b;
pub const COL_BORDER: u32 = 0x0027_272a;
pub const COL_MODAL_BORDER: u32 = 0x003f_3f46;
pub const COL_FG: u32 = 0x00f4_f4f5;
pub const COL_MUTED: u32 = 0x008e_8e93;
pub const COL_STAR_IDLE: u32 = 0x00a1_a1aa;
pub const COL_DISABLED: u32 = 0x0052_525b;
pub const COL_VER: u32 = 0x0071_717a;
pub const COL_DANGER_TEXT: u32 = 0x00f8_7171;
pub const COL_DANGER_BG: u32 = 0x00b9_1c1c;
pub const COL_DANGER_VER_FOCUS: u32 = 0x00fe_caca;
pub const COL_WHITE: u32 = 0x00ff_ffff;
pub const COL_AMBER: u32 = 0x00f5_9e0b;
pub const COL_PROG_TRACK: u32 = 0x001f_1f24;
pub(super) const COL_DIM_BAR: u32 = 0x000e_0e11;
pub(super) const COL_DIM_BOX: u32 = 0x000b_0b0e;
pub(super) const COL_DIM_BOX_BORDER: u32 = 0x0012_1216;

pub(super) const HEADER_H: i32 = 56;
pub(super) const FOOTER_Y: i32 = 424;
pub(super) const BODY_Y: i32 = 56;
pub(super) const BODY_H: i32 = 368;
pub(super) const PAD_X: i32 = 32;
pub(super) const ROW_W: i32 = SCREEN_W as i32 - 2 * PAD_X; // 736
pub(super) const ROW_TEXT_PAD: i32 = 22;
pub(super) const INLINE_VER_GAP: i32 = 10;

/// Amber scratch-drive guidance line shown on `ConfirmUninstall` when no 3 GB USB drive is plugged.
pub const UNINSTALL_NEED_USB_TEXT: &str = "Plug in a USB drive (3 GB free) for temporary backup.";

/// Rotation interval for optional OS-sourced install tips during multi-minute installs (seconds).
pub const INSTALL_TIP_ROTATE_SECS: u64 = 15;

/// Select the active OS-sourced install tip index and text for `elapsed_secs` (rotates every 15 s).
/// Returns `None` whenever the OS bundle supplied no tips (keeping Layer-1 `mzd-boot` OS-agnostic).
pub fn select_install_progress_tip(tips: &[String], elapsed_secs: u64) -> Option<(usize, &str)> {
    if tips.is_empty() {
        return None;
    }
    let idx = ((elapsed_secs / INSTALL_TIP_ROTATE_SECS) % (tips.len() as u64)) as usize;
    Some((idx, tips[idx].as_str()))
}
