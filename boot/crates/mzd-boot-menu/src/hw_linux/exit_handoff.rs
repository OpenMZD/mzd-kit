// SPDX-License-Identifier: GPL-3.0-or-later
//! Standalone Stock `3.0.35` `/dev/fb0` menu exit display blanking and handoff.

#![forbid(unsafe_code)]

use super::drm_display::StandaloneDisplay;
use super::gpio_lvds::{blank_lvds_backlight_write_only_linux, set_lvds_pwrdwn_gpio};
use crate::render::{render_menu, Canvas};
use crate::state::{MenuAction, MenuState};

/// Paint progress/status OR blank LVDS pitch dark immediately before worker join / unmount.
/// Returns `true` iff LVDS has already been blanked dark.
pub(super) fn apply_exit_display_state(
    disp: &mut StandaloneDisplay,
    canvas: &mut Canvas,
    state: &MenuState,
    act: &MenuAction,
    keep_progress_display: bool,
) -> bool {
    if keep_progress_display {
        render_menu(state, canvas);
        let _ = disp.present(canvas, None);
        return false;
    }
    if matches!(
        act,
        MenuAction::BootStock
            | MenuAction::Restart
            | MenuAction::BootInstalled
            | MenuAction::TryUsb(_)
    ) {
        disp.display.blank_black();
        blank_lvds_backlight_write_only_linux();
        let _ = set_lvds_pwrdwn_gpio(false);
        return true;
    }
    false
}

/// Tear down or hand off the active `/dev/fb0` display guard after worker join and USB handoff.
pub(super) fn finalize_display_handoff(
    disp: StandaloneDisplay,
    lvds_blanked: bool,
) -> Option<crate::fbdev::Fb0Display> {
    if lvds_blanked {
        drop(disp.display);
        None
    } else {
        Some(disp.display)
    }
}
