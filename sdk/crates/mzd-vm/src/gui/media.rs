// SPDX-License-Identifier: GPL-3.0-or-later
//! GUI pixel encoding, zero-allocation RGBA buffer ring, FPS meter, touch/scroll mapping, and fast IPC injector.
#![forbid(unsafe_code)]

use super::Message;
use crate::GuestProcessState;
use crate::render::{CMU_H, CMU_W};
use iced::advanced::graphics::core::Bytes;
use iced::keyboard::{self, key};
use iced::mouse::{self, ScrollDelta};
use iced::widget::canvas;
use iced::{Point, Rectangle, Renderer, Size, Theme};
use mzd_protocol::{
    CarKey, HAL_SOCK_FILE, HalClient, HalCommand, InputPhase, MzdFlags, MzdInputEvent, MzdStateShm,
    RotaryId, SimInject, VehicleGear, endpoint_path,
};
use mzd_protocol::{DiscKind, SimDisc};
use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

pub(super) const FPS_WINDOW: Duration = Duration::from_secs(1);
const FPS_MAX_SAMPLES: usize = 256;
const RGBA_POOL_MAX_SLOTS: usize = 6;

/// Persistent non-blocking `hal.sock` client for zero-stall 60–100 Hz GUI event injection.
pub(super) struct FastInjector {
    hal_path: PathBuf,
    client: Option<HalClient>,
    next_id: u32,
}

impl FastInjector {
    pub(super) fn new(run_dir: &Path) -> Self {
        Self {
            hal_path: endpoint_path(run_dir, HAL_SOCK_FILE),
            client: None,
            next_id: 5000,
        }
    }

    fn ensure_connected(&mut self) -> Option<&mut HalClient> {
        if self.client.is_none()
            && let Ok(cli) = HalClient::connect(&self.hal_path)
            && cli.set_nonblocking(true).is_ok()
        {
            self.client = Some(cli);
        }
        self.client.as_mut()
    }

    pub(super) fn drain(&mut self) {
        if let Some(cli) = self.client.as_mut() {
            for _ in 0..32 {
                match cli.try_recv() {
                    Ok(Some(_)) => {}
                    Ok(None) => break,
                    Err(_) => {
                        self.client = None;
                        break;
                    }
                }
            }
        }
    }

    pub(super) fn send_inject(&mut self, inj: SimInject) {
        self.drain();
        let id = self.next_id;
        self.next_id = self.next_id.wrapping_add(1).max(1);
        if let Some(cli) = self.ensure_connected()
            && cli.send_cmd(id, false, HalCommand::SimInject(inj)).is_err()
        {
            self.client = None;
        }
    }

    pub(super) fn tap_button(&mut self, key: CarKey) {
        self.send_inject(SimInject::Input(MzdInputEvent::button(0, key, true, 0)));
        self.send_inject(SimInject::Input(MzdInputEvent::button(0, key, false, 0)));
    }
}

/// Minimal optical state affecting `apply_display_optics()` on Guest frames.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct DisplayOpticsKey {
    reverse: bool,
    blanked: bool,
    scrim_alpha: u8,
}

impl DisplayOpticsKey {
    fn from_state(s: &MzdStateShm) -> Self {
        let blanked = s.has_flag(MzdFlags::SCREEN_OFF)
            || s.has_flag(MzdFlags::STEALTH_DARK)
            || (s.is_hal_ready() && s.backlight_pct == 0);
        Self {
            reverse: s.is_reverse(),
            blanked,
            scrim_alpha: s.scrim_alpha,
        }
    }
}

/// Mode-aware fingerprint of the composed `800×480` display frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum FrameCacheKey {
    ReverseFailover {
        camera_sig_state: u8,
        steering_deg: i32,
    },
    Stopped {
        acc_on: bool,
        exit_code: i32,
        night_mode: bool,
    },
    BootPrompt {
        night_mode: bool,
    },
    Guest {
        display_seq: u32,
        optics: DisplayOpticsKey,
    },
    Waiting {
        night_mode: bool,
        acc_on: bool,
        volume: u8,
        max_volume: u8,
        backlight_pct: u8,
        battery_mv: u16,
        optics: DisplayOpticsKey,
    },
}

impl FrameCacheKey {
    pub(super) fn from_state(
        display_seq: u32,
        s: &MzdStateShm,
        guest_state: GuestProcessState,
    ) -> Self {
        if s.is_drm_failover() {
            if s.is_reverse() {
                let steering_deg = (f32::from(s.steering_deg_x10) * 0.1)
                    .round()
                    .clamp(-45.0, 45.0) as i32;
                Self::ReverseFailover {
                    camera_sig_state: s.camera_sig_state,
                    steering_deg,
                }
            } else {
                Self::BootPrompt {
                    night_mode: s.is_night_mode(),
                }
            }
        } else if let Some(exit_code) = guest_state.exit_code() {
            Self::Stopped {
                acc_on: s.is_acc_on(),
                exit_code,
                night_mode: s.is_night_mode(),
            }
        } else if display_seq != 0 {
            Self::Guest {
                display_seq,
                optics: DisplayOpticsKey::from_state(s),
            }
        } else {
            Self::Waiting {
                night_mode: s.is_night_mode(),
                acc_on: s.is_acc_on(),
                volume: s.volume,
                max_volume: s.max_volume,
                backlight_pct: s.backlight_pct,
                battery_mv: s.battery_mv,
                optics: DisplayOpticsKey::from_state(s),
            }
        }
    }
}

/// Convert a raw `display.shm` seqlock sequence (`2, 4, 6, ...`) into the 1-based Guest frame count.
#[inline]
pub(crate) const fn guest_frame_number(seq: u32) -> u32 {
    seq / 2
}

/// Convert a software `0x00RRGGBB` XRGB8888 framebuffer in-place into tightly packed `RGBA8888`
/// bytes without per-pixel bounds checks or allocations.
pub(crate) fn xrgb_to_rgba_into(src_xrgb: &[u32], dst_rgba: &mut [u8]) {
    let (dst_chunks, _) = dst_rgba.as_chunks_mut::<4>();
    for (&px, dst) in src_xrgb.iter().zip(dst_chunks.iter_mut()) {
        *dst = [
            ((px >> 16) & 0xFF) as u8,
            ((px >> 8) & 0xFF) as u8,
            (px & 0xFF) as u8,
            0xFF,
        ];
    }
}

/// Convert a software `0x00RRGGBB` XRGB8888 framebuffer into tightly packed `RGBA8888` bytes.
#[cfg(test)]
pub(crate) fn xrgb_to_rgba(src_xrgb: &[u32]) -> Vec<u8> {
    let mut out = vec![0u8; src_xrgb.len() * 4];
    xrgb_to_rgba_into(src_xrgb, &mut out);
    out
}

/// Bounded ring pool of `1.5 MiB` `Bytes` buffers recycled via `Bytes::try_into_mut()`.
pub(super) struct RgbaBufferPool {
    ring: VecDeque<Bytes>,
}

impl RgbaBufferPool {
    pub(super) fn new() -> Self {
        Self {
            ring: VecDeque::with_capacity(RGBA_POOL_MAX_SLOTS),
        }
    }

    pub(super) fn encode_xrgb(&mut self, src_xrgb: &[u32]) -> Bytes {
        let byte_len = src_xrgb.len() * 4;
        let mut recycled = None;
        for _ in 0..self.ring.len() {
            if let Some(candidate) = self.ring.pop_front()
                && candidate.len() == byte_len
            {
                match candidate.try_into_mut() {
                    Ok(mut buf) => {
                        xrgb_to_rgba_into(src_xrgb, &mut buf);
                        recycled = Some(buf.freeze());
                        break;
                    }
                    Err(still_shared) => self.ring.push_back(still_shared),
                }
            }
        }
        let frozen = recycled.unwrap_or_else(|| {
            let mut raw = vec![0u8; byte_len];
            xrgb_to_rgba_into(src_xrgb, &mut raw);
            Bytes::from(raw)
        });
        if self.ring.len() >= RGBA_POOL_MAX_SLOTS {
            self.ring.pop_front();
        }
        self.ring.push_back(frozen.clone());
        frozen
    }
}

/// Bounded 1-second sliding-window FPS meter for live presented CMU display frames.
pub(super) struct FpsMeter {
    samples: VecDeque<Instant>,
}

impl FpsMeter {
    pub(super) fn new() -> Self {
        Self {
            samples: VecDeque::with_capacity(FPS_MAX_SAMPLES),
        }
    }

    pub(super) fn record(&mut self, now: Instant) -> u32 {
        if self.samples.len() >= FPS_MAX_SAMPLES {
            self.samples.pop_front();
        }
        self.samples.push_back(now);
        self.prune(now)
    }

    pub(super) fn prune(&mut self, now: Instant) -> u32 {
        while let Some(&oldest) = self.samples.front() {
            if now.saturating_duration_since(oldest) > FPS_WINDOW {
                self.samples.pop_front();
            } else {
                break;
            }
        }
        self.samples.len() as u32
    }

    pub(super) fn newest(&self) -> Option<Instant> {
        self.samples.back().copied()
    }
}

/// Convert `RGBA8888` screenshot bytes into `0x00RRGGBB` pixels for `crate::png::write_xrgb_png`.
pub(crate) fn rgba_to_xrgb(src_rgba: &[u8]) -> Vec<u32> {
    let mut out = Vec::with_capacity(src_rgba.len() / 4);
    for &[r, g, b, _a] in src_rgba.as_chunks::<4>().0 {
        out.push((u32::from(r) << 16) | (u32::from(g) << 8) | u32::from(b));
    }
    out
}

/// Map a point inside a display widget rectangle to clamped `0..799 × 0..479` CMU touch coordinates.
pub(crate) fn map_point_to_cmu(local: Point, size: Size) -> (i16, i16) {
    if size.width <= 0.0 || size.height <= 0.0 {
        return (0, 0);
    }
    let nx = (local.x / size.width).clamp(0.0, 1.0);
    let ny = (local.y / size.height).clamp(0.0, 1.0);
    let sx = (nx * (CMU_W as f32)).floor().clamp(0.0, (CMU_W - 1) as f32) as i16;
    let sy = (ny * (CMU_H as f32)).floor().clamp(0.0, (CMU_H - 1) as f32) as i16;
    (sx, sy)
}

/// Accumulate smooth line/pixel scroll deltas into integer rotary detents.
pub(crate) fn accumulate_scroll_steps(accum: &mut f32, delta: ScrollDelta) -> i16 {
    let lines = match delta {
        ScrollDelta::Lines { y, .. } => y,
        ScrollDelta::Pixels { y, .. } => y / 24.0,
    };
    *accum += lines;
    let steps = accum.trunc() as i16;
    if steps != 0 {
        *accum -= f32::from(steps);
    }
    steps
}

/// Perceptual volume bar fill (`vis = norm.powf(0.68)`), preserving exact `0.0 -> 0.0` and `1.0 -> 1.0`.
pub(crate) fn perceptual_volume_fill(volume: u8, max_volume: u8) -> f32 {
    let max_v = f32::from(max_volume.max(1));
    let norm = (f32::from(volume) / max_v).clamp(0.0, 1.0);
    if norm <= 0.0 {
        0.0
    } else if norm >= 1.0 {
        1.0
    } else {
        norm.powf(0.68)
    }
}

/// Invisible transparent touch/scroll hit target stacked over the `800×480` CMU display image.
pub(super) struct ScreenTouchOverlay {
    pub(super) injector: Arc<Mutex<FastInjector>>,
}

#[derive(Default)]
pub(super) struct ScreenOverlayState {
    dragging: bool,
    last_pos: Option<(i16, i16)>,
    scroll_accum: f32,
}

impl canvas::Program<Message> for ScreenTouchOverlay {
    type State = ScreenOverlayState;

    fn update(
        &self,
        state: &mut Self::State,
        event: &canvas::Event,
        bounds: Rectangle,
        cursor: mouse::Cursor,
    ) -> Option<canvas::Action<Message>> {
        let canvas::Event::Mouse(mouse_event) = event else {
            return None;
        };
        match *mouse_event {
            mouse::Event::ButtonPressed(mouse::Button::Left) => {
                let local = cursor.position_in(bounds)?;
                state.dragging = true;
                let (x, y) = map_point_to_cmu(local, bounds.size());
                state.last_pos = Some((x, y));
                if let Ok(mut inj) = self.injector.lock() {
                    inj.send_inject(SimInject::Input(MzdInputEvent::touch(
                        0,
                        0,
                        InputPhase::Down,
                        x,
                        y,
                        0,
                    )));
                }
                Some(canvas::Action::capture())
            }
            mouse::Event::CursorMoved { .. } if state.dragging => {
                let pos = cursor.position()?;
                let local = Point::new(pos.x - bounds.x, pos.y - bounds.y);
                let (x, y) = map_point_to_cmu(local, bounds.size());
                if state.last_pos != Some((x, y)) {
                    state.last_pos = Some((x, y));
                    if let Ok(mut inj) = self.injector.lock() {
                        inj.send_inject(SimInject::Input(MzdInputEvent::touch(
                            0,
                            0,
                            InputPhase::Move,
                            x,
                            y,
                            0,
                        )));
                    }
                }
                Some(canvas::Action::capture())
            }
            mouse::Event::ButtonReleased(mouse::Button::Left) if state.dragging => {
                state.dragging = false;
                state.last_pos = None;
                let local = cursor.position().map_or(Point::ORIGIN, |pos| {
                    Point::new(pos.x - bounds.x, pos.y - bounds.y)
                });
                let (x, y) = map_point_to_cmu(local, bounds.size());
                if let Ok(mut inj) = self.injector.lock() {
                    inj.send_inject(SimInject::Input(MzdInputEvent::touch(
                        0,
                        0,
                        InputPhase::Up,
                        x,
                        y,
                        0,
                    )));
                }
                Some(canvas::Action::capture())
            }
            mouse::Event::WheelScrolled { delta } if cursor.is_over(bounds) => {
                let steps = accumulate_scroll_steps(&mut state.scroll_accum, delta);
                if steps != 0
                    && let Ok(mut inj) = self.injector.lock()
                {
                    inj.send_inject(SimInject::Input(MzdInputEvent::rotary(
                        0,
                        RotaryId::Commander,
                        steps,
                        0,
                    )));
                }
                Some(canvas::Action::capture())
            }
            _ => None,
        }
    }

    fn draw(
        &self,
        _state: &Self::State,
        _renderer: &Renderer,
        _theme: &Theme,
        _bounds: Rectangle,
        _cursor: mouse::Cursor,
    ) -> Vec<canvas::Geometry> {
        Vec::new()
    }

    fn mouse_interaction(
        &self,
        state: &Self::State,
        bounds: Rectangle,
        cursor: mouse::Cursor,
    ) -> mouse::Interaction {
        if state.dragging {
            mouse::Interaction::Grabbing
        } else if cursor.is_over(bounds) {
            mouse::Interaction::Crosshair
        } else {
            mouse::Interaction::default()
        }
    }
}

pub(super) fn map_keyboard_shortcut(
    event: &keyboard::Event,
    camera_preview: bool,
) -> Option<Message> {
    let keyboard::Event::KeyPressed {
        physical_key: key::Physical::Code(code),
        modifiers,
        repeat,
        ..
    } = event
    else {
        return None;
    };
    if modifiers.command() || modifiers.control() || modifiers.alt() {
        return None;
    }
    match code {
        key::Code::KeyS if modifiers.shift() => Some(Message::SaveBenchScreenshot),
        key::Code::KeyS => Some(Message::SaveScreenshot),
        key::Code::KeyL => Some(Message::SaveLogs),
        key::Code::KeyR if !repeat => Some(Message::ToggleReverse),
        key::Code::KeyP if !repeat => Some(Message::ParkingGear(VehicleGear::Park)),
        key::Code::KeyD if !repeat => Some(Message::ParkingGear(VehicleGear::Drive)),
        key::Code::KeyK if !repeat => Some(Message::ParkingSpeed),
        key::Code::KeyV if !repeat => Some(Message::CameraView),
        key::Code::KeyC if camera_preview && !repeat => Some(Message::CycleCameraProfile),
        key::Code::KeyN => Some(Message::ToggleNight),
        key::Code::KeyA => Some(Message::ToggleAcc),
        key::Code::KeyH => Some(Message::ButtonTap(CarKey::Home, "Home pressed")),
        key::Code::KeyM => Some(Message::MuteTap),
        key::Code::KeyC if !camera_preview && !repeat && modifiers.shift() => Some(Message::Disc(
            SimDisc::Insert(DiscKind::Data),
            "Inserted a CD with files",
        )),
        key::Code::KeyC if !camera_preview && !repeat => Some(Message::Disc(
            SimDisc::Insert(DiscKind::Audio),
            "Inserted an audio CD",
        )),
        key::Code::KeyE => Some(Message::Disc(SimDisc::Eject, "Ejected the CD")),
        key::Code::KeyX => Some(Message::ToggleAux),
        key::Code::Escape | key::Code::Backspace => {
            Some(Message::ButtonTap(CarKey::Back, "Back pressed"))
        }
        key::Code::Enter | key::Code::Space => {
            Some(Message::ButtonTap(CarKey::CommanderPush, "Commander Push"))
        }
        key::Code::ArrowUp => Some(Message::ButtonTap(CarKey::CommanderUp, "Commander Up")),
        key::Code::ArrowDown => Some(Message::ButtonTap(CarKey::CommanderDown, "Commander Down")),
        key::Code::ArrowLeft => Some(Message::ButtonTap(CarKey::CommanderLeft, "Commander Left")),
        key::Code::ArrowRight => Some(Message::ButtonTap(
            CarKey::CommanderRight,
            "Commander Right",
        )),
        key::Code::BracketLeft => Some(Message::CommanderRotary(-1)),
        key::Code::BracketRight => Some(Message::CommanderRotary(1)),
        key::Code::Minus => Some(Message::VolumeRotary(-1)),
        key::Code::Equal => Some(Message::VolumeRotary(1)),
        _ => None,
    }
}

impl super::MzdVmGui {
    pub(super) fn toggle_aux(&mut self) {
        let connected = !self.snap.is_aux_connected();
        self.send_inject(mzd_protocol::SimInject::Aux { connected });
        let label = if connected {
            "Plugged something into AUX"
        } else {
            "Pulled the AUX plug"
        };
        self.set_toast(label, super::ToastTone::Info);
    }
}
