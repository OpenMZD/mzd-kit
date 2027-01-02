// SPDX-License-Identifier: GPL-3.0-or-later
//! Owning cadence-throttled trackers for `EvtVehicleClock` (`0x0025`) and `EvtVehicleDynamics` (`0x001D`).

use super::types::EngineStepOutput;
use super::{
    VEHICLE_CLOCK_GRT_JUMP_MS, VEHICLE_CLOCK_IG_JUMP_MS, VEHICLE_CLOCK_STEADY_CADENCE_MS,
    VEHICLE_DYNAMICS_MIN_CADENCE_MS,
};
use crate::flight::FlightRecorder;
use mzd_protocol::{
    HalEvent, VehicleClockEvent, VehicleDynamicsEvent, VEHICLE_CLOCK_FLAG_HAS_GRT,
    VEHICLE_CLOCK_FLAG_HAS_IG_TIMER, VEHICLE_CLOCK_FLAG_HAS_POWER_MODE,
};

/// Owns `EvtVehicleDynamics` (`0x001D`) state and `<= 20 Hz` (`>= 50 ms`) rate-limiting + trailing flush.
#[derive(Default)]
pub(super) struct VehicleDynamicsTracker {
    current: VehicleDynamicsEvent,
    last_emitted: Option<VehicleDynamicsEvent>,
    last_emit_ms: Option<u64>,
    ever_valid_mask: u32,
}

impl VehicleDynamicsTracker {
    #[inline]
    pub(super) const fn current(&self) -> VehicleDynamicsEvent {
        self.current
    }

    #[cfg(feature = "sim")]
    pub(super) fn seed_sim_baseline(&mut self, ev: VehicleDynamicsEvent) {
        self.current = ev;
        self.last_emitted = Some(ev);
        self.last_emit_ms = Some(0);
        self.ever_valid_mask = ev.valid_mask;
    }

    pub(super) fn flush_deadline_ms(&self) -> Option<u64> {
        if self.last_emitted.is_none() && self.current.is_empty() {
            return None;
        }
        if self.last_emitted == Some(self.current) {
            return None;
        }
        self.last_emit_ms
            .map(|t| t.saturating_add(VEHICLE_DYNAMICS_MIN_CADENCE_MS))
    }

    pub(super) fn on_bus_update(
        &mut self,
        delta: &VehicleDynamicsEvent,
        source_mask: u32,
        now_ms: u64,
        out: &mut EngineStepOutput,
    ) {
        self.current.apply_source_group(delta, source_mask);
        if self.last_emitted.is_none() && self.current.is_empty() {
            return;
        }
        let first_time_bit = (self.current.valid_mask & !self.ever_valid_mask) != 0;
        self.ever_valid_mask |= self.current.valid_mask;
        let immediate = self.last_emitted.is_none() || first_time_bit;
        if self.last_emitted == Some(self.current) {
            return;
        }
        let cadence_due = match self.last_emit_ms {
            None => true,
            Some(t) => now_ms.saturating_sub(t) >= VEHICLE_DYNAMICS_MIN_CADENCE_MS,
        };
        if immediate || cadence_due {
            self.last_emit_ms = Some(now_ms);
            self.last_emitted = Some(self.current);
            out.hal_events.push(HalEvent::VehicleDynamics(self.current));
        }
    }

    pub(super) fn flush_pending(&mut self, now_ms: u64, out: &mut EngineStepOutput) {
        if self.last_emitted.is_none() && self.current.is_empty() {
            return;
        }
        if self.last_emitted == Some(self.current) {
            return;
        }
        let due = match self.last_emit_ms {
            None => true,
            Some(t) => now_ms.saturating_sub(t) >= VEHICLE_DYNAMICS_MIN_CADENCE_MS,
        };
        if due {
            self.last_emit_ms = Some(now_ms);
            self.last_emitted = Some(self.current);
            out.hal_events.push(HalEvent::VehicleDynamics(self.current));
        }
    }

    #[cfg(feature = "sim")]
    pub(super) fn on_sim_inject(
        &mut self,
        ev: VehicleDynamicsEvent,
        now_ms: u64,
        out: &mut EngineStepOutput,
    ) {
        if ev.valid_mask == 0 {
            self.current = VehicleDynamicsEvent::default();
            self.last_emitted = None;
            self.last_emit_ms = None;
            self.ever_valid_mask = 0;
        } else if ev.has_any_valid_sensor() {
            self.current.merge_from(&ev);
            self.ever_valid_mask |= self.current.valid_mask;
            self.last_emitted = Some(self.current);
            self.last_emit_ms = Some(now_ms);
            out.hal_events.push(HalEvent::VehicleDynamics(self.current));
        }
    }
}

/// Owns `EvtVehicleClock` (`0x0025`) state, passive `GlobalRealTime` latch, and discontinuity-aware
/// `>= 10 s` steady-tick emission cadence.
#[derive(Default)]
pub(super) struct VehicleClockTracker {
    current: VehicleClockEvent,
    last_emitted: Option<VehicleClockEvent>,
    last_emit_ms: Option<u64>,
    last_grt: Option<(u32, u64)>,
    last_ig: Option<(u16, u64)>,
    last_global_real_time_ds: Option<(u32, u64)>,
}

impl VehicleClockTracker {
    #[inline]
    pub(super) const fn current(&self) -> VehicleClockEvent {
        self.current
    }

    #[inline]
    pub(super) const fn last_global_real_time_ds(&self) -> Option<(u32, u64)> {
        self.last_global_real_time_ds
    }

    #[cfg(feature = "sim")]
    pub(super) fn seed_sim_baseline(&mut self, ev: VehicleClockEvent) {
        self.current = ev;
        self.last_emitted = Some(ev);
        self.last_emit_ms = Some(0);
        if let Some(grt) = ev.global_real_time_ds() {
            self.last_global_real_time_ds = Some((grt, ev.observed_mono_ms));
            self.last_grt = Some((grt, ev.observed_mono_ms));
        }
        if let Some(ig) = ev.ig_on_timer_s() {
            self.last_ig = Some((ig, 0));
        }
    }

    pub(super) fn on_global_real_time_ds(
        &mut self,
        ds: u32,
        now_ms: u64,
        flight: &mut FlightRecorder,
    ) {
        if self.last_global_real_time_ds.is_none() {
            flight.record(now_ms, "time", &format!("grt_ds={ds}"));
        }
        self.last_global_real_time_ds = Some((ds, now_ms));
    }

    pub(super) fn on_bus_update(
        &mut self,
        delta: &VehicleClockEvent,
        now_ms: u64,
        flight: &mut FlightRecorder,
        out: &mut EngineStepOutput,
    ) {
        let mut normalized = *delta;
        if normalized.observed_mono_ms == 0 {
            normalized.observed_mono_ms = now_ms;
        }
        let new_grt = normalized.global_real_time_ds();
        let new_ig = normalized.ig_on_timer_s();
        let new_pm = normalized.power_mode_raw();
        let mut valid_delta_flags = 0u8;
        if new_grt.is_some() {
            valid_delta_flags |= VEHICLE_CLOCK_FLAG_HAS_GRT;
        }
        if new_ig.is_some() {
            valid_delta_flags |= VEHICLE_CLOCK_FLAG_HAS_IG_TIMER;
        }
        if new_pm.is_some() {
            valid_delta_flags |= VEHICLE_CLOCK_FLAG_HAS_POWER_MODE;
        }
        if valid_delta_flags == 0 {
            return;
        }

        let prev = self.current;
        let mut immediate = self.last_emit_ms.is_none() || (valid_delta_flags & !prev.flags) != 0;

        if let Some(pm) = new_pm {
            if prev.power_mode_raw() != Some(pm) {
                immediate = true;
            }
        }
        if let Some(grt_ds) = new_grt {
            if self.last_global_real_time_ds.is_none() {
                flight.record(now_ms, "time", &format!("grt_ds={grt_ds}"));
            }
            self.last_global_real_time_ds = Some((grt_ds, normalized.observed_mono_ms));
            if let Some((old_ds, old_ms)) = self.last_grt {
                if grt_ds < old_ds {
                    immediate = true;
                } else if grt_ds > old_ds {
                    let actual_ms = u64::from(grt_ds - old_ds).saturating_mul(100);
                    let expected_ms = normalized.observed_mono_ms.saturating_sub(old_ms);
                    if actual_ms.abs_diff(expected_ms) > VEHICLE_CLOCK_GRT_JUMP_MS {
                        immediate = true;
                    }
                }
            }
            self.last_grt = Some((grt_ds, normalized.observed_mono_ms));
        }
        if let Some(ig_s) = new_ig {
            if let Some((old_s, old_ms)) = self.last_ig {
                if ig_s < old_s {
                    immediate = true;
                } else if ig_s > old_s {
                    let actual_ms = u64::from(ig_s - old_s).saturating_mul(1_000);
                    let expected_ms = now_ms.saturating_sub(old_ms);
                    if actual_ms.abs_diff(expected_ms) > VEHICLE_CLOCK_IG_JUMP_MS {
                        immediate = true;
                    }
                }
            }
            self.last_ig = Some((ig_s, now_ms));
        }

        self.current.merge_from(&normalized);
        let cadence_due = match self.last_emit_ms {
            None => true,
            Some(t) => now_ms.saturating_sub(t) >= VEHICLE_CLOCK_STEADY_CADENCE_MS,
        };
        let changed_since_emit = self.last_emitted != Some(self.current);
        if immediate || (cadence_due && changed_since_emit) {
            self.last_emit_ms = Some(now_ms);
            self.last_emitted = Some(self.current);
            out.hal_events.push(HalEvent::VehicleClock(self.current));
        }
    }

    #[cfg(feature = "sim")]
    pub(super) fn on_sim_inject(
        &mut self,
        mut ev: VehicleClockEvent,
        now_ms: u64,
        out: &mut EngineStepOutput,
    ) {
        if ev.is_empty() {
            *self = Self::default();
            return;
        }
        let new_grt = ev.global_real_time_ds();
        let new_ig = ev.ig_on_timer_s();
        let new_pm = ev.power_mode_raw();
        if new_grt.is_some() || new_ig.is_some() || new_pm.is_some() {
            if ev.observed_mono_ms == 0 {
                ev.observed_mono_ms = now_ms;
            }
            self.current.merge_from(&ev);
            if let Some(grt) = new_grt {
                self.last_global_real_time_ds = Some((grt, ev.observed_mono_ms));
                self.last_grt = Some((grt, ev.observed_mono_ms));
            }
            if let Some(ig_s) = new_ig {
                self.last_ig = Some((ig_s, now_ms));
            }
            self.last_emit_ms = Some(now_ms);
            self.last_emitted = Some(self.current);
            out.hal_events.push(HalEvent::VehicleClock(self.current));
        }
    }
}
