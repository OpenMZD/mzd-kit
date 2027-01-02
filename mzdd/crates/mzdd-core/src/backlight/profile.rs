// SPDX-License-Identifier: GPL-3.0-or-later
//! Owning Day/Night brightness profile, illumination regime, and transient hardware scale state.

use super::curves::{
    percent_to_stock_pwm, stock_step_to_percent, IlluminationInputs, TransientScaleState,
    PREWAKE_REVERSE_MIN_PWM, REVERSE_MIN_NIGHT_PWM, STOCK_NIGHT_CAMERA_CURVE, STOCK_NIGHT_CURVE,
};
use crate::prefs::HwPrefs;
use mzd_protocol::NightModePolicy;

/// Outcome of an illumination policy or CAN day/night update.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct IlluminationDelta {
    pub(super) was_night: bool,
    pub(super) is_night: bool,
    pub(super) dimmer_changed: bool,
}

/// Owns Day/Night user brightness settings, CAN illumination state, and transient PWM scale.
#[derive(Debug, Clone)]
pub(super) struct BrightnessProfile {
    day_percent: u8,
    night_percent: u8,
    night_trim_step: Option<i8>,
    illumination: IlluminationInputs,
    scale: TransientScaleState,
}

impl Default for BrightnessProfile {
    fn default() -> Self {
        Self {
            day_percent: 50,   // Stock DP0 = 5000 PWM
            night_percent: 50, // Stock NP0 = 150 PWM
            night_trim_step: Some(0),
            illumination: IlluminationInputs {
                policy: NightModePolicy::Auto,
                can_night_mode: false,
                dimmer_level: 0,
            },
            scale: TransientScaleState::default(),
        }
    }
}

impl BrightnessProfile {
    #[inline]
    pub(super) fn effective_night_mode(&self) -> bool {
        self.illumination.effective_night_mode()
    }

    #[inline]
    pub(super) fn will_flip_can_night(&self, night_mode: bool) -> bool {
        self.illumination.policy == NightModePolicy::Auto
            && self.effective_night_mode() != night_mode
    }

    #[inline]
    fn active_percent_setting(&self) -> u8 {
        if self.effective_night_mode() {
            self.night_percent
        } else {
            self.day_percent
        }
    }

    #[inline]
    pub(super) fn night_policy(&self) -> NightModePolicy {
        self.illumination.policy
    }

    #[inline]
    pub(super) fn day_percent(&self) -> u8 {
        self.day_percent
    }

    #[inline]
    pub(super) fn night_percent(&self) -> u8 {
        self.night_percent
    }

    #[inline]
    pub(super) fn night_trim_step(&self) -> Option<i8> {
        self.night_trim_step
    }

    #[inline]
    pub(super) fn dimmer_level(&self) -> u8 {
        self.illumination.dimmer_level
    }

    #[inline]
    pub(super) fn transient_scale_x1000(&self) -> u32 {
        self.scale.cur_x1000()
    }

    #[inline]
    pub(super) fn is_scale_ramping(&self) -> bool {
        self.scale.is_ramping()
    }

    pub(super) fn apply_prefs(&mut self, prefs: &HwPrefs) {
        self.illumination.policy = prefs.night_mode;
        self.day_percent = prefs.day_pct.min(100);
        self.night_percent = prefs.night_pct.min(100);
        self.night_trim_step = prefs.night_trim_step.map(|s| s.clamp(-5, 5));
    }

    pub(super) fn base_awake_pwm(&self, reverse_active: bool, stealth_dark: bool) -> u16 {
        let is_night = self.effective_night_mode();
        let pwm = if is_night {
            if let Some(step) = self.night_trim_step {
                let idx = (step.clamp(-5, 5) + 5) as usize;
                if reverse_active {
                    STOCK_NIGHT_CAMERA_CURVE[idx].max(REVERSE_MIN_NIGHT_PWM)
                } else {
                    STOCK_NIGHT_CURVE[idx]
                }
            } else {
                percent_to_stock_pwm(self.night_percent, true, reverse_active)
            }
        } else {
            percent_to_stock_pwm(self.day_percent, false, reverse_active)
        };
        if reverse_active && stealth_dark {
            pwm.max(PREWAKE_REVERSE_MIN_PWM)
        } else {
            pwm
        }
    }

    pub(super) fn target_awake_pwm(&self, reverse_active: bool, stealth_dark: bool) -> u16 {
        let base = self.base_awake_pwm(reverse_active, stealth_dark);
        if reverse_active {
            // FMVSS 111: Reverse unconditionally bypasses transient scale (100% + Reverse floor).
            base
        } else {
            self.scale.apply_to_pwm(base)
        }
    }

    pub(super) fn target_awake_pct(&self, reverse_active: bool) -> u8 {
        let pct = self.active_percent_setting();
        if reverse_active {
            pct.max(25)
        } else {
            pct
        }
    }

    pub(super) fn set_percent(&mut self, percent: u8) {
        let clamped = percent.min(100);
        if self.effective_night_mode() {
            self.night_percent = clamped;
            self.night_trim_step = None;
        } else {
            self.day_percent = clamped;
        }
    }

    pub(super) fn set_night_trim_step(&mut self, step: i8) {
        let clamped = step.clamp(-5, 5);
        self.night_trim_step = Some(clamped);
        self.night_percent = stock_step_to_percent(clamped);
    }

    pub(super) fn set_night_policy(&mut self, policy: NightModePolicy) -> IlluminationDelta {
        let was_night = self.effective_night_mode();
        self.illumination.policy = policy;
        IlluminationDelta {
            was_night,
            is_night: self.effective_night_mode(),
            dimmer_changed: false,
        }
    }

    pub(super) fn set_can_illumination(
        &mut self,
        night_mode: bool,
        dimmer_level: u8,
    ) -> IlluminationDelta {
        let was_night = self.effective_night_mode();
        let old_dimmer = self.illumination.dimmer_level;
        self.illumination.can_night_mode = night_mode;
        self.illumination.dimmer_level = dimmer_level;
        IlluminationDelta {
            was_night,
            is_night: self.effective_night_mode(),
            dimmer_changed: old_dimmer != dimmer_level,
        }
    }

    pub(super) fn set_can_dimmer_level(&mut self, dimmer_level: u8) -> bool {
        if self.illumination.dimmer_level == dimmer_level {
            return false;
        }
        self.illumination.dimmer_level = dimmer_level;
        true
    }

    pub(super) fn advance_scale(&mut self, now_ms: u64) {
        self.scale.advance(now_ms);
    }

    pub(super) fn set_transient_scale(
        &mut self,
        scale_pct: u8,
        ramp_ms: u16,
        now_ms: u64,
        modeset_ready: bool,
    ) {
        self.scale.set(scale_pct, ramp_ms, now_ms, modeset_ready);
    }

    pub(super) fn on_display_modeset_ready(&mut self, reverse_active: bool, now_ms: u64) -> bool {
        self.scale.on_modeset_ready(reverse_active, now_ms)
    }

    pub(super) fn reset_transient_scale(&mut self) -> bool {
        self.scale.reset()
    }

    pub(super) fn reanchor_for_base_change(
        &mut self,
        prev_pwm: u16,
        reverse_active: bool,
        stealth_dark: bool,
        now_ms: u64,
    ) {
        let new_base = self.base_awake_pwm(reverse_active, stealth_dark);
        self.scale
            .reanchor_for_base_change(prev_pwm, new_base, now_ms);
    }
}
