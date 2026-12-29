// SPDX-License-Identifier: GPL-3.0-or-later
//! Adwaita / COSMIC top-level shell, headerbar, display viewport, telemetry footer, and shared
//! widget helpers for the `mzd-vm` native bench window.
#![forbid(unsafe_code)]

use super::media::{ScreenTouchOverlay, guest_frame_number};
use super::sidebar::{view_audio_group, view_commander_group, view_vehicle_group};
use super::theme::{
    BODY_H, DISPLAY_BEZEL_PAD, DISPLAY_H, DISPLAY_W, FONT_MEDIUM, FONT_REGULAR, FONT_SEMIBOLD,
    HEADER_H, LEFT_COL_W, NativeTokens, SIDEBAR_W, adw_button_style, adw_suggested_button_style,
    adw_switch_style, group_card_style, hairline_rule_style, headerbar_style, screen_frame_style,
    status_pill_style, window_canvas_style,
};
use super::{DISPLAY_FILTER, Message, MzdVmGui, ToastTone};
use crate::render::FrameSource;
use iced::widget::{
    button, canvas, column, container, image, row, rule, space, stack, text, toggler,
};
use iced::{Alignment, Color, ContentFit, Element, Length, Padding};
use mzd_protocol::MzdFlags;
use std::sync::Arc;

pub(super) fn view_app(gui: &MzdVmGui) -> Element<'_, Message> {
    let tok = gui.theme_state.tokens();

    let left_col = column![
        view_display_viewport(gui, tok),
        view_telemetry_card(gui, tok),
    ]
    .spacing(12)
    .width(Length::Fixed(LEFT_COL_W))
    .height(Length::Fixed(BODY_H));

    let sidebar = column![
        view_commander_group(tok),
        view_audio_group(gui, tok),
        view_vehicle_group(gui, tok),
    ]
    .spacing(if gui.camera_selector.is_some() { 8 } else { 12 })
    .width(Length::Fixed(SIDEBAR_W))
    .height(Length::Fixed(BODY_H));

    let body = container(
        row![left_col, sidebar]
            .spacing(16)
            .align_y(Alignment::Start),
    )
    .width(Length::Fill)
    .height(Length::Fill)
    .center_x(Length::Fill)
    .center_y(Length::Fill)
    .padding(16);

    let root = column![
        view_headerbar(gui, tok),
        rule::horizontal(1).style(hairline_rule_style(tok.divider)),
        body,
    ];

    container(root)
        .width(Length::Fill)
        .height(Length::Fill)
        .style(window_canvas_style(tok))
        .into()
}

fn view_headerbar(gui: &MzdVmGui, tok: NativeTokens) -> Element<'_, Message> {
    let (src_label, src_fg, src_bg) = match gui.hud.source {
        FrameSource::Guest(seq) => (
            format!("Frame #{}", guest_frame_number(seq)),
            tok.text_muted,
            tok.pill_neutral_bg,
        ),
        FrameSource::ReverseFailover => ("Backup Cam".to_string(), tok.danger_fg, tok.danger_bg),
        FrameSource::BootPrompt => (
            "USB Boot Prompt".to_string(),
            tok.warning_fg,
            tok.warning_bg,
        ),
        FrameSource::Waiting => ("Standby".to_string(), tok.text_muted, tok.pill_neutral_bg),
        FrameSource::Stopped => (
            if gui.snap.is_acc_on() {
                "Offline".to_string()
            } else {
                "ACC Off".to_string()
            },
            tok.text_muted,
            tok.pill_neutral_bg,
        ),
    };

    let hud_fps = gui.hud.fps;
    let (fps_fg, fps_bg) = if hud_fps >= 50 {
        (tok.success_fg, tok.success_bg)
    } else if hud_fps > 0 {
        (tok.text, tok.pill_neutral_bg)
    } else {
        (tok.text_muted, tok.pill_neutral_bg)
    };
    let fps_pill = container(
        text(format!("{hud_fps} fps"))
            .size(11.5)
            .font(FONT_SEMIBOLD)
            .wrapping(text::Wrapping::None)
            .color(fps_fg),
    )
    .width(Length::Fixed(62.0))
    .align_x(iced::alignment::Horizontal::Center)
    .padding(Padding::from([4.0, 8.0]))
    .style(status_pill_style(fps_bg));

    let (health_label, health_fg, health_bg) = if let Some(code) = gui.guest.state.exit_code() {
        if code != 0 && gui.snap.is_acc_on() {
            ("Stopped", tok.danger_fg, tok.danger_bg)
        } else {
            ("Stopped", tok.text_muted, tok.pill_neutral_bg)
        }
    } else if gui.guest.healthy {
        ("Healthy", tok.success_fg, tok.success_bg)
    } else {
        ("Booting", tok.warning_fg, tok.warning_bg)
    };

    let logs_btn = button(
        text("Save Logs")
            .size(12.5)
            .font(FONT_MEDIUM)
            .wrapping(text::Wrapping::None)
            .height(Length::Fill)
            .center(),
    )
    .height(Length::Fixed(30.0))
    .padding(Padding::from([0.0, 12.0]))
    .style(adw_button_style(tok))
    .on_press(Message::SaveLogs);

    let save_btn = button(
        text("Save PNG")
            .size(12.5)
            .font(FONT_SEMIBOLD)
            .wrapping(text::Wrapping::None)
            .height(Length::Fill)
            .center(),
    )
    .height(Length::Fixed(30.0))
    .padding(Padding::from([0.0, 14.0]))
    .style(adw_suggested_button_style(tok))
    .on_press(Message::SaveScreenshot);

    let mut header_row = row![
        text("Mazda Connect Gen-1")
            .size(14.0)
            .font(FONT_SEMIBOLD)
            .wrapping(text::Wrapping::None)
            .color(tok.text),
        text(format!("800×480  ·  {}", gui.guest_id))
            .size(12.5)
            .font(FONT_REGULAR)
            .wrapping(text::Wrapping::None)
            .color(tok.text_muted),
        space::horizontal(),
        fps_pill,
        status_pill(src_label, src_fg, src_bg),
        status_pill(health_label.to_string(), health_fg, health_bg),
    ]
    .spacing(8)
    .align_y(Alignment::Center);

    if gui.guest.has_managed_guest {
        let restart_btn = button(
            text("Restart OS")
                .size(12.5)
                .font(FONT_MEDIUM)
                .wrapping(text::Wrapping::None)
                .height(Length::Fill)
                .center(),
        )
        .height(Length::Fixed(30.0))
        .padding(Padding::from([0.0, 12.0]))
        .style(adw_button_style(tok))
        .on_press(Message::RestartGuest);
        header_row = header_row.push(restart_btn);
    }

    header_row = header_row.push(logs_btn).push(save_btn);

    container(header_row)
        .width(Length::Fill)
        .height(Length::Fixed(HEADER_H))
        .padding(Padding::from([0.0, 16.0]))
        .align_y(iced::alignment::Vertical::Center)
        .style(headerbar_style(tok))
        .into()
}

fn view_display_viewport(gui: &MzdVmGui, tok: NativeTokens) -> Element<'_, Message> {
    let screen_img = image(&gui.frames.display_handle)
        .width(Length::Fixed(DISPLAY_W))
        .height(Length::Fixed(DISPLAY_H))
        .content_fit(ContentFit::Fill)
        .filter_method(DISPLAY_FILTER);

    let touch_overlay = canvas(ScreenTouchOverlay {
        injector: Arc::clone(&gui.injector),
    })
    .width(Length::Fixed(DISPLAY_W))
    .height(Length::Fixed(DISPLAY_H));

    container(stack![screen_img, touch_overlay])
        .padding(DISPLAY_BEZEL_PAD)
        .style(screen_frame_style(tok))
        .into()
}

fn view_telemetry_card(gui: &MzdVmGui, tok: NativeTokens) -> Element<'_, Message> {
    let snap = &gui.snap;
    let gear_str = match snap.gear {
        1 => "Park",
        2 => "Reverse",
        3 => "Neutral",
        4 => "Drive",
        5 => "Low",
        _ => "Unknown",
    };
    let gear_col = match snap.gear {
        2 => tok.danger_fg,
        4 => tok.success_fg,
        _ => tok.text,
    };

    let muted = snap.has_flag(MzdFlags::MUTED);
    let vol_str = if muted {
        format!("Muted ({})", snap.volume)
    } else {
        format!("{}/{}", snap.volume, snap.max_volume)
    };
    let vol_col = if muted { tok.text_muted } else { tok.text };
    let batt_col = if snap.battery_mv > 0 && snap.battery_mv < 11_500 {
        tok.warning_fg
    } else {
        tok.text
    };

    let telemetry_row = row![
        stat_item("Gear", gear_str.to_string(), gear_col, tok.text_muted),
        text("·").size(12.0).color(tok.text_muted),
        stat_item(
            "Speed",
            format!("{:.1} km/h", snap.speed_kph()),
            tok.text,
            tok.text_muted,
        ),
        text("·").size(12.0).color(tok.text_muted),
        stat_item("Volume", vol_str, vol_col, tok.text_muted),
        text("·").size(12.0).color(tok.text_muted),
        stat_item(
            "Backlight",
            format!("{}%", snap.backlight_pct),
            tok.text,
            tok.text_muted,
        ),
        text("·").size(12.0).color(tok.text_muted),
        stat_item(
            "Battery",
            format!("{:.1} V", f32::from(snap.battery_mv) / 1000.0),
            batt_col,
            tok.text_muted,
        ),
        text("·").size(12.0).color(tok.text_muted),
        text(if snap.has_flag(MzdFlags::BOSE_AMP) {
            "Bose"
        } else {
            "Standard"
        })
        .size(12.0)
        .font(FONT_MEDIUM)
        .color(tok.text_muted),
        space::horizontal(),
        text(format!("State #{}", gui.hud.state_seq))
            .size(12.0)
            .font(FONT_REGULAR)
            .color(tok.text_muted),
    ]
    .spacing(7)
    .align_y(Alignment::Center);

    let footer_row: Element<'_, Message> = if let Some((msg, tone)) = gui.log.active_toast() {
        let col = match tone {
            ToastTone::Success => tok.success_fg,
            ToastTone::Info => tok.accent,
            ToastTone::Alert => tok.danger_fg,
        };
        text(msg)
            .size(12.0)
            .font(FONT_SEMIBOLD)
            .wrapping(text::Wrapping::None)
            .color(col)
            .into()
    } else {
        text(if gui.camera_selector.is_some() {
            "P Park · R Reverse · D Drive · K Speed · V View · Enter Cycle · Esc Back · C Camera · S PNG"
        } else {
            "Shortcuts: S PNG · L Logs · R Reverse · N Night · A ACC · M Mute · Arrows/Enter Commander · Esc/Bksp Back · [ ] Dial · -/+ Volume"
        })
            .size(11.5)
            .font(FONT_REGULAR)
            .wrapping(text::Wrapping::None)
            .color(tok.text_muted)
            .into()
    };

    container(column![telemetry_row, footer_row].spacing(6))
        .width(Length::Fixed(LEFT_COL_W))
        .height(Length::Fixed(62.0))
        .padding(Padding::from([9.0, 14.0]))
        .style(group_card_style(tok))
        .into()
}

fn status_pill<'a>(label: String, fg: Color, bg: Color) -> Element<'a, Message> {
    container(
        text(label)
            .size(11.5)
            .font(FONT_SEMIBOLD)
            .wrapping(text::Wrapping::None)
            .color(fg),
    )
    .padding(Padding::from([4.0, 10.0]))
    .style(status_pill_style(bg))
    .into()
}

pub(super) fn adw_btn<'a>(
    label: &'static str,
    msg: Message,
    tok: NativeTokens,
) -> Element<'a, Message> {
    button(
        text(label)
            .size(12.5)
            .font(FONT_MEDIUM)
            .wrapping(text::Wrapping::None)
            .width(Length::Fill)
            .height(Length::Fill)
            .center(),
    )
    .width(Length::Fill)
    .height(Length::Fixed(31.0))
    .padding(0)
    .style(adw_button_style(tok))
    .on_press(msg)
    .into()
}

pub(super) fn pref_switch_row<'a>(
    label: &'static str,
    is_on: bool,
    on_color: Color,
    tok: NativeTokens,
    on_toggle: fn(bool) -> Message,
) -> Element<'a, Message> {
    container(
        row![
            text(label)
                .size(13.0)
                .font(FONT_REGULAR)
                .wrapping(text::Wrapping::None)
                .color(tok.text),
            space::horizontal(),
            toggler(is_on)
                .on_toggle(on_toggle)
                .size(20.0)
                .style(adw_switch_style(tok, on_color)),
        ]
        .align_y(Alignment::Center),
    )
    .padding(Padding::from([8.0, 12.0]))
    .into()
}

fn stat_item<'a>(
    label: &'static str,
    value: String,
    val_col: Color,
    muted_col: Color,
) -> Element<'a, Message> {
    row![
        text(label)
            .size(12.0)
            .font(FONT_REGULAR)
            .wrapping(text::Wrapping::None)
            .color(muted_col),
        text(value)
            .size(12.0)
            .font(FONT_SEMIBOLD)
            .wrapping(text::Wrapping::None)
            .color(val_col),
    ]
    .spacing(4)
    .align_y(Alignment::Center)
    .into()
}
