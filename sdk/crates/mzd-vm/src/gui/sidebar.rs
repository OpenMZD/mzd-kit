// SPDX-License-Identifier: GPL-3.0-or-later
//! Right-hand sidebar control groups (Commander, Audio, Vehicle) for the `mzd-vm` bench GUI.
#![forbid(unsafe_code)]

use super::media::perceptual_volume_fill;
use super::theme::{
    FONT_MEDIUM, FONT_REGULAR, FONT_SEMIBOLD, NativeTokens, SIDEBAR_W, adw_button_style,
    adw_progress_style, adw_slider_style, adw_suggested_button_style, adw_tinted_button_style,
    group_card_style, hairline_rule_style,
};
use super::views::{adw_btn, pref_switch_row};
use super::{Message, MzdVmGui};
use crate::sim_server::CameraProfile;
use iced::widget::{
    button, column, container, mouse_area, progress_bar, row, rule, slider, space, text,
};
use iced::{Alignment, Element, Length, Padding};
use mzd_protocol::{AudioStream, CarKey, MzdFlags, VehicleGear};

pub(super) fn view_commander_group<'a>(tok: NativeTokens) -> Element<'a, Message> {
    let heading = row![
        text("Commander")
            .size(12.5)
            .font(FONT_SEMIBOLD)
            .wrapping(text::Wrapping::None)
            .color(tok.text),
        space::horizontal(),
        text("Scroll or Arrows")
            .size(11.5)
            .wrapping(text::Wrapping::None)
            .color(tok.text_muted),
    ]
    .padding(Padding::from([0.0, 4.0]))
    .align_y(Alignment::Center);

    let dpad_row1 = row![
        adw_btn("CCW", Message::CommanderRotary(-1), tok),
        adw_btn(
            "↑",
            Message::ButtonTap(CarKey::CommanderUp, "Commander Up"),
            tok,
        ),
        adw_btn("CW", Message::CommanderRotary(1), tok),
    ]
    .spacing(6);

    let dpad_row2 = row![
        adw_btn(
            "←",
            Message::ButtonTap(CarKey::CommanderLeft, "Commander Left"),
            tok,
        ),
        button(
            text("OK")
                .size(12.5)
                .font(FONT_SEMIBOLD)
                .wrapping(text::Wrapping::None)
                .width(Length::Fill)
                .height(Length::Fill)
                .center(),
        )
        .width(Length::Fill)
        .height(Length::Fixed(31.0))
        .padding(0)
        .style(adw_suggested_button_style(tok))
        .on_press(Message::ButtonTap(CarKey::CommanderPush, "Commander Push")),
        adw_btn(
            "→",
            Message::ButtonTap(CarKey::CommanderRight, "Commander Right"),
            tok,
        ),
    ]
    .spacing(6);

    let dpad_row3 = row![
        adw_btn(
            "Back",
            Message::ButtonTap(CarKey::Back, "Back pressed"),
            tok,
        ),
        adw_btn(
            "↓",
            Message::ButtonTap(CarKey::CommanderDown, "Commander Down"),
            tok,
        ),
        adw_btn(
            "Home",
            Message::ButtonTap(CarKey::Home, "Home pressed"),
            tok,
        ),
    ]
    .spacing(6);

    let shortcuts = row![
        adw_btn("Nav", Message::ButtonTap(CarKey::Nav, "Nav pressed"), tok),
        adw_btn(
            "Music",
            Message::ButtonTap(CarKey::Music, "Music pressed"),
            tok,
        ),
        adw_btn(
            "Favorites",
            Message::ButtonTap(CarKey::Favorites, "Favorites pressed"),
            tok,
        ),
    ]
    .spacing(6);

    let card = container(
        column![
            dpad_row1,
            dpad_row2,
            dpad_row3,
            rule::horizontal(1).style(hairline_rule_style(tok.divider)),
            shortcuts,
        ]
        .spacing(7),
    )
    .width(Length::Fixed(SIDEBAR_W))
    .padding(10)
    .style(group_card_style(tok));

    mouse_area(column![heading, card].spacing(6))
        .on_scroll(Message::CommanderScroll)
        .into()
}

pub(super) fn view_audio_group(gui: &MzdVmGui, tok: NativeTokens) -> Element<'_, Message> {
    let snap = &gui.snap;
    let muted = snap.has_flag(MzdFlags::MUTED);
    let stream_name = match AudioStream::try_from(snap.active_stream) {
        Ok(AudioStream::Media) => "Media",
        Ok(AudioStream::Nav) => "Navigation",
        Ok(AudioStream::Voice) => "Voice",
        Ok(AudioStream::Call) => "Call",
        Ok(AudioStream::Chime) => "Chime",
        Err(_) => "Media",
    };
    let status_label = if muted {
        format!("{}/{} · Muted", snap.volume, snap.max_volume)
    } else {
        format!("{}/{} · {stream_name}", snap.volume, snap.max_volume)
    };

    let heading = row![
        text("Audio")
            .size(12.5)
            .font(FONT_SEMIBOLD)
            .wrapping(text::Wrapping::None)
            .color(tok.text),
        space::horizontal(),
        text(status_label)
            .size(12.0)
            .font(FONT_REGULAR)
            .wrapping(text::Wrapping::None)
            .color(tok.text_muted),
    ]
    .padding(Padding::from([0.0, 4.0]))
    .align_y(Alignment::Center);

    let bar_fill = if muted { tok.text_muted } else { tok.accent };
    let bar = progress_bar(
        0.0..=1.0,
        perceptual_volume_fill(snap.volume, snap.max_volume),
    )
    .girth(6.0)
    .style(adw_progress_style(tok.track_bg, bar_fill));

    let controls = row![
        adw_btn("−", Message::VolumeRotary(-1), tok),
        adw_btn(if muted { "Unmute" } else { "Mute" }, Message::MuteTap, tok),
        adw_btn("+", Message::VolumeRotary(1), tok),
    ]
    .spacing(6);

    let card = container(column![bar, controls].spacing(9))
        .width(Length::Fixed(SIDEBAR_W))
        .padding(10)
        .style(group_card_style(tok));

    mouse_area(column![heading, card].spacing(6))
        .on_scroll(Message::VolumeScroll)
        .into()
}

fn view_camera_signal_row<'a>(
    camera_sig_state: u8,
    profile: Option<CameraProfile>,
    tok: NativeTokens,
) -> Element<'a, Message> {
    let cam_btn: Element<'a, Message> = match camera_sig_state {
        2 => button(
            text("Locked")
                .size(12.0)
                .font(FONT_SEMIBOLD)
                .wrapping(text::Wrapping::None),
        )
        .padding(Padding::from([4.0, 12.0]))
        .style(adw_tinted_button_style(
            tok.success_btn_bg,
            tok.success_btn_hover,
        ))
        .on_press(Message::CycleCamera)
        .into(),
        1 => button(
            text("No Signal")
                .size(12.0)
                .font(FONT_SEMIBOLD)
                .wrapping(text::Wrapping::None),
        )
        .padding(Padding::from([4.0, 12.0]))
        .style(adw_tinted_button_style(
            tok.danger_btn_bg,
            tok.danger_btn_hover,
        ))
        .on_press(Message::CycleCamera)
        .into(),
        _ => button(
            text("Auto")
                .size(12.0)
                .font(FONT_MEDIUM)
                .wrapping(text::Wrapping::None),
        )
        .padding(Padding::from([4.0, 12.0]))
        .style(adw_button_style(tok))
        .on_press(Message::CycleCamera)
        .into(),
    };

    let camera_controls: Element<'a, Message> = if profile == Some(CameraProfile::Surround) {
        let view_btn = button(
            text("360° View (V)")
                .size(12.0)
                .font(FONT_MEDIUM)
                .wrapping(text::Wrapping::None),
        )
        .padding(Padding::from([4.0, 10.0]))
        .style(adw_button_style(tok))
        .on_press(Message::CameraView);
        row![view_btn, cam_btn]
            .spacing(6)
            .align_y(Alignment::Center)
            .into()
    } else {
        cam_btn
    };
    let signal_row = row![
        text(if profile.is_some() {
            "Signal"
        } else {
            "Camera Signal"
        })
        .size(13.0)
        .font(FONT_REGULAR)
        .wrapping(text::Wrapping::None)
        .color(tok.text),
        space::horizontal(),
        camera_controls,
    ]
    .align_y(Alignment::Center);

    if let Some(current) = profile {
        let option = |label: &'static str, value| {
            let choice = button(
                text(label)
                    .size(12.0)
                    .font(FONT_MEDIUM)
                    .wrapping(text::Wrapping::None)
                    .width(Length::Fill)
                    .center(),
            )
            .width(Length::Fixed(94.0))
            .padding(Padding::from([5.0, 0.0]))
            .on_press(Message::SetCameraProfile(value));
            if current == value {
                choice.style(adw_suggested_button_style(tok))
            } else {
                choice.style(adw_button_style(tok))
            }
        };
        let camera_row = row![
            text("Camera").size(13.0).font(FONT_REGULAR).color(tok.text),
            space::horizontal(),
            option("Rear only", CameraProfile::Rear),
            option("360°", CameraProfile::Surround),
        ]
        .spacing(4)
        .align_y(Alignment::Center);
        container(column![camera_row, signal_row.height(Length::Fixed(25.0))].spacing(5))
            .padding(Padding::from([6.0, 12.0]))
            .into()
    } else {
        container(signal_row)
            .padding(Padding::from([7.0, 12.0]))
            .into()
    }
}

fn view_parking_gear_row<'a>(
    current_gear: u8,
    speed_kph: f32,
    tok: NativeTokens,
) -> Element<'a, Message> {
    let gear = |label: &'static str, value: VehicleGear| {
        let choice = button(
            text(label)
                .size(12.5)
                .font(FONT_SEMIBOLD)
                .width(Length::Fill)
                .center(),
        )
        .width(Length::Fixed(44.0))
        .padding([5.0, 0.0])
        .on_press(Message::ParkingGear(value));
        if current_gear == value as u8 {
            choice.style(adw_suggested_button_style(tok))
        } else {
            choice.style(adw_button_style(tok))
        }
    };
    let speed = button(
        text(format!("{speed_kph:.0} km/h"))
            .size(12.0)
            .font(FONT_MEDIUM)
            .width(Length::Fill)
            .center(),
    )
    .width(Length::Fixed(75.0))
    .padding([5.0, 0.0])
    .style(adw_button_style(tok))
    .on_press(Message::ParkingSpeed);
    container(
        row![
            text("Gear").size(13.0).font(FONT_REGULAR).color(tok.text),
            space::horizontal(),
            gear("P", VehicleGear::Park),
            gear("R", VehicleGear::Reverse),
            gear("D", VehicleGear::Drive),
            speed,
        ]
        .spacing(4)
        .align_y(Alignment::Center),
    )
    .padding([6.0, 12.0])
    .into()
}

fn view_steering_row<'a>(steering_deg_x10: i16, tok: NativeTokens) -> Element<'a, Message> {
    let steer_deg = ((f32::from(steering_deg_x10) * 0.1).round() as i32).clamp(-45, 45);
    let steer_txt = if steer_deg == 0 {
        "0°".to_string()
    } else {
        format!("{steer_deg:+}°")
    };

    let mut steer_header = row![
        text("Steering")
            .size(13.0)
            .font(FONT_REGULAR)
            .wrapping(text::Wrapping::None)
            .color(tok.text),
        space::horizontal(),
        text(steer_txt)
            .size(12.5)
            .font(FONT_SEMIBOLD)
            .wrapping(text::Wrapping::None)
            .color(if steer_deg == 0 { tok.text } else { tok.accent }),
    ]
    .spacing(8)
    .align_y(Alignment::Center);

    if steer_deg != 0 {
        steer_header = steer_header.push(
            button(
                text("Center")
                    .size(11.0)
                    .font(FONT_MEDIUM)
                    .wrapping(text::Wrapping::None),
            )
            .padding(Padding::from([2.0, 8.0]))
            .style(adw_button_style(tok))
            .on_press(Message::ResetSteering),
        );
    }

    let steer_slider = slider(-45..=45, steer_deg, Message::SetSteering)
        .step(1)
        .width(Length::Fill)
        .style(adw_slider_style(tok));

    container(column![steer_header, steer_slider].spacing(6))
        .padding(Padding::from([8.0, 12.0]))
        .into()
}

pub(super) fn view_vehicle_group(gui: &MzdVmGui, tok: NativeTokens) -> Element<'_, Message> {
    let snap = &gui.snap;
    let rev_on = snap.is_reverse();

    let heading = row![
        text("Vehicle")
            .size(12.5)
            .font(FONT_SEMIBOLD)
            .wrapping(text::Wrapping::None)
            .color(tok.text),
        space::horizontal(),
        text(if rev_on { "Reverse Active" } else { "Ready" })
            .size(11.5)
            .font(if rev_on { FONT_SEMIBOLD } else { FONT_REGULAR })
            .wrapping(text::Wrapping::None)
            .color(if rev_on {
                tok.danger_fg
            } else {
                tok.text_muted
            }),
    ]
    .padding(Padding::from([0.0, 4.0]))
    .align_y(Alignment::Center);

    let profile = gui.camera_profile();
    let rev_row = if profile.is_some() {
        view_parking_gear_row(snap.gear, snap.speed_kph(), tok)
    } else {
        pref_switch_row(
            "Reverse (Gear R)",
            rev_on,
            tok.danger_btn_bg,
            tok,
            Message::SetReverse,
        )
    };

    let card = container(column![
        rev_row,
        rule::horizontal(1).style(hairline_rule_style(tok.divider)),
        pref_switch_row(
            "Night Mode",
            snap.is_night_mode(),
            tok.accent,
            tok,
            Message::SetNight,
        ),
        rule::horizontal(1).style(hairline_rule_style(tok.divider)),
        pref_switch_row(
            "ACC Ignition",
            snap.is_acc_on(),
            tok.success_btn_bg,
            tok,
            Message::SetAcc,
        ),
        rule::horizontal(1).style(hairline_rule_style(tok.divider)),
        view_camera_signal_row(snap.camera_sig_state, profile, tok),
        rule::horizontal(1).style(hairline_rule_style(tok.divider)),
        view_steering_row(snap.steering_deg_x10, tok),
    ])
    .width(Length::Fixed(SIDEBAR_W))
    .style(group_card_style(tok));

    column![heading, card].spacing(6).into()
}
