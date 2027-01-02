// SPDX-License-Identifier: GPL-3.0-or-later
//! Per-warning live-CAN Set/Reset debounce timers and rear-fog source merging.

use super::super::{
    WARNING_RESET_DEBOUNCE_ACTIVE_BONNET_MS, WARNING_RESET_DEBOUNCE_DEFAULT_MS,
    WARNING_SET_DEBOUNCE_ACTIVE_BONNET_MS, WARNING_SET_DEBOUNCE_CHARGING_MS,
    WARNING_SET_DEBOUNCE_DEFAULT_MS,
};
use mzd_protocol::{WARN_ACTIVE_BONNET, WARN_BATTERY_CHARGING};

/// Per-warning live-CAN Set/Reset debounce timer slot.
///
/// While `allowable` is `true`, assertions must persist continuously for `set_ms` before setting
/// `active = true`, and live-CAN clears must persist continuously for `reset_ms` before clearing
/// `active = false`. Whenever `allowable` drops to `false` (ignition off/ACC, engine stall, or
/// trim mismatch), `active` clears immediately (`0 ms`).
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(super) struct WarningDebounceSlot {
    active: bool,
    pending_set_since_ms: Option<u64>,
    pending_reset_since_ms: Option<u64>,
    latched_value: u8,
}

impl WarningDebounceSlot {
    #[inline]
    pub(super) const fn is_active(&self) -> bool {
        self.active
    }

    pub(super) fn update(
        &mut self,
        raw_asserted: bool,
        raw_value: u8,
        allowable: bool,
        set_ms: u64,
        reset_ms: u64,
        now_ms: u64,
    ) {
        if !allowable {
            self.active = false;
            self.pending_set_since_ms = None;
            self.pending_reset_since_ms = None;
            self.latched_value = 0;
            return;
        }
        if raw_asserted {
            self.pending_reset_since_ms = None;
            self.latched_value = raw_value;
            if !self.active {
                let since = *self.pending_set_since_ms.get_or_insert(now_ms);
                if now_ms.saturating_sub(since) >= set_ms {
                    self.active = true;
                    self.pending_set_since_ms = None;
                }
            }
        } else {
            self.pending_set_since_ms = None;
            if !self.active {
                self.pending_reset_since_ms = None;
                self.latched_value = 0;
            } else {
                let since = *self.pending_reset_since_ms.get_or_insert(now_ms);
                if now_ms.saturating_sub(since) >= reset_ms {
                    self.active = false;
                    self.pending_reset_since_ms = None;
                    self.latched_value = 0;
                }
            }
        }
    }

    #[inline]
    pub(super) const fn effective_value(&self, raw_asserted: bool, raw_value: u8) -> u8 {
        if !self.active {
            0
        } else if raw_asserted {
            raw_value
        } else {
            self.latched_value
        }
    }

    #[inline]
    pub(super) const fn is_pending(&self) -> bool {
        self.pending_set_since_ms.is_some() || self.pending_reset_since_ms.is_some()
    }
}

/// Complete bank of per-warning Set/Reset debounce timers across `EvtVehicleWarnings` (`0x0022`),
/// `EvtSafetyAndAdas` (`0x001B`), and `EvtBodyLightingWipers` (`0x001A`).
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(super) struct WarningDebounceBank {
    pub(super) vehicle_warnings: [WarningDebounceSlot; 29],
    pub(super) safety_adas_faults: [WarningDebounceSlot; 7],
    pub(super) safety_tpms_display: WarningDebounceSlot,
    pub(super) safety_tpms_lamp: WarningDebounceSlot,
    pub(super) safety_tpms_buzzer: WarningDebounceSlot,
    pub(super) body_washer_fluid: WarningDebounceSlot,
    pub(super) body_brake_fluid: WarningDebounceSlot,
    pub(super) body_headlight_fault: WarningDebounceSlot,
    pub(super) body_oil_pressure: WarningDebounceSlot,
}

impl WarningDebounceBank {
    #[inline]
    pub(super) const fn vehicle_warning_durations(bit_idx: usize) -> (u64, u64) {
        let bit = 1u64 << bit_idx;
        if bit == WARN_BATTERY_CHARGING {
            (
                WARNING_SET_DEBOUNCE_CHARGING_MS,
                WARNING_RESET_DEBOUNCE_DEFAULT_MS,
            )
        } else if bit == WARN_ACTIVE_BONNET {
            (
                WARNING_SET_DEBOUNCE_ACTIVE_BONNET_MS,
                WARNING_RESET_DEBOUNCE_ACTIVE_BONNET_MS,
            )
        } else {
            (
                WARNING_SET_DEBOUNCE_DEFAULT_MS,
                WARNING_RESET_DEBOUNCE_DEFAULT_MS,
            )
        }
    }

    pub(super) fn has_pending_timers(&self) -> bool {
        self.vehicle_warnings
            .iter()
            .any(WarningDebounceSlot::is_pending)
            || self
                .safety_adas_faults
                .iter()
                .any(WarningDebounceSlot::is_pending)
            || self.safety_tpms_display.is_pending()
            || self.safety_tpms_lamp.is_pending()
            || self.safety_tpms_buzzer.is_pending()
            || self.body_washer_fluid.is_pending()
            || self.body_brake_fluid.is_pending()
            || self.body_headlight_fault.is_pending()
            || self.body_oil_pressure.is_pending()
    }

    #[cfg(feature = "sim")]
    pub(super) fn clear_vehicle_warnings(&mut self) {
        self.vehicle_warnings = [WarningDebounceSlot::default(); 29];
    }

    #[cfg(feature = "sim")]
    pub(super) fn clear_safety_adas(&mut self) {
        self.safety_adas_faults = [WarningDebounceSlot::default(); 7];
        self.safety_tpms_display = WarningDebounceSlot::default();
        self.safety_tpms_lamp = WarningDebounceSlot::default();
        self.safety_tpms_buzzer = WarningDebounceSlot::default();
    }

    #[cfg(feature = "sim")]
    pub(super) fn clear_body_faults(&mut self) {
        self.body_washer_fluid = WarningDebounceSlot::default();
        self.body_brake_fluid = WarningDebounceSlot::default();
        self.body_headlight_fault = WarningDebounceSlot::default();
        self.body_oil_pressure = WarningDebounceSlot::default();
    }
}

#[derive(Debug, Default, Clone, Copy)]
pub(super) struct RearFogSources {
    pub(super) from_0101: bool,
    pub(super) from_0122: bool,
}

impl RearFogSources {
    #[inline]
    pub(super) const fn any(self) -> bool {
        self.from_0101 || self.from_0122
    }
}
