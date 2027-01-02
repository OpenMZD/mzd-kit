// SPDX-License-Identifier: GPL-3.0-or-later
//! Cross-platform native HiDPI zero-X11 `mzd-vm` graphical simulator (`mzd-vm run --gui`).
//!
//! Styled with authentic GNOME Adwaita / COSMIC visual language and automatic OS Light/Dark
//! detection (`iced 0.14`, `tiny-skia`, `cosmic-text`, strictly ZERO X11/XCB/XWayland and
//! ZERO `wgpu`).
#![forbid(unsafe_code)]

mod media;
mod pipeline;
mod screen;
mod sidebar;
mod theme;
mod vehicle;
mod views;
mod watch;

#[cfg(test)]
mod tests;

use self::media::{FastInjector, accumulate_scroll_steps, map_keyboard_shortcut};
use self::pipeline::{
    CaptureState, FramePipeline, GuestSessionState, HUD_COALESCE_INTERVAL, HudCoalescer,
    NotificationLog, ThemeState,
};
use self::theme::{MIN_WIN_H, MIN_WIN_W, WIN_H, WIN_W};
use self::watch::{check_healthy_file, shm_watch_subscription};
use crate::render::read_state_or_default;
use crate::sim_server::{CameraProfile, CameraSelector};
use crate::{DiagnosticLogContext, GuestController};
use iced::keyboard;
use iced::mouse::ScrollDelta;
use iced::theme::Mode;
use iced::widget::image;
use iced::{Element, Size, Subscription, Task, Theme, window};
use mzd_protocol::SimDisc;
use mzd_protocol::{
    CarKey, DISPLAY_SHM_FILE, DisplayShmHost, IgnitionState, MzdFlags, MzdInputEvent, MzdStateShm,
    RotaryId, STATE_SHM_FILE, SimInject, StateShmReader, VehicleGear, endpoint_path,
};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const FPS_DECAY_DELAY: Duration = Duration::from_millis(1100);

/// Always use bilinear filtering for the `800×480` CMU display viewport so fractional HiDPI scales
/// (`125%–150%`) render smooth Inter stems continuously without motion-to-rest filter shimmer.
pub(crate) const DISPLAY_FILTER: image::FilterMethod = image::FilterMethod::Linear;

/// Options controlling the native `mzd-vm` GUI session.
pub struct GuiOptions<'a> {
    pub run_dir: &'a Path,
    pub display_host: &'a DisplayShmHost,
    pub guest_id: &'a str,
    pub guest_controller: Option<Arc<Mutex<GuestController>>>,
}

#[derive(Debug, Clone)]
enum Message {
    Tick,
    FrameDrawn,
    SystemTheme(Mode),
    KeyEvent(keyboard::Event),
    CommanderScroll(ScrollDelta),
    VolumeScroll(ScrollDelta),
    CommanderRotary(i16),
    VolumeRotary(i16),
    ButtonTap(CarKey, &'static str),
    MuteTap,
    Disc(SimDisc, &'static str),
    ToggleAux,
    SetReverse(bool),
    ToggleReverse,
    SetNight(bool),
    ToggleNight,
    SetAcc(bool),
    ToggleAcc,
    CycleCamera,
    CameraView,
    ParkingGear(VehicleGear),
    ParkingSpeed,
    SetCameraProfile(CameraProfile),
    CycleCameraProfile,
    SetSteering(i32),
    ResetSteering,
    RestartGuest,
    SaveLogs,
    SaveScreenshot,
    SaveBenchScreenshot,
    BenchScreenshotCaptured(window::Screenshot),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ToastTone {
    Success,
    Info,
    Alert,
}

struct MzdVmGui {
    run_dir: PathBuf,
    guest_id: String,
    boot_at: Instant,
    guest: GuestSessionState,
    camera_selector: Option<CameraSelector>,
    injector: Arc<Mutex<FastInjector>>,
    state_reader: Option<StateShmReader>,
    display_reader: Option<DisplayShmHost>,
    frames: FramePipeline,
    hud: HudCoalescer,
    snap: MzdStateShm,
    cmd_scroll_accum: f32,
    vol_scroll_accum: f32,
    capture: CaptureState,
    log: NotificationLog,
    next_wake_ms: Arc<AtomicU64>,
    theme_state: ThemeState,
}

impl MzdVmGui {
    fn boot(
        run_dir: PathBuf,
        guest_id: String,
        guest_controller: Option<Arc<Mutex<GuestController>>>,
        camera_selector: Option<CameraSelector>,
    ) -> (Self, Task<Message>) {
        let boot_at = Instant::now();
        let state_reader = StateShmReader::open(&endpoint_path(&run_dir, STATE_SHM_FILE)).ok();
        let display_reader =
            DisplayShmHost::open_readonly(&endpoint_path(&run_dir, DISPLAY_SHM_FILE)).ok();
        let snap = state_reader
            .as_ref()
            .and_then(StateShmReader::try_read)
            .unwrap_or_else(|| read_state_or_default(&run_dir));
        let guest = GuestSessionState::boot(&run_dir, guest_controller, snap.is_acc_on());
        let frames = FramePipeline::boot(&run_dir, display_reader.as_ref(), &snap, guest.state);
        let hud = HudCoalescer::new(boot_at, frames.last_source, snap.seq);
        let (theme_state, init_theme) = ThemeState::boot();
        let log = NotificationLog::boot(boot_at, &guest_id, guest.state);

        let app = Self {
            injector: Arc::new(Mutex::new(FastInjector::new(&run_dir))),
            run_dir,
            guest_id,
            boot_at,
            guest,
            camera_selector,
            state_reader,
            display_reader,
            frames,
            hud,
            snap,
            cmd_scroll_accum: 0.0,
            vol_scroll_accum: 0.0,
            capture: CaptureState::default(),
            log,
            next_wake_ms: Arc::new(AtomicU64::new(0)),
            theme_state,
        };
        (app, init_theme)
    }

    fn theme(&self) -> Theme {
        self.theme_state.theme()
    }

    fn title(&self) -> String {
        format!("Mazda Connect Gen-1 Simulator — {}", self.guest_id)
    }

    fn send_inject(&self, inj: SimInject) {
        if let Ok(mut guard) = self.injector.lock() {
            guard.send_inject(inj);
        }
    }

    fn tap_button(&self, key: CarKey) {
        if let Ok(mut guard) = self.injector.lock() {
            guard.tap_button(key);
        }
    }

    fn sync_next_wake(&self) {
        let mut earliest: Option<Instant> = None;
        let mut push_deadline = |deadline: Instant| {
            earliest = Some(earliest.map_or(deadline, |cur| cur.min(deadline)));
        };
        if let Some(deadline) = self.log.toast_deadline() {
            push_deadline(deadline);
        }
        if self.hud.dirty {
            push_deadline(self.hud.last_sync + HUD_COALESCE_INTERVAL);
        }
        if (self.frames.displayed_fps > 0 || self.hud.fps > 0)
            && let Some(newest) = self.frames.fps_meter.newest()
        {
            push_deadline(newest + FPS_DECAY_DELAY);
        }
        let wake_ms = earliest.map_or(0, |d| {
            let rel = d.saturating_duration_since(self.boot_at).as_millis();
            (rel.min(u128::from(u64::MAX)) as u64).max(1)
        });
        self.next_wake_ms.store(wake_ms, Ordering::Release);
    }

    fn set_toast(&mut self, msg: impl Into<String>, tone: ToastTone) {
        self.log.set_toast(msg, tone);
        self.sync_next_wake();
    }

    fn restart_guest(&mut self, reason: &str, auto_triggered: bool) {
        if !self.guest.has_managed_guest {
            self.set_toast("No managed OS configured to restart", ToastTone::Info);
            return;
        }
        if !self.snap.is_acc_on() {
            self.send_inject(SimInject::Acc {
                on: true,
                ignition: IgnitionState::Run,
            });
            self.guest.prev_acc_on = true;
        }
        match self.guest.restart_controller() {
            Ok(new_state) => {
                self.guest.state = new_state;
                self.guest.healthy = false;
                self.frames.invalidate();
                self.log.push(format!(
                    "restarted OS ({reason}) -> {}",
                    new_state.describe()
                ));
                self.set_toast(
                    if auto_triggered {
                        "ACC on — restarting OS"
                    } else {
                        "Restarting OS..."
                    },
                    ToastTone::Success,
                );
                self.poll_shm_and_refresh_display();
            }
            Err(e) => {
                self.log.push(format!("restart OS ({reason}) failed: {e}"));
                eprintln!("mzd-vm: restart OS failed: {e}");
                self.set_toast("Restart OS failed", ToastTone::Alert);
            }
        }
    }

    fn poll_shm_and_refresh_display(&mut self) {
        let now = Instant::now();
        if let Ok(mut guard) = self.injector.lock() {
            guard.drain();
        }
        if self.state_reader.is_none() {
            self.state_reader =
                StateShmReader::open(&endpoint_path(&self.run_dir, STATE_SHM_FILE)).ok();
        }
        if self.display_reader.is_none() {
            self.display_reader =
                DisplayShmHost::open_readonly(&endpoint_path(&self.run_dir, DISPLAY_SHM_FILE)).ok();
        }

        let snap = self
            .state_reader
            .as_ref()
            .and_then(StateShmReader::try_read)
            .unwrap_or_else(|| read_state_or_default(&self.run_dir));
        let acc_turned_on = !self.guest.prev_acc_on && snap.is_acc_on();
        self.guest.prev_acc_on = snap.is_acc_on();
        self.snap = snap;

        let polled_guest = self.guest.poll_controller();
        if polled_guest != self.guest.state {
            self.guest.state = polled_guest;
            self.log
                .push(format!("guest -> {}", polled_guest.describe()));
            if polled_guest.exit_code().is_some() {
                self.guest.healthy = false;
            }
        }
        if acc_turned_on && self.guest.has_managed_guest && self.guest.state.exit_code().is_some() {
            self.restart_guest("ACC On", true);
            return;
        }

        self.guest.healthy_poll_counter = self.guest.healthy_poll_counter.wrapping_add(1);
        if self.guest.state.exit_code().is_some() {
            self.guest.healthy = false;
        } else if !self.guest.healthy || self.guest.healthy_poll_counter.is_multiple_of(15) {
            self.guest.healthy =
                snap.has_flag(MzdFlags::GUEST_READY) || check_healthy_file(&self.run_dir);
        }

        self.log.prune_expired_toast(now);

        self.frames.refresh(
            now,
            &self.run_dir,
            self.display_reader.as_ref(),
            &snap,
            self.guest.state,
        );
        self.hud.sync(
            now,
            self.frames.displayed_fps,
            self.frames.last_source,
            self.snap.seq,
            false,
        );
        self.sync_next_wake();
    }

    fn save_diagnostic_logs(&mut self) {
        self.log.push("saving diagnostic log");
        let ui_events = self.log.snapshot_events();
        let disp_seq = self
            .display_reader
            .as_ref()
            .map_or(0, DisplayShmHost::current_seq);
        let ctx = DiagnosticLogContext {
            run_dir: &self.run_dir,
            guest_id: &self.guest_id,
            guest_state: self.guest.state,
            healthy: self.guest.healthy,
            frame_source: self.frames.last_source,
            display_seq: disp_seq,
            measured_fps: self.frames.displayed_fps,
            snap: &self.snap,
            ui_events: &ui_events,
        };
        let (msg, tone) = self.capture.save_diagnostic_logs(&ctx);
        self.set_toast(msg, tone);
    }

    fn save_hotkey_screenshot(&mut self) {
        let (msg, tone, log_msg) = self.capture.save_hotkey_screenshot(
            &self.run_dir,
            self.display_reader.as_ref(),
            &self.snap,
            self.guest.state,
        );
        if let Some(entry) = log_msg {
            self.log.push(entry);
        }
        self.set_toast(msg, tone);
    }

    fn send_rotary(&self, id: RotaryId, delta: i16) {
        if delta != 0 {
            self.send_inject(SimInject::Input(MzdInputEvent::rotary(0, id, delta, 0)));
        }
    }

    fn update(&mut self, message: Message) -> Task<Message> {
        match message {
            Message::Tick if !self.capture.pending_bench_shot => {
                self.poll_shm_and_refresh_display();
            }
            Message::Tick => {}
            Message::FrameDrawn if self.capture.pending_bench_shot => {
                self.capture.pending_bench_shot = false;
                return window::oldest()
                    .then(|id| id.map_or_else(Task::none, window::screenshot))
                    .map(Message::BenchScreenshotCaptured);
            }
            Message::FrameDrawn => {}
            Message::SystemTheme(mode) => self.theme_state.on_system_mode(mode),
            Message::KeyEvent(ev) => {
                if let Some(mapped) = map_keyboard_shortcut(&ev, self.camera_selector.is_some()) {
                    return self.update(mapped);
                }
            }
            Message::CommanderScroll(delta) => {
                let steps = accumulate_scroll_steps(&mut self.cmd_scroll_accum, delta);
                self.send_rotary(RotaryId::Commander, steps);
            }
            Message::VolumeScroll(delta) => {
                let steps = accumulate_scroll_steps(&mut self.vol_scroll_accum, delta);
                self.send_rotary(RotaryId::Volume, steps);
            }
            Message::CommanderRotary(delta) => self.send_rotary(RotaryId::Commander, delta),
            Message::VolumeRotary(delta) => self.send_rotary(RotaryId::Volume, delta),
            Message::ButtonTap(key, label) => {
                self.tap_button(key);
                self.set_toast(label, ToastTone::Info);
            }
            Message::MuteTap => {
                self.tap_button(CarKey::SwcMute);
                self.set_toast("Toggled audio mute", ToastTone::Info);
            }
            Message::Disc(sim, label) => {
                self.send_inject(SimInject::Disc(sim));
                self.set_toast(label, ToastTone::Info);
            }
            Message::ToggleAux => self.toggle_aux(),
            Message::SetReverse(engaged) => self.apply_reverse(engaged),
            Message::ToggleReverse => self.apply_reverse(!self.snap.is_reverse()),
            Message::SetNight(night) => self.apply_night(night),
            Message::ToggleNight => self.apply_night(!self.snap.is_night_mode()),
            Message::SetAcc(on) => self.apply_acc(on),
            Message::ToggleAcc => self.apply_acc(!self.snap.is_acc_on()),
            Message::CycleCamera => self.cycle_camera_signal(),
            Message::CameraView => self.request_camera_view(),
            Message::ParkingGear(gear) => self.parking_gear(gear, 0),
            Message::ParkingSpeed => self.cycle_parking_speed(),
            Message::SetCameraProfile(profile) => self.set_camera_profile(profile),
            Message::CycleCameraProfile => self.cycle_camera_profile(),
            Message::SetSteering(deg) => self.set_steering_deg(deg),
            Message::ResetSteering => {
                self.set_steering_deg(0);
                self.set_toast("Steering centered (0°)", ToastTone::Info);
            }
            Message::RestartGuest => self.restart_guest("Restart OS button", false),
            Message::SaveLogs => self.save_diagnostic_logs(),
            Message::SaveScreenshot => self.save_hotkey_screenshot(),
            Message::SaveBenchScreenshot => {
                self.hud.sync(
                    Instant::now(),
                    self.frames.displayed_fps,
                    self.frames.last_source,
                    self.snap.seq,
                    true,
                );
                self.capture.pending_bench_shot = true;
            }
            Message::BenchScreenshotCaptured(shot) => {
                let (msg, tone) = self
                    .capture
                    .save_bench_screenshot_bytes(&self.run_dir, &shot);
                self.set_toast(msg, tone);
            }
        }
        Task::none()
    }

    fn subscription(&self) -> Subscription<Message> {
        let mut subs = vec![
            shm_watch_subscription(
                self.run_dir.clone(),
                self.boot_at,
                Arc::clone(&self.next_wake_ms),
                self.guest.controller.clone(),
            ),
            keyboard::listen().map(Message::KeyEvent),
            iced::system::theme_changes().map(Message::SystemTheme),
        ];
        if self.capture.pending_bench_shot {
            subs.push(window::frames().map(|_| Message::FrameDrawn));
        }
        Subscription::batch(subs)
    }

    fn view(&self) -> Element<'_, Message> {
        views::view_app(self)
    }
}

/// Launch the native HiDPI `iced 0.14` GUI event loop on the current (main) thread.
pub fn run_gui(opts: GuiOptions<'_>) -> Result<(), String> {
    run_gui_with_camera_selector(opts, None)
}

pub(crate) fn run_gui_with_camera_selector(
    opts: GuiOptions<'_>,
    selector: Option<CameraSelector>,
) -> Result<(), String> {
    let run_dir = opts.run_dir.to_path_buf();
    let guest_id = opts.guest_id.to_string();
    let guest_controller = opts.guest_controller;
    let _display_host_ref = opts.display_host;

    iced::application(
        move || {
            MzdVmGui::boot(
                run_dir.clone(),
                guest_id.clone(),
                guest_controller.clone(),
                selector.clone(),
            )
        },
        MzdVmGui::update,
        MzdVmGui::view,
    )
    .title(MzdVmGui::title)
    .theme(MzdVmGui::theme)
    .subscription(MzdVmGui::subscription)
    .antialiasing(true)
    .window(window::Settings {
        size: Size::new(WIN_W, WIN_H),
        min_size: Some(Size::new(MIN_WIN_W, MIN_WIN_H)),
        position: window::Position::Centered,
        resizable: true,
        exit_on_close_request: true,
        ..window::Settings::default()
    })
    .run()
    .map_err(|e| format!("GUI event loop exited with error: {e}"))
}
