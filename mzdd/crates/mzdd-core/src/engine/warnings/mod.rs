// SPDX-License-Identifier: GPL-3.0-or-later
//! Owning warning controller: Stock VWM allowable gating, Set/Reset debounce timers, and
//! edge-triggered warning flight logs across `0x0022`, `0x001B`, and `0x001A`.

mod body_safety;
mod debounce;

use super::types::EngineStepOutput;
use crate::bus::{EcoBusDelta, MaintBusDelta};
use crate::flight::FlightRecorder;
use crate::warning_gate::WarningAllowableState;
use debounce::{RearFogSources, WarningDebounceBank};
use mzd_protocol::{
    BodyLightingWipersEvent, HalEvent, IgnitionState, SafetyAdasEvent, VehicleCapabilitiesEvent,
    VehicleWarningsEvent, EXT_LAMP_HEADLIGHT_FAULT, VEH_CAP_BLK_BF01, VEH_CAP_BLK_BF05,
    VEH_CAP_BLK_BF10, VEH_CAP_BLK_C103, WARN_BITS_MASK_0102, WARN_BITS_MASK_0106,
    WARN_BITS_MASK_0143, WARN_BITS_MASK_0157, WARN_BITS_MASK_0158, WARN_COOLANT_TEMP_HIGH,
    WARN_EPB_MALFUNCTION, WARN_SRC_0102, WARN_SRC_0106, WARN_SRC_0143, WARN_SRC_0157,
    WARN_SRC_0158, WARN_TPMS,
};

const WARNING_SOURCES: [(u32, u64); 5] = [
    (WARN_SRC_0157, WARN_BITS_MASK_0157),
    (WARN_SRC_0106, WARN_BITS_MASK_0106),
    (WARN_SRC_0143, WARN_BITS_MASK_0143),
    (WARN_SRC_0102, WARN_BITS_MASK_0102),
    (WARN_SRC_0158, WARN_BITS_MASK_0158),
];

/// Owns all live-CAN warning, body/lighting fault, and safety/ADAS state, VWM allowable
/// preconditions, Set/Reset debounce timers, simulator overrides, and flight-log edge trackers.
pub(super) struct WarningController {
    vehicle_warnings: VehicleWarningsEvent,
    vehicle_warnings_raw: VehicleWarningsEvent,
    #[cfg(feature = "sim")]
    vehicle_warnings_sim: VehicleWarningsEvent,
    #[cfg(feature = "sim")]
    vehicle_warnings_sim_override_mask: u32,
    body_lighting_wipers: BodyLightingWipersEvent,
    body_washer_fluid_raw: u8,
    body_brake_fluid_raw: u8,
    body_headlight_fault_raw: bool,
    body_oil_pressure_raw: u8,
    #[cfg(feature = "sim")]
    body_washer_fluid_sim: u8,
    #[cfg(feature = "sim")]
    body_brake_fluid_sim: u8,
    #[cfg(feature = "sim")]
    body_headlight_fault_sim: bool,
    #[cfg(feature = "sim")]
    body_oil_pressure_sim: u8,
    #[cfg(feature = "sim")]
    body_sim_source_mask: u32,
    rear_fog: RearFogSources,
    safety_adas: SafetyAdasEvent,
    safety_adas_raw_faults: u8,
    #[cfg(feature = "sim")]
    safety_adas_sim_faults: u8,
    #[cfg(feature = "sim")]
    safety_adas_sim_source_mask: u32,
    safety_tpms_display_raw: u8,
    #[cfg(feature = "sim")]
    safety_tpms_display_sim: u8,
    safety_tpms_lamp_raw: u8,
    #[cfg(feature = "sim")]
    safety_tpms_lamp_sim: u8,
    safety_tpms_buzzer_raw: u8,
    #[cfg(feature = "sim")]
    safety_tpms_buzzer_sim: u8,
    safety_scbs_on_off: Option<bool>,
    safety_ica_type: Option<u8>,
    vwm_allow: WarningAllowableState,
    vwm_debounce: WarningDebounceBank,
    last_logged_vwm_allow: (Option<u8>, bool, bool),
    last_logged_warn_0022: (u64, u8, u8, u8),
    last_logged_warn_001b: (u8, u8, u8, u8),
    last_logged_warn_001a: (bool, u8, u8, u8),
}

impl WarningController {
    pub(super) fn new(acc_on: bool, ieloop_equipped: Option<bool>) -> Self {
        let mut vwm_allow = WarningAllowableState::new(acc_on);
        if ieloop_equipped == Some(true) {
            let _ = vwm_allow.set_regen_type(2);
        }
        Self {
            vehicle_warnings: VehicleWarningsEvent::default(),
            vehicle_warnings_raw: VehicleWarningsEvent::default(),
            #[cfg(feature = "sim")]
            vehicle_warnings_sim: VehicleWarningsEvent::default(),
            #[cfg(feature = "sim")]
            vehicle_warnings_sim_override_mask: 0,
            body_lighting_wipers: BodyLightingWipersEvent::default(),
            body_washer_fluid_raw: 0,
            body_brake_fluid_raw: 0,
            body_headlight_fault_raw: false,
            body_oil_pressure_raw: 0,
            #[cfg(feature = "sim")]
            body_washer_fluid_sim: 0,
            #[cfg(feature = "sim")]
            body_brake_fluid_sim: 0,
            #[cfg(feature = "sim")]
            body_headlight_fault_sim: false,
            #[cfg(feature = "sim")]
            body_oil_pressure_sim: 0,
            #[cfg(feature = "sim")]
            body_sim_source_mask: 0,
            rear_fog: RearFogSources::default(),
            safety_adas: SafetyAdasEvent::default(),
            safety_adas_raw_faults: 0,
            #[cfg(feature = "sim")]
            safety_adas_sim_faults: 0,
            #[cfg(feature = "sim")]
            safety_adas_sim_source_mask: 0,
            safety_tpms_display_raw: 0,
            #[cfg(feature = "sim")]
            safety_tpms_display_sim: 0,
            safety_tpms_lamp_raw: 0,
            #[cfg(feature = "sim")]
            safety_tpms_lamp_sim: 0,
            safety_tpms_buzzer_raw: 0,
            #[cfg(feature = "sim")]
            safety_tpms_buzzer_sim: 0,
            safety_scbs_on_off: None,
            safety_ica_type: None,
            vwm_allow,
            vwm_debounce: WarningDebounceBank::default(),
            last_logged_vwm_allow: (None, false, false),
            last_logged_warn_0022: (0, 0, 0, 0),
            last_logged_warn_001b: (0, 0, 0, 0),
            last_logged_warn_001a: (false, 0, 0, 0),
        }
    }

    #[inline]
    pub(super) const fn vehicle_warnings(&self) -> VehicleWarningsEvent {
        self.vehicle_warnings
    }

    #[inline]
    pub(super) const fn body_lighting_wipers(&self) -> BodyLightingWipersEvent {
        self.body_lighting_wipers
    }

    #[inline]
    pub(super) const fn safety_adas(&self) -> SafetyAdasEvent {
        self.safety_adas
    }

    pub(super) fn push_extended_telemetry_replay(&self, unicast: &mut Vec<HalEvent>) {
        if !self.body_lighting_wipers.is_empty() {
            unicast.push(HalEvent::BodyLightingWipers(self.body_lighting_wipers));
        }
        if !self.safety_adas.is_empty() {
            unicast.push(HalEvent::SafetyAndAdas(self.safety_adas));
        }
        if !self.vehicle_warnings.is_empty() {
            unicast.push(HalEvent::VehicleWarnings(self.vehicle_warnings));
        }
    }

    pub(super) fn on_ieloop_equipped(&mut self, eq: bool) {
        if eq {
            let _ = self.vwm_allow.set_regen_type(2);
        }
    }

    pub(super) fn on_acc_changed(
        &mut self,
        acc_on: bool,
        now_ms: u64,
        flight: &mut FlightRecorder,
        out: &mut EngineStepOutput,
    ) {
        if self.vwm_allow.on_acc_changed(acc_on, now_ms) {
            self.recompute_all_gates(now_ms, flight, out);
        } else {
            self.record_edges(now_ms, flight);
        }
    }

    pub(super) fn on_ignition_and_acc(
        &mut self,
        acc_on: bool,
        ign: IgnitionState,
        now_ms: u64,
        flight: &mut FlightRecorder,
        out: &mut EngineStepOutput,
    ) {
        self.vwm_allow.on_acc_changed(acc_on, now_ms);
        self.vwm_allow.on_ignition_state(ign);
        self.recompute_all_gates(now_ms, flight, out);
    }

    #[cfg(feature = "sim")]
    pub(super) fn on_sim_acc_and_ignition(
        &mut self,
        acc_on: bool,
        ign: IgnitionState,
        now_ms: u64,
        flight: &mut FlightRecorder,
        out: &mut EngineStepOutput,
    ) {
        self.vwm_allow.on_ignition_state(ign);
        self.vwm_allow.on_acc_changed(acc_on, now_ms);
        self.recompute_all_gates(now_ms, flight, out);
    }

    pub(super) fn on_ignition_ctrl_raw(
        &mut self,
        raw: u8,
        now_ms: u64,
        flight: &mut FlightRecorder,
        out: &mut EngineStepOutput,
    ) {
        self.vwm_allow.on_ignition_ctrl_raw(raw, now_ms);
        self.recompute_all_gates(now_ms, flight, out);
    }

    pub(super) fn on_ignition_timer_5sec(
        &mut self,
        raw: u8,
        now_ms: u64,
        flight: &mut FlightRecorder,
        out: &mut EngineStepOutput,
    ) {
        self.vwm_allow.on_ignition_timer_5sec(raw, now_ms);
        self.recompute_all_gates(now_ms, flight, out);
    }

    pub(super) fn on_shutdown_requested(
        &mut self,
        now_ms: u64,
        flight: &mut FlightRecorder,
        out: &mut EngineStepOutput,
    ) {
        self.vwm_allow.on_shutdown_requested();
        self.recompute_all_gates(now_ms, flight, out);
    }

    pub(super) fn on_washer_lvl_equipped(
        &mut self,
        eq: bool,
        now_ms: u64,
        flight: &mut FlightRecorder,
        out: &mut EngineStepOutput,
    ) {
        if self.vwm_allow.set_washer_lvl_equipped(eq) {
            self.recompute_all_gates(now_ms, flight, out);
        }
    }

    pub(super) fn apply_capabilities_trim(
        &mut self,
        delta: &VehicleCapabilitiesEvent,
        ieloop_equipped: Option<bool>,
        now_ms: u64,
        flight: &mut FlightRecorder,
        out: &mut EngineStepOutput,
    ) {
        if delta.has_block(VEH_CAP_BLK_BF01) {
            let _ = self.vwm_allow.set_drive_type(delta.drive_type);
        }
        if delta.has_block(VEH_CAP_BLK_BF05) {
            let _ = self.vwm_allow.set_pcs_mrcc_type(delta.pcs_mrcc_type);
        }
        if delta.has_block(VEH_CAP_BLK_BF10)
            && (ieloop_equipped != Some(true) || delta.regen_type == 2)
        {
            let _ = self.vwm_allow.set_regen_type(delta.regen_type);
        }
        if delta.has_block(VEH_CAP_BLK_C103) {
            let _ = self.vwm_allow.set_fuel_type_fallback(delta.fuel_capability);
        }
        self.recompute_all_gates(now_ms, flight, out);
    }

    pub(super) fn apply_eco_trim(&mut self, delta: &EcoBusDelta, ieloop_equipped: Option<bool>) {
        if let Some(v) = delta.fuel_type_primary {
            let _ = self.vwm_allow.set_fuel_type_primary(v);
        }
        if let Some(v) = delta.fuel_type_fallback {
            let _ = self.vwm_allow.set_fuel_type_fallback(v);
        }
        if let Some(v) = delta.regen_type {
            if ieloop_equipped != Some(true) || v == 2 {
                let _ = self.vwm_allow.set_regen_type(v);
            }
        }
    }

    pub(super) fn apply_maint_trim(&mut self, delta: &MaintBusDelta) {
        if let Some(v) = delta.fuel_type {
            let _ = self.vwm_allow.set_fuel_type_primary(v);
        }
    }

    pub(super) fn poll_allowable_pre_batch(
        &mut self,
        now_ms: u64,
        flight: &mut FlightRecorder,
        out: &mut EngineStepOutput,
    ) {
        if self.vwm_allow.poll_timers(now_ms) {
            self.recompute_all_gates(now_ms, flight, out);
        }
    }

    pub(super) fn poll_debounce_post_batch(
        &mut self,
        now_ms: u64,
        flight: &mut FlightRecorder,
        out: &mut EngineStepOutput,
    ) {
        if self.vwm_debounce.has_pending_timers() {
            self.recompute_all_gates(now_ms, flight, out);
        }
    }

    pub(super) fn tick(
        &mut self,
        now_ms: u64,
        flight: &mut FlightRecorder,
        out: &mut EngineStepOutput,
    ) {
        let allow_changed = self.vwm_allow.poll_timers(now_ms);
        if allow_changed || self.vwm_debounce.has_pending_timers() {
            self.recompute_all_gates(now_ms, flight, out);
        } else {
            self.record_edges(now_ms, flight);
        }
    }

    pub(super) fn on_bus_vehicle_warnings(
        &mut self,
        delta: &VehicleWarningsEvent,
        now_ms: u64,
        flight: &mut FlightRecorder,
        out: &mut EngineStepOutput,
    ) {
        if delta.is_empty() {
            return;
        }
        let mut probe = VehicleWarningsEvent::default();
        probe.merge_from(delta);
        if probe.is_empty() {
            return;
        }
        #[cfg(feature = "sim")]
        {
            self.vehicle_warnings_sim_override_mask &= !probe.valid_mask;
        }
        self.vehicle_warnings_raw.merge_from(delta);
        let next = self.build_effective_vehicle_warnings(now_ms);
        if next != self.vehicle_warnings {
            self.vehicle_warnings = next;
            out.hal_events
                .push(HalEvent::VehicleWarnings(self.vehicle_warnings));
        }
        self.record_edges(now_ms, flight);
    }

    #[cfg(feature = "sim")]
    pub(super) fn sim_inject_vehicle_warnings(
        &mut self,
        ev: VehicleWarningsEvent,
        now_ms: u64,
        out: &mut EngineStepOutput,
    ) {
        if ev.valid_mask == 0 {
            self.vehicle_warnings = VehicleWarningsEvent::default();
            self.vehicle_warnings_raw = VehicleWarningsEvent::default();
            self.vehicle_warnings_sim = VehicleWarningsEvent::default();
            self.vehicle_warnings_sim_override_mask = 0;
            self.vwm_debounce.clear_vehicle_warnings();
            return;
        }
        let mut probe = VehicleWarningsEvent::default();
        probe.merge_from(&ev);
        if !probe.is_empty() {
            self.vehicle_warnings_sim_override_mask |= probe.valid_mask;
            self.vehicle_warnings_sim.merge_from(&ev);
            self.vehicle_warnings = self.build_effective_vehicle_warnings(now_ms);
            out.hal_events
                .push(HalEvent::VehicleWarnings(self.vehicle_warnings));
        }
    }

    fn update_vehicle_warning_source_debounce(
        &mut self,
        mask: u64,
        allowed_bits: u64,
        now_ms: u64,
    ) {
        let raw = &self.vehicle_warnings_raw;
        let mut rem = mask;
        while rem != 0 {
            let idx = rem.trailing_zeros() as usize;
            rem &= rem - 1;
            let bit = 1u64 << idx;
            let raw_asserted = (raw.warning_bits_lo & bit) != 0;
            let raw_val = if bit == WARN_TPMS {
                raw.tpms_state_raw
            } else if bit == WARN_COOLANT_TEMP_HIGH {
                if matches!(raw.coolant_warn_raw, 1 | 2) {
                    raw.coolant_warn_raw
                } else {
                    0
                }
            } else if bit == WARN_EPB_MALFUNCTION {
                raw.epb_disp_raw
            } else {
                u8::from(raw_asserted)
            };
            let (set_ms, reset_ms) = WarningDebounceBank::vehicle_warning_durations(idx);
            self.vwm_debounce.vehicle_warnings[idx].update(
                raw_asserted,
                raw_val,
                (allowed_bits & bit) != 0,
                set_ms,
                reset_ms,
                now_ms,
            );
        }
    }

    fn apply_debounced_vehicle_warning_source(
        &self,
        src: u32,
        mask: u64,
        out: &mut VehicleWarningsEvent,
    ) {
        out.valid_mask |= src;
        let mut rem = mask;
        while rem != 0 {
            let idx = rem.trailing_zeros() as usize;
            rem &= rem - 1;
            if self.vwm_debounce.vehicle_warnings[idx].is_active() {
                out.warning_bits_lo |= 1u64 << idx;
            }
        }
        let raw = &self.vehicle_warnings_raw;
        if src == WARN_SRC_0143 {
            let tpms_idx = WARN_TPMS.trailing_zeros() as usize;
            out.tpms_state_raw = self.vwm_debounce.vehicle_warnings[tpms_idx]
                .effective_value((raw.warning_bits_lo & WARN_TPMS) != 0, raw.tpms_state_raw);
            let cool_idx = WARN_COOLANT_TEMP_HIGH.trailing_zeros() as usize;
            let cool_slot = self.vwm_debounce.vehicle_warnings[cool_idx];
            out.coolant_warn_raw = if cool_slot.is_active() {
                cool_slot
                    .effective_value(matches!(raw.coolant_warn_raw, 1 | 2), raw.coolant_warn_raw)
            } else if raw.coolant_warn_raw == 3 {
                3
            } else {
                0
            };
        } else if src == WARN_SRC_0102 {
            let epb_idx = WARN_EPB_MALFUNCTION.trailing_zeros() as usize;
            out.epb_disp_raw = self.vwm_debounce.vehicle_warnings[epb_idx].effective_value(
                (raw.warning_bits_lo & WARN_EPB_MALFUNCTION) != 0,
                raw.epb_disp_raw,
            );
        }
    }

    fn build_effective_vehicle_warnings(&mut self, now_ms: u64) -> VehicleWarningsEvent {
        let mut out = VehicleWarningsEvent::default();
        let allowed_bits = self.vwm_allow.allowed_vehicle_warning_bits();
        for (src, mask) in WARNING_SOURCES {
            if (self.vehicle_warnings_raw.valid_mask & src) != 0 {
                self.update_vehicle_warning_source_debounce(mask, allowed_bits, now_ms);
            }
            #[cfg(feature = "sim")]
            if (self.vehicle_warnings_sim_override_mask & src) != 0 {
                out.valid_mask |= src;
                out.warning_bits_lo |= self.vehicle_warnings_sim.warning_bits_lo & mask;
                if src == WARN_SRC_0143 {
                    out.tpms_state_raw = self.vehicle_warnings_sim.tpms_state_raw;
                    out.coolant_warn_raw = self.vehicle_warnings_sim.coolant_warn_raw;
                } else if src == WARN_SRC_0102 {
                    out.epb_disp_raw = self.vehicle_warnings_sim.epb_disp_raw;
                }
                continue;
            }
            if (self.vehicle_warnings_raw.valid_mask & src) != 0 {
                self.apply_debounced_vehicle_warning_source(src, mask, &mut out);
            }
        }
        out
    }

    pub(super) fn record_edges(&mut self, now_ms: u64, flight: &mut FlightRecorder) {
        let allow_cur = (
            self.vwm_allow.ig_raw(),
            self.vwm_allow.is_ig_on_allowed(),
            self.vwm_allow.is_engine_run_allowed(),
        );
        if allow_cur != self.last_logged_vwm_allow {
            self.last_logged_vwm_allow = allow_cur;
            flight.record(
                now_ms,
                "warnings",
                &format!(
                    "allow ig_raw={:?} ig_on_5s={} eng_run_5s={}",
                    allow_cur.0, allow_cur.1, allow_cur.2
                ),
            );
        }

        let cool_fault = if matches!(self.vehicle_warnings.coolant_warn_raw, 1 | 2) {
            self.vehicle_warnings.coolant_warn_raw
        } else {
            0
        };
        let w22 = (
            self.vehicle_warnings.warning_bits_lo,
            cool_fault,
            self.vehicle_warnings.tpms_state_raw,
            self.vehicle_warnings.epb_disp_raw,
        );
        if w22 != self.last_logged_warn_0022 {
            self.last_logged_warn_0022 = w22;
            flight.record(
                now_ms,
                "warnings",
                &format!(
                    "0x0022 bits=0x{:08x} cool={} tpms={} epb={}",
                    w22.0, w22.1, w22.2, w22.3
                ),
            );
        }

        let w1b = (
            self.safety_adas.adas_fault_flags,
            self.safety_adas.tpms_display,
            self.safety_adas.tpms_lamp,
            self.safety_adas.tpms_buzzer,
        );
        if w1b != self.last_logged_warn_001b {
            self.last_logged_warn_001b = w1b;
            flight.record(
                now_ms,
                "warnings",
                &format!(
                    "0x001b adas=0x{:02x} tpms={}/{}/{}",
                    w1b.0, w1b.1, w1b.2, w1b.3
                ),
            );
        }

        let w1a = (
            (self.body_lighting_wipers.exterior_lamp_mask & EXT_LAMP_HEADLIGHT_FAULT) != 0,
            self.body_lighting_wipers.washer_fluid_level,
            self.body_lighting_wipers.brake_fluid_level,
            self.body_lighting_wipers.oil_pressure_warn,
        );
        if w1a != self.last_logged_warn_001a {
            self.last_logged_warn_001a = w1a;
            flight.record(
                now_ms,
                "warnings",
                &format!(
                    "0x001a hl_fault={} washer={} brake_fluid={} oil={}",
                    u8::from(w1a.0),
                    w1a.1,
                    w1a.2,
                    w1a.3
                ),
            );
        }
    }

    #[cfg(feature = "sim")]
    pub(super) fn seed_virtual_cmu_baseline(
        &mut self,
        body: BodyLightingWipersEvent,
        safety: SafetyAdasEvent,
        warnings: VehicleWarningsEvent,
    ) {
        self.seed_body_and_safety_sim_baseline(body, safety);
        self.vehicle_warnings = warnings;
        self.vehicle_warnings_sim = warnings;
        self.vehicle_warnings_sim_override_mask = warnings.valid_mask;
    }

    pub(super) fn recompute_all_gates(
        &mut self,
        now_ms: u64,
        flight: &mut FlightRecorder,
        out: &mut EngineStepOutput,
    ) {
        let next_warn = self.build_effective_vehicle_warnings(now_ms);
        if next_warn != self.vehicle_warnings {
            self.vehicle_warnings = next_warn;
            out.hal_events
                .push(HalEvent::VehicleWarnings(self.vehicle_warnings));
        }

        let prev_safety = self.safety_adas;
        self.recompute_safety_adas_gated(now_ms);
        if self.safety_adas != prev_safety {
            out.hal_events
                .push(HalEvent::SafetyAndAdas(self.safety_adas));
        }

        let prev_body = self.body_lighting_wipers;
        self.recompute_body_faults_gated(now_ms);
        if self.body_lighting_wipers != prev_body {
            out.hal_events
                .push(HalEvent::BodyLightingWipers(self.body_lighting_wipers));
        }

        self.record_edges(now_ms, flight);
    }
}
