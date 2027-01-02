// SPDX-License-Identifier: GPL-3.0-or-later
//! Mazda Gen-1 Day/Night & Smooth LVDS Backlight Controller.
//!
//! Normalizes Stock Mazda Connect `74.00.324A` 11-step (`-5..=+5`) Day (`100..=9800`, DP0=5000),
//! Night (`10..=1500`, NP0=150), and Reverse Camera (`>= 233` Night / `>= 1500` Day / `>= 2500`
//! stealth pre-wake) LVDS UART1 PWM tables (`0..=10000`) behind a clean `0..=100` percentage API!
//!
//! - Smooth `380 ms` perceptual gamma-2.0 fade (`backlight_pct` + `scrim_alpha 0..=255`) to true LED-off (`0`).
//! - Smooth `340 ms` perceptual gamma-2.0 wake on Commander/Touch/Nav/Call/Daylight/ACC-ON (`0 ms` Reverse bypass).
//! - Smooth `180 ms` perceptual gamma-2.0 power-sleep fade-out + `30 ms` `SleepMode(6)` settle on ACC-OFF / dark `PowerHold`.
//! - Unconditional `0 ms` FMVSS 111 Reverse override (never consumed, never dark).

mod blanking;
mod curves;
mod power_sleep;
mod profile;
#[cfg(test)]
mod tests;

pub use curves::{
    apply_transient_scale_to_pwm, percent_to_stock_pwm, stock_step_to_percent,
    BacklightTickOutcome, BACKLIGHT_SCALE_MAX_RAMP_MS, BACKLIGHT_SCALE_UNIT, DIM_FADE_MS,
    ILLUMINATION_VEIL_RAMP_MS, LVDS_BRIGHTNESS_MAX, MIN_HW_DUTY, NAV_WAKE_APPROACH_DIST_M,
    PREWAKE_REVERSE_MIN_PWM, REVERSE_MIN_DAY_PWM, REVERSE_MIN_NIGHT_PWM, STOCK_DAY_CAMERA_CURVE,
    STOCK_DAY_CURVE, STOCK_NIGHT_CAMERA_CURVE, STOCK_NIGHT_CURVE, WAKE_RAMP_MS,
};
pub use power_sleep::{POWER_SLEEP_FADE_MS, POWER_SLEEP_SETTLE_MS};

use crate::prefs::HwPrefs;
use blanking::ScreenBlanking;
use curves::{RampSample, ScreenRamp};
use mzd_protocol::{HalEvent, NightModePolicy};
use power_sleep::PowerSleepState;
use profile::{BrightnessProfile, IlluminationDelta};

/// Normalized Day/Night, power-sleep fade, and smooth screen-off backlight controller.
#[derive(Debug, Clone)]
pub struct BacklightController {
    profile: BrightnessProfile,
    blanking: ScreenBlanking,
    stealth_dark: bool,
    reverse_active: bool,
    ramp: ScreenRamp,
    power_sleep: PowerSleepState,
    output: RampSample,
}

impl Default for BacklightController {
    fn default() -> Self {
        Self::new(false)
    }
}

impl BacklightController {
    pub fn new(stealth_dark: bool) -> Self {
        let mut s = Self {
            profile: BrightnessProfile::default(),
            blanking: ScreenBlanking::default(),
            stealth_dark,
            reverse_active: false,
            ramp: ScreenRamp::None,
            power_sleep: PowerSleepState::Awake,
            output: if stealth_dark {
                RampSample::BLANKED
            } else {
                RampSample::default()
            },
        };
        if !stealth_dark {
            s.snap_awake();
        }
        s
    }

    pub fn effective_night_mode(&self) -> bool {
        self.profile.effective_night_mode()
    }

    pub fn night_policy(&self) -> NightModePolicy {
        self.profile.night_policy()
    }

    pub fn day_percent(&self) -> u8 {
        self.profile.day_percent()
    }

    pub fn night_percent(&self) -> u8 {
        self.profile.night_percent()
    }

    pub fn night_trim_step(&self) -> Option<i8> {
        self.profile.night_trim_step()
    }

    pub fn auto_off_timeout_s(&self) -> u16 {
        self.blanking.auto_off_timeout_s()
    }

    pub fn wake_for_nav(&self) -> bool {
        self.blanking.wake_for_nav()
    }

    /// Hydrate display preferences from persisted [`HwPrefs`].
    pub fn apply_prefs(&mut self, prefs: &HwPrefs) {
        self.profile.apply_prefs(prefs);
        self.blanking.apply_prefs(prefs);
        if self.is_display_allowed_lit() {
            self.snap_awake();
        }
    }

    fn target_awake_pwm(&self) -> u16 {
        self.profile
            .target_awake_pwm(self.reverse_active, self.stealth_dark)
    }

    fn target_awake_pct(&self) -> u8 {
        self.profile.target_awake_pct(self.reverse_active)
    }

    #[inline]
    fn is_display_allowed_lit(&self) -> bool {
        self.reverse_active
            || (!self.blanking.is_off() && !self.stealth_dark && self.power_sleep.is_awake())
    }

    fn refresh_awake_pwm_if_idle(&mut self) {
        if self.is_display_allowed_lit() && !self.ramp.is_active() {
            self.output.pwm = self.target_awake_pwm();
        }
    }

    fn snap_awake(&mut self) {
        self.ramp = ScreenRamp::None;
        self.output = RampSample::awake(self.target_awake_pwm(), self.target_awake_pct());
    }

    fn snap_blanked(&mut self) {
        self.ramp = ScreenRamp::None;
        self.output = RampSample::BLANKED;
    }

    fn arm_wake_ramp(&mut self, now_ms: u64) {
        self.ramp = ScreenRamp::waking(now_ms, self.output);
    }

    fn arm_dim_ramp(&mut self, now_ms: u64) {
        self.ramp = ScreenRamp::dimming(now_ms, self.output);
    }

    pub fn hardware_pwm(&self) -> u16 {
        self.output.pwm
    }

    pub fn backlight_pct(&self) -> u8 {
        self.output.pct
    }

    pub fn scrim_alpha(&self) -> u8 {
        self.output.scrim_alpha
    }

    pub fn is_screen_off(&self) -> bool {
        self.blanking.is_off() || (self.stealth_dark && !self.reverse_active)
    }

    pub fn dimmer_level(&self) -> u8 {
        self.profile.dimmer_level()
    }

    /// Instantaneous transient backlight scale in thousandths of a percent (`0..=100_000`).
    pub fn transient_scale_x1000(&self) -> u32 {
        self.profile.transient_scale_x1000()
    }

    /// True while a graceful ACC-OFF / dark `PowerHold` LVDS fade-out is actively descending
    /// toward `0` (before `SleepMode(6)` asserts). Always `false` during FMVSS 111 Reverse.
    pub fn is_power_sleep_fading_out(&self) -> bool {
        !self.reverse_active && self.power_sleep.is_fading_out()
    }

    /// True while hardware PWM has reached `0` and `mzd-lvds` is completing `SleepMode(6)`.
    pub fn is_power_sleep_settling(&self) -> bool {
        !self.reverse_active && self.power_sleep.is_settling()
    }

    /// True while either `FadingOut` or `SettlingSleep` is active outside Reverse.
    pub fn is_power_sleep_busy(&self) -> bool {
        !self.reverse_active && self.power_sleep.is_busy()
    }

    /// Arm or continue a graceful `180 ms` perceptual fade-out followed by `30 ms` `SleepMode(6)`
    /// settle. Returns `true` when fade or settle work remains active, or `false` when already
    /// dark (`0 ms` fast path) or inhibited by Reverse.
    pub fn begin_power_sleep_fade(&mut self, now_ms: u64) -> bool {
        if self.reverse_active {
            return false;
        }
        self.ramp = ScreenRamp::None;
        if self.stealth_dark {
            self.power_sleep = PowerSleepState::Asleep;
            self.output.pwm = 0;
            return false;
        }
        self.power_sleep.begin_fade(self.output.pwm, now_ms)
    }

    /// Immediately cut power-sleep backlight to `0` (`Asleep`) with `0 ms` delay for emergency
    /// `LowVoltage` / `Thermal` shutdowns or final `SignalPowerdownReady`.
    pub fn snap_power_sleep_dark(&mut self) {
        self.power_sleep = PowerSleepState::Asleep;
        if !self.reverse_active {
            self.ramp = ScreenRamp::None;
            self.output.pwm = 0;
        }
    }

    pub fn wake_from_power_sleep(&mut self, now_ms: u64) -> bool {
        if self.power_sleep.is_awake() {
            return false;
        }
        self.power_sleep = PowerSleepState::Awake;
        if self.reverse_active || self.stealth_dark || self.blanking.is_off() {
            return false;
        }
        self.blanking.note_activity(now_ms);
        let (target_pwm, target_pct) = (self.target_awake_pwm(), self.target_awake_pct());
        if target_pwm == 0 {
            self.ramp = ScreenRamp::None;
            self.output.pwm = 0;
        } else if self.output == RampSample::awake(target_pwm, target_pct) {
            self.ramp = ScreenRamp::None;
        } else {
            self.arm_wake_ramp(now_ms);
        }
        true
    }

    /// Exit Door-Open Stealth Pre-Wake (`stealth_dark: true -> false`) on ACC-ON.
    /// Honors a Guest `scale == 0%` pre-wake pin with `0` PWM; otherwise ramps over `WAKE_RAMP_MS`.
    pub fn wake_from_stealth_dark(&mut self, now_ms: u64) {
        self.stealth_dark = false;
        self.power_sleep = PowerSleepState::Awake;
        if self.reverse_active {
            self.snap_awake();
        } else if !self.blanking.is_off() {
            self.blanking.note_activity(now_ms);
            if self.target_awake_pwm() == 0 {
                self.snap_awake();
            } else {
                self.arm_wake_ramp(now_ms);
            }
        }
    }

    /// Apply a strictly transient hardware backlight PWM multiplier (`0..=100%`) with optional
    /// perceptual gamma-2.0 ramp (`0..=3000 ms`). Never mutates user Day/Night settings or `HwPrefs`.
    pub fn set_transient_scale(
        &mut self,
        scale_pct: u8,
        ramp_ms: u16,
        now_ms: u64,
        modeset_ready: bool,
    ) {
        self.profile
            .set_transient_scale(scale_pct, ramp_ms, now_ms, modeset_ready);
        self.refresh_awake_pwm_if_idle();
    }

    /// Called strictly when `CmdGuestReady` unlocks DRM/LVDS modeset so any pre-ready
    /// `CmdSetBacklightScale` starts its smooth `0 -> target` ramp right at Frame 0 reveal.
    pub fn on_display_modeset_ready(&mut self, now_ms: u64) {
        if self
            .profile
            .on_display_modeset_ready(self.reverse_active, now_ms)
        {
            self.refresh_awake_pwm_if_idle();
        }
    }

    /// Unconditionally reset transient scale back to `100%` (`ramp_ms = 0`, immediate) so Guest
    /// crash/disconnect or DRM failover can NEVER strand the LCD dim or dark.
    pub fn reset_transient_scale(&mut self) -> bool {
        let prev_pwm = self.output.pwm;
        let had_non_default = self.profile.reset_transient_scale();
        self.refresh_awake_pwm_if_idle();
        had_non_default || prev_pwm != self.output.pwm
    }

    pub fn set_stealth_dark(&mut self, dark: bool) {
        self.stealth_dark = dark;
        self.power_sleep = PowerSleepState::Awake;
        if self.reverse_active {
            self.snap_awake();
        } else if dark {
            self.snap_blanked();
        } else if !self.blanking.is_off() {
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
            if self.power_sleep.is_busy() {
                self.power_sleep = PowerSleepState::Asleep;
            }
            self.blanking.record_reverse_wake();
            self.snap_awake();
        } else if self.stealth_dark || self.blanking.is_off() {
            self.snap_blanked();
        } else if !self.power_sleep.is_awake() {
            self.ramp = ScreenRamp::None;
            self.output.pwm = 0;
        } else {
            self.blanking.note_activity(now_ms);
            self.snap_awake();
        }
        true
    }

    /// Set normalized brightness `0..=100` for the current Day/Night regime.
    pub fn set_percent(&mut self, percent: u8, now_ms: u64) {
        self.profile.set_percent(percent);
        self.blanking.note_activity(now_ms);
        if self.is_display_allowed_lit() {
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
        self.profile.set_night_trim_step(step);
        self.blanking.note_activity(now_ms);
        if self.effective_night_mode() && self.is_display_allowed_lit() {
            self.snap_awake();
        }
    }

    fn apply_effective_night_transition(
        &mut self,
        prev_pwm: u16,
        preserve_wake_ramp: bool,
        now_ms: u64,
    ) {
        if preserve_wake_ramp && !self.reverse_active && self.ramp.is_waking() {
            self.arm_wake_ramp(now_ms);
            return;
        }
        if !self.reverse_active && self.is_display_allowed_lit() {
            self.profile.reanchor_for_base_change(
                prev_pwm,
                self.reverse_active,
                self.stealth_dark,
                now_ms,
            );
        }
        self.snap_awake();
    }

    fn apply_illumination_delta(
        &mut self,
        delta: IlluminationDelta,
        prev_pwm: u16,
        snap_unchanged: bool,
        now_ms: u64,
    ) -> bool {
        if delta.was_night
            && !delta.is_night
            && self.blanking.is_off()
            && !self.stealth_dark
            && self.power_sleep.is_awake()
        {
            self.wake("daylight", now_ms);
            return true;
        }
        let changed = delta.was_night != delta.is_night || delta.dimmer_changed;
        if (changed || snap_unchanged) && self.is_display_allowed_lit() {
            if delta.was_night != delta.is_night {
                self.apply_effective_night_transition(prev_pwm, !snap_unchanged, now_ms);
            } else if snap_unchanged {
                self.snap_awake();
            } else {
                self.refresh_awake_pwm_if_idle();
            }
        }
        changed
    }

    pub fn set_night_policy(&mut self, policy: NightModePolicy, now_ms: u64) {
        self.profile.advance_scale(now_ms);
        self.refresh_awake_pwm_if_idle();
        let prev_pwm = self.output.pwm;
        let delta = self.profile.set_night_policy(policy);
        let _ = self.apply_illumination_delta(delta, prev_pwm, true, now_ms);
    }

    pub fn on_can_illumination(&mut self, night_mode: bool, dimmer_level: u8, now_ms: u64) -> bool {
        if self.profile.will_flip_can_night(night_mode) && self.is_display_allowed_lit() {
            self.profile.advance_scale(now_ms);
            if self.ramp.is_waking() {
                self.advance_ramp_step(now_ms);
            }
            self.refresh_awake_pwm_if_idle();
        }
        let prev_pwm = self.output.pwm;
        let delta = self.profile.set_can_illumination(night_mode, dimmer_level);
        self.apply_illumination_delta(delta, prev_pwm, false, now_ms)
    }

    /// Update the reported instrument-cluster dimmer level (`0..=100` from HEC `0x0118`)
    /// without altering the authoritative CAN day/night state (`0x00E0`).
    pub fn on_can_dimmer_level(&mut self, dimmer_level: u8) -> bool {
        self.profile.set_can_dimmer_level(dimmer_level)
    }

    pub fn set_screen_off(&mut self, off: bool, now_ms: u64) {
        if self.reverse_active {
            // FMVSS 111: screen-off is recorded for post-Reverse, never darkens Reverse.
            self.blanking.set_manual_mode_for_reverse(off);
            return;
        }
        if off {
            if self.blanking.enter_manual_off() && !self.stealth_dark && self.power_sleep.is_awake()
            {
                self.arm_dim_ramp(now_ms);
            }
        } else {
            self.wake("manual", now_ms);
        }
    }

    pub fn set_auto_screen_off(&mut self, timeout_s: u16, wake_for_nav: Option<bool>, now_ms: u64) {
        self.blanking
            .set_auto_screen_off(timeout_s, wake_for_nav, now_ms);
    }

    /// Notify of user physical input (Commander/Touch). Returns `true` if the event was
    /// consumed solely to wake a sleeping/fading screen (never consumed during Reverse).
    pub fn on_user_input(&mut self, reason: &'static str, now_ms: u64) -> bool {
        self.blanking.note_activity(now_ms);
        if self.reverse_active {
            return false;
        }
        if self.stealth_dark || !self.power_sleep.is_awake() {
            return true;
        }
        if self.blanking.is_off() || self.ramp.is_dimming() {
            self.wake(reason, now_ms);
            return true;
        }
        false
    }

    /// Wake screen cleanly when ACC transitions OFF -> ON if dimmed/blanked during ACC-OFF hold.
    pub fn on_acc_on(&mut self, now_ms: u64) -> bool {
        if self.blanking.is_off()
            && !self.stealth_dark
            && !self.reverse_active
            && self.power_sleep.is_awake()
        {
            self.wake("acc_on", now_ms);
            return true;
        }
        false
    }

    /// Reset nav-wake edge tracking when active turn-by-turn guidance clears.
    pub fn on_nav_cleared(&mut self) {
        self.blanking.clear_nav();
    }

    /// Approach-gated nav wake and mid-turn keep-awake:
    /// - Ignores empty / `"noturn"` / `"none"` maneuvers and highway cruises (`> 500 m`).
    /// - Never wakes a manually blanked screen (`ManualOff`).
    /// - Wakes an auto-dimmed screen (`AutoOff`) on turns within `<= 500 m` or fresh
    ///   `"rerouting"` / `"arrived"` edges, and refreshes activity while awake during an
    ///   approaching turn so the display does not auto-dim mid-intersection.
    pub fn on_nav_maneuver(&mut self, maneuver: &str, distance_m: u32, now_ms: u64) -> bool {
        let can_wake = !self.stealth_dark && self.power_sleep.is_awake() && !self.reverse_active;
        if self
            .blanking
            .evaluate_nav_wake(maneuver, distance_m, can_wake, now_ms)
        {
            self.wake("nav", now_ms);
            return true;
        }
        false
    }

    fn wake(&mut self, reason: &'static str, now_ms: u64) {
        self.blanking.record_wake(reason, now_ms);
        if (self.stealth_dark || !self.power_sleep.is_awake()) && !self.reverse_active {
            return;
        }
        self.arm_wake_ramp(now_ms);
    }

    /// Returns `true` while an active smooth ramp (screen-off dim, wake, power-sleep fade/settle,
    /// or transient scale) requires a 100 Hz (`10 ms`) reactor tick.
    pub fn has_active_ramp(&self) -> bool {
        self.ramp.is_active() || self.profile.is_scale_ramping() || self.is_power_sleep_busy()
    }

    /// Backwards-compatible alias for [`Self::has_active_ramp`].
    pub fn is_ramping(&self) -> bool {
        self.has_active_ramp()
    }

    /// Advance auto-screen-off timer, 100 Hz transient scale, power-sleep fade, and screen ramps.
    pub fn tick(&mut self, now_ms: u64) -> bool {
        let o = self.tick_detailed(now_ms);
        o.pwm_changed || o.display_event_changed
    }

    fn display_event_key(&self) -> (u8, u8, bool) {
        (
            self.output.pct,
            self.output.scrim_alpha,
            self.blanking.is_off(),
        )
    }

    /// Detailed tick separating silent 100 Hz hardware PWM updates from `HalEvent::Display` changes.
    pub fn tick_detailed(&mut self, now_ms: u64) -> BacklightTickOutcome {
        let prev_pwm = self.output.pwm;
        let prev_display = self.display_event_key();

        self.profile.advance_scale(now_ms);
        self.refresh_awake_pwm_if_idle();

        if !self.reverse_active && !self.power_sleep.is_awake() {
            if let Some(pwm) = self.power_sleep.advance(now_ms) {
                self.output.pwm = pwm;
            }
        } else {
            if !self.reverse_active
                && !self.stealth_dark
                && self
                    .blanking
                    .check_auto_off_timeout(self.effective_night_mode(), now_ms)
            {
                self.arm_dim_ramp(now_ms);
            }
            self.advance_ramp_step(now_ms);
        }

        BacklightTickOutcome {
            pwm_changed: prev_pwm != self.output.pwm,
            display_event_changed: prev_display != self.display_event_key(),
        }
    }

    fn advance_ramp_step(&mut self, now_ms: u64) {
        let (target_pwm, target_pct) = (self.target_awake_pwm(), self.target_awake_pct());
        if let Some(sample) = self.ramp.advance(now_ms, target_pwm, target_pct) {
            self.output = sample;
        }
    }

    pub fn to_hal_event(&self, drm_failover: bool) -> HalEvent {
        HalEvent::Display {
            backlight_pct: self.output.pct,
            scrim_alpha: self.output.scrim_alpha,
            night_mode: self.effective_night_mode(),
            screen_off: self.is_screen_off(),
            drm_failover,
            reverse_override: self.reverse_active,
            last_wake: self.blanking.last_wake().map(String::from),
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
    assert!(percent_to_stock_pwm(0, true, true) >= REVERSE_MIN_NIGHT_PWM);
    assert!(percent_to_stock_pwm(0, false, true) >= REVERSE_MIN_DAY_PWM);
}
