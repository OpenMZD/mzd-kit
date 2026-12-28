// SPDX-License-Identifier: GPL-3.0-or-later
//! Top-level screen dispatch (`render_menu`) and Main / Recovery / MainWithUsb / ParkedPopup screens.

#![forbid(unsafe_code)]

use super::canvas::{Canvas, Rect};
use super::modal_screens::{
    render_action_complete, render_confirm_install, render_confirm_uninstall, render_error_screen,
};
use super::progress::render_progress_screen;
use super::widgets::{
    draw_footer, draw_footer_custom, draw_header, draw_notice_lines, draw_os_inline_vcenter,
    draw_row, draw_status_notice_if_any, InlineOsLabel, RowDensity, RowKind, RowSpec,
};
use super::{
    BODY_H, BODY_Y, COL_AMBER, COL_BG, COL_BORDER, COL_DIM_BAR, COL_DIM_BOX, COL_DIM_BOX_BORDER,
    COL_FG, COL_MODAL_BORDER, COL_MUTED, FOOTER_Y, PAD_X, ROW_TEXT_PAD, ROW_W, SCREEN_W,
};
use crate::font_inter::{INTER_BOLD_22, INTER_BOLD_24};
use crate::state::{DefaultOsChoice, ErrorScreenKind, MenuState, Screen};

/// Render the current [`MenuState`] into an 800×480 `XRGB8888` [`Canvas`].
pub fn render_menu(state: &MenuState, c: &mut Canvas) {
    c.clear(COL_BG);
    let fav_footer = state.focus_supports_favorite_default();

    match state.screen {
        Screen::Main { focus } => render_main(c, state, focus, fav_footer),
        Screen::Recovery {
            focus,
            countdown_s,
            paused,
        } => render_recovery(c, state, focus, countdown_s, paused),
        Screen::MainWithUsb { focus } => render_main_with_usb(c, state, focus, fav_footer),
        Screen::ConfirmUninstall { focus, .. } => {
            draw_header(c, &state.version);
            draw_footer(c, true, false);
            render_confirm_uninstall(c, state, focus);
        }
        Screen::ConfirmInstall { focus, return_to } => {
            draw_header(c, &state.version);
            draw_footer(c, true, false);
            render_confirm_install(c, state, focus, return_to);
        }
        Screen::ParkedPopup { focus } => render_parked_popup(c, state, focus),
        Screen::Progress {
            kind,
            step_idx,
            pct_override,
            eta_secs_override,
        } => render_progress_screen(c, state, kind, step_idx, pct_override, eta_secs_override),
        Screen::ActionComplete {
            kind,
            media_removed,
            auto_restart_s,
        } => {
            draw_header(c, &state.version);
            if !kind.requires_media_removal() || media_removed {
                draw_footer_custom(c, "OK  \u{00b7}  Restart");
            }
            render_action_complete(c, kind, media_removed, auto_restart_s);
        }
        Screen::Error {
            kind,
            can_return_to_menu,
        } => {
            draw_header(c, &state.version);
            let footer = match kind {
                ErrorScreenKind::UnsupportedStorage { .. } => "OK  \u{00b7}  Exit",
                _ if can_return_to_menu => "OK  \u{00b7}  Back",
                _ => "OK  \u{00b7}  Restart",
            };
            draw_footer_custom(c, footer);
            render_error_screen(c, kind, can_return_to_menu);
        }
    }
}

fn render_main(c: &mut Canvas, state: &MenuState, focus: usize, fav_footer: bool) {
    draw_header(c, &state.version);
    draw_footer(c, true, fav_footer);
    let (inst_base, inst_ver) = state.installed_name_and_version();
    let h = RowDensity::Regular.height();
    let total_h = if state.allow_uninstall {
        h + 4 + h + 21 + h
    } else {
        h + 4 + h
    };
    let mut y = BODY_Y + (BODY_H - total_h) / 2;
    let boot_label = format!("Boot {inst_base}");
    draw_row(
        c,
        RowSpec {
            x: PAD_X,
            y,
            w: ROW_W,
            density: RowDensity::Regular,
            kind: RowKind::Normal,
            focused: focus == 0,
            starred: state.default_os == DefaultOsChoice::Custom,
            label: &boot_label,
            version: inst_ver,
        },
    );
    y += h + 4;
    draw_row(
        c,
        RowSpec {
            x: PAD_X,
            y,
            w: ROW_W,
            density: RowDensity::Regular,
            kind: RowKind::Normal,
            focused: focus == 1,
            starred: state.default_os == DefaultOsChoice::Stock,
            label: "Boot Mazda Connect",
            version: None,
        },
    );
    if state.allow_uninstall {
        y += h + 10;
        c.fill_rect(PAD_X, y, ROW_W, 1, COL_BORDER);
        y += 11;
        draw_row(
            c,
            RowSpec {
                x: PAD_X,
                y,
                w: ROW_W,
                density: RowDensity::Regular,
                kind: RowKind::Subtle,
                focused: focus == 2,
                starred: false,
                label: "Restore Factory",
                version: None,
            },
        );
    }
    draw_status_notice_if_any(c, state.status_notice.as_deref());
}

fn render_recovery(c: &mut Canvas, state: &MenuState, focus: usize, countdown_s: u8, paused: bool) {
    draw_header(c, &state.version);
    draw_footer(c, true, false);
    let (inst_base, inst_ver) = state.installed_name_and_version();
    let mut y = BODY_Y + 22;
    let warn_msg = if paused {
        format!("{inst_base} couldn't start. Countdown paused.")
    } else {
        format!("{inst_base} couldn't start. Booting Mazda Connect in {countdown_s} s.")
    };
    let warn_h = draw_notice_lines(
        c,
        PAD_X + ROW_TEXT_PAD,
        y,
        ROW_W - 2 * ROW_TEXT_PAD,
        COL_AMBER,
        &warn_msg,
    );
    y += warn_h + 20;

    let h = RowDensity::Compact.height();
    draw_row(
        c,
        RowSpec {
            x: PAD_X,
            y,
            w: ROW_W,
            density: RowDensity::Compact,
            kind: RowKind::Normal,
            focused: focus == 0,
            starred: false,
            label: "Boot Mazda Connect",
            version: None,
        },
    );
    y += h + 4;
    let retry_label = format!("Retry {inst_base}");
    draw_row(
        c,
        RowSpec {
            x: PAD_X,
            y,
            w: ROW_W,
            density: RowDensity::Compact,
            kind: RowKind::Normal,
            focused: focus == 1,
            starred: false,
            label: &retry_label,
            version: inst_ver,
        },
    );
    if state.allow_uninstall {
        y += h + 10;
        c.fill_rect(PAD_X, y, ROW_W, 1, COL_BORDER);
        y += 11;
        draw_row(
            c,
            RowSpec {
                x: PAD_X,
                y,
                w: ROW_W,
                density: RowDensity::Compact,
                kind: RowKind::Subtle,
                focused: focus == 2,
                starred: false,
                label: "Restore Factory",
                version: None,
            },
        );
    }
}

fn render_main_with_usb(c: &mut Canvas, state: &MenuState, focus: usize, fav_footer: bool) {
    draw_header(c, &state.version);
    draw_footer(c, true, fav_footer);
    let (usb_base, usb_ver) = state.usb_name_and_version();
    let (inst_base, inst_ver) = state.installed_name_and_version();
    let h = RowDensity::Dense.height();
    let allow_install = state.install_allowed();
    let usb_rows = if allow_install { 2 } else { 1 };
    let sec_h = 26;
    let usb_block_h = if allow_install { h + 3 + h } else { h };
    let sys_block_h = h + 3 + h;
    let uninst_h = if state.allow_uninstall { 13 + h } else { 0 };
    let total_h = sec_h + 6 + usb_block_h + 13 + sys_block_h + uninst_h;
    let mut y = BODY_Y + (BODY_H - total_h) / 2 + 4;

    c.draw_text_vcenter(
        &INTER_BOLD_22,
        PAD_X + ROW_TEXT_PAD,
        y,
        sec_h,
        COL_MUTED,
        "USB",
    );
    y += sec_h + 6;

    let try_label = format!("Try {usb_base}");
    draw_row(
        c,
        RowSpec {
            x: PAD_X,
            y,
            w: ROW_W,
            density: RowDensity::Dense,
            kind: RowKind::Normal,
            focused: focus == 0,
            starred: false,
            label: &try_label,
            version: usb_ver,
        },
    );
    y += h;
    if allow_install {
        y += 3;
        let action_verb = if state.is_same_os_upgrade() {
            "Upgrade"
        } else {
            "Install"
        };
        let action_label = format!("{action_verb} {usb_base}");
        draw_row(
            c,
            RowSpec {
                x: PAD_X,
                y,
                w: ROW_W,
                density: RowDensity::Dense,
                kind: RowKind::Normal,
                focused: focus == 1,
                starred: false,
                label: &action_label,
                version: usb_ver,
            },
        );
        y += h;
    }

    y += 6;
    c.fill_rect(PAD_X, y, ROW_W, 1, COL_BORDER);
    y += 7;

    let boot_label = format!("Boot {inst_base}");
    draw_row(
        c,
        RowSpec {
            x: PAD_X,
            y,
            w: ROW_W,
            density: RowDensity::Dense,
            kind: RowKind::Normal,
            focused: focus == usb_rows,
            starred: state.default_os == DefaultOsChoice::Custom,
            label: &boot_label,
            version: inst_ver,
        },
    );
    y += h + 3;
    draw_row(
        c,
        RowSpec {
            x: PAD_X,
            y,
            w: ROW_W,
            density: RowDensity::Dense,
            kind: RowKind::Normal,
            focused: focus == usb_rows + 1,
            starred: state.default_os == DefaultOsChoice::Stock,
            label: "Boot Mazda Connect",
            version: None,
        },
    );
    y += h;

    if state.allow_uninstall {
        y += 6;
        c.fill_rect(PAD_X, y, ROW_W, 1, COL_BORDER);
        y += 7;
        draw_row(
            c,
            RowSpec {
                x: PAD_X,
                y,
                w: ROW_W,
                density: RowDensity::Dense,
                kind: RowKind::Subtle,
                focused: focus == usb_rows + 2,
                starred: false,
                label: "Restore Factory",
                version: None,
            },
        );
    }
    draw_status_notice_if_any(c, state.status_notice.as_deref());
}

fn render_parked_popup(c: &mut Canvas, state: &MenuState, focus: usize) {
    c.fill_rounded_rect(24, 24, SCREEN_W as i32 - 48, 48, 6, COL_DIM_BAR);
    let col_w = (SCREEN_W as i32 - 48 - 16) / 2;
    c.stroke_rounded_rect_1px(
        Rect::new(24, 88, col_w, 368),
        8,
        COL_DIM_BOX,
        COL_DIM_BOX_BORDER,
    );
    c.stroke_rounded_rect_1px(
        Rect::new(24 + col_w + 16, 88, col_w, 368),
        8,
        COL_DIM_BOX,
        COL_DIM_BOX_BORDER,
    );

    let h = RowDensity::Compact.height();
    let allow_install = state.install_allowed();
    let list_rows = if allow_install { 3 } else { 2 };
    let list_h = list_rows * h + (list_rows - 1) * 4;
    let title_h = 34;
    let mx = 56;
    let mw = SCREEN_W as i32 - 2 * mx; // 688
    let mh = 22 + title_h + 14 + 1 + 22 + list_h + 22;
    let my = (FOOTER_Y - mh) / 2;
    c.stroke_rounded_rect_1px(Rect::new(mx, my, mw, mh), 10, COL_BG, COL_MODAL_BORDER);

    let inner_x = mx + 24;
    let inner_w = mw - 48; // 640
    let title_y = my + 22;
    let (usb_base, usb_ver) = state.usb_name_and_version();
    if let Some(ver) = usb_ver {
        draw_os_inline_vcenter(
            c,
            Rect::new(
                inner_x + ROW_TEXT_PAD,
                title_y,
                inner_w - 2 * ROW_TEXT_PAD,
                title_h,
            ),
            InlineOsLabel {
                font: &INTER_BOLD_24,
                primary_col: COL_FG,
                ver_col: COL_MUTED,
                head: usb_base,
                version: Some(ver),
                suffix: Some("on USB"),
            },
        );
    } else {
        let title = format!("{usb_base} on USB");
        let fitted_title = Canvas::fit_text(&INTER_BOLD_24, &title, inner_w - 2 * ROW_TEXT_PAD);
        c.draw_text_vcenter(
            &INTER_BOLD_24,
            inner_x + ROW_TEXT_PAD,
            title_y,
            title_h,
            COL_FG,
            &fitted_title,
        );
    }
    let sep_y = title_y + title_h + 14;
    c.fill_rect(inner_x, sep_y, inner_w, 1, COL_BORDER);

    let mut ry = sep_y + 1 + 22;
    draw_row(
        c,
        RowSpec {
            x: inner_x,
            y: ry,
            w: inner_w,
            density: RowDensity::Compact,
            kind: RowKind::Normal,
            focused: focus == 0,
            starred: false,
            label: "Cancel",
            version: None,
        },
    );
    ry += h + 4;
    draw_row(
        c,
        RowSpec {
            x: inner_x,
            y: ry,
            w: inner_w,
            density: RowDensity::Compact,
            kind: RowKind::Normal,
            focused: focus == 1,
            starred: false,
            label: "Try",
            version: None,
        },
    );
    if allow_install {
        ry += h + 4;
        let action_label = if state.is_same_os_upgrade() {
            "Upgrade"
        } else {
            "Install"
        };
        draw_row(
            c,
            RowSpec {
                x: inner_x,
                y: ry,
                w: inner_w,
                density: RowDensity::Compact,
                kind: RowKind::Normal,
                focused: focus == 2,
                starred: false,
                label: action_label,
                version: None,
            },
        );
    }

    draw_footer(c, true, false);
}
