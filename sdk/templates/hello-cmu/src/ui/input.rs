// SPDX-License-Identifier: GPL-3.0-or-later
//! Touch slider drag and Commander rotary/button input dispatch for `hello-cmu`.

use super::state::{volume_from_bar_frac, ActiveGesture, DashboardState};
use super::{BL_BAR_Y, SLIDER_H, SLIDER_W, SLIDER_X, VOL_BAR_Y};
use mzd_protocol::{
    AudioStream, CarKey, HalClient, HalCommand, InputKind, InputPhase, MzdInputEvent, MzdStateShm,
    RotaryId,
};

fn update_volume_drag(ui: &mut DashboardState, px: i32, max_vol: u8) -> Option<HalCommand> {
    let frac = ((px - SLIDER_X) as f32 / SLIDER_W as f32).clamp(0.0, 1.0);
    let level = volume_from_bar_frac(frac, max_vol);
    let prev = ui.vol_drag_level;
    ui.vol_drag_frac = Some(frac);
    ui.vol_drag_level = Some(level);
    ui.last_input = format!("Volume {level}/{max_vol}");
    (prev != Some(level)).then_some(HalCommand::SetVolume {
        level,
        stream: Some(AudioStream::Media),
    })
}

fn update_backlight_drag(
    ui: &mut DashboardState,
    brightness: &mut u8,
    px: i32,
) -> Option<HalCommand> {
    let frac = ((px - SLIDER_X) as f32 / SLIDER_W as f32).clamp(0.0, 1.0);
    let percent = (frac * 100.0).round().clamp(10.0, 100.0) as u8;
    let prev = ui.bl_drag_pct;
    ui.bl_drag_frac = Some(frac);
    ui.bl_drag_pct = Some(percent);
    *brightness = percent;
    ui.last_input = format!("Backlight {percent}%");
    (prev != Some(percent)).then_some(HalCommand::SetBrightness { percent })
}

fn clear_drag(ui: &mut DashboardState) {
    ui.gesture = ActiveGesture::None;
    ui.vol_drag_frac = None;
    ui.vol_drag_level = None;
    ui.bl_drag_frac = None;
    ui.bl_drag_pct = None;
}

/// Pure touch slider handler separated from socket I/O so 1:1 Volume & Backlight dragging
/// is directly unit-testable without mocks.
pub(super) fn apply_touch_event(
    ev: &MzdInputEvent,
    snap: &MzdStateShm,
    brightness: &mut u8,
    ui: &mut DashboardState,
) -> Option<HalCommand> {
    let phase = InputPhase::try_from(ev.phase).ok()?;
    let max_vol = snap.max_volume.max(1);
    let x = i32::from(ev.x);
    let y = i32::from(ev.y);
    match phase {
        InputPhase::Down => {
            if (SLIDER_X - 12..=SLIDER_X + SLIDER_W + 12).contains(&x)
                && (VOL_BAR_Y - 14..=VOL_BAR_Y + SLIDER_H + 14).contains(&y)
            {
                ui.gesture = ActiveGesture::VolumeSlider;
                ui.vol_drag_level = None;
                return update_volume_drag(ui, x, max_vol);
            }
            if (SLIDER_X - 12..=SLIDER_X + SLIDER_W + 12).contains(&x)
                && (BL_BAR_Y - 14..=BL_BAR_Y + SLIDER_H + 14).contains(&y)
            {
                ui.gesture = ActiveGesture::BacklightSlider;
                ui.bl_drag_pct = None;
                return update_backlight_drag(ui, brightness, x);
            }
            ui.last_input = format!("Touch ({}, {}) · phase {}", ev.x, ev.y, ev.phase);
            None
        }
        InputPhase::Move => match ui.gesture {
            ActiveGesture::VolumeSlider => update_volume_drag(ui, x, max_vol),
            ActiveGesture::BacklightSlider => update_backlight_drag(ui, brightness, x),
            ActiveGesture::None => None,
        },
        InputPhase::Up | InputPhase::Cancel => {
            clear_drag(ui);
            None
        }
    }
}

/// Handle a 16-byte binary input event from `/run/mzd/input.sock`.
pub(crate) fn handle_input(
    ev: &MzdInputEvent,
    snap: &MzdStateShm,
    brightness: &mut u8,
    hal: &HalClient,
    next_id: &mut u32,
    ui: &mut DashboardState,
) {
    let reverse_active = snap.is_reverse();
    match InputKind::try_from(ev.kind) {
        Ok(InputKind::Rotary) => match RotaryId::try_from(ev.code) {
            Ok(RotaryId::Volume) => {
                // Layer 1 consumes hardware volume controls below the API (state.shm + EvtVolumeUi).
            }
            Ok(RotaryId::Commander) => {
                if !reverse_active {
                    let next = (i32::from(*brightness) + i32::from(ev.x) * 5).clamp(10, 100) as u8;
                    if next != *brightness {
                        *brightness = next;
                        let id = *next_id;
                        *next_id = next_id.wrapping_add(1).max(1);
                        if let Err(e) =
                            hal.send_cmd(id, false, HalCommand::SetBrightness { percent: next })
                        {
                            eprintln!("[hello-cmu] warn: SetBrightness failed: {e}");
                        }
                    }
                }
                ui.last_input = format!("Commander {:+} · Backlight {}%", ev.x, *brightness);
                println!(
                    "[hello-cmu] commander dial delta={:+} -> brightness={}%",
                    ev.x, *brightness
                );
            }
            Err(_) => {}
        },
        Ok(InputKind::Button) => {
            if let Ok(key) = CarKey::try_from(ev.code) {
                let pressed = ev.phase == InputPhase::Down as u8;
                if pressed {
                    ui.last_input = format!("Button {key:?}");
                }
                println!("[hello-cmu] button {key:?} pressed={pressed}");
            }
        }
        Ok(InputKind::Touch) => {
            if let Some(cmd) = apply_touch_event(ev, snap, brightness, ui) {
                if !reverse_active {
                    let id = *next_id;
                    *next_id = next_id.wrapping_add(1).max(1);
                    if let Err(e) = hal.send_cmd(id, false, cmd) {
                        eprintln!("[hello-cmu] warn: touch slider command failed: {e}");
                    }
                }
            }
            if ev.phase != InputPhase::Move as u8 {
                println!(
                    "[hello-cmu] touch slot={} phase={} ({}, {})",
                    ev.code, ev.phase, ev.x, ev.y
                );
            }
        }
        Err(_) => {}
    }
}
