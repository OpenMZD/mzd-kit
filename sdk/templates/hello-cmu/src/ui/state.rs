// SPDX-License-Identifier: GPL-3.0-or-later
//! Dashboard animation state, render-skip fingerprinting, and `Display` framebuffer adapter.

use super::pages::render_dashboard_pixels;
use super::{
    CAROUSEL_PAGES, CAROUSEL_SPRING_DAMP, CAROUSEL_SPRING_K, SLIDER_W, STAGE_SPRING_DAMP,
    STAGE_SPRING_K,
};
use mzd_display::{Display, DisplayError, DrmMasterControl};
use mzd_protocol::{
    MzdStateShm, RadioBand, DISPLAY_SHM_HEIGHT, DISPLAY_SHM_PIXEL_COUNT, DISPLAY_SHM_WIDTH,
};
#[cfg(test)]
use std::path::Path;
use std::time::Instant;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ActiveGesture {
    None,
    VolumeSlider,
    BacklightSlider,
    StagePad,
    CarouselSwipe,
}

/// Live dashboard state rendered via `mzd_display::Display` (both `mzd-vm` and Mazda3 7" LVDS).
pub(crate) struct DashboardState {
    pub(super) started: Instant,
    pub(crate) band: RadioBand,
    pub(crate) freq_khz: u32,
    pub(crate) station: String,
    pub(crate) last_input: String,
    pub(super) frame_count: u32,
    // Swipeable 3-page carousel with 1:1 finger tracking + 60 fps critically-damped spring settle.
    pub(super) carousel_pos: f32,
    pub(super) carousel_vel: f32,
    pub(super) target_page: usize,
    // Directly touch-draggable Volume & Backlight slider fractional override while dragging.
    pub(super) vol_drag_frac: Option<f32>,
    pub(super) vol_drag_level: Option<u8>,
    pub(super) bl_drag_frac: Option<f32>,
    pub(super) bl_drag_pct: Option<u8>,
    // Page 2 Bose Balance/Fader 2D draggable cabin puck (`-1.0..=1.0` in both axes).
    pub(super) stage_x: f32,
    pub(super) stage_y: f32,
    pub(super) stage_vx: f32,
    pub(super) stage_vy: f32,
    pub(super) stage_centering: bool,
    // Active touch gesture tracking.
    pub(super) gesture: ActiveGesture,
    pub(super) drag_start_x: i16,
    pub(super) drag_start_pos: f32,
    pub(super) drag_start_page: usize,
    pub(super) last_drag_x: i16,
    pub(super) last_drag_at: Instant,
    pub(super) swipe_vel: f32,
    pub(crate) last_anim_at: Instant,
}

impl Default for DashboardState {
    fn default() -> Self {
        let now = Instant::now();
        Self {
            started: now,
            band: RadioBand::Fm,
            freq_khz: 89_900,
            station: "MZD-FM".to_string(),
            last_input: "Swipe pages or drag Volume / Backlight".to_string(),
            frame_count: 0,
            carousel_pos: 0.0,
            carousel_vel: 0.0,
            target_page: 0,
            vol_drag_frac: None,
            vol_drag_level: None,
            bl_drag_frac: None,
            bl_drag_pct: None,
            stage_x: 0.0,
            stage_y: 0.0,
            stage_vx: 0.0,
            stage_vy: 0.0,
            stage_centering: false,
            gesture: ActiveGesture::None,
            drag_start_x: 0,
            drag_start_pos: 0.0,
            drag_start_page: 0,
            last_drag_x: 0,
            last_drag_at: now,
            swipe_vel: 0.0,
            last_anim_at: now,
        }
    }
}

impl DashboardState {
    pub(crate) fn is_animating(&self) -> bool {
        let carousel_moving = self.gesture != ActiveGesture::CarouselSwipe
            && ((self.carousel_pos - self.target_page as f32).abs() > 0.0005
                || self.carousel_vel.abs() > 0.002);
        carousel_moving || self.stage_centering
    }

    /// Advance 60 fps critically-damped spring animations by `dt` seconds.
    /// Snaps cleanly to exact resting targets once settled so idle CPU returns to ~0%.
    pub(crate) fn step_animations(&mut self, dt: f32) {
        let dt = dt.clamp(0.001, 0.033);
        if self.gesture != ActiveGesture::CarouselSwipe {
            let target = self.target_page as f32;
            let disp = self.carousel_pos - target;
            if disp.abs() <= 0.0005 && self.carousel_vel.abs() <= 0.002 {
                self.carousel_pos = target;
                self.carousel_vel = 0.0;
            } else {
                let acc = -CAROUSEL_SPRING_K * disp - CAROUSEL_SPRING_DAMP * self.carousel_vel;
                self.carousel_vel += acc * dt;
                self.carousel_pos += self.carousel_vel * dt;
                if (self.carousel_pos - target).abs() <= 0.0005 && self.carousel_vel.abs() <= 0.01 {
                    self.carousel_pos = target;
                    self.carousel_vel = 0.0;
                }
            }
        }
        if self.stage_centering {
            let ax = -STAGE_SPRING_K * self.stage_x - STAGE_SPRING_DAMP * self.stage_vx;
            let ay = -STAGE_SPRING_K * self.stage_y - STAGE_SPRING_DAMP * self.stage_vy;
            self.stage_vx += ax * dt;
            self.stage_vy += ay * dt;
            self.stage_x += self.stage_vx * dt;
            self.stage_y += self.stage_vy * dt;
            if self.stage_x.abs() <= 0.002
                && self.stage_y.abs() <= 0.002
                && self.stage_vx.abs() <= 0.01
                && self.stage_vy.abs() <= 0.01
            {
                self.stage_x = 0.0;
                self.stage_y = 0.0;
                self.stage_vx = 0.0;
                self.stage_vy = 0.0;
                self.stage_centering = false;
            }
        }
    }

    pub(super) fn set_target_page(&mut self, page: usize, now: Instant) {
        self.target_page = page.min(CAROUSEL_PAGES - 1);
        self.last_anim_at = now;
    }
}

/// Snapshot of every visible datum on the `800×480` dashboard so idle event-loop ticks
/// skip redundant full-framebuffer software redraws (near-0% idle CPU).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RenderFingerprint {
    flags: u32,
    battery_mv: u16,
    volume: u8,
    max_volume: u8,
    backlight_pct: u8,
    gear: u8,
    speed_kph_x10: u16,
    steering_deg_x10: i16,
    camera_sig_state: u8,
    state_seq: u32,
    band: RadioBand,
    freq_khz: u32,
    station: String,
    last_input: String,
    elapsed_secs: u64,
    carousel_px: i32,
    vol_drag_px: i16,
    bl_drag_px: i16,
    stage_x_px: i16,
    stage_y_px: i16,
    gesture: ActiveGesture,
}

impl RenderFingerprint {
    pub(crate) fn capture(snap: &MzdStateShm, ui: &DashboardState) -> Self {
        Self {
            flags: snap.flags,
            battery_mv: snap.battery_mv,
            volume: snap.volume,
            max_volume: snap.max_volume,
            backlight_pct: snap.backlight_pct,
            gear: snap.gear,
            speed_kph_x10: snap.speed_kph_x10,
            steering_deg_x10: snap.steering_deg_x10,
            camera_sig_state: snap.camera_sig_state,
            state_seq: snap.seq,
            band: ui.band,
            freq_khz: ui.freq_khz,
            station: ui.station.clone(),
            last_input: ui.last_input.clone(),
            elapsed_secs: ui.started.elapsed().as_secs(),
            carousel_px: (ui.carousel_pos * DISPLAY_SHM_WIDTH as f32).round() as i32,
            vol_drag_px: ui
                .vol_drag_frac
                .map_or(-1, |f| (f * SLIDER_W as f32).round() as i16),
            bl_drag_px: ui
                .bl_drag_frac
                .map_or(-1, |f| (f * SLIDER_W as f32).round() as i16),
            stage_x_px: (ui.stage_x * 200.0).round() as i16,
            stage_y_px: (ui.stage_y * 200.0).round() as i16,
            gesture: ui.gesture,
        }
    }
}

/// Unified pure-2D `800×480` framebuffer backed by `mzd_display::Display` (`$MZD_SIM_DISPLAY_SHM`
/// under `mzd-vm`, or pure-`libc` DRM dumb buffers on `$MZD_DRM_DEVICE` on real Mazda hardware).
pub(crate) struct GuestDisplay {
    display: Display,
    canvas: Vec<u32>,
    scanout: Vec<u32>,
}

impl GuestDisplay {
    pub(crate) fn open() -> Option<Self> {
        match Display::open() {
            Ok(display) => Some(Self::from_display(display)),
            Err(DisplayError::NoBackend(_)) => None,
            Err(e) => {
                eprintln!("[hello-cmu] warn: display unavailable, running headless: {e}");
                None
            }
        }
    }

    #[cfg(test)]
    pub(crate) fn open_sim_shm(path: &Path) -> Option<Self> {
        match Display::open_sim_shm(path) {
            Ok(display) => Some(Self::from_display(display)),
            Err(e) => {
                eprintln!(
                    "[hello-cmu] warn: failed to open display.shm {}: {e}",
                    path.display()
                );
                None
            }
        }
    }

    fn from_display(display: Display) -> Self {
        let w = display.width() as usize;
        let h = display.height() as usize;
        println!(
            "[hello-cmu] display ready: {:?} {}x{} ({})",
            display.backend(),
            w,
            h,
            display.device_path().display()
        );
        let scanout = if w == DISPLAY_SHM_WIDTH as usize && h == DISPLAY_SHM_HEIGHT as usize {
            Vec::new()
        } else {
            vec![0u32; w.saturating_mul(h)]
        };
        Self {
            display,
            canvas: vec![0u32; DISPLAY_SHM_PIXEL_COUNT],
            scanout,
        }
    }

    pub(crate) fn render_and_present(&mut self, snap: &MzdStateShm, ui: &mut DashboardState) {
        if !self.display.is_master() {
            return;
        }
        render_dashboard_pixels(&mut self.canvas, snap, ui);
        let res = if self.scanout.is_empty() {
            self.display.present_xrgb8888(&self.canvas)
        } else {
            let dw = self.display.width() as usize;
            let dh = self.display.height() as usize;
            let sw = DISPLAY_SHM_WIDTH as usize;
            let sh = DISPLAY_SHM_HEIGHT as usize;
            let copy_w = dw.min(sw);
            let copy_h = dh.min(sh);
            self.scanout.fill(0);
            for y in 0..copy_h {
                self.scanout[y * dw..y * dw + copy_w]
                    .copy_from_slice(&self.canvas[y * sw..y * sw + copy_w]);
            }
            self.display.present_xrgb8888(&self.scanout)
        };
        if let Err(e) = res {
            eprintln!("[hello-cmu] warn: display present failed: {e}");
        }
    }
}

impl DrmMasterControl for GuestDisplay {
    fn is_master(&self) -> bool {
        self.display.is_master()
    }

    fn drop_master(&mut self) -> Result<(), DisplayError> {
        self.display.drop_master()
    }

    fn reclaim_master(&mut self) -> Result<(), DisplayError> {
        self.display.reclaim_master()
    }
}

/// Optional display wrapper allowing headless tests and lazy open after cold-boot Reverse failover.
pub(crate) struct OptionalDisplay {
    pub(crate) inner: Option<GuestDisplay>,
    pub(crate) auto_open: bool,
}

impl DrmMasterControl for OptionalDisplay {
    fn is_master(&self) -> bool {
        self.inner.as_ref().map_or(true, GuestDisplay::is_master)
    }

    fn drop_master(&mut self) -> Result<(), DisplayError> {
        if let Some(fb) = self.inner.as_mut() {
            fb.display.drop_master()?;
        }
        Ok(())
    }

    fn reclaim_master(&mut self) -> Result<(), DisplayError> {
        if self.inner.is_none() && self.auto_open {
            self.inner = GuestDisplay::open();
        }
        if let Some(fb) = self.inner.as_mut() {
            fb.display.reclaim_master()?;
        }
        Ok(())
    }
}

/// Re-render and present only when vehicle state, input, or active animation actually changed.
pub(crate) fn render_if_changed(
    disp: &mut OptionalDisplay,
    cur: &MzdStateShm,
    ui: &mut DashboardState,
    last_fp: &mut Option<RenderFingerprint>,
) {
    if let Some(fb) = disp.inner.as_mut() {
        if cur.is_drm_failover() {
            return;
        }
        let fp = RenderFingerprint::capture(cur, ui);
        if last_fp.as_ref() != Some(&fp) {
            fb.render_and_present(cur, ui);
            *last_fp = Some(fp);
        }
    }
}

/// Perceptual volume bar fill (`docs/mazda-ux-invariants.md` §1): `norm.powf(0.68)`.
pub(super) fn perceptual_volume_fill(volume: u8, max_volume: u8) -> f32 {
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

/// Inverse of `perceptual_volume_fill` so touch-dragging the Volume bar keeps the thumb
/// 1:1 glued directly under the finger across `0..=max_volume`.
pub(super) fn volume_from_bar_frac(vis_frac: f32, max_volume: u8) -> u8 {
    let f = vis_frac.clamp(0.0, 1.0);
    if f <= 0.0 {
        return 0;
    }
    if f >= 1.0 {
        return max_volume;
    }
    let norm = f.powf(1.0 / 0.68).clamp(0.0, 1.0);
    (norm * f32::from(max_volume))
        .round()
        .clamp(0.0, f32::from(max_volume)) as u8
}

pub(super) fn format_stage_axis(val: f32, neg_ch: char, pos_ch: char) -> String {
    let steps = (val * 9.0).round().clamp(-9.0, 9.0) as i32;
    if steps == 0 {
        "Center".to_string()
    } else if steps < 0 {
        format!("{neg_ch}{}", -steps)
    } else {
        format!("{pos_ch}{steps}")
    }
}
