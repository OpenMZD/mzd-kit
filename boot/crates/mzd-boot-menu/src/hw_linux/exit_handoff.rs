// SPDX-License-Identifier: GPL-3.0-or-later
//! Standalone Stock `3.0.35` `/dev/fb0` menu exit display blanking and handoff.

#![forbid(unsafe_code)]

use super::drm_display::StandaloneDisplay;
use super::gpio_lvds::{blank_lvds_backlight_write_only_linux, set_lvds_pwrdwn_gpio};
use super::standalone_transition_title;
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
    let transition_title = standalone_transition_title(act, state.installed_base_name());
    let should_blank_dark = matches!(
        act,
        MenuAction::BootStock
            | MenuAction::Restart
            | MenuAction::BootInstalled
            | MenuAction::TryUsb(_)
    );
    if keep_progress_display {
        render_menu(state, canvas);
        let _ = disp.present(canvas, None);
        return false;
    }
    if let Some(ref title) = transition_title {
        let status_canvas = crate::render::render_standalone_status(title, None, &state.version);
        let _ = disp.present(&status_canvas, None);
        return false;
    }
    if should_blank_dark {
        // Instant pitch-black LVDS blank (zero transient `"Restarting..."` /
        // `"Starting..."` flash!): blank `/dev/fb0` + PWM=0 + LVDS Sleep Mode 6 +
        // MAX9259 PWDNB LOW immediately before worker join / unmount!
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
        // Keep `/dev/fb0` and LVDS awake on handoff to `stage2_menu` so painted progress /
        // completion frames stay visible until `stage2_menu` blanks cleanly before reboot / kexec!
        Some(disp.display)
    }
}
