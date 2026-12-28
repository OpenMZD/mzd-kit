// SPDX-License-Identifier: GPL-3.0-or-later
//! Owning sub-controllers for the `mzd-vm` GUI: theme, frame pipeline, HUD coalescer,
//! guest session tracker, and screenshot / diagnostic log capture.
#![forbid(unsafe_code)]

use super::media::{FpsMeter, FrameCacheKey, RgbaBufferPool, rgba_to_xrgb};
use super::theme::{NativeTokens, adwaita_theme, resolve_env_theme_override};
use super::watch::check_healthy_file;
use super::{Message, ToastTone};
use crate::render::{
    CMU_H, CMU_W, FrameSource, capture_screenshot, compose_from_snapshot, render_stopped_screen,
};
use crate::{DiagnosticLogContext, GuestController, GuestProcessState, dump_diagnostic_log};
use iced::theme::Mode;
use iced::widget::image;
use iced::{Task, Theme, window};
use mzd_protocol::{DisplayShmHost, MzdStateShm};
use std::collections::VecDeque;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

pub(super) const TOAST_DURATION: Duration = Duration::from_secs(3);
pub(super) const HUD_COALESCE_INTERVAL: Duration = Duration::from_millis(160);
const MAX_UI_LOG_ENTRIES: usize = 128;

pub(super) struct NotificationLog {
    boot_at: Instant,
    events: VecDeque<String>,
    toast: Option<(String, ToastTone, Instant)>,
}

impl NotificationLog {
    pub(super) fn boot(boot_at: Instant, guest_id: &str, state: GuestProcessState) -> Self {
        let mut events = VecDeque::with_capacity(MAX_UI_LOG_ENTRIES);
        events.push_back(format!(
            "[       0ms] [gui] booted (guest={guest_id}, state={})",
            state.describe()
        ));
        Self {
            boot_at,
            events,
            toast: None,
        }
    }

    pub(super) fn push(&mut self, msg: impl AsRef<str>) {
        let elapsed_ms = Instant::now()
            .saturating_duration_since(self.boot_at)
            .as_millis();
        if self.events.len() >= MAX_UI_LOG_ENTRIES {
            self.events.pop_front();
        }
        self.events
            .push_back(format!("[{elapsed_ms:>8}ms] [gui] {}", msg.as_ref()));
    }

    pub(super) fn set_toast(&mut self, msg: impl Into<String>, tone: ToastTone) {
        self.toast = Some((msg.into(), tone, Instant::now()));
    }

    pub(super) fn prune_expired_toast(&mut self, now: Instant) {
        if let Some((_, _, at)) = self.toast
            && now.saturating_duration_since(at) >= TOAST_DURATION
        {
            self.toast = None;
        }
    }

    pub(super) fn toast_deadline(&self) -> Option<Instant> {
        self.toast.as_ref().map(|(_, _, at)| *at + TOAST_DURATION)
    }

    pub(super) fn active_toast(&self) -> Option<(&str, ToastTone)> {
        self.toast
            .as_ref()
            .map(|(msg, tone, _)| (msg.as_str(), *tone))
    }

    pub(super) fn snapshot_events(&self) -> Vec<String> {
        self.events.iter().cloned().collect()
    }
}

pub(super) struct ThemeState {
    env_override: Option<bool>,
    is_light: bool,
}

impl ThemeState {
    pub(super) fn boot() -> (Self, Task<Message>) {
        let env_override = resolve_env_theme_override();
        let is_light = env_override.unwrap_or(false);
        let init = if env_override.is_some() {
            Task::none()
        } else {
            iced::system::theme().map(Message::SystemTheme)
        };
        (
            Self {
                env_override,
                is_light,
            },
            init,
        )
    }

    pub(super) fn on_system_mode(&mut self, mode: Mode) {
        if self.env_override.is_none() {
            self.is_light = matches!(mode, Mode::Light);
        }
    }

    pub(super) fn tokens(&self) -> NativeTokens {
        NativeTokens::for_mode(self.is_light)
    }

    pub(super) fn theme(&self) -> Theme {
        adwaita_theme(self.is_light)
    }
}

pub(super) struct FramePipeline {
    screen_xrgb: Vec<u32>,
    rgba_pool: RgbaBufferPool,
    pub(super) display_handle: image::Handle,
    last_frame_key: Option<FrameCacheKey>,
    pub(super) last_source: FrameSource,
    pub(super) fps_meter: FpsMeter,
    pub(super) displayed_fps: u32,
}

impl FramePipeline {
    pub(super) fn boot(
        run_dir: &Path,
        display_reader: Option<&DisplayShmHost>,
        snap: &MzdStateShm,
        guest_state: GuestProcessState,
    ) -> Self {
        let mut screen_xrgb = vec![0u32; CMU_W * CMU_H];
        let source =
            compose_or_stopped(run_dir, display_reader, snap, guest_state, &mut screen_xrgb);
        let disp_seq = display_reader.map_or(0, DisplayShmHost::current_seq);
        let mut rgba_pool = RgbaBufferPool::new();
        let rgba_bytes = rgba_pool.encode_xrgb(&screen_xrgb);
        let display_handle = image::Handle::from_rgba(CMU_W as u32, CMU_H as u32, rgba_bytes);
        Self {
            screen_xrgb,
            rgba_pool,
            display_handle,
            last_frame_key: Some(FrameCacheKey::from_state(disp_seq, snap, guest_state)),
            last_source: source,
            fps_meter: FpsMeter::new(),
            displayed_fps: 0,
        }
    }

    pub(super) fn invalidate(&mut self) {
        self.last_frame_key = None;
    }

    fn record_frame(&mut self, now: Instant, key: FrameCacheKey, source: FrameSource) {
        self.last_source = source;
        let rgba_bytes = self.rgba_pool.encode_xrgb(&self.screen_xrgb);
        self.display_handle = image::Handle::from_rgba(CMU_W as u32, CMU_H as u32, rgba_bytes);
        self.last_frame_key = Some(key);
        self.displayed_fps = self.fps_meter.record(now);
    }

    pub(super) fn refresh(
        &mut self,
        now: Instant,
        run_dir: &Path,
        display_reader: Option<&DisplayShmHost>,
        snap: &MzdStateShm,
        guest_state: GuestProcessState,
    ) {
        let disp_seq = display_reader.map_or(0, DisplayShmHost::current_seq);
        let key = FrameCacheKey::from_state(disp_seq, snap, guest_state);
        if self.last_frame_key != Some(key) {
            let source = compose_or_stopped(
                run_dir,
                display_reader,
                snap,
                guest_state,
                &mut self.screen_xrgb,
            );
            self.record_frame(now, key, source);
        } else {
            self.displayed_fps = self.fps_meter.prune(now);
        }
    }

    pub(super) fn optimistic_reverse_update(
        &mut self,
        now: Instant,
        run_dir: &Path,
        display_reader: Option<&DisplayShmHost>,
        snap: &MzdStateShm,
        guest_state: GuestProcessState,
    ) -> bool {
        let key = FrameCacheKey::from_state(0, snap, guest_state);
        if self.last_frame_key == Some(key) {
            return false;
        }
        let source = compose_from_snapshot(run_dir, display_reader, snap, &mut self.screen_xrgb);
        self.record_frame(now, key, source);
        true
    }
}

fn compose_or_stopped(
    run_dir: &Path,
    display_reader: Option<&DisplayShmHost>,
    snap: &MzdStateShm,
    guest_state: GuestProcessState,
    screen_xrgb: &mut [u32],
) -> FrameSource {
    if !snap.is_drm_failover()
        && let Some(code) = guest_state.exit_code()
    {
        render_stopped_screen(screen_xrgb, snap, code);
        FrameSource::Stopped
    } else {
        compose_from_snapshot(run_dir, display_reader, snap, screen_xrgb)
    }
}

pub(super) struct HudCoalescer {
    pub(super) fps: u32,
    pub(super) source: FrameSource,
    pub(super) state_seq: u32,
    pub(super) last_sync: Instant,
    pub(super) dirty: bool,
}

impl HudCoalescer {
    pub(super) fn new(boot_at: Instant, source: FrameSource, state_seq: u32) -> Self {
        Self {
            fps: 0,
            source,
            state_seq,
            last_sync: boot_at,
            dirty: false,
        }
    }

    pub(super) fn sync(
        &mut self,
        now: Instant,
        displayed_fps: u32,
        last_source: FrameSource,
        state_seq: u32,
        force: bool,
    ) {
        let source_kind_changed =
            std::mem::discriminant(&self.source) != std::mem::discriminant(&last_source);
        let values_differ =
            self.fps != displayed_fps || self.source != last_source || self.state_seq != state_seq;
        if force
            || source_kind_changed
            || now.saturating_duration_since(self.last_sync) >= HUD_COALESCE_INTERVAL
        {
            self.fps = displayed_fps;
            self.source = last_source;
            self.state_seq = state_seq;
            self.last_sync = now;
            self.dirty = false;
        } else if values_differ {
            self.dirty = true;
        }
    }
}

pub(super) struct GuestSessionState {
    pub(super) controller: Option<Arc<Mutex<GuestController>>>,
    pub(super) has_managed_guest: bool,
    pub(super) state: GuestProcessState,
    pub(super) healthy: bool,
    pub(super) healthy_poll_counter: u8,
    pub(super) prev_acc_on: bool,
}

impl GuestSessionState {
    pub(super) fn boot(
        run_dir: &Path,
        controller: Option<Arc<Mutex<GuestController>>>,
        acc_on: bool,
    ) -> Self {
        let (has_managed_guest, state) = match controller.as_ref() {
            Some(ctrl) => ctrl
                .lock()
                .map(|mut g| (g.is_managed(), g.poll_state()))
                .unwrap_or((false, GuestProcessState::Standalone)),
            None => (false, GuestProcessState::Standalone),
        };
        let healthy = state.exit_code().is_none() && check_healthy_file(run_dir);
        Self {
            controller,
            has_managed_guest,
            state,
            healthy,
            healthy_poll_counter: 0,
            prev_acc_on: acc_on,
        }
    }

    pub(super) fn poll_controller(&self) -> GuestProcessState {
        match self.controller.as_ref() {
            Some(ctrl) => ctrl
                .lock()
                .map(|mut g| g.poll_state())
                .unwrap_or(self.state),
            None => GuestProcessState::Standalone,
        }
    }

    pub(super) fn restart_controller(&self) -> Result<GuestProcessState, String> {
        self.controller
            .as_ref()
            .ok_or_else(|| "guest controller unavailable".to_string())
            .and_then(|ctrl| {
                ctrl.lock()
                    .map_err(|_| "guest controller mutex poisoned".to_string())
                    .and_then(|mut g| g.restart())
            })
    }
}

#[derive(Default)]
pub(super) struct CaptureState {
    shot_counter: u32,
    log_counter: u32,
    bench_shot_counter: u32,
    pub(super) pending_bench_shot: bool,
}

impl CaptureState {
    pub(super) fn save_diagnostic_logs(
        &mut self,
        ctx: &DiagnosticLogContext<'_>,
    ) -> (String, ToastTone) {
        self.log_counter = self.log_counter.saturating_add(1);
        match dump_diagnostic_log(ctx, self.log_counter) {
            Ok(out_path) => {
                let name = out_path
                    .file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or("mzd-vm-diag.log");
                eprintln!("mzd-vm: saved diagnostic log -> {}", out_path.display());
                (format!("Saved {name}"), ToastTone::Success)
            }
            Err(e) => {
                eprintln!("mzd-vm: save logs failed: {e}");
                ("Save logs failed".to_string(), ToastTone::Alert)
            }
        }
    }

    pub(super) fn save_hotkey_screenshot(
        &mut self,
        run_dir: &Path,
        display_reader: Option<&DisplayShmHost>,
        snap: &MzdStateShm,
        guest_state: GuestProcessState,
    ) -> (String, ToastTone, Option<String>) {
        self.shot_counter += 1;
        let out_path = run_dir.join(format!("screenshot-{:03}.png", self.shot_counter));
        let res = if !snap.is_drm_failover()
            && let Some(code) = guest_state.exit_code()
        {
            let mut fb = vec![0u32; CMU_W * CMU_H];
            render_stopped_screen(&mut fb, snap, code);
            crate::png::write_xrgb_png(&out_path, CMU_W as u32, CMU_H as u32, &fb)
                .map(|()| FrameSource::Stopped)
        } else {
            capture_screenshot(run_dir, display_reader, &out_path)
        };
        match res {
            Ok(src) => {
                eprintln!(
                    "mzd-vm: saved 800x480 PNG -> {} (source={})",
                    out_path.display(),
                    src.label()
                );
                let log_msg = format!(
                    "saved screenshot-{:03}.png ({})",
                    self.shot_counter,
                    src.label()
                );
                let toast = format!("Saved screenshot-{:03}.png", self.shot_counter);
                (toast, ToastTone::Success, Some(log_msg))
            }
            Err(e) => {
                eprintln!("mzd-vm: screenshot failed: {e}");
                ("Screenshot failed".to_string(), ToastTone::Alert, None)
            }
        }
    }

    pub(super) fn save_bench_screenshot_bytes(
        &mut self,
        run_dir: &Path,
        shot: &window::Screenshot,
    ) -> (String, ToastTone) {
        self.bench_shot_counter += 1;
        let out_path = run_dir.join(format!("bench-{:03}.png", self.bench_shot_counter));
        let xrgb = rgba_to_xrgb(&shot.rgba);
        match crate::png::write_xrgb_png(&out_path, shot.size.width, shot.size.height, &xrgb) {
            Ok(()) => {
                eprintln!(
                    "mzd-vm: saved {}x{} HiDPI bench PNG -> {}",
                    shot.size.width,
                    shot.size.height,
                    out_path.display()
                );
                (
                    format!("Saved bench-{:03}.png", self.bench_shot_counter),
                    ToastTone::Success,
                )
            }
            Err(e) => {
                eprintln!("mzd-vm: bench screenshot failed: {e}");
                ("Bench screenshot failed".to_string(), ToastTone::Alert)
            }
        }
    }
}
