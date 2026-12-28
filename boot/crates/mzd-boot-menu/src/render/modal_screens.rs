// SPDX-License-Identifier: GPL-3.0-or-later
//! Confirmation, ActionComplete, and Error screen renderers.

#![forbid(unsafe_code)]

use super::canvas::{wrap_lines, Canvas, Rect};
use super::widgets::{
    draw_notice_lines, draw_os_inline_vcenter, draw_row, InlineOsLabel, RowDensity, RowKind,
    RowSpec,
};
use super::{
    BODY_H, BODY_Y, COL_AMBER, COL_FG, COL_MUTED, PAD_X, ROW_TEXT_PAD, ROW_W,
    UNINSTALL_NEED_USB_TEXT,
};
use crate::font_inter::{INTER_BOLD_28, INTER_REG_22};
use crate::state::{CompleteKind, ErrorScreenKind, MenuState, ReturnScreen, DEFAULT_UNNAMED_OS};

pub(super) fn format_restore_factory_subtitle(state: &MenuState) -> String {
    let (inst_base, inst_ver) = state.installed_name_and_version();
    let trimmed = inst_base.trim();
    if state.is_first_time_install || trimmed.is_empty() || trimmed == DEFAULT_UNNAMED_OS {
        "Restores factory Mazda Connect.".to_string()
    } else if let Some(ver) = inst_ver {
        format!("Removes {trimmed} {ver} and mzd-boot.")
    } else {
        format!("Removes {trimmed} and mzd-boot.")
    }
}

pub(super) fn render_confirm_uninstall(c: &mut Canvas, state: &MenuState, focus: usize) {
    let sub = format_restore_factory_subtitle(state);
    if !state.require_scratch_for_uninstall {
        render_confirm_legacy_uninstall(c, &sub, focus);
        return;
    }
    let h = RowDensity::Compact.height();
    let (text_col, gate_msg) = match state.scratch_media {
        Some(media) => (COL_MUTED, media.ready_text()),
        None => match state.scratch_issue {
            Some(issue) => (COL_AMBER, issue.guidance_text()),
            None => (COL_AMBER, UNINSTALL_NEED_USB_TEXT),
        },
    };
    let notice_max_w = ROW_W - 2 * ROW_TEXT_PAD;
    let gate_lines = wrap_lines(&INTER_REG_22, gate_msg, notice_max_w);
    let gate_h = (gate_lines.len() as i32 * 29).max(29);
    let total_h = 34 + 6 + 26 + 14 + gate_h + 20 + h + 4 + h;
    let mut y = BODY_Y + (BODY_H - total_h) / 2;

    c.draw_text_vcenter(
        &INTER_BOLD_28,
        PAD_X + ROW_TEXT_PAD,
        y,
        34,
        COL_FG,
        "Restore Factory?",
    );
    y += 34 + 6;
    let fitted_sub = Canvas::fit_text(&INTER_REG_22, &sub, notice_max_w);
    c.draw_text_vcenter(
        &INTER_REG_22,
        PAD_X + ROW_TEXT_PAD,
        y,
        26,
        COL_MUTED,
        &fitted_sub,
    );
    y += 26 + 14;

    let drawn_h = draw_notice_lines(c, PAD_X + ROW_TEXT_PAD, y, notice_max_w, text_col, gate_msg);
    y += drawn_h + 20;

    let ready = state.scratch_media.is_some();
    draw_row(
        c,
        RowSpec {
            x: PAD_X,
            y,
            w: ROW_W,
            density: RowDensity::Compact,
            kind: RowKind::Normal,
            focused: !ready || focus == 0,
            starred: false,
            label: "Cancel",
            version: None,
        },
    );
    y += h + 4;
    draw_row(
        c,
        RowSpec {
            x: PAD_X,
            y,
            w: ROW_W,
            density: RowDensity::Compact,
            kind: if ready {
                RowKind::Danger
            } else {
                RowKind::Disabled
            },
            focused: ready && focus == 1,
            starred: false,
            label: "Restore Factory",
            version: None,
        },
    );
}

fn render_confirm_legacy_uninstall(c: &mut Canvas, sub: &str, focus: usize) {
    let h = RowDensity::Regular.height();
    let head_h = 34 + 6 + 26 + 24;
    let total_h = head_h + h + 4 + h;
    let mut y = BODY_Y + (BODY_H - total_h) / 2;

    c.draw_text_vcenter(
        &INTER_BOLD_28,
        PAD_X + ROW_TEXT_PAD,
        y,
        34,
        COL_FG,
        "Restore Factory?",
    );
    y += 34 + 6;
    let fitted_sub = Canvas::fit_text(&INTER_REG_22, sub, ROW_W - 2 * ROW_TEXT_PAD);
    c.draw_text_vcenter(
        &INTER_REG_22,
        PAD_X + ROW_TEXT_PAD,
        y,
        26,
        COL_MUTED,
        &fitted_sub,
    );
    y += 26 + 24;

    draw_row(
        c,
        RowSpec {
            x: PAD_X,
            y,
            w: ROW_W,
            density: RowDensity::Regular,
            kind: RowKind::Normal,
            focused: focus == 0,
            starred: false,
            label: "Cancel",
            version: None,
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
            kind: RowKind::Danger,
            focused: focus == 1,
            starred: false,
            label: "Restore Factory",
            version: None,
        },
    );
}

fn draw_confirm_install_title(
    c: &mut Canvas,
    y: i32,
    usb_base: &str,
    usb_ver: Option<&str>,
    title_h: i32,
) {
    let text_x = PAD_X + ROW_TEXT_PAD;
    let text_max_w = ROW_W - 2 * ROW_TEXT_PAD;
    if usb_base.is_empty() {
        c.draw_text_vcenter(&INTER_BOLD_28, text_x, y, title_h, COL_FG, "Install");
    } else {
        draw_os_inline_vcenter(
            c,
            Rect::new(text_x, y, text_max_w, title_h),
            InlineOsLabel {
                font: &INTER_BOLD_28,
                primary_col: COL_FG,
                ver_col: COL_MUTED,
                head: usb_base,
                version: usb_ver,
                suffix: None,
            },
        );
    }
}

fn draw_confirm_install_buttons(
    c: &mut Canvas,
    y: i32,
    safe_focus: usize,
    cancel_label: &str,
    action_label: &str,
) {
    let density = RowDensity::Regular;
    let row_h = density.height();
    let row_gap = 4;
    draw_row(
        c,
        RowSpec {
            x: PAD_X,
            y,
            w: ROW_W,
            density,
            kind: RowKind::Normal,
            focused: safe_focus == 0,
            starred: false,
            label: cancel_label,
            version: None,
        },
    );
    draw_row(
        c,
        RowSpec {
            x: PAD_X,
            y: y + row_h + row_gap,
            w: ROW_W,
            density,
            kind: RowKind::Normal,
            focused: safe_focus == 1,
            starred: false,
            label: action_label,
            version: None,
        },
    );
}

pub(super) fn render_confirm_install(
    c: &mut Canvas,
    state: &MenuState,
    focus: usize,
    return_to: ReturnScreen,
) {
    let (usb_base, usb_ver) = state.usb_name_and_version();
    let cancel_label = if return_to == ReturnScreen::ExitToCaller {
        "Exit"
    } else {
        "Cancel"
    };
    let row_h = RowDensity::Regular.height();
    let list_h = 2 * row_h + 4;
    let title_h = 34;
    let text_x = PAD_X + ROW_TEXT_PAD;
    let text_max_w = ROW_W - 2 * ROW_TEXT_PAD;
    let safe_focus = focus.min(1);

    if state.is_first_time_install {
        // Minimalist first-time confirm: OS Title (`Greenlight  2.0.0`, fallback `Install`) +
        // `Exit`/`Cancel` (safe default focus 0) / `Install`.
        let title_gap = 24;
        let total_h = title_h + title_gap + list_h;
        let y = BODY_Y + (BODY_H - total_h) / 2;

        draw_confirm_install_title(c, y, usb_base, usb_ver, title_h);
        draw_confirm_install_buttons(
            c,
            y + title_h + title_gap,
            safe_focus,
            cancel_label,
            "Install",
        );
        return;
    }

    // Upgrade / OS swap: OS Title (`Greenlight  2.0.0`) + single quiet muted transition line
    // (`fe329cde → aab38211` for same-version dev upgrades, or `Greenlight 0.4.0 → 2.0.0` /
    // `Greenlight 2.0.0 → OtherOS 1.0.0`, appending `  ·  mzd-boot X.Y.Z` inline if bundled
    // differs) + `Exit`/`Cancel` / `Upgrade` (same OS) or `Install` (OS swap).
    let sub_h = 28;
    let title_gap = 8;
    let sub_bottom_gap = 24;
    let total_h = title_h + title_gap + sub_h + sub_bottom_gap + list_h;
    let mut y = BODY_Y + (BODY_H - total_h) / 2;

    draw_confirm_install_title(c, y, usb_base, usb_ver, title_h);
    y += title_h + title_gap;

    let (left_txt, right_core) = if let Some((old8, new8)) = state.upgrade_sha_transition() {
        (old8, new8)
    } else {
        let (inst_base, inst_ver) = state.installed_name_and_version();
        let left = match inst_ver {
            Some(v) => format!("{inst_base} {v}"),
            None => inst_base.to_string(),
        };
        let right = if !inst_base.is_empty() && inst_base.eq_ignore_ascii_case(usb_base) {
            usb_ver
                .map(str::to_string)
                .unwrap_or_else(|| usb_base.to_string())
        } else if let Some(v) = usb_ver {
            format!("{usb_base} {v}")
        } else {
            usb_base.to_string()
        };
        (left, right)
    };
    let right_txt = match state.mzd_boot_transition_labels() {
        Some((_, new_mb)) => format!("{right_core}  \u{00b7}  mzd-boot {new_mb}"),
        None => right_core,
    };

    let cap_h = ((i32::from(INTER_REG_22.px) * 73) + 50) / 100;
    let baseline = y + (sub_h + cap_h) / 2;
    let mut pen_x = text_x;
    let left_fit = Canvas::fit_text(&INTER_REG_22, &left_txt, (text_max_w / 2 - 20).max(80));
    c.draw_text_baseline(&INTER_REG_22, pen_x, baseline, COL_MUTED, &left_fit);
    pen_x += Canvas::measure_text(&INTER_REG_22, &left_fit) + 10;
    pen_x += c.draw_right_arrow(pen_x, baseline, COL_MUTED) + 10;
    let rem_w = (text_x + text_max_w - pen_x).max(80);
    let right_fit = Canvas::fit_text(&INTER_REG_22, &right_txt, rem_w);
    c.draw_text_baseline(&INTER_REG_22, pen_x, baseline, COL_MUTED, &right_fit);
    y += sub_h + sub_bottom_gap;

    let action_label = if state.is_same_os_upgrade() {
        "Upgrade"
    } else {
        "Install"
    };
    draw_confirm_install_buttons(c, y, safe_focus, cancel_label, action_label);
}

pub(super) fn render_action_complete(
    c: &mut Canvas,
    kind: CompleteKind,
    media_removed: bool,
    auto_restart_s: Option<u8>,
) {
    let restart_enabled = !kind.requires_media_removal() || media_removed;
    let prompt_col = if kind.requires_media_removal() && !media_removed {
        COL_AMBER
    } else if auto_restart_s.is_some() {
        COL_MUTED
    } else {
        COL_FG
    };

    let h = RowDensity::Regular.height();
    let title_h = 36;
    let sub_h = 28;
    let total_h = title_h + 12 + sub_h + 28 + h;
    let mut y = BODY_Y + (BODY_H - total_h) / 2;

    c.draw_text_vcenter(
        &INTER_BOLD_28,
        PAD_X + ROW_TEXT_PAD,
        y,
        title_h,
        COL_FG,
        kind.title(),
    );
    y += title_h + 12;

    let prompt = kind.prompt_text(media_removed, auto_restart_s);
    let fitted = Canvas::fit_text(&INTER_REG_22, &prompt, ROW_W - 2 * ROW_TEXT_PAD);
    c.draw_text_vcenter(
        &INTER_REG_22,
        PAD_X + ROW_TEXT_PAD,
        y,
        sub_h,
        prompt_col,
        &fitted,
    );
    y += sub_h + 28;

    draw_row(
        c,
        RowSpec {
            x: PAD_X,
            y,
            w: ROW_W,
            density: RowDensity::Regular,
            kind: if restart_enabled {
                RowKind::Normal
            } else {
                RowKind::Disabled
            },
            focused: restart_enabled,
            starred: false,
            label: "Restart",
            version: None,
        },
    );
}

pub(super) fn render_error_screen(c: &mut Canvas, kind: ErrorScreenKind, can_return_to_menu: bool) {
    let h = RowDensity::Regular.height();
    let title_h = 36;
    let body_max_w = ROW_W - 2 * ROW_TEXT_PAD;
    let body_lines = wrap_lines(&INTER_REG_22, kind.body(), body_max_w);
    let body_h = (body_lines.len() as i32 * 29).max(29);
    let diag_h = if kind.diagnostic_code().is_some() {
        10 + 28
    } else {
        0
    };
    let total_h = title_h + 14 + body_h + diag_h + 28 + h;
    let mut y = BODY_Y + (BODY_H - total_h) / 2;

    c.draw_text_vcenter(
        &INTER_BOLD_28,
        PAD_X + ROW_TEXT_PAD,
        y,
        title_h,
        COL_AMBER,
        kind.title(),
    );
    y += title_h + 14;

    let drawn_h = draw_notice_lines(c, PAD_X + ROW_TEXT_PAD, y, body_max_w, COL_FG, kind.body());
    y += drawn_h;

    if let Some(code) = kind.diagnostic_code() {
        y += 10;
        let label = format!("Code: {code}");
        c.draw_text_vcenter(
            &INTER_REG_22,
            PAD_X + ROW_TEXT_PAD,
            y,
            28,
            COL_MUTED,
            &label,
        );
        y += 28;
    }
    y += 28;

    draw_row(
        c,
        RowSpec {
            x: PAD_X,
            y,
            w: ROW_W,
            density: RowDensity::Regular,
            kind: RowKind::Normal,
            focused: true,
            starred: false,
            label: kind.button_label(can_return_to_menu),
            version: None,
        },
    );
}
