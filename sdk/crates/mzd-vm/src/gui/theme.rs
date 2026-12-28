// SPDX-License-Identifier: GPL-3.0-or-later
//! GNOME Adwaita / COSMIC adaptive Light & Dark tokens and zero-shadow widget styles.
#![forbid(unsafe_code)]

use crate::render::{CMU_H, CMU_W};
use iced::border::{self, Radius};
use iced::font::{Family, Weight};
use iced::theme::Palette;
use iced::widget::{button, container, progress_bar, rule, slider, toggler};
use iced::{Background, Border, Color, Font, Shadow, Theme};

pub(super) const HEADER_H: f32 = 48.0;
pub(super) const WIN_W: f32 = 1160.0;
pub(super) const WIN_H: f32 = 648.0;
pub(super) const MIN_WIN_W: f32 = 980.0;
pub(super) const MIN_WIN_H: f32 = 560.0;

pub(super) const DISPLAY_W: f32 = CMU_W as f32;
pub(super) const DISPLAY_H: f32 = CMU_H as f32;
pub(super) const DISPLAY_BEZEL_PAD: f32 = 4.0;
pub(super) const LEFT_COL_W: f32 = DISPLAY_W + DISPLAY_BEZEL_PAD * 2.0;
pub(super) const SIDEBAR_W: f32 = 304.0;
pub(super) const BODY_H: f32 = DISPLAY_H + DISPLAY_BEZEL_PAD * 2.0 + 12.0 + 62.0;

pub(super) const FONT_REGULAR: Font = Font::DEFAULT;

pub(super) const FONT_MEDIUM: Font = Font {
    family: Family::SansSerif,
    weight: Weight::Medium,
    ..Font::DEFAULT
};

pub(super) const FONT_SEMIBOLD: Font = Font {
    family: Family::SansSerif,
    weight: Weight::Semibold,
    ..Font::DEFAULT
};

#[derive(Debug, Clone, Copy)]
pub(super) struct NativeTokens {
    pub(super) window_bg: Color,
    pub(super) header_bg: Color,
    pub(super) card_bg: Color,
    pub(super) border: Color,
    pub(super) divider: Color,
    pub(super) btn_bg: Color,
    pub(super) btn_hover: Color,
    pub(super) btn_press: Color,
    pub(super) btn_border: Color,
    pub(super) accent: Color,
    pub(super) accent_hover: Color,
    pub(super) accent_press: Color,
    pub(super) text: Color,
    pub(super) text_muted: Color,
    pub(super) pill_neutral_bg: Color,
    pub(super) success_fg: Color,
    pub(super) success_bg: Color,
    pub(super) warning_fg: Color,
    pub(super) warning_bg: Color,
    pub(super) danger_fg: Color,
    pub(super) danger_bg: Color,
    pub(super) danger_btn_bg: Color,
    pub(super) danger_btn_hover: Color,
    pub(super) success_btn_bg: Color,
    pub(super) success_btn_hover: Color,
    pub(super) switch_off: Color,
    pub(super) track_bg: Color,
    pub(super) thumb_border: Color,
}

impl NativeTokens {
    pub(super) const fn dark() -> Self {
        Self {
            window_bg: Color::from_rgb(0.141, 0.141, 0.141),
            header_bg: Color::from_rgb(0.173, 0.173, 0.173),
            card_bg: Color::from_rgb(0.188, 0.188, 0.188),
            border: Color::from_rgb(0.247, 0.247, 0.247),
            divider: Color::from_rgb(0.243, 0.243, 0.243),
            btn_bg: Color::from_rgb(0.235, 0.235, 0.235),
            btn_hover: Color::from_rgb(0.278, 0.278, 0.278),
            btn_press: Color::from_rgb(0.200, 0.200, 0.200),
            btn_border: Color::from_rgb(0.286, 0.286, 0.286),
            accent: Color::from_rgb(0.208, 0.518, 0.894),
            accent_hover: Color::from_rgb(0.286, 0.576, 0.918),
            accent_press: Color::from_rgb(0.165, 0.447, 0.788),
            text: Color::from_rgb(0.949, 0.949, 0.949),
            text_muted: Color::from_rgb(0.651, 0.651, 0.651),
            pill_neutral_bg: Color::from_rgb(0.235, 0.235, 0.235),
            success_fg: Color::from_rgb(0.341, 0.890, 0.537),
            success_bg: Color::from_rgb(0.125, 0.235, 0.173),
            warning_fg: Color::from_rgb(0.973, 0.894, 0.361),
            warning_bg: Color::from_rgb(0.247, 0.208, 0.102),
            danger_fg: Color::from_rgb(1.000, 0.482, 0.388),
            danger_bg: Color::from_rgb(0.282, 0.122, 0.133),
            danger_btn_bg: Color::from_rgb(0.753, 0.110, 0.157),
            danger_btn_hover: Color::from_rgb(0.878, 0.106, 0.141),
            success_btn_bg: Color::from_rgb(0.149, 0.635, 0.412),
            success_btn_hover: Color::from_rgb(0.180, 0.761, 0.494),
            switch_off: Color::from_rgb(0.302, 0.302, 0.302),
            track_bg: Color::from_rgb(0.275, 0.275, 0.275),
            thumb_border: Color::from_rgb(0.188, 0.188, 0.188),
        }
    }

    pub(super) const fn light() -> Self {
        Self {
            window_bg: Color::from_rgb(0.980, 0.980, 0.980),
            header_bg: Color::from_rgb(1.000, 1.000, 1.000),
            card_bg: Color::from_rgb(1.000, 1.000, 1.000),
            border: Color::from_rgb(0.878, 0.878, 0.878),
            divider: Color::from_rgb(0.914, 0.914, 0.914),
            btn_bg: Color::from_rgb(0.922, 0.922, 0.922),
            btn_hover: Color::from_rgb(0.878, 0.878, 0.878),
            btn_press: Color::from_rgb(0.824, 0.824, 0.824),
            btn_border: Color::from_rgb(0.843, 0.843, 0.843),
            accent: Color::from_rgb(0.208, 0.518, 0.894),
            accent_hover: Color::from_rgb(0.110, 0.443, 0.847),
            accent_press: Color::from_rgb(0.102, 0.373, 0.706),
            text: Color::from_rgb(0.141, 0.141, 0.141),
            text_muted: Color::from_rgb(0.369, 0.369, 0.369),
            pill_neutral_bg: Color::from_rgb(0.922, 0.922, 0.922),
            success_fg: Color::from_rgb(0.118, 0.525, 0.337),
            success_bg: Color::from_rgb(0.890, 0.965, 0.925),
            warning_fg: Color::from_rgb(0.659, 0.349, 0.000),
            warning_bg: Color::from_rgb(0.996, 0.953, 0.863),
            danger_fg: Color::from_rgb(0.753, 0.110, 0.157),
            danger_bg: Color::from_rgb(0.992, 0.910, 0.918),
            danger_btn_bg: Color::from_rgb(0.753, 0.110, 0.157),
            danger_btn_hover: Color::from_rgb(0.647, 0.114, 0.176),
            success_btn_bg: Color::from_rgb(0.149, 0.635, 0.412),
            success_btn_hover: Color::from_rgb(0.118, 0.525, 0.337),
            switch_off: Color::from_rgb(0.808, 0.808, 0.808),
            track_bg: Color::from_rgb(0.867, 0.867, 0.867),
            thumb_border: Color::from_rgb(0.745, 0.745, 0.745),
        }
    }

    pub(super) const fn for_mode(light: bool) -> Self {
        if light { Self::light() } else { Self::dark() }
    }
}

pub(super) fn adwaita_theme(light: bool) -> Theme {
    let tok = NativeTokens::for_mode(light);
    Theme::custom(
        if light {
            "AdwaitaLight".to_string()
        } else {
            "AdwaitaDark".to_string()
        },
        Palette {
            background: tok.window_bg,
            text: tok.text,
            primary: tok.accent,
            success: tok.success_fg,
            warning: tok.warning_fg,
            danger: tok.danger_fg,
        },
    )
}

pub(super) fn resolve_env_theme_override() -> Option<bool> {
    let v = std::env::var("ICED_THEME").ok()?;
    if v.eq_ignore_ascii_case("light") {
        Some(true)
    } else if v.eq_ignore_ascii_case("dark") {
        Some(false)
    } else {
        None
    }
}

pub(super) fn window_canvas_style(tok: NativeTokens) -> impl Fn(&Theme) -> container::Style {
    move |_| container::Style {
        background: Some(Background::Color(tok.window_bg)),
        text_color: Some(tok.text),
        shadow: Shadow::default(),
        snap: true,
        ..container::Style::default()
    }
}

pub(super) fn headerbar_style(tok: NativeTokens) -> impl Fn(&Theme) -> container::Style {
    move |_| container::Style {
        background: Some(Background::Color(tok.header_bg)),
        text_color: Some(tok.text),
        shadow: Shadow::default(),
        snap: true,
        ..container::Style::default()
    }
}

pub(super) fn group_card_style(tok: NativeTokens) -> impl Fn(&Theme) -> container::Style {
    move |_| container::Style {
        background: Some(Background::Color(tok.card_bg)),
        text_color: Some(tok.text),
        border: Border {
            color: tok.border,
            width: 1.0,
            radius: Radius::from(12.0),
        },
        shadow: Shadow::default(),
        snap: true,
    }
}

pub(super) fn screen_frame_style(tok: NativeTokens) -> impl Fn(&Theme) -> container::Style {
    move |_| container::Style {
        background: Some(Background::Color(Color::from_rgb(0.055, 0.055, 0.063))),
        border: Border {
            color: tok.border,
            width: 1.0,
            radius: Radius::from(8.0),
        },
        shadow: Shadow::default(),
        snap: true,
        ..container::Style::default()
    }
}

pub(super) fn status_pill_style(bg: Color) -> impl Fn(&Theme) -> container::Style {
    move |_| container::Style {
        background: Some(Background::Color(bg)),
        border: Border {
            radius: Radius::from(999.0),
            ..Border::default()
        },
        shadow: Shadow::default(),
        snap: true,
        ..container::Style::default()
    }
}

pub(super) fn hairline_rule_style(color: Color) -> impl Fn(&Theme) -> rule::Style {
    move |_| rule::Style {
        color,
        radius: Radius::from(0.0),
        fill_mode: rule::FillMode::Full,
        snap: true,
    }
}

pub(super) fn adw_button_style(
    tok: NativeTokens,
) -> impl Fn(&Theme, button::Status) -> button::Style {
    move |_, status| {
        let bg = match status {
            button::Status::Active => tok.btn_bg,
            button::Status::Hovered => tok.btn_hover,
            button::Status::Pressed => tok.btn_press,
            button::Status::Disabled => tok.card_bg,
        };
        button::Style {
            background: Some(Background::Color(bg)),
            text_color: if matches!(status, button::Status::Disabled) {
                tok.text_muted
            } else {
                tok.text
            },
            border: Border {
                color: tok.btn_border,
                width: 1.0,
                radius: Radius::from(8.0),
            },
            shadow: Shadow::default(),
            snap: true,
        }
    }
}

pub(super) fn adw_suggested_button_style(
    tok: NativeTokens,
) -> impl Fn(&Theme, button::Status) -> button::Style {
    move |_, status| {
        let bg = match status {
            button::Status::Active => tok.accent,
            button::Status::Hovered => tok.accent_hover,
            button::Status::Pressed => tok.accent_press,
            button::Status::Disabled => tok.switch_off,
        };
        button::Style {
            background: Some(Background::Color(bg)),
            text_color: Color::WHITE,
            border: Border {
                color: Color::TRANSPARENT,
                width: 0.0,
                radius: Radius::from(8.0),
            },
            shadow: Shadow::default(),
            snap: true,
        }
    }
}

pub(super) fn adw_tinted_button_style(
    base: Color,
    hover: Color,
) -> impl Fn(&Theme, button::Status) -> button::Style {
    move |_, status| {
        let bg = match status {
            button::Status::Active | button::Status::Disabled => base,
            button::Status::Hovered | button::Status::Pressed => hover,
        };
        button::Style {
            background: Some(Background::Color(bg)),
            text_color: Color::WHITE,
            border: Border {
                color: Color::TRANSPARENT,
                width: 0.0,
                radius: Radius::from(8.0),
            },
            shadow: Shadow::default(),
            snap: true,
        }
    }
}

pub(super) fn adw_switch_style(
    tok: NativeTokens,
    on_color: Color,
) -> impl Fn(&Theme, toggler::Status) -> toggler::Style {
    move |_, status| {
        let is_on = match status {
            toggler::Status::Active { is_toggled }
            | toggler::Status::Hovered { is_toggled }
            | toggler::Status::Disabled { is_toggled } => is_toggled,
        };
        let bg = if is_on { on_color } else { tok.switch_off };
        toggler::Style {
            background: Background::Color(bg),
            background_border_width: 0.0,
            background_border_color: Color::TRANSPARENT,
            foreground: Background::Color(Color::WHITE),
            foreground_border_width: 0.0,
            foreground_border_color: Color::TRANSPARENT,
            text_color: Some(tok.text),
            border_radius: None,
            padding_ratio: 0.14,
        }
    }
}

pub(super) fn adw_progress_style(
    track: Color,
    fill: Color,
) -> impl Fn(&Theme) -> progress_bar::Style {
    move |_| progress_bar::Style {
        background: Background::Color(track),
        bar: Background::Color(fill),
        border: border::rounded(999.0),
    }
}

pub(super) fn adw_slider_style(
    tok: NativeTokens,
) -> impl Fn(&Theme, slider::Status) -> slider::Style {
    move |_, status| {
        let radius = match status {
            slider::Status::Active => 8.0,
            slider::Status::Hovered | slider::Status::Dragged => 9.0,
        };
        slider::Style {
            rail: slider::Rail {
                backgrounds: (
                    Background::Color(tok.accent),
                    Background::Color(tok.track_bg),
                ),
                width: 4.0,
                border: border::rounded(999.0),
            },
            handle: slider::Handle {
                shape: slider::HandleShape::Circle { radius },
                background: Background::Color(Color::WHITE),
                border_width: 1.5,
                border_color: match status {
                    slider::Status::Active => tok.thumb_border,
                    slider::Status::Hovered | slider::Status::Dragged => tok.accent,
                },
            },
        }
    }
}
