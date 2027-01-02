// SPDX-License-Identifier: GPL-3.0-or-later
//! Stock Mazda Gen-1 LVDS PWM curves and smooth transient scale-ramp state.

/// Maximum Mazda Gen-1 LVDS UART1 backlight PWM value (`0..=10000`, `0.01%` duty units).
pub const LVDS_BRIGHTNESS_MAX: u16 = 10_000;
/// FMVSS 111 minimum visible Night Reverse camera backlight (Stock `NP0` floor `233`).
pub const REVERSE_MIN_NIGHT_PWM: u16 = 233;
/// FMVSS 111 minimum visible Day Reverse camera backlight (Stock `DM5` floor `1500`).
pub const REVERSE_MIN_DAY_PWM: u16 = 1_500;
/// FMVSS 111 minimum visible Reverse backlight when waking from stealth dark pre-wake.
pub const PREWAKE_REVERSE_MIN_PWM: u16 = 2_500;
/// Lowest flicker-free Mazda 7" LVDS LED duty cycle before software scrim takes over.
pub const MIN_HW_DUTY: u16 = 10;
/// Fixed-point unit (`100.000%`) for transient hardware backlight scale (`scale_pct * 1000`).
pub const BACKLIGHT_SCALE_UNIT: u32 = 100_000;
/// Maximum transient backlight PWM ramp duration (`3000 ms`, matching `MZD_BACKLIGHT_SCALE_MAX_RAMP_MS`).
pub const BACKLIGHT_SCALE_MAX_RAMP_MS: u16 = mzd_protocol::BACKLIGHT_SCALE_MAX_RAMP_MS;

/// Stock Mazda 11-step (`-5..=+5`) Day brightness PWM table.
pub const STOCK_DAY_CURVE: [u16; 11] = [
    100, 230, 500, 1140, 2430, 5000, 5890, 6670, 7440, 8450, 9800,
];
/// Stock Mazda 11-step (`-5..=+5`) Night brightness PWM table.
pub const STOCK_NIGHT_CURVE: [u16; 11] = [10, 20, 30, 50, 90, 150, 250, 390, 620, 940, 1500];
/// Stock Mazda 11-step (`-5..=+5`) Day Reverse camera PWM table.
pub const STOCK_DAY_CAMERA_CURVE: [u16; 11] = [
    1500, 2200, 2900, 3600, 4300, 5000, 5890, 6670, 7440, 8450, 9800,
];
/// Stock Mazda 11-step (`-5..=+5`) Night Reverse camera PWM table.
pub const STOCK_NIGHT_CAMERA_CURVE: [u16; 11] =
    [150, 167, 183, 200, 217, 233, 250, 390, 620, 940, 1500];

/// Smooth perceptual gamma-2.0 fade-to-off duration (`380 ms`), finishing right after a `340 ms`
/// guest curtain reaches pure black so physical LVDS LEDs glide smoothly to true LED-off (`0`).
pub const DIM_FADE_MS: u64 = 380;
/// Smooth perceptual gamma-2.0 wake-from-off ramp duration (`340 ms`); FMVSS 111 Reverse always
/// bypasses this ramp with a `0 ms` immediate snap.
pub const WAKE_RAMP_MS: u64 = 340;
/// Smooth PWM ramp duration (`250 ms`) when Day/Night illumination flips while a transient
/// BootVeil scale (`< 100%`) is active (outside Reverse), eliminating Night->Day PWM spikes.
pub const ILLUMINATION_VEIL_RAMP_MS: u64 = 250;
/// Maximum maneuver distance (`500 m`, ~0.3 mi) that counts as an approaching turn for
/// auto-screen-off `wake_for_nav` wake and mid-turn keep-awake.
pub const NAV_WAKE_APPROACH_DIST_M: u32 = 500;

/// Map normalized `0..=100` brightness onto a Stock `74.00.324A` 11-step curve with smooth
/// piecewise-linear interpolation (`0` -> `0` LED off, `50` -> Stock `DP0`/`NP0`, `100` -> `DP5`/`NP5`).
pub fn percent_to_stock_pwm(percent: u8, night_mode: bool, reverse: bool) -> u16 {
    let pct = percent.min(100);
    if pct == 0 && !reverse {
        return 0;
    }
    let curve = match (night_mode, reverse) {
        (false, false) => &STOCK_DAY_CURVE,
        (true, false) => &STOCK_NIGHT_CURVE,
        (false, true) => &STOCK_DAY_CAMERA_CURVE,
        (true, true) => &STOCK_NIGHT_CAMERA_CURVE,
    };
    let scaled = u32::from(pct) * 10; // 0..=1000 across 10 intervals
    let idx = (scaled / 100).min(9) as usize;
    let frac = scaled - (idx as u32 * 100);
    let lo = u32::from(curve[idx]);
    let hi = u32::from(curve[idx + 1]);
    let raw = (lo + ((hi - lo) * frac + 50) / 100) as u16;
    if reverse {
        let floor = if night_mode {
            REVERSE_MIN_NIGHT_PWM
        } else {
            REVERSE_MIN_DAY_PWM
        };
        raw.max(floor).min(LVDS_BRIGHTNESS_MAX)
    } else {
        raw.min(LVDS_BRIGHTNESS_MAX)
    }
}

/// Convert a Stock `-5..=+5` brightness step onto normalized `0..=100` (`-5 -> 0`, `0 -> 50`, `+5 -> 100`).
pub const fn stock_step_to_percent(step: i8) -> u8 {
    mzd_protocol::brightness_step_to_percent(step)
}

/// Apply fixed-point transient scale (`0..=BACKLIGHT_SCALE_UNIT`, thousandths of a percent)
/// to a base Stock PWM value, honoring true LED-off (`0`) and the flicker-free `MIN_HW_DUTY` floor.
pub fn apply_transient_scale_to_pwm(base_pwm: u16, scale_x1000: u32) -> u16 {
    let clamped_scale = scale_x1000.min(BACKLIGHT_SCALE_UNIT);
    if base_pwm == 0 || clamped_scale == 0 {
        return 0;
    }
    let num = u64::from(base_pwm) * u64::from(clamped_scale) + u64::from(BACKLIGHT_SCALE_UNIT / 2);
    let scaled = (num / u64::from(BACKLIGHT_SCALE_UNIT)) as u16;
    scaled.clamp(MIN_HW_DUTY, LVDS_BRIGHTNESS_MAX)
}

use super::power_sleep::{lerp_u32, perceptual_gamma_u32};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ScaleRamp {
    start_ms: u64,
    duration_ms: u64,
    start_scale_x1000: u32,
    target_scale_x1000: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct DeferredColdScale {
    target_scale_x1000: u32,
    ramp_ms: u16,
}

/// Owning sub-state for transient hardware backlight scale (`CmdSetBacklightScale`),
/// pre-`CmdGuestReady` deferred zero-flash reveal, and Day/Night veil re-anchoring.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct TransientScaleState {
    cur_x1000: u32,
    target_x1000: u32,
    ramp: Option<ScaleRamp>,
    deferred_cold: Option<DeferredColdScale>,
}

impl Default for TransientScaleState {
    fn default() -> Self {
        Self {
            cur_x1000: BACKLIGHT_SCALE_UNIT,
            target_x1000: BACKLIGHT_SCALE_UNIT,
            ramp: None,
            deferred_cold: None,
        }
    }
}

impl TransientScaleState {
    pub(super) fn cur_x1000(&self) -> u32 {
        self.cur_x1000
    }

    pub(super) fn is_ramping(&self) -> bool {
        self.ramp.is_some()
    }

    pub(super) fn apply_to_pwm(&self, base_pwm: u16) -> u16 {
        apply_transient_scale_to_pwm(base_pwm, self.cur_x1000)
    }

    pub(super) fn advance(&mut self, now_ms: u64) {
        if let Some(sr) = self.ramp {
            let elapsed = now_ms.saturating_sub(sr.start_ms);
            if elapsed >= sr.duration_ms {
                self.cur_x1000 = sr.target_scale_x1000;
                self.ramp = None;
            } else {
                self.cur_x1000 = perceptual_gamma_u32(
                    sr.start_scale_x1000,
                    sr.target_scale_x1000,
                    elapsed,
                    sr.duration_ms,
                );
            }
        }
    }

    pub(super) fn set(&mut self, scale_pct: u8, ramp_ms: u16, now_ms: u64, modeset_ready: bool) {
        let target_x1000 = u32::from(scale_pct.min(100)) * 1_000;
        let ramp_ms = ramp_ms.min(BACKLIGHT_SCALE_MAX_RAMP_MS);

        if !modeset_ready {
            self.cur_x1000 = 0;
            self.target_x1000 = target_x1000;
            self.ramp = None;
            self.deferred_cold = Some(DeferredColdScale {
                target_scale_x1000: target_x1000,
                ramp_ms,
            });
            return;
        }

        self.deferred_cold = None;
        self.advance(now_ms);
        self.target_x1000 = target_x1000;
        if ramp_ms == 0 || target_x1000 == self.cur_x1000 {
            self.cur_x1000 = target_x1000;
            self.ramp = None;
        } else {
            self.ramp = Some(ScaleRamp {
                start_ms: now_ms,
                duration_ms: u64::from(ramp_ms),
                start_scale_x1000: self.cur_x1000,
                target_scale_x1000: target_x1000,
            });
        }
    }

    pub(super) fn on_modeset_ready(&mut self, reverse_active: bool, now_ms: u64) -> bool {
        let Some(deferred) = self.deferred_cold.take() else {
            return false;
        };
        if reverse_active || deferred.ramp_ms == 0 || deferred.target_scale_x1000 == 0 {
            self.cur_x1000 = deferred.target_scale_x1000;
            self.target_x1000 = deferred.target_scale_x1000;
            self.ramp = None;
        } else {
            self.cur_x1000 = 0;
            self.target_x1000 = deferred.target_scale_x1000;
            self.ramp = Some(ScaleRamp {
                start_ms: now_ms,
                duration_ms: u64::from(deferred.ramp_ms),
                start_scale_x1000: 0,
                target_scale_x1000: deferred.target_scale_x1000,
            });
        }
        true
    }

    pub(super) fn reset(&mut self) -> bool {
        let had_non_default = self.cur_x1000 != BACKLIGHT_SCALE_UNIT
            || self.target_x1000 != BACKLIGHT_SCALE_UNIT
            || self.ramp.is_some()
            || self.deferred_cold.is_some();
        *self = Self::default();
        had_non_default
    }

    pub(super) fn reanchor_for_base_change(&mut self, prev_pwm: u16, new_base: u16, now_ms: u64) {
        if self.deferred_cold.is_some()
            || (self.cur_x1000 >= BACKLIGHT_SCALE_UNIT && self.target_x1000 >= BACKLIGHT_SCALE_UNIT)
            || new_base == 0
        {
            return;
        }
        // Re-anchor transient scale onto the new Day/Night base PWM so physical brightness
        // stays continuous at t=0 (zero instant Night->Day spike!), then ramp smoothly
        // over ILLUMINATION_VEIL_RAMP_MS toward the active scale target.
        let mut equiv_scale = ((u64::from(prev_pwm) * u64::from(BACKLIGHT_SCALE_UNIT)
            + u64::from(new_base) / 2)
            / u64::from(new_base))
        .min(u64::from(BACKLIGHT_SCALE_UNIT)) as u32;
        if prev_pwm > 0 && equiv_scale == 0 {
            equiv_scale = 1;
        }
        self.cur_x1000 = equiv_scale;
        if equiv_scale != self.target_x1000 {
            self.ramp = Some(ScaleRamp {
                start_ms: now_ms,
                duration_ms: ILLUMINATION_VEIL_RAMP_MS,
                start_scale_x1000: equiv_scale,
                target_scale_x1000: self.target_x1000,
            });
        } else {
            self.ramp = None;
        }
    }
}

/// Outcome of a single `BacklightController::tick_detailed` step, distinguishing silent 100 Hz
/// hardware PWM updates from observable `HalEvent::Display` state changes (zero Guest IPC chatter!).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct BacklightTickOutcome {
    pub pwm_changed: bool,
    pub display_event_changed: bool,
}

/// Instantaneous hardware PWM, normalized percentage, and compositor scrim output.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(super) struct RampSample {
    pub(super) pwm: u16,
    pub(super) pct: u8,
    pub(super) scrim_alpha: u8,
}

impl RampSample {
    pub(super) const BLANKED: Self = Self {
        pwm: 0,
        pct: 0,
        scrim_alpha: 255,
    };

    pub(super) const fn awake(pwm: u16, pct: u8) -> Self {
        Self {
            pwm,
            pct,
            scrim_alpha: 0,
        }
    }
}

/// Pure-integer `easeInQuad` (`t^2`) interpolation so compositor scrim closes smoothly during
/// the tail of `DimmingToOff` without creating an early double-darkening cliff against PWM fade.
fn ease_in_quad_u32(start: u32, target: u32, elapsed_ms: u64, duration_ms: u64) -> u32 {
    if duration_ms == 0 || elapsed_ms >= duration_ms {
        return target;
    }
    if elapsed_ms == 0 || start == target {
        return start;
    }
    let e = u128::from(elapsed_ms);
    let d = u128::from(duration_ms);
    let d2 = d * d;
    let e2 = e * e;
    if target >= start {
        let delta = u128::from(target - start);
        start + ((delta * e2 + d2 / 2) / d2) as u32
    } else {
        let delta = u128::from(start - target);
        start - ((delta * e2 + d2 / 2) / d2) as u32
    }
}

/// Smooth perceptual gamma-2.0 screen-off (`380 ms`) and wake (`340 ms`) ramp state machine.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ScreenRamp {
    None,
    DimmingToOff {
        start_ms: u64,
        start_pwm: u16,
        start_pct: u8,
        start_scrim: u8,
    },
    Waking {
        start_ms: u64,
        start_pwm: u16,
        start_pct: u8,
        start_scrim: u8,
    },
}

impl ScreenRamp {
    pub(super) const fn dimming(now_ms: u64, sample: RampSample) -> Self {
        Self::DimmingToOff {
            start_ms: now_ms,
            start_pwm: sample.pwm,
            start_pct: sample.pct,
            start_scrim: sample.scrim_alpha,
        }
    }

    pub(super) const fn waking(now_ms: u64, sample: RampSample) -> Self {
        Self::Waking {
            start_ms: now_ms,
            start_pwm: sample.pwm,
            start_pct: sample.pct,
            start_scrim: sample.scrim_alpha,
        }
    }

    pub(super) fn is_active(self) -> bool {
        !matches!(self, Self::None)
    }

    pub(super) fn is_dimming(self) -> bool {
        matches!(self, Self::DimmingToOff { .. })
    }

    pub(super) fn is_waking(self) -> bool {
        matches!(self, Self::Waking { .. })
    }

    pub(super) fn advance(
        &mut self,
        now_ms: u64,
        target_pwm: u16,
        target_pct: u8,
    ) -> Option<RampSample> {
        match *self {
            Self::None => None,
            Self::DimmingToOff {
                start_ms,
                start_pwm,
                start_pct,
                start_scrim,
            } => {
                let elapsed = now_ms.saturating_sub(start_ms);
                if elapsed >= DIM_FADE_MS {
                    *self = Self::None;
                    Some(RampSample {
                        pwm: 0,
                        pct: 0,
                        scrim_alpha: 255,
                    })
                } else {
                    let floor_pwm = MIN_HW_DUTY.min(start_pwm);
                    let pwm = perceptual_gamma_u32(
                        u32::from(start_pwm),
                        u32::from(floor_pwm),
                        elapsed,
                        DIM_FADE_MS,
                    ) as u16;
                    let floor_pct = start_pct.min(1);
                    let pct = lerp_u32(
                        u32::from(start_pct),
                        u32::from(floor_pct),
                        elapsed,
                        DIM_FADE_MS,
                    ) as u8;
                    let scrim_alpha = ease_in_quad_u32(
                        u32::from(start_scrim),
                        255,
                        elapsed,
                        DIM_FADE_MS,
                    )
                    .min(255) as u8;
                    Some(RampSample {
                        pwm,
                        pct,
                        scrim_alpha,
                    })
                }
            }
            Self::Waking {
                start_ms,
                start_pwm,
                start_pct,
                start_scrim,
            } => {
                let elapsed = now_ms.saturating_sub(start_ms);
                if elapsed >= WAKE_RAMP_MS {
                    *self = Self::None;
                    Some(RampSample {
                        pwm: target_pwm,
                        pct: target_pct,
                        scrim_alpha: 0,
                    })
                } else if elapsed == 0 {
                    Some(RampSample {
                        pwm: start_pwm,
                        pct: start_pct,
                        scrim_alpha: start_scrim,
                    })
                } else {
                    // When rising from true LED-off (`0`), anchor luminance interpolation at the
                    // flicker-free `MIN_HW_DUTY` floor (`10`) so the very first 10 ms tick rises
                    // gently off black with zero dead-zone plateau or harsh bottom-end pop.
                    let eff_start_pwm = if start_pwm == 0 {
                        MIN_HW_DUTY.min(target_pwm)
                    } else {
                        start_pwm
                    };
                    let pwm = perceptual_gamma_u32(
                        u32::from(eff_start_pwm),
                        u32::from(target_pwm),
                        elapsed,
                        WAKE_RAMP_MS,
                    )
                    .min(u32::from(LVDS_BRIGHTNESS_MAX)) as u16;
                    let pct = lerp_u32(
                        u32::from(start_pct),
                        u32::from(target_pct),
                        elapsed,
                        WAKE_RAMP_MS,
                    )
                    .min(100) as u8;
                    let scrim_alpha =
                        perceptual_gamma_u32(u32::from(start_scrim), 0, elapsed, WAKE_RAMP_MS)
                            .min(255) as u8;
                    Some(RampSample {
                        pwm,
                        pct,
                        scrim_alpha,
                    })
                }
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct IlluminationInputs {
    pub(super) policy: mzd_protocol::NightModePolicy,
    pub(super) can_night_mode: bool,
    pub(super) dimmer_level: u8,
}

impl IlluminationInputs {
    pub(super) fn effective_night_mode(self) -> bool {
        match self.policy {
            mzd_protocol::NightModePolicy::Auto => self.can_night_mode,
            mzd_protocol::NightModePolicy::Day => false,
            mzd_protocol::NightModePolicy::Night => true,
        }
    }
}
