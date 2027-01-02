// SPDX-License-Identifier: GPL-3.0-or-later
//! Dashboard state, render-skip fingerprinting, and `Display` framebuffer adapter.

use super::render::render_dashboard_pixels;
use super::SLIDER_W;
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
}

/// Live dashboard state rendered via `mzd_display::Display` (both `mzd-vm` and Mazda3 7" LVDS).
pub(crate) struct DashboardState {
    pub(super) started: Instant,
    pub(crate) band: RadioBand,
    pub(crate) freq_khz: u32,
    pub(crate) station: String,
    pub(crate) last_input: String,
    pub(super) frame_count: u32,
    pub(super) vol_drag_frac: Option<f32>,
    pub(super) vol_drag_level: Option<u8>,
    pub(super) bl_drag_frac: Option<f32>,
    pub(super) bl_drag_pct: Option<u8>,
    pub(super) gesture: ActiveGesture,
}

impl Default for DashboardState {
    fn default() -> Self {
        Self {
            started: Instant::now(),
            band: RadioBand::Fm,
            freq_khz: 89_900,
            station: "MZD-FM".to_string(),
            last_input: "Turn Commander or drag Volume / Backlight".to_string(),
            frame_count: 0,
            vol_drag_frac: None,
            vol_drag_level: None,
            bl_drag_frac: None,
            bl_drag_pct: None,
            gesture: ActiveGesture::None,
        }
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
    state_seq: u32,
    band: RadioBand,
    freq_khz: u32,
    station: String,
    last_input: String,
    elapsed_secs: u64,
    vol_drag_px: i16,
    bl_drag_px: i16,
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
            state_seq: snap.seq,
            band: ui.band,
            freq_khz: ui.freq_khz,
            station: ui.station.clone(),
            last_input: ui.last_input.clone(),
            elapsed_secs: ui.started.elapsed().as_secs(),
            vol_drag_px: ui
                .vol_drag_frac
                .map_or(-1, |f| (f * SLIDER_W as f32).round() as i16),
            bl_drag_px: ui
                .bl_drag_frac
                .map_or(-1, |f| (f * SLIDER_W as f32).round() as i16),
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

/// Optional display wrapper allowing headless tests and lazy open after cold-boot Reverse failover.
pub(crate) struct OptionalDisplay {
    pub(crate) inner: Option<GuestDisplay>,
    pub(crate) auto_open: bool,
}

impl DrmMasterControl for OptionalDisplay {
    fn is_master(&self) -> bool {
        self.inner
            .as_ref()
            .map_or(true, |fb| fb.display.is_master())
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

/// Re-render and present only when visible vehicle state or input actually changed.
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
