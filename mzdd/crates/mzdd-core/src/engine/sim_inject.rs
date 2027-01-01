// SPDX-License-Identifier: GPL-3.0-or-later
//! Single-destructure exhaustive simulator-only `HalCommand::SimInject` router (zero wildcards).

use super::state::MzdCoreEngine;
use super::types::{err_ack, BootPromptOutcome, EngineStepOutput};
use mzd_protocol::{
    AckStatus, HalAck, HalEvent, IgnitionState, MzdInputEvent, RadioBand, ReverseSource, SimInject,
    TimeObservation, VehicleGear, VehicleSettingKey, VehicleSettingValue, EEM_VALID_UNITS,
    INPUT_FLAG_SIM, MAX_PLAUSIBLE_BATTERY_MV,
};

struct SimTunerSnapshot {
    band: RadioBand,
    freq_khz: u32,
    signal: u8,
    stereo: bool,
    station: Option<String>,
    radio_text: Option<String>,
}

impl MzdCoreEngine {
    fn sim_inject_acc(
        &mut self,
        on: bool,
        ignition: IgnitionState,
        now_ms: u64,
        out: &mut EngineStepOutput,
    ) {
        let was_acc = self.power.acc_on();
        let prev_display_mode = self.power.display_power_mode();
        let was_quiescing = self.power.is_quiescing();
        let rev = self.dual_rev.is_effective_reverse();
        let acts =
            self.power
                .on_sim_acc_changed(on, ignition, now_ms, rev, self.cfg.virtual_cmu_profile);
        self.apply_power_actions(acts, now_ms, out);
        self.sync_audio_and_display_on_acc_transition(
            was_acc,
            prev_display_mode,
            was_quiescing,
            now_ms,
            out,
        );
        self.sync_camera_power(now_ms, out);
        out.hal_events.push(self.power.to_hal_event(now_ms));
        out.hal_events.push(self.lifecycle_event(now_ms));
        self.evaluate_drm_failover(now_ms, out);
        self.warnings.on_sim_acc_and_ignition(
            self.power.acc_on(),
            ignition,
            now_ms,
            &mut self.flight,
            out,
        );
    }

    fn sim_inject_reverse(
        &mut self,
        engaged: bool,
        source: ReverseSource,
        now_ms: u64,
        out: &mut EngineStepOutput,
    ) {
        match source {
            ReverseSource::Gpio => {
                self.dual_rev.set_gpio(engaged);
            }
            ReverseSource::Vip => {
                self.dual_rev.set_vip(engaged);
            }
            ReverseSource::Sim => {
                if engaged {
                    self.dual_rev.set_sim(true);
                } else {
                    self.dual_rev.set_gpio(false);
                    self.dual_rev.set_vip(false);
                    self.dual_rev.set_sim(false);
                }
            }
        }
        if self.cfg.virtual_cmu_profile {
            self.telem
                .sim_on_reverse_gear(self.dual_rev.is_effective_reverse());
        }
        self.sync_reverse_change(now_ms, out);
    }

    fn sim_inject_battery_mv(
        &mut self,
        mv: u16,
        now_ms: u64,
        out: &mut EngineStepOutput,
    ) -> Result<(), HalAck> {
        if mv > MAX_PLAUSIBLE_BATTERY_MV {
            return Err(err_ack(
                AckStatus::InvalidValue,
                "battery_mv exceeds 20000 mV",
            ));
        }
        if mv == 0 && self.cfg.virtual_cmu_profile {
            self.power.clear_battery_for_sim();
        } else {
            let rev = self.dual_rev.is_effective_reverse();
            let (accepted, acts) = self.power.on_battery_sample(mv, now_ms, rev);
            if accepted.is_some() {
                self.apply_power_actions(acts, now_ms, out);
            }
        }
        out.hal_events.push(self.power.to_hal_event(now_ms));
        out.hal_events.push(self.lifecycle_event(now_ms));
        self.evaluate_drm_failover(now_ms, out);
        Ok(())
    }

    fn sim_inject_vehicle(
        &mut self,
        speed_kph_x10: u16,
        steering_deg_x10: i16,
        gear: VehicleGear,
        parking_brake: bool,
        now_ms: u64,
        out: &mut EngineStepOutput,
    ) {
        let rev = self.dual_rev.is_effective_reverse();
        self.telem
            .sim_set_vehicle(speed_kph_x10, steering_deg_x10, gear, parking_brake, rev);
        out.hal_events.push(self.vehicle_event());
        out.hal_events.push(self.lifecycle_event(now_ms));
        self.evaluate_drm_failover(now_ms, out);
    }

    fn sim_inject_illumination(
        &mut self,
        night_mode: bool,
        dimmer_level: u8,
        now_ms: u64,
        out: &mut EngineStepOutput,
    ) {
        if self
            .backlight
            .on_can_illumination(night_mode, dimmer_level, now_ms)
        {
            out.desired_pwm = Some(self.effective_lvds_pwm());
            out.hal_events
                .push(self.backlight.to_hal_event(self.is_drm_failover_active()));
        }
        out.hal_events.push(self.vehicle_event());
    }

    fn sim_inject_input(&mut self, mut ev: MzdInputEvent, now_ms: u64, out: &mut EngineStepOutput) {
        ev.seq = self.guest.next_sim_input_seq();
        if ev.ts_ms == 0 {
            ev.ts_ms = now_ms as u32;
        }
        ev.flags |= INPUT_FLAG_SIM;
        self.process_input(ev, now_ms, out);
        // In virtual-CMU (`mzd-vm`) mode there is no external `/bin/mzd-boot usb-prompt` process,
        // so dismiss the simulated BootPrompt synchronously on Back (`b'b'`) before `publish_shm`
        // and `Ack(Ok)` for strict linearizability.
        if self.cfg.virtual_cmu_profile && out.boot_prompt_keys.contains(&b'b') {
            out.boot_prompt_keys.clear();
            let dismiss_step = self.on_boot_prompt_finished(BootPromptOutcome::Dismissed, now_ms);
            crate::server::merge_step(out, dismiss_step);
        }
    }

    fn sim_inject_tuner(&mut self, snap: SimTunerSnapshot, out: &mut EngineStepOutput) {
        self.tuner.band = snap.band;
        self.tuner.freq_khz = snap.freq_khz;
        self.tuner.signal = snap.signal;
        self.tuner.stereo = snap.stereo;
        self.tuner.station = snap.station;
        self.tuner.radio_text = snap.radio_text;
        out.hal_events.push(self.tuner.to_hal_event());
        let phase = if snap.freq_khz == 0 {
            super::radio::FmPhase::Released
        } else {
            super::radio::FmPhase::Tuned
        };
        self.set_fm_phase(phase, out);
    }

    fn sim_inject_time_obs(
        &mut self,
        mut obs: TimeObservation,
        now_ms: u64,
        out: &mut EngineStepOutput,
    ) {
        if obs.observed_mono_ms == 0 {
            obs.observed_mono_ms = now_ms;
        }
        out.hal_events.push(self.time_sources.record(obs));
    }

    fn sim_inject_energy_economy(
        &mut self,
        ev: mzd_protocol::EnergyEconomyEvent,
        out: &mut EngineStepOutput,
    ) {
        let sync_dist = self.cfg.virtual_cmu_profile
            && !ev.is_empty()
            && (ev.valid_mask & EEM_VALID_UNITS) != 0
            && matches!(ev.dist_unit_cfg, 1 | 2);
        let dist_miles = ev.dist_unit_cfg == 2;
        let merged = self.eco.set_sim_eco(ev);
        if !merged.is_empty() {
            out.hal_events.push(HalEvent::EnergyEconomy(merged));
        }
        if sync_dist {
            if let Some(setting_ev) = self.oem.settings.set_sim_value(
                VehicleSettingKey::DistanceUnitMiles,
                VehicleSettingValue::Bool(dist_miles),
            ) {
                out.hal_events.push(setting_ev);
            }
        }
    }

    #[allow(clippy::too_many_lines)] // Keep the simulated protocol dispatch exhaustive.
    pub(super) fn apply_sim_inject(
        &mut self,
        inj: SimInject,
        now_ms: u64,
        out: &mut EngineStepOutput,
    ) -> Result<(), HalAck> {
        // Single-destructure exhaustive match over all `SimInject` variants (zero wildcards).
        match inj {
            SimInject::Reverse { engaged, source } => {
                self.sim_inject_reverse(engaged, source, now_ms, out);
            }
            SimInject::Acc { on, ignition } => self.sim_inject_acc(on, ignition, now_ms, out),
            SimInject::DoorUnlockWake => {
                let acts = if self.cfg.virtual_cmu_profile {
                    self.power.on_sim_door_unlock(now_ms)
                } else {
                    self.power.on_door_unlock(now_ms)
                };
                self.apply_power_actions(acts, now_ms, out);
                out.hal_events.push(HalEvent::DoorUnlockWake);
                out.hal_events.push(self.power.to_hal_event(now_ms));
            }
            SimInject::BatteryMv { mv } => self.sim_inject_battery_mv(mv, now_ms, out)?,
            SimInject::Vehicle {
                speed_kph_x10,
                steering_deg_x10,
                gear,
                parking_brake,
            } => {
                self.sim_inject_vehicle(
                    speed_kph_x10,
                    steering_deg_x10,
                    gear,
                    parking_brake,
                    now_ms,
                    out,
                );
            }
            SimInject::Illumination {
                night_mode,
                dimmer_level,
            } => {
                self.sim_inject_illumination(night_mode, dimmer_level, now_ms, out);
            }
            SimInject::Input(ev) => self.sim_inject_input(ev, now_ms, out),
            SimInject::Tuner {
                band,
                freq_khz,
                signal,
                stereo,
                station,
                radio_text,
            } => {
                self.sim_inject_tuner(
                    SimTunerSnapshot {
                        band,
                        freq_khz,
                        signal,
                        stereo,
                        station,
                        radio_text,
                    },
                    out,
                );
            }
            SimInject::Disc(disc) => match &mut self.virtual_media {
                Some(m) => m.disc.inject(disc, now_ms),
                None => self.disc.inject(disc, now_ms),
            },
            SimInject::HdRadio(state) => match &mut self.virtual_media {
                Some(m) => m.hd.inject(state),
                None => self.hd_radio.inject(state, now_ms),
            },
            SimInject::Aux { connected } => {
                out.state_changed |= self.aux_jack.is_connected() != connected;
                self.aux_jack.set_connected(connected, now_ms);
            }
            SimInject::AmpProfile { bose_amp } => {
                self.audio.set_bose_amp(bose_amp);
                out.broadcast_hello = true;
                out.hal_events.push(self.audio_event(now_ms));
                self.telem.sim_sync_amp_capability(bose_amp, out);
            }
            SimInject::CameraSignal {
                signal,
                standard,
                power_good,
            } => {
                self.cam.on_sim_signal(signal, standard, power_good, out);
                self.sync_camera_power(now_ms, out);
            }
            SimInject::TimeObservation(obs) => self.sim_inject_time_obs(obs, now_ms, out),
            SimInject::UsbBundle(info) => {
                self.apply_usb_bundle_changed(info.present.then_some(info), now_ms, out);
            }
            SimInject::Powertrain(delta) => self.telem.sim_inject_powertrain(delta, out),
            SimInject::GnssFix(fix) => self.telem.sim_inject_gnss_fix(fix, now_ms, out),
            SimInject::EnergyEconomy(ev) => self.sim_inject_energy_economy(ev, out),
            SimInject::Maintenance(ev) => {
                let merged = self.eco.set_sim_maint(ev);
                if !merged.is_empty() {
                    out.hal_events.push(HalEvent::Maintenance(merged));
                }
            }
            SimInject::KeylessAndDriver(ev) => self.telem.sim_inject_keyless_driver(ev, out),
            SimInject::BodyLightingWipers(ev) => {
                self.warnings.sim_inject_body_lighting(ev, now_ms, out)
            }
            SimInject::SafetyAndAdas(ev) => self.warnings.sim_inject_safety_adas(ev, now_ms, out),
            SimInject::VehicleClock(ev) => self.telem.sim_inject_vehicle_clock(ev, now_ms, out),
            SimInject::VehicleCapabilities(ev) => self.telem.sim_inject_capabilities(ev, out),
            SimInject::ParkingSensors(ev) => self.telem.sim_inject_parking_sensors(ev, out),
            SimInject::VehicleDynamics(ev) => self.telem.sim_inject_dynamics(ev, now_ms, out),
            SimInject::HudStatus(ev) => self.hud.on_sim_inject(ev, &mut self.oem, now_ms, out),
            SimInject::VehicleWarnings(ev) => {
                self.warnings.sim_inject_vehicle_warnings(ev, now_ms, out)
            }
            SimInject::BtSsp {
                address,
                name,
                passkey,
                clear,
            } => self.bt.sim_inject_ssp(address, name, passkey, clear, out),
            SimInject::BtDevices(devices) => self.bt.sim_set_devices(devices, out),
            SimInject::AudioOutputReady { ready } => {
                self.audio_sync.set_sim_tau_present(ready);
                self.audio
                    .tau_gate
                    .set_session_ready_for_sim(ready && self.power.display_power_mode().is_awake());
                self.sync_audio_output_ready(now_ms, out);
            }
        }
        Ok(())
    }
}
