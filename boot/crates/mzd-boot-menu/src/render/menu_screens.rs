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
    BODY_Y, COL_AMBER, COL_BG, COL_BORDER, COL_DIM_BAR, COL_DIM_BOX, COL_DIM_BOX_BORDER, COL_FG,
    COL_MODAL_BORDER, COL_MUTED, FOOTER_Y, PAD_X, ROW_TEXT_PAD, ROW_W, SCREEN_W,
};
use crate::font_inter::{INTER_BOLD_22, INTER_BOLD_24, INTER_BOLD_28, INTER_REG_22};
use crate::state::{
    DefaultOsChoice, ErrorScreenKind, MainMenuItem, MenuState, Screen, UsbPickerIntent,
};

/// Render the current [`MenuState`] into an 800×480 `XRGB8888` [`Canvas`].
pub fn render_menu(state: &MenuState, c: &mut Canvas) {
    c.clear(COL_BG);
    let fav_footer = state.focus_supports_favorite_default();

    match &state.screen {
        Screen::Main { focus } => render_main_menu(c, state, *focus, false, fav_footer),
        Screen::Recovery {
            focus,
            countdown_s,
            paused,
        } => render_recovery(c, state, *focus, *countdown_s, *paused),
        Screen::MainWithUsb { focus } => render_main_menu(c, state, *focus, true, fav_footer),
        Screen::UsbPicker { focus, intent, .. } => render_usb_picker(c, state, *focus, *intent),
        Screen::ConfirmUninstall { focus, .. } => {
            draw_header(c, &state.version);
            draw_footer(c, true, false);
            render_confirm_uninstall(c, state, *focus);
        }
        Screen::ConfirmInstall { focus, return_to } => {
            draw_header(c, &state.version);
            draw_footer(c, true, false);
            render_confirm_install(c, state, *focus, *return_to);
        }
        Screen::ParkedPopup { focus } => render_parked_popup(c, state, *focus),
        Screen::Progress {
            kind,
            step_idx,
            pct_override,
            eta_secs_override,
        } => render_progress_screen(
            c,
            state,
            *kind,
            *step_idx,
            *pct_override,
            *eta_secs_override,
        ),
        Screen::ActionComplete {
            kind,
            media_removed,
            auto_restart_s,
        } => {
            draw_header(c, &state.version);
            if !kind.requires_media_removal() || *media_removed {
                draw_footer_custom(c, "OK  \u{00b7}  Restart");
            }
            render_action_complete(c, *kind, *media_removed, *auto_restart_s);
        }
        Screen::Error {
            kind,
            can_return_to_menu,
        } => {
            draw_header(c, &state.version);
            let footer = match kind {
                ErrorScreenKind::UnsupportedStorage { .. } => "OK  \u{00b7}  Exit",
                _ if *can_return_to_menu => "OK  \u{00b7}  Back",
                _ => "OK  \u{00b7}  Restart",
            };
            draw_footer_custom(c, footer);
            render_error_screen(c, kind, *can_return_to_menu);
        }
    }
}

fn render_main_menu(
    c: &mut Canvas,
    state: &MenuState,
    focus: usize,
    show_usb: bool,
    fav_footer: bool,
) {
    draw_header(c, &state.version);
    draw_footer(c, true, fav_footer);
    let (inst_base, inst_ver) = state.installed_name_and_version();
    let focused_item = state.main_menu_items().get(focus).copied();
    let h = RowDensity::Dense.height();
    // Anchor core rows at the exact same top Y and density on both Main and MainWithUsb so
    // dynamic USB insertion or removal never shifts any existing row vertically, while leaving
    // row 4 strictly above the transient status notice (`FOOTER_Y - 36 = 388`).
    let mut y = BODY_Y + 14;

    let boot_label = format!("Boot {inst_base}");
    draw_row(
        c,
        RowSpec {
            x: PAD_X,
            y,
            w: ROW_W,
            density: RowDensity::Dense,
            kind: RowKind::Normal,
            focused: focused_item == Some(MainMenuItem::BootInstalled),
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
            focused: focused_item == Some(MainMenuItem::BootStock),
            starred: state.default_os == DefaultOsChoice::Stock,
            label: "Boot Mazda Connect",
            version: None,
        },
    );
    y += h;

    if state.allow_uninstall {
        y += 5;
        c.fill_rect(PAD_X, y, ROW_W, 1, COL_BORDER);
        y += 6;
        draw_row(
            c,
            RowSpec {
                x: PAD_X,
                y,
                w: ROW_W,
                density: RowDensity::Dense,
                kind: RowKind::Subtle,
                focused: focused_item == Some(MainMenuItem::RestoreFactory),
                starred: false,
                label: "Restore Factory",
                version: None,
            },
        );
        y += h;
    }

    if show_usb && state.usb().is_some() {
        render_main_menu_usb_section(c, state, focused_item, y, h);
    }

    draw_status_notice_if_any(c, state.status_notice.as_deref());
}

fn render_main_menu_usb_section(
    c: &mut Canvas,
    state: &MenuState,
    focused_item: Option<MainMenuItem>,
    mut y: i32,
    h: i32,
) {
    let multi = state.has_multiple_usb_bundles();
    let (usb_base, usb_ver) = state.usb_name_and_version();
    let sec_h = 22;
    y += 5;
    c.fill_rect(PAD_X, y, ROW_W, 1, COL_BORDER);
    y += 6;
    c.draw_text_vcenter(
        &INTER_BOLD_22,
        PAD_X + ROW_TEXT_PAD,
        y,
        sec_h,
        COL_MUTED,
        if multi { "OS Bundles" } else { "OS Bundle" },
    );
    y += sec_h + 3;

    let try_label = if multi {
        "Try Once from USB".to_string()
    } else {
        format!("Try {usb_base} Once")
    };
    draw_row(
        c,
        RowSpec {
            x: PAD_X,
            y,
            w: ROW_W,
            density: RowDensity::Dense,
            kind: RowKind::Normal,
            focused: focused_item == Some(MainMenuItem::TryUsb),
            starred: false,
            label: &try_label,
            version: if multi { None } else { usb_ver },
        },
    );
    y += h;

    if state.install_allowed() {
        y += 3;
        let action_label = if multi {
            "Install OS Bundle".to_string()
        } else {
            let action_verb = if state.is_same_os_upgrade() {
                "Upgrade"
            } else {
                "Install"
            };
            format!("{action_verb} {usb_base}")
        };
        draw_row(
            c,
            RowSpec {
                x: PAD_X,
                y,
                w: ROW_W,
                density: RowDensity::Dense,
                kind: RowKind::Normal,
                focused: focused_item == Some(MainMenuItem::InstallUsb),
                starred: false,
                label: &action_label,
                version: if multi { None } else { usb_ver },
            },
        );
    }
}

fn render_usb_picker(c: &mut Canvas, state: &MenuState, focus: usize, intent: UsbPickerIntent) {
    draw_header(c, &state.version);
    draw_footer(c, true, false);

    let title = match intent {
        UsbPickerIntent::Try => "Try Once  \u{00b7}  Choose OS Bundle",
        UsbPickerIntent::Install => "Install  \u{00b7}  Choose OS Bundle",
    };
    let mut y = BODY_Y + 18;
    let title_h = 34;
    let total = state.usb_bundles.len();
    let safe_focus = focus.min(total.saturating_sub(1));

    let counter_text = if total > 5 {
        Some(format!("{} / {total}", safe_focus + 1))
    } else {
        None
    };
    let counter_w = counter_text
        .as_deref()
        .map(|s| Canvas::measure_text(&INTER_REG_22, s) + 16)
        .unwrap_or(0);
    let title_fit = Canvas::fit_text(
        &INTER_BOLD_28,
        title,
        (ROW_W - 2 * ROW_TEXT_PAD - counter_w).max(160),
    );
    c.draw_text_vcenter(
        &INTER_BOLD_28,
        PAD_X + ROW_TEXT_PAD,
        y,
        title_h,
        COL_FG,
        &title_fit,
    );
    if let Some(ref cnt) = counter_text {
        let cw = Canvas::measure_text(&INTER_REG_22, cnt);
        c.draw_text_vcenter(
            &INTER_REG_22,
            PAD_X + ROW_W - ROW_TEXT_PAD - cw,
            y,
            title_h,
            COL_MUTED,
            cnt,
        );
    }
    y += title_h + 14;

    const MAX_VISIBLE: usize = 5;
    let start = if total <= MAX_VISIBLE {
        0
    } else {
        safe_focus
            .saturating_sub(MAX_VISIBLE - 1)
            .min(total - MAX_VISIBLE)
    };
    let end = (start + MAX_VISIBLE).min(total);
    let h = RowDensity::Dense.height();

    for (idx, bundle) in state.usb_bundles.iter().enumerate().take(end).skip(start) {
        let (base, ver) = bundle.name_and_version();
        draw_row(
            c,
            RowSpec {
                x: PAD_X,
                y,
                w: ROW_W,
                density: RowDensity::Dense,
                kind: RowKind::Normal,
                focused: idx == safe_focus,
                starred: false,
                label: base,
                version: ver,
            },
        );
        y += h + 4;
    }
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
            label: "Try Once",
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
