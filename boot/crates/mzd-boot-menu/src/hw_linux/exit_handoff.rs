// SPDX-License-Identifier: GPL-3.0-or-later
//! Standalone menu exit display blanking and DRM/`/dev/fb0` ownership handoff.

#![forbid(unsafe_code)]

use super::drm_display::{DrmDumbDisplay, StandaloneDisplay};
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
    let should_blank_dark = match disp {
        // On Stock 3.0.35 Stage 2 (`/dev/fb0`), all four exit/boot/restart actions
        // immediately trigger warm reset or kexec -> blank dark with zero transient
        // `"Restarting..."` or `"Starting <OS>..."` flash!
        StandaloneDisplay::Fb0 { .. } => matches!(
            act,
            MenuAction::BootStock
                | MenuAction::Restart
                | MenuAction::BootInstalled
                | MenuAction::TryUsb(_)
        ),
        // On Linux 7 DRM (`mzd-boot menu`), `BootInstalled` returns to `/init` ->
        // `mzdd` -> guest without rebooting, while `BootStock`/`Restart`/`TryUsb`
        // reboot or kexec immediately -> blank LVDS dark immediately on those.
        StandaloneDisplay::Drm(_) => matches!(
            act,
            MenuAction::BootStock | MenuAction::Restart | MenuAction::TryUsb(_)
        ),
    };
    if keep_progress_display {
        render_menu(state, canvas);
        let _ = disp.present(canvas, false);
        return false;
    }
    if let Some(ref title) = transition_title {
        let status_canvas = crate::render::render_standalone_status(title, None, &state.version);
        let _ = disp.present(&status_canvas, false);
        return false;
    }
    if should_blank_dark {
        // Instant pitch-black LVDS blank (zero transient `"Restarting..."` /
        // `"Starting..."` flash!): blank `/dev/fb0` + PWM=0 + LVDS Sleep Mode 6 +
        // MAX9259 PWDNB LOW immediately before worker join / unmount!
        if let StandaloneDisplay::Fb0 {
            ref mut display, ..
        } = disp
        {
            display.blank_black();
        }
        blank_lvds_backlight_write_only_linux();
        if matches!(disp, StandaloneDisplay::Fb0 { .. }) {
            let _ = set_lvds_pwrdwn_gpio(false);
        }
        return true;
    }
    false
}

/// Tear down or hand off the active DRM/`/dev/fb0` display guard after worker join and USB handoff.
pub(super) fn finalize_display_handoff(
    disp: StandaloneDisplay,
    act: &MenuAction,
    keep_progress_display: bool,
    lvds_blanked: &mut bool,
) -> (Option<DrmDumbDisplay>, Option<crate::fbdev::Fb0Display>) {
    match disp {
        StandaloneDisplay::Drm(drm) => {
            if keep_progress_display {
                (Some(drm), None)
            } else {
                if matches!(
                    act,
                    MenuAction::BootStock | MenuAction::TryUsb(_) | MenuAction::Restart
                ) && !*lvds_blanked
                {
                    blank_lvds_backlight_write_only_linux();
                    *lvds_blanked = true;
                }
                drop(drm);
                if matches!(act, MenuAction::BootStock | MenuAction::Restart) {
                    crate::diag_log::flush_final_before_reboot_best_effort(None);
                }
                (None, None)
            }
        }
        StandaloneDisplay::Fb0 { display, .. } => {
            if *lvds_blanked {
                drop(display);
                (None, None)
            } else {
                // Keep `/dev/fb0` and LVDS awake on handoff to `stage2_menu.rs` so
                // painted progress / "Starting <OS>..." frames stay visible until
                // `stage2_menu.rs` blanks cleanly before reboot / kexec!
                (None, Some(display))
            }
        }
    }
}
