// SPDX-License-Identifier: GPL-3.0-or-later
//! Body/lighting (`0x001A`) and Safety/ADAS (`0x001B`) fault gating on [`WarningController`].

use super::super::types::EngineStepOutput;
use super::super::{
    SAFETY_CCM_FAULT_BITS, SAFETY_SCBS_FAULT_BITS, SAFETY_SMARTBRAKE_FAULT_BITS,
    WARNING_RESET_DEBOUNCE_DEFAULT_MS, WARNING_SET_DEBOUNCE_DEFAULT_MS,
};
use super::WarningController;
use crate::flight::FlightRecorder;
use mzd_protocol::{
    BodyLightingWipersEvent, HalEvent, SafetyAdasEvent, ADAS_FAULT_ACC_FAIL,
    ADAS_FAULT_CAM_OVERTEMP, ADAS_FAULT_DRSS_FAIL, ADAS_FAULT_PCS_FAIL, ADAS_FAULT_RADAR_BLOCKED,
    ADAS_FAULT_SCBS_BLOCKED, ADAS_FAULT_SCBS_UNAVAIL, BODY_VALID_DOORS, BODY_VALID_FBCM,
    BODY_VALID_LIGHTS_WIPERS, EXT_LAMP_HEADLIGHT_FAULT, EXT_LAMP_REAR_FOG, SAFETY_VALID_CCM,
    SAFETY_VALID_SCBS, SAFETY_VALID_SMARTBRAKE, SAFETY_VALID_TPMS,
};

impl WarningController {
    #[cfg(feature = "sim")]
    pub(super) fn seed_body_and_safety_sim_baseline(
        &mut self,
        body: BodyLightingWipersEvent,
        safety: SafetyAdasEvent,
    ) {
        let rear_fog = (body.exterior_lamp_mask & EXT_LAMP_REAR_FOG) != 0;
        self.body_lighting_wipers = body;
        self.body_sim_source_mask = body.valid_mask;
        self.rear_fog.from_0122 = (body.valid_mask & BODY_VALID_DOORS) != 0 && rear_fog;
        self.rear_fog.from_0101 = (body.valid_mask & BODY_VALID_LIGHTS_WIPERS) != 0 && rear_fog;
        self.body_washer_fluid_sim = body.washer_fluid_level;
        self.body_brake_fluid_sim = body.brake_fluid_level;
        self.body_headlight_fault_sim = (body.exterior_lamp_mask & EXT_LAMP_HEADLIGHT_FAULT) != 0;
        self.body_oil_pressure_sim = body.oil_pressure_warn;
        self.safety_adas = safety;
        self.safety_adas_sim_source_mask = safety.valid_mask;
        self.safety_adas_sim_faults = safety.adas_fault_flags;
        self.safety_tpms_display_sim = safety.tpms_display;
        self.safety_tpms_lamp_sim = safety.tpms_lamp;
        self.safety_tpms_buzzer_sim = safety.tpms_buzzer;
    }

    pub(in super::super) fn on_bus_body_lighting(
        &mut self,
        delta: &BodyLightingWipersEvent,
        now_ms: u64,
        flight: &mut FlightRecorder,
        out: &mut EngineStepOutput,
    ) {
        if delta.is_empty() {
            return;
        }
        let prev = self.body_lighting_wipers;
        #[cfg(feature = "sim")]
        {
            self.body_sim_source_mask &= !delta.valid_mask;
        }
        if (delta.valid_mask & BODY_VALID_DOORS) != 0 {
            self.rear_fog.from_0122 = (delta.exterior_lamp_mask & EXT_LAMP_REAR_FOG) != 0;
        }
        if (delta.valid_mask & BODY_VALID_LIGHTS_WIPERS) != 0 {
            self.rear_fog.from_0101 = (delta.exterior_lamp_mask & EXT_LAMP_REAR_FOG) != 0;
            self.body_washer_fluid_raw = delta.washer_fluid_level;
            self.body_brake_fluid_raw = delta.brake_fluid_level;
        }
        if (delta.valid_mask & BODY_VALID_FBCM) != 0 {
            self.body_headlight_fault_raw =
                (delta.exterior_lamp_mask & EXT_LAMP_HEADLIGHT_FAULT) != 0;
            self.body_oil_pressure_raw = delta.oil_pressure_warn;
        }
        self.body_lighting_wipers.merge_from(delta);
        self.sync_rear_fog_lamp();
        self.recompute_body_faults_gated(now_ms);
        self.record_edges(now_ms, flight);
        if self.body_lighting_wipers != prev {
            out.hal_events
                .push(HalEvent::BodyLightingWipers(self.body_lighting_wipers));
        }
    }

    #[cfg(feature = "sim")]
    pub(in super::super) fn sim_inject_body_lighting(
        &mut self,
        ev: BodyLightingWipersEvent,
        now_ms: u64,
        out: &mut EngineStepOutput,
    ) {
        if ev.is_empty() {
            self.body_lighting_wipers = BodyLightingWipersEvent::default();
            self.body_washer_fluid_raw = 0;
            self.body_brake_fluid_raw = 0;
            self.body_headlight_fault_raw = false;
            self.body_oil_pressure_raw = 0;
            self.body_washer_fluid_sim = 0;
            self.body_brake_fluid_sim = 0;
            self.body_headlight_fault_sim = false;
            self.body_oil_pressure_sim = 0;
            self.body_sim_source_mask = 0;
            self.vwm_debounce.clear_body_faults();
            self.rear_fog.from_0101 = false;
            self.rear_fog.from_0122 = false;
            return;
        }
        let rear_fog_in = (ev.exterior_lamp_mask & EXT_LAMP_REAR_FOG) != 0;
        if (ev.valid_mask & BODY_VALID_DOORS) != 0 {
            self.rear_fog.from_0122 = rear_fog_in;
        }
        if (ev.valid_mask & BODY_VALID_LIGHTS_WIPERS) != 0 {
            self.rear_fog.from_0101 = rear_fog_in;
            if (ev.valid_mask & BODY_VALID_DOORS) == 0 && !rear_fog_in {
                self.rear_fog.from_0122 = false;
            }
            self.body_washer_fluid_sim = ev.washer_fluid_level;
            self.body_brake_fluid_sim = ev.brake_fluid_level;
        }
        if (ev.valid_mask & BODY_VALID_FBCM) != 0 {
            self.body_headlight_fault_sim = (ev.exterior_lamp_mask & EXT_LAMP_HEADLIGHT_FAULT) != 0;
            self.body_oil_pressure_sim = ev.oil_pressure_warn;
        }
        self.body_sim_source_mask |= ev.valid_mask;
        self.body_lighting_wipers.merge_from(&ev);
        self.sync_rear_fog_lamp();
        self.recompute_body_faults_gated(now_ms);
        out.hal_events
            .push(HalEvent::BodyLightingWipers(self.body_lighting_wipers));
    }

    pub(in super::super) fn on_bus_safety_adas(
        &mut self,
        delta: &SafetyAdasEvent,
        now_ms: u64,
        flight: &mut FlightRecorder,
        out: &mut EngineStepOutput,
    ) {
        if delta.is_empty() {
            return;
        }
        let prev = self.safety_adas;
        #[cfg(feature = "sim")]
        {
            self.safety_adas_sim_source_mask &= !delta.valid_mask;
        }
        if (delta.valid_mask & SAFETY_VALID_SCBS) != 0 {
            self.safety_adas_raw_faults = (self.safety_adas_raw_faults & !SAFETY_SCBS_FAULT_BITS)
                | (delta.adas_fault_flags & SAFETY_SCBS_FAULT_BITS);
        }
        if (delta.valid_mask & SAFETY_VALID_SMARTBRAKE) != 0 {
            self.safety_adas_raw_faults = (self.safety_adas_raw_faults
                & !SAFETY_SMARTBRAKE_FAULT_BITS)
                | (delta.adas_fault_flags & SAFETY_SMARTBRAKE_FAULT_BITS);
        }
        if (delta.valid_mask & SAFETY_VALID_CCM) != 0 {
            self.safety_adas_raw_faults = (self.safety_adas_raw_faults & !SAFETY_CCM_FAULT_BITS)
                | (delta.adas_fault_flags & SAFETY_CCM_FAULT_BITS);
        }
        if (delta.valid_mask & SAFETY_VALID_TPMS) != 0 {
            self.safety_tpms_display_raw = delta.tpms_display;
            self.safety_tpms_lamp_raw = delta.tpms_lamp;
            self.safety_tpms_buzzer_raw = delta.tpms_buzzer;
        }
        self.safety_adas.merge_from(delta);
        self.recompute_safety_adas_gated(now_ms);
        self.record_edges(now_ms, flight);
        if self.safety_adas != prev {
            out.hal_events
                .push(HalEvent::SafetyAndAdas(self.safety_adas));
        }
    }

    pub(in super::super) fn on_bus_scbs_control(
        &mut self,
        safety: &SafetyAdasEvent,
        cam_overtemp_raw: bool,
        now_ms: u64,
        flight: &mut FlightRecorder,
        out: &mut EngineStepOutput,
    ) {
        if safety.is_empty() {
            return;
        }
        let prev = self.safety_adas;
        #[cfg(feature = "sim")]
        {
            self.safety_adas_sim_source_mask &= !SAFETY_VALID_SCBS;
        }
        let mut scbs_raw =
            safety.adas_fault_flags & (ADAS_FAULT_SCBS_UNAVAIL | ADAS_FAULT_SCBS_BLOCKED);
        if cam_overtemp_raw {
            scbs_raw |= ADAS_FAULT_CAM_OVERTEMP;
        }
        self.safety_adas_raw_faults =
            (self.safety_adas_raw_faults & !SAFETY_SCBS_FAULT_BITS) | scbs_raw;
        self.safety_adas.merge_from(safety);
        self.recompute_safety_adas_gated(now_ms);
        self.record_edges(now_ms, flight);
        if self.safety_adas != prev {
            out.hal_events
                .push(HalEvent::SafetyAndAdas(self.safety_adas));
        }
    }

    pub(in super::super) fn on_bus_scbs_on_off(
        &mut self,
        on: bool,
        now_ms: u64,
        flight: &mut FlightRecorder,
        out: &mut EngineStepOutput,
    ) {
        if self.safety_scbs_on_off != Some(on) {
            self.safety_scbs_on_off = Some(on);
            let prev = self.safety_adas;
            self.recompute_safety_adas_gated(now_ms);
            self.record_edges(now_ms, flight);
            if self.safety_adas != prev {
                out.hal_events
                    .push(HalEvent::SafetyAndAdas(self.safety_adas));
            }
        }
    }

    pub(in super::super) fn on_bus_ica_type(
        &mut self,
        ica: u8,
        now_ms: u64,
        flight: &mut FlightRecorder,
        out: &mut EngineStepOutput,
    ) {
        if self.safety_ica_type != Some(ica) {
            self.safety_ica_type = Some(ica);
            let prev = self.safety_adas;
            self.recompute_safety_adas_gated(now_ms);
            self.record_edges(now_ms, flight);
            if self.safety_adas != prev {
                out.hal_events
                    .push(HalEvent::SafetyAndAdas(self.safety_adas));
            }
        }
    }

    #[cfg(feature = "sim")]
    pub(in super::super) fn sim_inject_safety_adas(
        &mut self,
        ev: SafetyAdasEvent,
        now_ms: u64,
        out: &mut EngineStepOutput,
    ) {
        if ev.is_empty() {
            self.safety_adas = SafetyAdasEvent::default();
            self.safety_adas_raw_faults = 0;
            self.safety_adas_sim_faults = 0;
            self.safety_adas_sim_source_mask = 0;
            self.safety_tpms_display_raw = 0;
            self.safety_tpms_display_sim = 0;
            self.safety_tpms_lamp_raw = 0;
            self.safety_tpms_lamp_sim = 0;
            self.safety_tpms_buzzer_raw = 0;
            self.safety_tpms_buzzer_sim = 0;
            self.safety_scbs_on_off = None;
            self.safety_ica_type = None;
            self.vwm_debounce.clear_safety_adas();
            return;
        }
        self.safety_adas_sim_source_mask |= ev.valid_mask;
        if (ev.valid_mask & SAFETY_VALID_SCBS) != 0 {
            self.safety_adas_sim_faults = (self.safety_adas_sim_faults & !SAFETY_SCBS_FAULT_BITS)
                | (ev.adas_fault_flags & SAFETY_SCBS_FAULT_BITS);
        }
        if (ev.valid_mask & SAFETY_VALID_SMARTBRAKE) != 0 {
            self.safety_adas_sim_faults = (self.safety_adas_sim_faults
                & !SAFETY_SMARTBRAKE_FAULT_BITS)
                | (ev.adas_fault_flags & SAFETY_SMARTBRAKE_FAULT_BITS);
        }
        if (ev.valid_mask & SAFETY_VALID_CCM) != 0 {
            self.safety_adas_sim_faults = (self.safety_adas_sim_faults & !SAFETY_CCM_FAULT_BITS)
                | (ev.adas_fault_flags & SAFETY_CCM_FAULT_BITS);
        }
        if (ev.valid_mask & SAFETY_VALID_TPMS) != 0 {
            self.safety_tpms_display_sim = ev.tpms_display;
            self.safety_tpms_lamp_sim = ev.tpms_lamp;
            self.safety_tpms_buzzer_sim = ev.tpms_buzzer;
        }
        self.safety_adas.merge_from(&ev);
        self.recompute_safety_adas_gated(now_ms);
        out.hal_events
            .push(HalEvent::SafetyAndAdas(self.safety_adas));
    }

    fn sync_rear_fog_lamp(&mut self) {
        if (self.body_lighting_wipers.valid_mask & (BODY_VALID_DOORS | BODY_VALID_LIGHTS_WIPERS))
            != 0
        {
            if self.rear_fog.any() {
                self.body_lighting_wipers.exterior_lamp_mask |= EXT_LAMP_REAR_FOG;
            } else {
                self.body_lighting_wipers.exterior_lamp_mask &= !EXT_LAMP_REAR_FOG;
            }
        }
    }

    fn update_safety_fault_group(
        &mut self,
        source_bit: u32,
        group_mask: u8,
        bits: &[u8],
        allowed_mask: u8,
        now_ms: u64,
        faults: &mut u8,
    ) {
        if (self.safety_adas.valid_mask & source_bit) == 0 {
            return;
        }
        for &bit in bits {
            let idx = bit.trailing_zeros() as usize;
            let raw_asserted = (self.safety_adas_raw_faults & bit) != 0;
            self.vwm_debounce.safety_adas_faults[idx].update(
                raw_asserted,
                u8::from(raw_asserted),
                (allowed_mask & bit) != 0,
                WARNING_SET_DEBOUNCE_DEFAULT_MS,
                WARNING_RESET_DEBOUNCE_DEFAULT_MS,
                now_ms,
            );
        }
        *faults &= !group_mask;
        #[cfg(feature = "sim")]
        if (self.safety_adas_sim_source_mask & source_bit) != 0 {
            *faults |= self.safety_adas_sim_faults & group_mask;
            return;
        }
        for &bit in bits {
            if self.vwm_debounce.safety_adas_faults[bit.trailing_zeros() as usize].is_active() {
                *faults |= bit;
            }
        }
    }

    fn recompute_safety_tpms_gated(&mut self, now_ms: u64) {
        if (self.safety_adas.valid_mask & SAFETY_VALID_TPMS) == 0 {
            return;
        }
        let allow_tpms = self.vwm_allow.allows_tpms_0120();
        let raw_disp = self.safety_tpms_display_raw;
        let raw_lamp = self.safety_tpms_lamp_raw;
        let raw_buzz = self.safety_tpms_buzzer_raw;
        self.vwm_debounce.safety_tpms_display.update(
            raw_disp != 0,
            raw_disp,
            allow_tpms,
            WARNING_SET_DEBOUNCE_DEFAULT_MS,
            WARNING_RESET_DEBOUNCE_DEFAULT_MS,
            now_ms,
        );
        self.vwm_debounce.safety_tpms_lamp.update(
            raw_lamp != 0,
            raw_lamp,
            allow_tpms,
            WARNING_SET_DEBOUNCE_DEFAULT_MS,
            WARNING_RESET_DEBOUNCE_DEFAULT_MS,
            now_ms,
        );
        self.vwm_debounce.safety_tpms_buzzer.update(
            raw_buzz != 0,
            raw_buzz,
            allow_tpms,
            WARNING_SET_DEBOUNCE_DEFAULT_MS,
            WARNING_RESET_DEBOUNCE_DEFAULT_MS,
            now_ms,
        );
        #[cfg(feature = "sim")]
        if (self.safety_adas_sim_source_mask & SAFETY_VALID_TPMS) != 0 {
            self.safety_adas.tpms_display = self.safety_tpms_display_sim;
            self.safety_adas.tpms_lamp = self.safety_tpms_lamp_sim;
            self.safety_adas.tpms_buzzer = self.safety_tpms_buzzer_sim;
            return;
        }
        self.safety_adas.tpms_display = self
            .vwm_debounce
            .safety_tpms_display
            .effective_value(raw_disp != 0, raw_disp);
        self.safety_adas.tpms_lamp = self
            .vwm_debounce
            .safety_tpms_lamp
            .effective_value(raw_lamp != 0, raw_lamp);
        self.safety_adas.tpms_buzzer = self
            .vwm_debounce
            .safety_tpms_buzzer
            .effective_value(raw_buzz != 0, raw_buzz);
    }

    pub(super) fn recompute_safety_adas_gated(&mut self, now_ms: u64) {
        let mut faults = self.safety_adas.adas_fault_flags;

        let ldw_overtemp = (self.safety_adas.valid_mask & SAFETY_VALID_SMARTBRAKE) != 0
            && self.safety_adas.adas_lamps_acc_ldw_hbc[1] == 3;
        let hbc_overtemp = (self.safety_adas.valid_mask & SAFETY_VALID_SMARTBRAKE) != 0
            && self.safety_adas.adas_lamps_acc_ldw_hbc[2] == 3;
        let scbs_cam_overtemp =
            self.safety_scbs_on_off == Some(true) && matches!(self.safety_ica_type, Some(4 | 5));
        let cam_corroborated = ldw_overtemp || hbc_overtemp || scbs_cam_overtemp;
        let scbs_allowed = if !self.vwm_allow.is_ig_on_allowed() {
            0
        } else if cam_corroborated {
            SAFETY_SCBS_FAULT_BITS
        } else {
            ADAS_FAULT_SCBS_UNAVAIL | ADAS_FAULT_SCBS_BLOCKED
        };
        self.update_safety_fault_group(
            SAFETY_VALID_SCBS,
            SAFETY_SCBS_FAULT_BITS,
            &[
                ADAS_FAULT_SCBS_UNAVAIL,
                ADAS_FAULT_SCBS_BLOCKED,
                ADAS_FAULT_CAM_OVERTEMP,
            ],
            scbs_allowed,
            now_ms,
            &mut faults,
        );

        let allowed_sb = self.vwm_allow.allowed_smartbrake_fault_bits();
        self.update_safety_fault_group(
            SAFETY_VALID_SMARTBRAKE,
            SAFETY_SMARTBRAKE_FAULT_BITS,
            &[ADAS_FAULT_ACC_FAIL, ADAS_FAULT_PCS_FAIL],
            allowed_sb,
            now_ms,
            &mut faults,
        );

        let allowed_ccm = self.vwm_allow.allowed_ccm_fault_bits();
        self.update_safety_fault_group(
            SAFETY_VALID_CCM,
            SAFETY_CCM_FAULT_BITS,
            &[ADAS_FAULT_RADAR_BLOCKED, ADAS_FAULT_DRSS_FAIL],
            allowed_ccm,
            now_ms,
            &mut faults,
        );

        self.safety_adas.adas_fault_flags = faults;
        self.recompute_safety_tpms_gated(now_ms);
    }

    pub(super) fn recompute_body_faults_gated(&mut self, now_ms: u64) {
        if (self.body_lighting_wipers.valid_mask & BODY_VALID_LIGHTS_WIPERS) != 0 {
            let raw_washer = self.body_washer_fluid_raw;
            let raw_brake = self.body_brake_fluid_raw;
            self.vwm_debounce.body_washer_fluid.update(
                raw_washer == 1,
                1,
                self.vwm_allow.allows_washer_fluid_warn(),
                WARNING_SET_DEBOUNCE_DEFAULT_MS,
                WARNING_RESET_DEBOUNCE_DEFAULT_MS,
                now_ms,
            );
            self.vwm_debounce.body_brake_fluid.update(
                raw_brake == 1,
                1,
                self.vwm_allow.is_ig_on_allowed(),
                WARNING_SET_DEBOUNCE_DEFAULT_MS,
                WARNING_RESET_DEBOUNCE_DEFAULT_MS,
                now_ms,
            );
            #[cfg(feature = "sim")]
            let used_sim_lights = if (self.body_sim_source_mask & BODY_VALID_LIGHTS_WIPERS) != 0 {
                self.body_lighting_wipers.washer_fluid_level = self.body_washer_fluid_sim;
                self.body_lighting_wipers.brake_fluid_level = self.body_brake_fluid_sim;
                true
            } else {
                false
            };
            #[cfg(not(feature = "sim"))]
            let used_sim_lights = false;
            if !used_sim_lights {
                self.body_lighting_wipers.washer_fluid_level = self
                    .vwm_debounce
                    .body_washer_fluid
                    .effective_value(raw_washer == 1, 1);
                self.body_lighting_wipers.brake_fluid_level = self
                    .vwm_debounce
                    .body_brake_fluid
                    .effective_value(raw_brake == 1, 1);
            }
        }
        if (self.body_lighting_wipers.valid_mask & BODY_VALID_FBCM) != 0 {
            let raw_hl = self.body_headlight_fault_raw;
            let raw_oil = self.body_oil_pressure_raw;
            self.vwm_debounce.body_headlight_fault.update(
                raw_hl,
                u8::from(raw_hl),
                self.vwm_allow.is_ig_on_allowed(),
                WARNING_SET_DEBOUNCE_DEFAULT_MS,
                WARNING_RESET_DEBOUNCE_DEFAULT_MS,
                now_ms,
            );
            self.vwm_debounce.body_oil_pressure.update(
                raw_oil != 0,
                raw_oil,
                self.vwm_allow.allows_engine_run_non_hev(),
                WARNING_SET_DEBOUNCE_DEFAULT_MS,
                WARNING_RESET_DEBOUNCE_DEFAULT_MS,
                now_ms,
            );
            #[cfg(feature = "sim")]
            let (hl_fault, oil_warn) = if (self.body_sim_source_mask & BODY_VALID_FBCM) != 0 {
                (self.body_headlight_fault_sim, self.body_oil_pressure_sim)
            } else {
                (
                    self.vwm_debounce.body_headlight_fault.is_active(),
                    self.vwm_debounce
                        .body_oil_pressure
                        .effective_value(raw_oil != 0, raw_oil),
                )
            };
            #[cfg(not(feature = "sim"))]
            let (hl_fault, oil_warn) = (
                self.vwm_debounce.body_headlight_fault.is_active(),
                self.vwm_debounce
                    .body_oil_pressure
                    .effective_value(raw_oil != 0, raw_oil),
            );
            if hl_fault {
                self.body_lighting_wipers.exterior_lamp_mask |= EXT_LAMP_HEADLIGHT_FAULT;
            } else {
                self.body_lighting_wipers.exterior_lamp_mask &= !EXT_LAMP_HEADLIGHT_FAULT;
            }
            self.body_lighting_wipers.oil_pressure_warn = oil_warn;
        }
    }
}
