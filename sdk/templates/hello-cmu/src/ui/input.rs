// SPDX-License-Identifier: GPL-3.0-or-later
//! Touch gesture state machine and Commander rotary/button input dispatch for `hello-cmu`.

use super::state::{format_stage_axis, volume_from_bar_frac, ActiveGesture, DashboardState};
use super::{
    BL_BAR_Y, CAROUSEL_BOT_Y, CAROUSEL_PAGES, CAROUSEL_TOP_Y, SLIDER_H, SLIDER_W, SLIDER_X,
    STAGE_CENTER_BTN_H, STAGE_CENTER_BTN_W, STAGE_CENTER_BTN_X, STAGE_CENTER_BTN_Y, STAGE_PAD_H,
    STAGE_PAD_W, STAGE_PAD_X, STAGE_PAD_Y, VOL_BAR_Y,
};
use mzd_protocol::{
    AudioStream, CarKey, HalClient, HalCommand, InputKind, InputPhase, MzdInputEvent, MzdStateShm,
    RotaryId, DISPLAY_SHM_WIDTH,
};
use std::time::Instant;

fn update_volume_drag(ui: &mut DashboardState, px: i32, max_vol: u8) -> Option<HalCommand> {
    let frac = ((px - SLIDER_X) as f32 / SLIDER_W as f32).clamp(0.0, 1.0);
    let level = volume_from_bar_frac(frac, max_vol);
    let prev = ui.vol_drag_level;
    ui.vol_drag_frac = Some(frac);
    ui.vol_drag_level = Some(level);
    ui.last_input = format!("Volume {level}/{max_vol}");
    if prev != Some(level) {
        Some(HalCommand::SetVolume {
            level,
            stream: Some(AudioStream::Media),
        })
    } else {
        None
    }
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
    if prev != Some(percent) {
        Some(HalCommand::SetBrightness { percent })
    } else {
        None
    }
}

fn update_stage_drag(ui: &mut DashboardState, px: i32, py: i32) {
    let cx = (STAGE_PAD_X + STAGE_PAD_W / 2) as f32;
    let cy = (STAGE_PAD_Y + STAGE_PAD_H / 2) as f32;
    ui.stage_x = ((px as f32 - cx) / 164.0).clamp(-1.0, 1.0);
    ui.stage_y = ((py as f32 - cy) / 94.0).clamp(-1.0, 1.0);
    ui.stage_vx = 0.0;
    ui.stage_vy = 0.0;
    ui.stage_centering = false;
    let bal = format_stage_axis(ui.stage_x, 'L', 'R');
    let fad = format_stage_axis(-ui.stage_y, 'R', 'F');
    ui.last_input = format!("Stage {bal} · {fad}");
}

fn on_touch_down(
    ev: &MzdInputEvent,
    max_vol: u8,
    brightness: &mut u8,
    ui: &mut DashboardState,
    now: Instant,
) -> Option<HalCommand> {
    let x = i32::from(ev.x);
    let y = i32::from(ev.y);

    // 1. Direct Volume / Backlight slider hit-boxes on Page 0 (52 px tall touch targets).
    if ui.carousel_pos.abs() < 0.15 {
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
    }

    // 2. Interactive Bose Balance/Fader 2D pad & Center button on Page 2.
    if (ui.carousel_pos - 2.0).abs() < 0.15 {
        if (STAGE_PAD_X..=STAGE_PAD_X + STAGE_PAD_W).contains(&x)
            && (STAGE_PAD_Y..=STAGE_PAD_Y + STAGE_PAD_H).contains(&y)
        {
            ui.gesture = ActiveGesture::StagePad;
            update_stage_drag(ui, x, y);
            return None;
        }
        if (STAGE_CENTER_BTN_X..=STAGE_CENTER_BTN_X + STAGE_CENTER_BTN_W).contains(&x)
            && (STAGE_CENTER_BTN_Y..=STAGE_CENTER_BTN_Y + STAGE_CENTER_BTN_H).contains(&y)
        {
            ui.stage_centering = true;
            ui.last_anim_at = now;
            ui.last_input = "Stage Centered".to_string();
            return None;
        }
    }

    // 3. Page indicator strip tap or carousel swipe gesture (y = 74..398).
    if (CAROUSEL_TOP_Y..=CAROUSEL_BOT_Y + 20).contains(&y) {
        ui.gesture = ActiveGesture::CarouselSwipe;
        ui.drag_start_x = ev.x;
        ui.drag_start_pos = ui.carousel_pos;
        ui.drag_start_page = ui
            .carousel_pos
            .round()
            .clamp(0.0, (CAROUSEL_PAGES - 1) as f32) as usize;
        ui.last_drag_x = ev.x;
        ui.last_drag_at = now;
        ui.swipe_vel = 0.0;
        ui.carousel_vel = 0.0;
    }
    ui.last_input = format!("Touch ({}, {}) · phase {}", ev.x, ev.y, ev.phase);
    None
}

fn on_touch_move(
    ev: &MzdInputEvent,
    max_vol: u8,
    brightness: &mut u8,
    ui: &mut DashboardState,
    now: Instant,
) -> Option<HalCommand> {
    let x = i32::from(ev.x);
    let y = i32::from(ev.y);
    match ui.gesture {
        ActiveGesture::VolumeSlider => update_volume_drag(ui, x, max_vol),
        ActiveGesture::BacklightSlider => update_backlight_drag(ui, brightness, x),
        ActiveGesture::StagePad => {
            update_stage_drag(ui, x, y);
            None
        }
        ActiveGesture::CarouselSwipe => {
            let dx = (i32::from(ev.x) - i32::from(ui.drag_start_x)) as f32;
            let raw = ui.drag_start_pos - dx / (DISPLAY_SHM_WIDTH as f32);
            let max_p = (CAROUSEL_PAGES - 1) as f32;
            ui.carousel_pos = if raw < 0.0 {
                raw * 0.28
            } else if raw > max_p {
                max_p + (raw - max_p) * 0.28
            } else {
                raw
            };
            let dt = now
                .saturating_duration_since(ui.last_drag_at)
                .as_secs_f32()
                .max(0.004);
            let inst_vel = -((i32::from(ev.x) - i32::from(ui.last_drag_x)) as f32)
                / (DISPLAY_SHM_WIDTH as f32)
                / dt;
            ui.swipe_vel = ui.swipe_vel * 0.45 + inst_vel * 0.55;
            ui.last_drag_x = ev.x;
            ui.last_drag_at = now;
            let nearest = ui.carousel_pos.round().clamp(0.0, max_p) as usize + 1;
            ui.last_input = format!("Swipe · Page {nearest}/{CAROUSEL_PAGES}");
            None
        }
        ActiveGesture::None => None,
    }
}

fn on_touch_up(ev: &MzdInputEvent, ui: &mut DashboardState, now: Instant) {
    let x = i32::from(ev.x);
    let y = i32::from(ev.y);
    let ended = ui.gesture;
    ui.gesture = ActiveGesture::None;
    match ended {
        ActiveGesture::VolumeSlider => {
            ui.vol_drag_frac = None;
            ui.vol_drag_level = None;
        }
        ActiveGesture::BacklightSlider => {
            ui.bl_drag_frac = None;
            ui.bl_drag_pct = None;
        }
        ActiveGesture::CarouselSwipe => {
            let max_idx = CAROUSEL_PAGES - 1;
            let moved_px = (i32::from(ev.x) - i32::from(ui.drag_start_x)).abs();
            let next_page = if moved_px < 12 && (376..=404).contains(&y) {
                // Tap on the page indicator strip jumps directly to the tapped page dot.
                if x < 386 {
                    0
                } else if x <= 414 {
                    1
                } else {
                    2
                }
            } else if ui.swipe_vel > 0.55 {
                (ui.drag_start_page + 1).min(max_idx)
            } else if ui.swipe_vel < -0.55 {
                ui.drag_start_page.saturating_sub(1)
            } else {
                ui.carousel_pos.round().clamp(0.0, max_idx as f32) as usize
            };
            ui.carousel_vel = if moved_px < 12 {
                0.0
            } else {
                ui.swipe_vel.clamp(-6.0, 6.0)
            };
            ui.set_target_page(next_page, now);
            let page_name = match next_page {
                0 => "Media & Controls",
                1 => "Vehicle Telemetry",
                _ => "Sound Stage",
            };
            ui.last_input = format!("Page {}/{CAROUSEL_PAGES} · {page_name}", next_page + 1);
        }
        ActiveGesture::StagePad | ActiveGesture::None => {}
    }
}

/// Pure gesture handler separated from socket I/O so slider drag, carousel swipe, spring settle,
/// and 2D stage pad behavior are directly unit-testable without mocks.
pub(super) fn apply_touch_event(
    ev: &MzdInputEvent,
    snap: &MzdStateShm,
    brightness: &mut u8,
    ui: &mut DashboardState,
    now: Instant,
) -> Option<HalCommand> {
    let phase = InputPhase::try_from(ev.phase).ok()?;
    let max_vol = snap.max_volume.max(1);
    match phase {
        InputPhase::Down => on_touch_down(ev, max_vol, brightness, ui, now),
        InputPhase::Move => on_touch_move(ev, max_vol, brightness, ui, now),
        InputPhase::Up => {
            on_touch_up(ev, ui, now);
            None
        }
        InputPhase::Cancel => {
            let ended = ui.gesture;
            ui.gesture = ActiveGesture::None;
            ui.vol_drag_frac = None;
            ui.vol_drag_level = None;
            ui.bl_drag_frac = None;
            ui.bl_drag_pct = None;
            if ended == ActiveGesture::CarouselSwipe {
                ui.carousel_vel = 0.0;
                ui.set_target_page(ui.drag_start_page, now);
            }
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
    now: Instant,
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
                        let _ =
                            hal.send_cmd(id, false, HalCommand::SetBrightness { percent: next });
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
                    match key {
                        CarKey::CommanderRight => {
                            let next = (ui.target_page + 1).min(CAROUSEL_PAGES - 1);
                            ui.set_target_page(next, now);
                            ui.last_input =
                                format!("Commander Right · Page {}/{CAROUSEL_PAGES}", next + 1);
                        }
                        CarKey::CommanderLeft => {
                            let next = ui.target_page.saturating_sub(1);
                            ui.set_target_page(next, now);
                            ui.last_input =
                                format!("Commander Left · Page {}/{CAROUSEL_PAGES}", next + 1);
                        }
                        CarKey::Home => {
                            ui.set_target_page(0, now);
                            ui.last_input = "Home · Page 1/3".to_string();
                        }
                        _ => {
                            ui.last_input = format!("Button {key:?}");
                        }
                    }
                }
                println!("[hello-cmu] button {key:?} pressed={pressed}");
            }
        }
        Ok(InputKind::Touch) => {
            if let Some(cmd) = apply_touch_event(ev, snap, brightness, ui, now) {
                if !reverse_active {
                    let id = *next_id;
                    *next_id = next_id.wrapping_add(1).max(1);
                    let _ = hal.send_cmd(id, false, cmd);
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
