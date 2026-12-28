// SPDX-License-Identifier: GPL-3.0-or-later
//! Mazda Gen-1 Day/Night & Smooth LVDS Backlight Controller.
//!
//! Normalizes Stock Mazda Connect `74.00.324A` 11-step (`-5..=+5`) Day (`100..=9800`, DP0=5000),
//! Night (`10..=1500`, NP0=150), and Reverse Camera (`>= 233` Night / `>= 1500` Day / `>= 2500`
//! stealth pre-wake) LVDS UART1 PWM tables (`0..=10000`) behind a clean `0..=100` percentage API!
//!
//! - 2-stage smooth 800 ms fade (`backlight_pct` + `scrim_alpha 0..=255`) to true LED-off (`0`).
//! - 25 ms smooth wake on Commander/Touch/Nav/Call/Daylight with first-blip wake consumption.
//! - Unconditional `0 ms` FMVSS 111 Reverse override (never consumed, never dark).

mod curves;
#[cfg(test)]
mod tests;

pub use curves::{
    apply_transient_scale_to_pwm, percent_to_stock_pwm, stock_step_to_percent,
    BACKLIGHT_SCALE_MAX_RAMP_MS, BACKLIGHT_SCALE_UNIT, DEFAULT_DAY_BRIGHTNESS,
    DEFAULT_NIGHT_BRIGHTNESS, DIM_FADE_MS, ILLUMINATION_VEIL_RAMP_MS, LVDS_BRIGHTNESS_MAX,
    MIN_HW_DUTY, PREWAKE_REVERSE_MIN_PWM, REVERSE_MIN_DAY_PWM, REVERSE_MIN_NIGHT_PWM,
    STOCK_DAY_CAMERA_CURVE, STOCK_DAY_CURVE, STOCK_NIGHT_CAMERA_CURVE, STOCK_NIGHT_CURVE,
    WAKE_RAMP_MS,
};

use crate::prefs::HwPrefs;
use curves::{RampSample, ScreenRamp, TransientScaleState};
use mzd_protocol::{HalEvent, NightModePolicy};

/// Outcome of a single [`BacklightController::tick_detailed`] step, distinguishing silent 100 Hz
/// hardware PWM updates from observable `HalEvent::Display` state changes (zero Guest IPC chatter!).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct BacklightTickOutcome {
    pub pwm_changed: bool,
    pub display_event_changed: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct IlluminationInputs {
    policy: NightModePolicy,
    can_night_mode: bool,
    dimmer_level: u8,
}

impl IlluminationInputs {
    fn effective_night_mode(self) -> bool {
        match self.policy {
            NightModePolicy::Auto => self.can_night_mode,
            NightModePolicy::Day => false,
            NightModePolicy::Night => true,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct AutoScreenOffConfig {
    timeout_s: u16,
    wake_for_nav: bool,
}

/// Normalized Day/Night & smooth screen-off backlight controller.
#[derive(Debug, Clone)]
pub struct BacklightController {
    day_percent: u8,
    night_percent: u8,
    night_trim_step: Option<i8>,
    illumination: IlluminationInputs,
    auto_off: AutoScreenOffConfig,
    screen_off: bool,
    stealth_dark: bool,
    reverse_active: bool,
    last_activity_ms: u64,
    last_wake: Option<&'static str>,
    ramp: ScreenRamp,
    scale: TransientScaleState,
    current_pwm: u16,
    current_pct: u8,
    scrim_alpha: u8,
}

impl Default for BacklightController {
    fn default() -> Self {
        Self::new(false)
    }
}

impl BacklightController {
    pub fn new(stealth_dark: bool) -> Self {
        let mut s = Self {
            day_percent: 50,   // Stock DP0 = 5000 PWM
            night_percent: 50, // Stock NP0 = 150 PWM
            night_trim_step: Some(0),
            illumination: IlluminationInputs {
                policy: NightModePolicy::Auto,
                can_night_mode: false,
                dimmer_level: 0,
            },
            auto_off: AutoScreenOffConfig {
                timeout_s: 0,
                wake_for_nav: true,
            },
            screen_off: false,
            stealth_dark,
            reverse_active: false,
            last_activity_ms: 0,
            last_wake: None,
            ramp: ScreenRamp::None,
            scale: TransientScaleState::default(),
            current_pwm: 0,
            current_pct: 0,
            scrim_alpha: if stealth_dark { 255 } else { 0 },
        };
        if !stealth_dark {
            s.snap_awake();
        }
        s
    }

    pub fn effective_night_mode(&self) -> bool {
        self.illumination.effective_night_mode()
    }

    pub fn active_percent_setting(&self) -> u8 {
        if self.effective_night_mode() {
            self.night_percent
        } else {
            self.day_percent
        }
    }

    pub fn night_policy(&self) -> NightModePolicy {
        self.illumination.policy
    }

    pub fn day_percent(&self) -> u8 {
        self.day_percent
    }

    pub fn night_percent(&self) -> u8 {
        self.night_percent
    }

    pub fn night_trim_step(&self) -> Option<i8> {
        self.night_trim_step
    }

    pub fn auto_off_timeout_s(&self) -> u16 {
        self.auto_off.timeout_s
    }

    pub fn wake_for_nav(&self) -> bool {
        self.auto_off.wake_for_nav
    }

    /// Hydrate display preferences from persisted [`HwPrefs`].
    pub fn apply_prefs(&mut self, prefs: &HwPrefs) {
        self.illumination.policy = prefs.night_mode;
        self.day_percent = prefs.day_pct.min(100);
        self.night_percent = prefs.night_pct.min(100);
        self.night_trim_step = prefs.night_trim_step.map(|s| s.clamp(-5, 5));
        self.auto_off.timeout_s = prefs.screen_off_timeout_s;
        self.auto_off.wake_for_nav = prefs.wake_for_nav;
        if !self.screen_off && (!self.stealth_dark || self.reverse_active) {
            self.snap_awake();
        }
    }

    fn base_awake_pwm(&self) -> u16 {
        let is_night = self.effective_night_mode();
        let pwm = if is_night {
            if let Some(step) = self.night_trim_step {
                let idx = (step.clamp(-5, 5) + 5) as usize;
                if self.reverse_active {
                    STOCK_NIGHT_CAMERA_CURVE[idx].max(REVERSE_MIN_NIGHT_PWM)
                } else {
                    STOCK_NIGHT_CURVE[idx]
                }
            } else {
                percent_to_stock_pwm(self.night_percent, true, self.reverse_active)
            }
        } else {
            percent_to_stock_pwm(self.day_percent, false, self.reverse_active)
        };
        if self.reverse_active && self.stealth_dark {
            pwm.max(PREWAKE_REVERSE_MIN_PWM)
        } else {
            pwm
        }
    }

    fn target_awake_pwm(&self) -> u16 {
        let base = self.base_awake_pwm();
        if self.reverse_active {
            // FMVSS 111: Reverse unconditionally bypasses transient scale (100% + Reverse floor).
            base
        } else {
            self.scale.apply_to_pwm(base)
        }
    }

    fn refresh_awake_pwm_if_idle(&mut self) {
        if !self.screen_off && (!self.stealth_dark || self.reverse_active) && !self.ramp.is_active()
        {
            self.current_pwm = self.target_awake_pwm();
        }
    }

    fn target_awake_pct(&self) -> u8 {
        let pct = self.active_percent_setting();
        if self.reverse_active {
            pct.max(25)
        } else {
            pct
        }
    }

    fn snap_awake(&mut self) {
        self.ramp = ScreenRamp::None;
        self.current_pwm = self.target_awake_pwm();
        self.current_pct = self.target_awake_pct();
        self.scrim_alpha = 0;
    }

    pub fn hardware_pwm(&self) -> u16 {
        self.current_pwm
    }

    pub fn backlight_pct(&self) -> u8 {
        self.current_pct
    }

    pub fn scrim_alpha(&self) -> u8 {
        self.scrim_alpha
    }

    pub fn is_screen_off(&self) -> bool {
        self.screen_off || (self.stealth_dark && !self.reverse_active)
    }

    pub fn is_reverse_override(&self) -> bool {
        self.reverse_active
    }

    pub fn dimmer_level(&self) -> u8 {
        self.illumination.dimmer_level
    }

    /// Instantaneous transient backlight scale in thousandths of a percent (`0..=100_000`).
    pub fn transient_scale_x1000(&self) -> u32 {
        self.scale.cur_x1000()
    }

    /// Target transient backlight scale percentage (`0..=100`).
    pub fn transient_scale_target_pct(&self) -> u8 {
        self.scale.target_pct()
    }

    /// Apply a strictly transient hardware backlight PWM multiplier (`0..=100%`) with optional
    /// `easeOutCubic` ramp (`0..=3000 ms`). Never mutates user Day/Night settings or `HwPrefs`.
    pub fn set_transient_scale(
        &mut self,
        scale_pct: u8,
        ramp_ms: u16,
        now_ms: u64,
        modeset_ready: bool,
    ) {
        self.scale.set(scale_pct, ramp_ms, now_ms, modeset_ready);
        self.refresh_awake_pwm_if_idle();
    }

    /// Called strictly when `CmdGuestReady` unlocks DRM/LVDS modeset so any pre-ready
    /// `CmdSetBacklightScale` starts its smooth `0 -> target` ramp right at Frame 0 reveal.
    pub fn on_display_modeset_ready(&mut self, now_ms: u64) {
        if self.scale.on_modeset_ready(self.reverse_active, now_ms) {
            self.refresh_awake_pwm_if_idle();
        }
    }

    /// Unconditionally reset transient scale back to `100%` (`ramp_ms = 0`, immediate) so Guest
    /// crash/disconnect or DRM failover can NEVER strand the LCD dim or dark.
    pub fn reset_transient_scale(&mut self) -> bool {
        let prev_pwm = self.current_pwm;
        let had_non_default = self.scale.reset();
        self.refresh_awake_pwm_if_idle();
        had_non_default || prev_pwm != self.current_pwm
    }

    pub fn set_stealth_dark(&mut self, dark: bool) {
        self.stealth_dark = dark;
        if self.reverse_active {
            self.snap_awake();
        } else if dark {
            self.ramp = ScreenRamp::None;
            self.current_pwm = 0;
            self.current_pct = 0;
            self.scrim_alpha = 255;
        } else if !self.screen_off {
            self.snap_awake();
        }
    }

    /// FMVSS 111 unconditional `0 ms` Reverse override.
    pub fn set_reverse(&mut self, engaged: bool, now_ms: u64) -> bool {
        if self.reverse_active == engaged {
            return false;
        }
        self.reverse_active = engaged;
        if engaged {
            self.last_wake = Some("reverse");
            self.snap_awake();
        } else if self.stealth_dark || self.screen_off {
            self.ramp = ScreenRamp::None;
            self.current_pwm = 0;
            self.current_pct = 0;
            self.scrim_alpha = 255;
        } else {
            self.last_activity_ms = now_ms;
            self.snap_awake();
        }
        true
    }

    /// Set normalized brightness `0..=100` for the current Day/Night regime.
    pub fn set_percent(&mut self, percent: u8, now_ms: u64) {
        let clamped = percent.min(100);
        if self.effective_night_mode() {
            self.night_percent = clamped;
            self.night_trim_step = None;
        } else {
            self.day_percent = clamped;
        }
        self.last_activity_ms = now_ms;
        if !self.screen_off && (!self.stealth_dark || self.reverse_active) {
            self.snap_awake();
        }
    }

    /// Set brightness using Stock Mazda `-5..=+5` step index for the active Day/Night regime.
    pub fn set_stock_step(&mut self, step: i8, now_ms: u64) {
        let clamped = step.clamp(-5, 5);
        if self.effective_night_mode() {
            self.set_night_trim_step(clamped, now_ms);
        } else {
            self.set_percent(stock_step_to_percent(clamped), now_ms);
        }
    }

    /// Set dedicated Stock `74.00.324A` Night brightness trim step (`-5..=+5`, `STOCK_NIGHT_CURVE`)
    /// without altering the Day brightness setting.
    pub fn set_night_trim_step(&mut self, step: i8, now_ms: u64) {
        let clamped = step.clamp(-5, 5);
        self.night_trim_step = Some(clamped);
        self.night_percent = stock_step_to_percent(clamped);
        self.last_activity_ms = now_ms;
        if self.effective_night_mode()
            && !self.screen_off
            && (!self.stealth_dark || self.reverse_active)
        {
            self.snap_awake();
        }
    }

    fn apply_effective_night_transition(&mut self, prev_pwm: u16, now_ms: u64) {
        if !self.reverse_active && !self.stealth_dark && !self.screen_off {
            let new_base = self.base_awake_pwm();
            self.scale
                .reanchor_for_base_change(prev_pwm, new_base, now_ms);
        }
        self.snap_awake();
    }

    pub fn set_night_policy(&mut self, policy: NightModePolicy, now_ms: u64) {
        self.scale.advance(now_ms);
        self.refresh_awake_pwm_if_idle();
        let was_night = self.effective_night_mode();
        let prev_pwm = self.current_pwm;
        self.illumination.policy = policy;
        let is_night = self.effective_night_mode();
        if was_night && !is_night && self.screen_off && !self.stealth_dark {
            self.wake("daylight", now_ms);
        } else if !self.screen_off && (!self.stealth_dark || self.reverse_active) {
            if was_night != is_night {
                self.apply_effective_night_transition(prev_pwm, now_ms);
            } else {
                self.snap_awake();
            }
        }
    }

    pub fn on_can_illumination(&mut self, night_mode: bool, dimmer_level: u8, now_ms: u64) -> bool {
        self.scale.advance(now_ms);
        self.refresh_awake_pwm_if_idle();
        let old_night = self.effective_night_mode();
        let old_dimmer = self.illumination.dimmer_level;
        let prev_pwm = self.current_pwm;
        self.illumination.can_night_mode = night_mode;
        self.illumination.dimmer_level = dimmer_level;
        let new_night = self.effective_night_mode();
        if old_night && !new_night && self.screen_off && !self.stealth_dark {
            self.wake("daylight", now_ms);
            return true;
        }
        if old_night != new_night || old_dimmer != dimmer_level {
            if !self.screen_off && (!self.stealth_dark || self.reverse_active) {
                if old_night != new_night {
                    self.apply_effective_night_transition(prev_pwm, now_ms);
                } else {
                    self.refresh_awake_pwm_if_idle();
                }
            }
            return true;
        }
        false
    }

    /// Update the reported instrument-cluster dimmer level (`0..=100` from HEC `0x0118`)
    /// without altering the authoritative CAN day/night state (`0x00E0`).
    pub fn on_can_dimmer_level(&mut self, dimmer_level: u8) -> bool {
        if self.illumination.dimmer_level == dimmer_level {
            return false;
        }
        self.illumination.dimmer_level = dimmer_level;
        true
    }

    pub fn set_screen_off(&mut self, off: bool, now_ms: u64) {
        if self.reverse_active {
            // FMVSS 111: screen-off is recorded for post-Reverse, never darkens Reverse.
            self.screen_off = off;
            return;
        }
        if off {
            if !self.screen_off {
                self.screen_off = true;
                self.ramp = ScreenRamp::DimmingToOff {
                    start_ms: now_ms,
                    start_pwm: self.current_pwm,
                    start_pct: self.current_pct,
                };
            }
        } else {
            self.wake("manual", now_ms);
        }
    }

    pub fn set_auto_screen_off(&mut self, timeout_s: u16, wake_for_nav: Option<bool>, now_ms: u64) {
        self.auto_off.timeout_s = timeout_s;
        if let Some(w) = wake_for_nav {
            self.auto_off.wake_for_nav = w;
        }
        self.last_activity_ms = now_ms;
    }

    /// Notify of user physical input (Commander/Touch). Returns `true` if the event was
    /// consumed solely to wake a sleeping/fading screen (never consumed during Reverse).
    pub fn on_user_input(&mut self, reason: &'static str, now_ms: u64) -> bool {
        self.last_activity_ms = now_ms;
        if self.reverse_active {
            return false;
        }
        if self.stealth_dark {
            return true;
        }
        if self.screen_off || self.ramp.is_dimming() {
            self.wake(reason, now_ms);
            return true;
        }
        false
    }

    /// Wake screen cleanly when ACC transitions OFF -> ON if dimmed/blanked during ACC-OFF hold.
    pub fn on_acc_on(&mut self, now_ms: u64) -> bool {
        if self.screen_off && !self.stealth_dark && !self.reverse_active {
            self.wake("acc_on", now_ms);
            return true;
        }
        false
    }

    /// Wake screen for upcoming navigation maneuver if `wake_for_nav` is enabled.
    pub fn on_nav_maneuver(&mut self, now_ms: u64) -> bool {
        if self.auto_off.wake_for_nav
            && self.screen_off
            && !self.stealth_dark
            && !self.reverse_active
        {
            self.wake("nav", now_ms);
            return true;
        }
        false
    }

    fn wake(&mut self, reason: &'static str, now_ms: u64) {
        self.screen_off = false;
        self.last_activity_ms = now_ms;
        self.last_wake = Some(reason);
        if self.stealth_dark && !self.reverse_active {
            return;
        }
        self.ramp = ScreenRamp::Waking {
            start_ms: now_ms,
            start_pwm: self.current_pwm,
            start_pct: self.current_pct,
            start_scrim: self.scrim_alpha,
        };
    }

    /// Returns `true` while an active smooth ramp (screen-off dim, wake, or transient scale)
    /// requires a 100 Hz (`10 ms`) reactor tick.
    pub fn has_active_ramp(&self) -> bool {
        self.ramp.is_active() || self.scale.is_ramping()
    }

    /// Backwards-compatible alias for [`Self::has_active_ramp`].
    pub fn is_ramping(&self) -> bool {
        self.has_active_ramp()
    }

    /// Advance auto-screen-off timer, 100 Hz transient scale ramp, and smooth 800 ms / 25 ms ramps.
    pub fn tick(&mut self, now_ms: u64) -> bool {
        let o = self.tick_detailed(now_ms);
        o.pwm_changed || o.display_event_changed
    }

    /// Detailed tick separating silent 100 Hz hardware PWM updates from `HalEvent::Display` changes.
    pub fn tick_detailed(&mut self, now_ms: u64) -> BacklightTickOutcome {
        let prev_pwm = self.current_pwm;
        let prev_display = (self.current_pct, self.scrim_alpha, self.screen_off);

        self.scale.advance(now_ms);
        self.refresh_awake_pwm_if_idle();

        if !self.reverse_active
            && !self.stealth_dark
            && !self.screen_off
            && self.effective_night_mode()
            && self.auto_off.timeout_s > 0
            && now_ms.saturating_sub(self.last_activity_ms)
                >= u64::from(self.auto_off.timeout_s) * 1_000
        {
            self.screen_off = true;
            self.ramp = ScreenRamp::DimmingToOff {
                start_ms: now_ms,
                start_pwm: self.current_pwm,
                start_pct: self.current_pct,
            };
        }

        let target_pwm = self.target_awake_pwm();
        let target_pct = self.target_awake_pct();
        if let Some(RampSample {
            pwm,
            pct,
            scrim_alpha,
        }) = self.ramp.advance(now_ms, target_pwm, target_pct)
        {
            self.current_pwm = pwm;
            self.current_pct = pct;
            self.scrim_alpha = scrim_alpha;
        }

        BacklightTickOutcome {
            pwm_changed: prev_pwm != self.current_pwm,
            display_event_changed: prev_display
                != (self.current_pct, self.scrim_alpha, self.screen_off),
        }
    }

    pub fn to_hal_event(&self, drm_failover: bool) -> HalEvent {
        HalEvent::Display {
            backlight_pct: self.current_pct,
            scrim_alpha: self.scrim_alpha,
            night_mode: self.effective_night_mode(),
            screen_off: self.is_screen_off(),
            drm_failover,
            reverse_override: self.reverse_active,
            last_wake: self.last_wake.map(String::from),
        }
    }
}

#[cfg(test)]
#[test]
fn stock_74_00_324a_curves_map_normalized_percent_verbatim() {
    assert_eq!(percent_to_stock_pwm(0, false, false), 0);
    assert_eq!(percent_to_stock_pwm(50, false, false), 5_000); // Stock DP0
    assert_eq!(percent_to_stock_pwm(100, false, false), 9_800); // Stock DP5
    assert_eq!(percent_to_stock_pwm(50, true, false), 150); // Stock NP0
    assert_eq!(percent_to_stock_pwm(100, true, false), 1_500); // Stock NP5
                                                               // Reverse camera minimum floors strictly enforced even at 0%
    assert!(percent_to_stock_pwm(0, true, true) >= REVERSE_MIN_NIGHT_PWM);
    assert!(percent_to_stock_pwm(0, false, true) >= REVERSE_MIN_DAY_PWM);
}
