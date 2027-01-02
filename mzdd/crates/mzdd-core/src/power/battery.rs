// SPDX-License-Identifier: GPL-3.0-or-later
//! Calibrated 12 V battery telemetry plausibility, freshness, and low-voltage hysteresis tracker.

use super::{
    BATTERY_MAX_AGE_MS, CRITICAL_BATTERY_MV, LOW_BATTERY_CUTOFF_MV, LOW_BATTERY_DEBOUNCE_SAMPLES,
    LOW_BATTERY_HYSTERESIS_MV, MIN_PLAUSIBLE_BATTERY_MV, MIN_SAFE_BATTERY_MV,
};
use mzd_protocol::MAX_PLAUSIBLE_BATTERY_MV;

/// Fail-closed 12 V rail battery monitor owned by [`super::PowerSupervisor`].
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct BatteryMonitor {
    mv: Option<u16>,
    ts_ms: Option<u64>,
    seen_calibrated: bool,
    low_voltage_streak: u8,
}

impl BatteryMonitor {
    #[inline]
    pub(crate) const fn mv(&self) -> Option<u16> {
        self.mv
    }

    #[inline]
    pub(crate) const fn ts_ms(&self) -> Option<u64> {
        self.ts_ms
    }

    #[inline]
    pub(crate) const fn is_calibrated(&self) -> bool {
        self.seen_calibrated
    }

    #[inline]
    pub(crate) const fn low_voltage_streak(&self) -> u8 {
        self.low_voltage_streak
    }

    #[inline]
    pub(crate) fn reset_low_voltage_streak(&mut self) {
        self.low_voltage_streak = 0;
    }

    /// Clear battery telemetry in virtual CMU simulator mode when `battery 0` is injected.
    #[cfg(feature = "sim")]
    pub(crate) fn clear_for_sim(&mut self) {
        self.mv = None;
        self.ts_ms = None;
        self.seen_calibrated = false;
        self.low_voltage_streak = 0;
    }

    /// Accept one calibrated 12 V rail sample (`5_000..=20_000 mV`).
    /// Implausible values (such as CAN SNA `0xFFFF`) return `None` without refreshing timestamps
    /// or clearing `low_voltage_streak`.
    pub(crate) fn record_sample(&mut self, mv: u16, now_ms: u64) -> Option<u16> {
        if !(MIN_PLAUSIBLE_BATTERY_MV..=MAX_PLAUSIBLE_BATTERY_MV).contains(&mv) {
            return None;
        }
        self.mv = Some(mv);
        self.ts_ms = Some(now_ms);
        self.seen_calibrated = true;
        Some(mv)
    }

    #[inline]
    pub(crate) fn is_fresh(&self, now_ms: u64) -> bool {
        match (self.mv, self.ts_ms) {
            (Some(_), Some(ts)) => now_ms.saturating_sub(ts) <= BATTERY_MAX_AGE_MS,
            _ => false,
        }
    }

    #[inline]
    pub(crate) fn is_fresh_and_safe(&self, now_ms: u64) -> bool {
        match (self.mv, self.ts_ms) {
            (Some(mv), Some(ts)) => {
                mv >= MIN_SAFE_BATTERY_MV && now_ms.saturating_sub(ts) <= BATTERY_MAX_AGE_MS
            }
            _ => false,
        }
    }

    /// True strictly when a fresh calibrated battery reading proves `> CRITICAL_BATTERY_MV`.
    /// Fail-closed (`false`) when `mv` is absent or stale so a genuine hardware VIP `0x00E1`
    /// (`MSG_SAFE_SHUTDOWN`) on bench / CAN-silent / stale-ATOD systems is never silently cancelled.
    #[inline]
    pub(crate) fn is_proven_healthy(&self, now_ms: u64) -> bool {
        self.is_fresh(now_ms) && self.mv.is_some_and(|mv| mv > CRITICAL_BATTERY_MV)
    }

    #[inline]
    pub(crate) fn is_fresh_critical(&self, now_ms: u64) -> bool {
        self.is_fresh(now_ms) && self.mv.is_some_and(|mv| mv <= CRITICAL_BATTERY_MV)
    }

    #[inline]
    pub(crate) fn is_below_low_cutoff(&self) -> bool {
        self.mv.is_some_and(|mv| mv < LOW_BATTERY_CUTOFF_MV)
    }

    /// Advance debounced low-voltage streak (`< 11_900 mV` across 2 samples, `+150 mV` recovery
    /// hysteresis `>= 12_050 mV`) for post-drive `PowerHold`. Returns `true` when cutoff trips.
    pub(crate) fn advance_hold_low_voltage(&mut self, mv: u16) -> bool {
        if mv < LOW_BATTERY_CUTOFF_MV {
            self.low_voltage_streak = self.low_voltage_streak.saturating_add(1);
            return self.low_voltage_streak >= LOW_BATTERY_DEBOUNCE_SAMPLES;
        }
        if mv >= LOW_BATTERY_CUTOFF_MV.saturating_add(LOW_BATTERY_HYSTERESIS_MV) {
            self.low_voltage_streak = 0;
        }
        false
    }
}
