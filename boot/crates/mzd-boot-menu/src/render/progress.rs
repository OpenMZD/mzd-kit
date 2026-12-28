// SPDX-License-Identifier: GPL-3.0-or-later
//! Progress screen body and standalone `/dev/fb0` frame renderers.

#![forbid(unsafe_code)]

use super::canvas::{wrap_lines, Canvas, Rect};
use super::modal_screens::render_action_complete;
use super::widgets::{
    draw_footer, draw_footer_custom, draw_header, draw_notice_lines, draw_os_inline_center,
    draw_os_transition_center, draw_row, InlineOsLabel, OsTransitionLabel, RowDensity, RowKind,
    RowSpec,
};
use super::{
    BODY_H, BODY_Y, COL_AMBER, COL_FG, COL_MUTED, COL_PROG_TRACK, PAD_X, ROW_TEXT_PAD, ROW_W,
    SCREEN_W,
};
use crate::font_inter::{INTER_BOLD_22, INTER_BOLD_28, INTER_REG_22};
use crate::state::{
    format_eta_secs, split_os_name_version, CompleteKind, MenuState, ProgressKind,
    FIRST_INSTALL_STEPS, INSTALL_STEPS, UNINSTALL_STEPS, UPGRADE_STEPS,
};

struct ProgressBodySpec<'a> {
    title_head: &'a str,
    title_ver: Option<&'a str>,
    title_transition: Option<(&'a str, &'a str)>,
    pct: u8,
    step_label: &'a str,
    eta_label: Option<&'a str>,
    multi_minute_p1_copy: bool,
    done: bool,
}

pub(super) fn render_progress_screen(
    c: &mut Canvas,
    state: &MenuState,
    kind: ProgressKind,
    step_idx: usize,
    pct_override: Option<u8>,
    eta_secs_override: Option<u16>,
) {
    draw_header(c, &state.version);
    let sha_transition = if matches!(kind, ProgressKind::Upgrading) {
        state.upgrade_sha_transition()
    } else {
        None
    };
    let (title_head, title_ver, steps, multi_minute) = match kind {
        ProgressKind::FirstTimeInstall => {
            let (usb_base, usb_ver) = state.usb_name_and_version();
            let head = if usb_base.is_empty() {
                "Installing".to_string()
            } else {
                format!("Installing {usb_base}")
            };
            (head, usb_ver, &FIRST_INSTALL_STEPS, true)
        }
        ProgressKind::Installing => {
            let (usb_base, usb_ver) = state.usb_name_and_version();
            let head = if usb_base.is_empty() {
                "Installing".to_string()
            } else {
                format!("Installing {usb_base}")
            };
            (head, usb_ver, &INSTALL_STEPS, false)
        }
        ProgressKind::Upgrading => {
            let (usb_base, usb_ver) = state.usb_name_and_version();
            let head = if usb_base.is_empty() {
                "Upgrading".to_string()
            } else {
                format!("Upgrading {usb_base}")
            };
            let ver = if sha_transition.is_some() {
                None
            } else {
                usb_ver
            };
            (head, ver, &UPGRADE_STEPS, false)
        }
        ProgressKind::Uninstalling => (
            "Restoring Factory".to_string(),
            None,
            &UNINSTALL_STEPS,
            true,
        ),
    };
    let st = steps[step_idx.min(steps.len() - 1)];
    if matches!(kind, ProgressKind::FirstTimeInstall) && multi_minute && !st.done {
        if let Some(tip) = state
            .usb
            .as_ref()
            .and_then(|u| u.install_tips.first())
            .map(String::as_str)
        {
            draw_footer_custom(c, tip);
        } else {
            draw_footer(c, false, false);
        }
    } else {
        draw_footer(c, false, false);
    }
    let pct = pct_override.unwrap_or(st.pct).min(100);
    let eta = format_eta_secs(eta_secs_override.or(st.eta_secs));
    render_progress_body(
        c,
        &ProgressBodySpec {
            title_head: &title_head,
            title_ver,
            title_transition: sha_transition
                .as_ref()
                .map(|(a, b)| (a.as_str(), b.as_str())),
            pct,
            step_label: st.label,
            eta_label: eta.as_deref(),
            multi_minute_p1_copy: multi_minute,
            done: st.done,
        },
    );
}

fn render_progress_body(c: &mut Canvas, spec: &ProgressBodySpec<'_>) {
    let show_acc_hint = spec.multi_minute_p1_copy && !spec.done;
    let title_h = 36;
    let caution_h = 28;
    let acc_h = if show_acc_hint { 28 } else { 0 };
    let bar_h = 12;
    let step_h = 28;
    let gap = if show_acc_hint { 18 } else { 22 };
    let total_h = title_h
        + gap
        + caution_h
        + if show_acc_hint { 6 + acc_h } else { 0 }
        + gap
        + bar_h
        + gap
        + step_h;
    let mut y = BODY_Y + (BODY_H - total_h) / 2;

    if let Some((left, right)) = spec.title_transition {
        draw_os_transition_center(
            c,
            Rect::new(0, y, SCREEN_W as i32, title_h),
            OsTransitionLabel {
                font: &INTER_BOLD_28,
                primary_col: COL_FG,
                ver_col: COL_MUTED,
                head: spec.title_head,
                left,
                right,
            },
        );
    } else {
        draw_os_inline_center(
            c,
            Rect::new(0, y, SCREEN_W as i32, title_h),
            InlineOsLabel {
                font: &INTER_BOLD_28,
                primary_col: COL_FG,
                ver_col: COL_MUTED,
                head: spec.title_head,
                version: spec.title_ver,
                suffix: None,
            },
        );
    }
    y += title_h + gap;

    let (caution, c_col) = if spec.done {
        ("Done.", COL_MUTED)
    } else if spec.multi_minute_p1_copy {
        ("Do not turn off the car or remove USB/SD.", COL_AMBER)
    } else {
        ("Do not turn off the car.", COL_AMBER)
    };
    c.draw_text_center(
        &INTER_REG_22,
        Rect::new(0, y, SCREEN_W as i32, caution_h),
        c_col,
        caution,
    );
    y += caution_h;

    if show_acc_hint {
        y += 6;
        c.draw_text_center(
            &INTER_REG_22,
            Rect::new(0, y, SCREEN_W as i32, acc_h),
            COL_MUTED,
            "Press brake or open driver door every 5 mins.",
        );
        y += acc_h;
    }
    y += gap;

    let track_w = 500;
    let pct_gap = 14;
    let pct_col_w = 56;
    let total_bar_w = track_w + pct_gap + pct_col_w;
    let track_x = (SCREEN_W as i32 - total_bar_w) / 2;
    c.fill_rounded_rect(track_x, y, track_w, bar_h, 6, COL_PROG_TRACK);
    if spec.pct > 0 {
        let fill_w = ((track_w * i32::from(spec.pct.min(100))) / 100).max(12);
        c.fill_rounded_rect(track_x, y, fill_w, bar_h, 6, COL_FG);
    }
    let pct_text = format!("{}%", spec.pct.min(100));
    c.draw_text_vcenter(
        &INTER_REG_22,
        track_x + track_w + pct_gap,
        y - 8,
        28,
        if spec.done { COL_FG } else { COL_MUTED },
        &pct_text,
    );
    y += bar_h + gap;

    let status_line = if spec.done {
        spec.step_label.to_string()
    } else if let Some(eta) = spec.eta_label {
        format!("{}  \u{00b7}  {eta}", spec.step_label)
    } else {
        spec.step_label.to_string()
    };
    let (s_font, s_col) = if spec.done {
        (&INTER_BOLD_22, COL_FG)
    } else {
        (&INTER_REG_22, COL_MUTED)
    };
    c.draw_text_center(
        s_font,
        Rect::new(0, y, SCREEN_W as i32, step_h),
        s_col,
        &status_line,
    );
}

/// Standalone progress frame specification shared by Linux DRM `mzd-boot` and Stock `3.0.35`
/// `/dev/fb0` Stage 2 / PID-1 flash-helper (zero duplicated font or renderer code).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StandaloneProgressFrame<'a> {
    pub kind: ProgressKind,
    pub os_name: &'a str,
    /// Optional `(from, to)` transition shown inline with a vector right arrow (`draw_right_arrow`)
    /// beside the progress heading (e.g. `("fe329cde", "aab38211")` on non-release upgrades).
    pub transition: Option<(&'a str, &'a str)>,
    pub pct: u8,
    pub step_label: &'a str,
    pub eta_label: Option<&'a str>,
    pub multi_minute_p1_copy: bool,
    pub done: bool,
    pub tip: Option<&'a str>,
    pub version: &'a str,
}

/// Render a standalone 800×480 `XRGB8888` progress screen via the single canonical `Canvas` +
/// `font_inter` renderer.
pub fn render_standalone_progress(spec: &StandaloneProgressFrame<'_>) -> Canvas {
    let mut c = Canvas::new();
    draw_header(&mut c, spec.version);
    if matches!(
        spec.kind,
        ProgressKind::FirstTimeInstall | ProgressKind::Installing
    ) && spec.multi_minute_p1_copy
        && !spec.done
    {
        if let Some(tip) = spec.tip {
            draw_footer_custom(&mut c, tip);
        }
    }
    let (title_head, title_ver, title_transition) = match spec.kind {
        ProgressKind::FirstTimeInstall | ProgressKind::Installing => {
            let (base, ver) = split_os_name_version(spec.os_name);
            let head = if base.is_empty() {
                "Installing".to_string()
            } else {
                format!("Installing {base}")
            };
            (head, ver, None)
        }
        ProgressKind::Upgrading => {
            let (base, ver) = split_os_name_version(spec.os_name);
            let head = if base.is_empty() {
                "Upgrading".to_string()
            } else {
                format!("Upgrading {base}")
            };
            let eff_ver = if spec.transition.is_some() { None } else { ver };
            (head, eff_ver, spec.transition)
        }
        ProgressKind::Uninstalling => ("Restoring Factory".to_string(), None, None),
    };
    render_progress_body(
        &mut c,
        &ProgressBodySpec {
            title_head: &title_head,
            title_ver,
            title_transition,
            pct: spec.pct,
            step_label: spec.step_label,
            eta_label: spec.eta_label,
            multi_minute_p1_copy: spec.multi_minute_p1_copy,
            done: spec.done,
        },
    );
    c
}

/// Render a calm 800×480 `XRGB8888` transition status screen (e.g. `"Returning to Mazda Connect..."`,
/// `"Starting Greenlight..."`) immediately on OS-boot exit actions so the screen
/// never appears frozen while unmounting, blanking LVDS, or triggering reset/kexec.
pub fn render_standalone_status(title: &str, subtitle: Option<&str>, version: &str) -> Canvas {
    let mut c = Canvas::new();
    draw_header(&mut c, version);
    let title_h = 36;
    let sub_h = 28;
    let total_h = if subtitle.is_some() {
        title_h + 10 + sub_h
    } else {
        title_h
    };
    let mut y = BODY_Y + (BODY_H - total_h) / 2;
    let fitted_title = Canvas::fit_text(&INTER_BOLD_28, title, ROW_W);
    c.draw_text_center(
        &INTER_BOLD_28,
        Rect::new(0, y, SCREEN_W as i32, title_h),
        COL_FG,
        &fitted_title,
    );
    if let Some(sub) = subtitle {
        y += title_h + 10;
        let fitted_sub = Canvas::fit_text(&INTER_REG_22, sub, ROW_W);
        c.draw_text_center(
            &INTER_REG_22,
            Rect::new(0, y, SCREEN_W as i32, sub_h),
            COL_MUTED,
            &fitted_sub,
        );
    }
    c
}

/// Render a standalone 800×480 `XRGB8888` Install/Update/Restore Complete screen (blank footer
/// while Restore waits for USB/SD removal; `OK  ·  Restart` once ready or on Install/Update).
pub fn render_standalone_complete(
    kind: CompleteKind,
    media_removed: bool,
    auto_restart_s: Option<u8>,
    version: &str,
) -> Canvas {
    let mut c = Canvas::new();
    draw_header(&mut c, version);
    if !kind.requires_media_removal() || media_removed {
        draw_footer_custom(&mut c, "OK  \u{00b7}  Restart");
    }
    render_action_complete(&mut c, kind, media_removed, auto_restart_s);
    c
}

/// Standalone calm error screen copy shared by Stock `3.0.35` `/dev/fb0` Stage 2 / PID-1 helper.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StandaloneErrorFrame<'a> {
    pub title: &'a str,
    pub reassurance: &'a str,
    pub detail: &'a str,
    pub button_label: &'a str,
    pub version: &'a str,
}

/// Render a standalone 800×480 `XRGB8888` calm error screen with reassurance + recovery guidance.
pub fn render_standalone_error(spec: &StandaloneErrorFrame<'_>) -> Canvas {
    let mut c = Canvas::new();
    draw_header(&mut c, spec.version);
    let footer = format!("OK  {}", spec.button_label);
    draw_footer_custom(&mut c, &footer);

    let h = RowDensity::Regular.height();
    let title_h = 34;
    let reass_h = 29;
    let body_max_w = ROW_W - 2 * ROW_TEXT_PAD;
    let detail_lines = wrap_lines(&INTER_REG_22, spec.detail, body_max_w);
    let detail_h = (detail_lines.len() as i32 * 29).max(29);
    let total_h = title_h + 12 + reass_h + 10 + detail_h + 26 + h;
    let mut y = BODY_Y + (BODY_H - total_h) / 2;

    c.draw_text_vcenter(
        &INTER_BOLD_28,
        PAD_X + ROW_TEXT_PAD,
        y,
        title_h,
        COL_FG,
        spec.title,
    );
    y += title_h + 12;
    c.draw_text_vcenter(
        &INTER_REG_22,
        PAD_X + ROW_TEXT_PAD,
        y,
        reass_h,
        COL_AMBER,
        spec.reassurance,
    );
    y += reass_h + 10;
    let drawn_h = draw_notice_lines(
        &mut c,
        PAD_X + ROW_TEXT_PAD,
        y,
        body_max_w,
        COL_MUTED,
        spec.detail,
    );
    y += drawn_h + 26;
    draw_row(
        &mut c,
        RowSpec {
            x: PAD_X,
            y,
            w: ROW_W,
            density: RowDensity::Regular,
            kind: RowKind::Normal,
            focused: true,
            starred: false,
            label: spec.button_label,
            version: None,
        },
    );
    c
}
