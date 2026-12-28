// SPDX-License-Identifier: GPL-3.0-or-later
//! Software `800×480` CMU display composer, anti-aliased proportional Inter typography,
//! and simulated FMVSS 111 Reverse camera test card for both headless `mzd-vm screenshot`
//! and native `mzd-vm run --gui`.
#![forbid(unsafe_code)]

mod draw;
mod font;
mod screens;

#[cfg(test)]
mod tests;

pub use screens::{
    cached_camera_shm_rgb565, render_boot_prompt_overlay, render_reverse_test_card,
    render_stopped_screen, render_waiting_screen,
};

use crate::png::write_xrgb_png;
use mzd_protocol::{
    DISPLAY_SHM_FILE, DISPLAY_SHM_HEIGHT, DISPLAY_SHM_PIXEL_COUNT, DISPLAY_SHM_WIDTH,
    DisplayShmHost, MzdFlags, MzdStateShm, STATE_SHM_FILE, StateShmReader, endpoint_path,
};
use std::path::Path;

pub const CMU_W: usize = DISPLAY_SHM_WIDTH as usize;
pub const CMU_H: usize = DISPLAY_SHM_HEIGHT as usize;

/// Origin of the composed `800×480` CMU display frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FrameSource {
    /// Live frame published by the Guest into `$MZD_SIM_DISPLAY_SHM` (with its raw seqlock seq).
    Guest(u32),
    /// Layer-1 `mzdd` DRM failover rendering the simulated Reverse camera test card.
    ReverseFailover,
    /// Layer-1 `mzdd` hosting `/bin/mzd-boot usb-prompt` over DRM after cooperative yield.
    BootPrompt,
    /// Virtual CMU splash shown before the Guest presents Frame 0 into `display.shm`.
    Waiting,
    /// Managed Guest process exited (clean ACC-Off shutdown or crash/evict).
    Stopped,
}

impl FrameSource {
    pub fn label(self) -> String {
        match self {
            FrameSource::Guest(seq) => format!("guest(seq={seq})"),
            FrameSource::ReverseFailover => "reverse-failover".to_string(),
            FrameSource::BootPrompt => "boot-prompt".to_string(),
            FrameSource::Waiting => "waiting".to_string(),
            FrameSource::Stopped => "stopped".to_string(),
        }
    }
}

/// Compose the live `800×480` CMU display framebuffer from `state.shm` + `display.shm`.
///
/// If `state.shm` indicates `MzdFlags::DRM_FAILOVER`, renders the simulated Reverse camera test
/// card (taking priority over Guest pixels exactly as `mzdd` does on car hardware!).
pub fn compose_display_frame(
    run_dir: &Path,
    display_host: Option<&DisplayShmHost>,
    fb: &mut [u32],
) -> Result<(FrameSource, MzdStateShm), String> {
    if fb.len() < DISPLAY_SHM_PIXEL_COUNT {
        return Err(format!(
            "framebuffer too small ({} < {DISPLAY_SHM_PIXEL_COUNT})",
            fb.len()
        ));
    }
    let snap = read_state_or_default(run_dir);
    let source = compose_from_snapshot(run_dir, display_host, &snap, &mut fb[..CMU_W * CMU_H]);
    Ok((source, snap))
}

/// Compose an `800×480` frame given an already-read `MzdStateShm` snapshot.
pub fn compose_from_snapshot(
    run_dir: &Path,
    display_host: Option<&DisplayShmHost>,
    snap: &MzdStateShm,
    fb: &mut [u32],
) -> FrameSource {
    if snap.is_drm_failover() {
        if snap.is_reverse() {
            render_reverse_test_card(fb, snap);
            return FrameSource::ReverseFailover;
        }
        render_boot_prompt_overlay(fb, snap);
        return FrameSource::BootPrompt;
    }

    let guest_seq = if let Some(host) = display_host {
        host.read_latest_xrgb(fb)
    } else {
        let disp_path = endpoint_path(run_dir, DISPLAY_SHM_FILE);
        DisplayShmHost::open_readonly(&disp_path)
            .ok()
            .and_then(|h| h.read_latest_xrgb(fb))
    };

    let source = if let Some(seq) = guest_seq {
        FrameSource::Guest(seq)
    } else {
        render_waiting_screen(fb, snap);
        FrameSource::Waiting
    };

    apply_display_optics(fb, snap);
    source
}

/// Capture the current `800×480` virtual CMU screen to a standard PNG file (100% headless).
pub fn capture_screenshot(
    run_dir: &Path,
    display_host: Option<&DisplayShmHost>,
    out_path: &Path,
) -> Result<FrameSource, String> {
    let mut fb = vec![0u32; DISPLAY_SHM_PIXEL_COUNT];
    let (source, _snap) = compose_display_frame(run_dir, display_host, &mut fb)?;
    write_xrgb_png(out_path, DISPLAY_SHM_WIDTH, DISPLAY_SHM_HEIGHT, &fb)?;
    Ok(source)
}

pub fn read_state_or_default(run_dir: &Path) -> MzdStateShm {
    let shm_path = endpoint_path(run_dir, STATE_SHM_FILE);
    StateShmReader::open(&shm_path)
        .ok()
        .and_then(|r| r.try_read())
        .unwrap_or_default()
}

/// Apply `SCREEN_OFF`, `STEALTH_DARK`, `backlight_pct == 0`, and compositor `scrim_alpha`
/// (outside Reverse, which always overrides screen-off per FMVSS 111).
pub fn apply_display_optics(fb: &mut [u32], snap: &MzdStateShm) {
    if snap.is_reverse() {
        return;
    }
    if snap.has_flag(MzdFlags::SCREEN_OFF)
        || snap.has_flag(MzdFlags::STEALTH_DARK)
        || (snap.is_hal_ready() && snap.backlight_pct == 0)
    {
        fb.fill(0x0000_0000);
        return;
    }
    if snap.scrim_alpha > 0 {
        let keep = u32::from(255u8.saturating_sub(snap.scrim_alpha));
        for px in fb.iter_mut() {
            let r = (((*px >> 16) & 0xFF) * keep) >> 8;
            let g = (((*px >> 8) & 0xFF) * keep) >> 8;
            let b = ((*px & 0xFF) * keep) >> 8;
            *px = (r << 16) | (g << 8) | b;
        }
    }
}
