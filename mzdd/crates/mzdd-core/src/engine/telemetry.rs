// SPDX-License-Identifier: GPL-3.0-or-later
//! Owning vehicle motion, powertrain, capabilities, parking sensors, and GNSS telemetry controller.

use super::cadence::{VehicleClockTracker, VehicleDynamicsTracker};
use super::types::EngineStepOutput;
use crate::flight::FlightRecorder;
use crate::power::VIP_ALIVE_MAX_AGE_MS;
use mzd_protocol::{
    GnssFixObservation, HalEvent, KeylessDriverEvent, ParkingSensorsEvent, PowertrainTelemetry,
    VehicleCapabilitiesEvent, VehicleClockEvent, VehicleDynamicsEvent, VehicleGear,
};
#[cfg(feature = "sim")]
use mzd_protocol::{VEH_CAP_BLK_BF10, VEH_CAP_FEAT_BOSE};

/// Owns passive vehicle telemetry caches, composed clock/dynamics cadence trackers, VIP heartbeat
/// recency, and the persisted `i-ELOOP` equipment latch.
pub(super) struct TelemetryController {
    #[cfg(feature = "sim")]
    allow_sim_inject: bool,
    #[cfg(feature = "sim")]
    lock_gear_in_reverse: bool,
    bus_last_rx_ms: Option<u64>,
    speed_kph_x10: u16,
    steering_deg_x10: i16,
    gear: VehicleGear,
    #[cfg(feature = "sim")]
    prev_non_reverse_gear: VehicleGear,
    parking_brake: bool,
    powertrain: PowertrainTelemetry,
    keyless_driver: KeylessDriverEvent,
    clock: VehicleClockTracker,
    vehicle_capabilities: VehicleCapabilitiesEvent,
    parking_sensors: ParkingSensorsEvent,
    dynamics: VehicleDynamicsTracker,
    last_gnss_fix: Option<GnssFixObservation>,
    ieloop_equipped: Option<bool>,
}

impl TelemetryController {
    pub(super) fn new(
        ieloop_equipped: Option<bool>,
        #[allow(unused_variables)] allow_sim_inject: bool,
    ) -> Self {
        Self {
            #[cfg(feature = "sim")]
            allow_sim_inject,
            #[cfg(feature = "sim")]
            lock_gear_in_reverse: false,
            bus_last_rx_ms: None,
            speed_kph_x10: 0,
            steering_deg_x10: 0,
            gear: VehicleGear::Park,
            #[cfg(feature = "sim")]
            prev_non_reverse_gear: VehicleGear::Park,
            parking_brake: true,
            powertrain: PowertrainTelemetry::default(),
            keyless_driver: KeylessDriverEvent::default(),
            clock: VehicleClockTracker::default(),
            vehicle_capabilities: VehicleCapabilitiesEvent::default(),
            parking_sensors: ParkingSensorsEvent::default(),
            dynamics: VehicleDynamicsTracker::default(),
            last_gnss_fix: None,
            ieloop_equipped,
        }
    }

    #[inline]
    pub(super) const fn speed_kph_x10(&self) -> u16 {
        self.speed_kph_x10
    }

    #[inline]
    pub(super) const fn steering_deg_x10(&self) -> i16 {
        self.steering_deg_x10
    }

    #[inline]
    pub(super) const fn gear(&self) -> VehicleGear {
        self.gear
    }

    #[inline]
    pub(super) const fn parking_brake(&self) -> bool {
        self.parking_brake
    }

    #[inline]
    pub(super) fn is_parked(&self) -> bool {
        self.speed_kph_x10 == 0
            && !matches!(
                self.gear,
                VehicleGear::Drive | VehicleGear::Low | VehicleGear::Reverse
            )
    }

    #[inline]
    pub(super) const fn last_global_real_time_ds(&self) -> Option<(u32, u64)> {
        self.clock.last_global_real_time_ds()
    }

    #[inline]
    pub(super) const fn vehicle_clock(&self) -> VehicleClockEvent {
        self.clock.current()
    }

    #[inline]
    pub(super) const fn vehicle_capabilities(&self) -> VehicleCapabilitiesEvent {
        self.vehicle_capabilities
    }

    #[inline]
    pub(super) const fn parking_sensors(&self) -> ParkingSensorsEvent {
        self.parking_sensors
    }

    #[inline]
    pub(super) const fn vehicle_dynamics(&self) -> VehicleDynamicsEvent {
        self.dynamics.current()
    }

    #[inline]
    pub(super) const fn ieloop_equipped(&self) -> Option<bool> {
        self.ieloop_equipped
    }

    pub(super) fn is_vip_alive(&self, now_ms: u64) -> bool {
        #[cfg(feature = "sim")]
        if self.allow_sim_inject {
            return true;
        }
        self.bus_last_rx_ms
            .is_some_and(|t| now_ms.saturating_sub(t) <= VIP_ALIVE_MAX_AGE_MS)
    }

    pub(super) fn record_bus_rx(&mut self, now_ms: u64) -> bool {
        let was_alive = self.is_vip_alive(now_ms);
        self.bus_last_rx_ms = Some(now_ms);
        was_alive
    }

    pub(super) fn vehicle_event(&self, night_mode: bool, dimmer_level: u8) -> HalEvent {
        HalEvent::Vehicle {
            speed_kph_x10: self.speed_kph_x10,
            gear: self.gear,
            parking_brake: self.parking_brake,
            steering_deg_x10: self.steering_deg_x10,
            night_mode,
            dimmer_level,
        }
    }

    pub(super) fn push_initial_events(&self, events: &mut Vec<HalEvent>) {
        if !self.powertrain.is_empty() {
            events.push(HalEvent::Powertrain(self.powertrain));
        }
        if let Some(ref fix) = self.last_gnss_fix {
            events.push(HalEvent::GnssFix(fix.clone()));
        }
    }

    pub(super) fn push_extended_telemetry_replay(&self, unicast: &mut Vec<HalEvent>) {
        if !self.vehicle_capabilities.is_empty() {
            unicast.push(HalEvent::VehicleCapabilities(self.vehicle_capabilities));
        }
        if !self.keyless_driver.is_empty() {
            unicast.push(HalEvent::KeylessAndDriver(self.keyless_driver));
        }
        if !self.parking_sensors.is_empty() {
            unicast.push(HalEvent::ParkingSensors(self.parking_sensors));
        }
        let dyn_ev = self.dynamics.current();
        if !dyn_ev.is_empty() {
            unicast.push(HalEvent::VehicleDynamics(dyn_ev));
        }
        let clk_ev = self.clock.current();
        if !clk_ev.is_empty() {
            unicast.push(HalEvent::VehicleClock(clk_ev));
        }
    }

    /// Returns `true` when moving vs stopped state (`speed_kph_x10 > 0`) flipped.
    pub(super) fn on_wheel_speed(
        &mut self,
        speed_kph_x10: u16,
        gear: VehicleGear,
        _now_ms: u64,
    ) -> bool {
        let prev_moving = self.speed_kph_x10 > 0;
        self.speed_kph_x10 = speed_kph_x10;
        if gear != VehicleGear::Unknown {
            self.gear = gear;
        }
        (self.speed_kph_x10 > 0) != prev_moving
    }

    pub(super) fn on_gear(&mut self, gear: VehicleGear) -> bool {
        if gear != VehicleGear::Unknown && self.gear != gear {
            self.gear = gear;
            true
        } else {
            false
        }
    }

    pub(super) fn on_parking_brake(&mut self, engaged: bool) -> bool {
        if self.parking_brake != engaged {
            self.parking_brake = engaged;
            true
        } else {
            false
        }
    }

    pub(super) fn on_steering_angle(&mut self, deg_x10: i16) -> bool {
        if self.steering_deg_x10 != deg_x10 {
            self.steering_deg_x10 = deg_x10;
            true
        } else {
            false
        }
    }

    pub(super) fn on_powertrain(
        &mut self,
        delta: &PowertrainTelemetry,
        out: &mut EngineStepOutput,
    ) {
        if self.powertrain.merge_from(delta) {
            out.hal_events.push(HalEvent::Powertrain(self.powertrain));
        }
    }

    pub(super) fn on_keyless_driver(
        &mut self,
        delta: &KeylessDriverEvent,
        out: &mut EngineStepOutput,
    ) {
        if !delta.is_empty() {
            let prev = self.keyless_driver;
            self.keyless_driver.merge_from(delta);
            if self.keyless_driver != prev {
                out.hal_events
                    .push(HalEvent::KeylessAndDriver(self.keyless_driver));
            }
        }
    }

    pub(super) fn on_parking_sensors(
        &mut self,
        delta: &ParkingSensorsEvent,
        out: &mut EngineStepOutput,
    ) {
        if !delta.is_empty() {
            let prev = self.parking_sensors;
            self.parking_sensors.merge_from(delta);
            if self.parking_sensors != prev {
                out.hal_events
                    .push(HalEvent::ParkingSensors(self.parking_sensors));
            }
        }
    }

    pub(super) fn on_global_real_time_ds(
        &mut self,
        ds: u32,
        now_ms: u64,
        flight: &mut FlightRecorder,
    ) {
        self.clock.on_global_real_time_ds(ds, now_ms, flight);
    }

    pub(super) fn on_vehicle_capabilities(
        &mut self,
        delta: &VehicleCapabilitiesEvent,
        now_ms: u64,
        flight: &mut FlightRecorder,
        out: &mut EngineStepOutput,
    ) {
        if delta.is_empty() {
            return;
        }
        let prev = self.vehicle_capabilities;
        self.vehicle_capabilities.merge_from(delta);
        if self.vehicle_capabilities != prev {
            let c = self.vehicle_capabilities;
            flight.record(
                now_ms,
                "caps",
                &format!(
                    "blocks=0x{:04x} feat=0x{:04x} drive={} fuel={} regen={} pcs={} amp={} tire_mm={}",
                    c.observed_blocks_mask,
                    c.feature_flags,
                    c.drive_type,
                    c.fuel_capability,
                    c.regen_type,
                    c.pcs_mrcc_type,
                    c.amp_type,
                    c.tire_circumference_mm
                ),
            );
            out.hal_events
                .push(HalEvent::VehicleCapabilities(self.vehicle_capabilities));
        }
    }

    pub(super) fn set_ieloop_equipped(
        &mut self,
        eq: bool,
        now_ms: u64,
        flight: &mut FlightRecorder,
        out: &mut EngineStepOutput,
    ) {
        if self.ieloop_equipped != Some(eq) {
            self.ieloop_equipped = Some(eq);
            out.persistence.hw_prefs = true;
            flight.record(
                now_ms,
                "eco",
                &format!("eco_hw persisted ieloop_equipped={eq}"),
            );
        }
    }

    pub(super) fn dynamics_flush_deadline_ms(&self) -> Option<u64> {
        self.dynamics.flush_deadline_ms()
    }

    pub(super) fn on_vehicle_dynamics(
        &mut self,
        delta: &VehicleDynamicsEvent,
        source_mask: u32,
        now_ms: u64,
        out: &mut EngineStepOutput,
    ) {
        self.dynamics.on_bus_update(delta, source_mask, now_ms, out);
    }

    pub(super) fn flush_pending_dynamics(&mut self, now_ms: u64, out: &mut EngineStepOutput) {
        self.dynamics.flush_pending(now_ms, out);
    }

    pub(super) fn on_vehicle_clock(
        &mut self,
        delta: &VehicleClockEvent,
        now_ms: u64,
        flight: &mut FlightRecorder,
        out: &mut EngineStepOutput,
    ) {
        self.clock.on_bus_update(delta, now_ms, flight, out);
    }

    pub(super) fn on_gnss_fix(
        &mut self,
        fix: GnssFixObservation,
        flight: &mut FlightRecorder,
        out: &mut EngineStepOutput,
    ) {
        let prev_gnss = self
            .last_gnss_fix
            .as_ref()
            .map(|prev| (prev.has_valid_fix(), prev.fix_quality));
        let cur_gnss = (fix.has_valid_fix(), fix.fix_quality);
        if prev_gnss != Some(cur_gnss) {
            flight.record(
                fix.observed_mono_ms,
                "gnss",
                &format!(
                    "locked={} quality={:?} sats={}",
                    cur_gnss.0, cur_gnss.1, fix.satellites
                ),
            );
        }
        self.last_gnss_fix = Some(fix.clone());
        out.hal_events.push(HalEvent::GnssFix(fix));
    }

    #[cfg(feature = "sim")]
    pub(super) fn seed_virtual_cmu_baseline(
        &mut self,
        caps: VehicleCapabilitiesEvent,
        keyless: KeylessDriverEvent,
        parking: ParkingSensorsEvent,
        dynamics: VehicleDynamicsEvent,
        clock: VehicleClockEvent,
    ) {
        self.vehicle_capabilities = caps;
        self.keyless_driver = keyless;
        self.parking_sensors = parking;
        self.dynamics.seed_sim_baseline(dynamics);
        self.clock.seed_sim_baseline(clock);
    }

    #[cfg(feature = "sim")]
    pub(super) fn sim_on_reverse_gear(&mut self, engaged: bool) {
        if engaged {
            if self.gear != VehicleGear::Reverse {
                self.prev_non_reverse_gear = self.gear;
            }
            self.gear = VehicleGear::Reverse;
        } else if self.gear == VehicleGear::Reverse {
            self.gear = self.prev_non_reverse_gear;
        }
    }

    #[cfg(feature = "sim")]
    pub(super) fn sim_set_vehicle(
        &mut self,
        speed_kph_x10: u16,
        steering_deg_x10: i16,
        gear: VehicleGear,
        parking_brake: bool,
        is_reverse: bool,
    ) {
        self.speed_kph_x10 = speed_kph_x10;
        self.steering_deg_x10 = steering_deg_x10;
        if gear != VehicleGear::Reverse {
            self.prev_non_reverse_gear = gear;
        }
        self.gear = if self.lock_gear_in_reverse && is_reverse {
            VehicleGear::Reverse
        } else {
            gear
        };
        self.parking_brake = parking_brake;
    }

    #[cfg(feature = "sim")]
    pub(super) fn sim_set_lock_gear_in_reverse(&mut self, lock: bool) {
        self.lock_gear_in_reverse = lock;
    }

    #[cfg(feature = "sim")]
    pub(super) fn sim_set_vehicle_capabilities(&mut self, caps: VehicleCapabilitiesEvent) {
        self.vehicle_capabilities = caps;
    }

    #[cfg(feature = "sim")]
    pub(super) fn sim_set_parking_sensors(&mut self, parking: ParkingSensorsEvent) {
        self.parking_sensors = parking;
    }

    #[cfg(feature = "sim")]
    pub(super) fn sim_sync_amp_capability(&mut self, bose_amp: bool, out: &mut EngineStepOutput) {
        if self.vehicle_capabilities.has_block(VEH_CAP_BLK_BF10) {
            let prev = self.vehicle_capabilities;
            self.vehicle_capabilities.amp_type = if bose_amp { 2 } else { 0 };
            if bose_amp {
                self.vehicle_capabilities.feature_flags |= VEH_CAP_FEAT_BOSE;
            } else {
                self.vehicle_capabilities.feature_flags &= !VEH_CAP_FEAT_BOSE;
            }
            if self.vehicle_capabilities != prev {
                out.hal_events
                    .push(HalEvent::VehicleCapabilities(self.vehicle_capabilities));
            }
        }
    }

    #[cfg(feature = "sim")]
    pub(super) fn sim_inject_capabilities(
        &mut self,
        ev: VehicleCapabilitiesEvent,
        out: &mut EngineStepOutput,
    ) {
        if ev.observed_blocks_mask == 0 {
            self.vehicle_capabilities = VehicleCapabilitiesEvent::default();
        } else {
            let mut probe = VehicleCapabilitiesEvent::default();
            probe.merge_from(&ev);
            if !probe.is_empty() {
                self.vehicle_capabilities.merge_from(&ev);
                out.hal_events
                    .push(HalEvent::VehicleCapabilities(self.vehicle_capabilities));
            }
        }
    }

    #[cfg(feature = "sim")]
    pub(super) fn sim_inject_parking_sensors(
        &mut self,
        ev: ParkingSensorsEvent,
        out: &mut EngineStepOutput,
    ) {
        if ev.valid_mask == 0 {
            self.parking_sensors = ParkingSensorsEvent::default();
        } else if !ev.is_empty() {
            self.parking_sensors.merge_from(&ev);
            out.hal_events
                .push(HalEvent::ParkingSensors(self.parking_sensors));
        }
    }

    #[cfg(feature = "sim")]
    pub(super) fn sim_inject_dynamics(
        &mut self,
        ev: VehicleDynamicsEvent,
        now_ms: u64,
        out: &mut EngineStepOutput,
    ) {
        self.dynamics.on_sim_inject(ev, now_ms, out);
    }

    #[cfg(feature = "sim")]
    pub(super) fn sim_inject_powertrain(
        &mut self,
        delta: PowertrainTelemetry,
        out: &mut EngineStepOutput,
    ) {
        if delta.is_empty() {
            self.powertrain = PowertrainTelemetry::default();
        } else {
            self.powertrain.merge_from(&delta);
        }
        out.hal_events.push(HalEvent::Powertrain(self.powertrain));
    }

    #[cfg(feature = "sim")]
    pub(super) fn sim_inject_keyless_driver(
        &mut self,
        ev: KeylessDriverEvent,
        out: &mut EngineStepOutput,
    ) {
        if ev.is_empty() {
            self.keyless_driver = KeylessDriverEvent::default();
        } else {
            self.keyless_driver.merge_from(&ev);
            out.hal_events
                .push(HalEvent::KeylessAndDriver(self.keyless_driver));
        }
    }

    #[cfg(feature = "sim")]
    pub(super) fn sim_inject_gnss_fix(
        &mut self,
        mut fix: GnssFixObservation,
        now_ms: u64,
        out: &mut EngineStepOutput,
    ) {
        if fix.observed_mono_ms == 0 {
            fix.observed_mono_ms = now_ms;
        }
        self.last_gnss_fix = Some(fix.clone());
        out.hal_events.push(HalEvent::GnssFix(fix));
    }

    #[cfg(feature = "sim")]
    pub(super) fn sim_inject_vehicle_clock(
        &mut self,
        ev: VehicleClockEvent,
        now_ms: u64,
        out: &mut EngineStepOutput,
    ) {
        self.clock.on_sim_inject(ev, now_ms, out);
    }
}
