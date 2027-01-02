// SPDX-License-Identifier: GPL-3.0-or-later
//! Backend 2: `mzd-vm`'s unified virtual CMU server (`SimServerHandle`).

use super::client_helpers::{drain_connect_burst, wait_for_ack};
use super::{unique_run_dir, CarStimulus, ConformanceBackend};
use mzd_protocol::{
    endpoint_path, AckStatus, CarKey, HalClient, HalCommand, IgnitionState, MzdInputEvent,
    PowertrainTelemetry, ReverseSource, RotaryId, SimInject, VehicleGear, HAL_SOCK_FILE,
};
use mzd_vm::sim_server::SimServerHandle;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::Duration;

pub struct MzdVmBackend {
    run_dir: PathBuf,
    _handle: SimServerHandle,
    clock_offset: Arc<AtomicU64>,
    injector: HalClient,
    inj_id: u32,
}

impl MzdVmBackend {
    pub fn start() -> Self {
        let run_dir = unique_run_dir();
        let clock_offset = Arc::new(AtomicU64::new(0));
        let handle = SimServerHandle::start_with_clock(&run_dir, Arc::clone(&clock_offset))
            .expect("start mzd-vm virtual CMU");

        let mut injector =
            HalClient::connect(&endpoint_path(&run_dir, HAL_SOCK_FILE)).expect("connect injector");
        injector.set_nonblocking(true).expect("nb");
        let _ = drain_connect_burst(&mut injector);

        Self {
            run_dir,
            _handle: handle,
            clock_offset,
            injector,
            inj_id: 50_000,
        }
    }

    pub fn send_inject(&mut self, inj: SimInject) {
        let id = self.inj_id;
        self.inj_id = self.inj_id.wrapping_add(1).max(1);
        self.injector
            .send_cmd(id, true, HalCommand::SimInject(inj))
            .expect("send SimInject");
        let ack = wait_for_ack(&mut self.injector, id, Duration::from_secs(2));
        assert_eq!(ack.status, AckStatus::Ok, "SimInject rejected: {ack:?}");
    }

    fn send_button_tap(&mut self, key: CarKey) {
        self.send_inject(SimInject::Input(MzdInputEvent::button(0, key, true, 0)));
        self.send_inject(SimInject::Input(MzdInputEvent::button(0, key, false, 0)));
    }

    fn stimulate_input(&mut self, stim: CarStimulus) {
        match stim {
            CarStimulus::VolumeKnob(delta) => {
                self.send_inject(SimInject::Input(MzdInputEvent::rotary(
                    0,
                    RotaryId::Volume,
                    delta,
                    0,
                )));
            }
            CarStimulus::SwcVolUpTap => self.send_button_tap(CarKey::SwcVolUp),
            CarStimulus::SwcVolDownTap => self.send_button_tap(CarKey::SwcVolDown),
            CarStimulus::SwcMuteTap => self.send_button_tap(CarKey::SwcMute),
            CarStimulus::CommanderRotary(delta) => {
                self.send_inject(SimInject::Input(MzdInputEvent::rotary(
                    0,
                    RotaryId::Commander,
                    delta,
                    0,
                )));
            }
            CarStimulus::ButtonTap(key) => self.send_button_tap(key),
            _ => unreachable!("non-input stimulus routed to stimulate_input"),
        }
    }

    fn stimulate_powertrain(&mut self, stim: CarStimulus) {
        match stim {
            CarStimulus::PowertrainThrottle {
                pcm_speed_kph_x100,
                rpm,
                accel_pedal_raw,
            } => {
                self.send_inject(SimInject::Powertrain(PowertrainTelemetry {
                    engine_rpm: Some(rpm),
                    pcm_speed_kph_x100: Some(pcm_speed_kph_x100),
                    accel_pedal_raw: Some(accel_pedal_raw),
                    ..PowertrainTelemetry::default()
                }));
            }
            CarStimulus::PowertrainCoolantBaro {
                coolant_temp_c,
                baro_kpa,
            } => {
                self.send_inject(SimInject::Powertrain(PowertrainTelemetry {
                    coolant_temp_c: Some(coolant_temp_c),
                    baro_kpa: Some(baro_kpa),
                    ..PowertrainTelemetry::default()
                }));
            }
            CarStimulus::PowertrainOdometerAmbient {
                odometer_km,
                ambient_temp_c,
            } => {
                self.send_inject(SimInject::Powertrain(PowertrainTelemetry {
                    odometer_km: Some(odometer_km),
                    ambient_temp_c: Some(ambient_temp_c),
                    ..PowertrainTelemetry::default()
                }));
            }
            CarStimulus::PowertrainCanBatteryMv(mv) => {
                self.send_inject(SimInject::Powertrain(PowertrainTelemetry {
                    can_battery_mv: Some(mv),
                    ..PowertrainTelemetry::default()
                }));
            }
            CarStimulus::PowertrainFuelLevel(raw) => {
                self.send_inject(SimInject::Powertrain(PowertrainTelemetry {
                    fuel_level_raw: Some(raw),
                    ..PowertrainTelemetry::default()
                }));
            }
            CarStimulus::PowertrainEpas {
                steering_deg_x10,
                assist_power,
                steering_torque,
            } => {
                if let Some(deg_x10) = steering_deg_x10 {
                    self.send_inject(SimInject::Vehicle {
                        speed_kph_x10: 0,
                        steering_deg_x10: deg_x10,
                        gear: VehicleGear::Park,
                        parking_brake: true,
                    });
                }
                self.send_inject(SimInject::Powertrain(PowertrainTelemetry {
                    steering_torque: Some(steering_torque),
                    epas_assist_power: Some(assist_power),
                    ..PowertrainTelemetry::default()
                }));
            }
            _ => unreachable!("non-powertrain stimulus routed to stimulate_powertrain"),
        }
    }
}

impl Drop for MzdVmBackend {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.run_dir);
    }
}

impl ConformanceBackend for MzdVmBackend {
    fn simulates_tuner(&self) -> bool {
        true
    }

    fn bt_ready_on_boot(&self) -> bool {
        true
    }

    fn name(&self) -> &'static str {
        "mzd_vm_virtual_cmu"
    }

    fn run_dir(&self) -> &Path {
        &self.run_dir
    }

    fn stimulate(&mut self, stim: CarStimulus) {
        match stim {
            CarStimulus::VolumeKnob(_)
            | CarStimulus::SwcVolUpTap
            | CarStimulus::SwcVolDownTap
            | CarStimulus::SwcMuteTap
            | CarStimulus::CommanderRotary(_)
            | CarStimulus::ButtonTap(_) => self.stimulate_input(stim),
            CarStimulus::Reverse(engaged) => {
                self.send_inject(SimInject::Reverse {
                    engaged,
                    source: ReverseSource::Gpio,
                });
            }
            CarStimulus::AccOffGenuine => {
                self.send_inject(SimInject::Acc {
                    on: false,
                    ignition: IgnitionState::Off,
                });
            }
            CarStimulus::AccOn => {
                self.send_inject(SimInject::Acc {
                    on: true,
                    ignition: IgnitionState::Run,
                });
            }
            CarStimulus::AmpProfile { bose_amp } => {
                self.send_inject(SimInject::AmpProfile { bose_amp });
            }
            CarStimulus::Illumination {
                night_mode,
                dimmer_level,
            } => {
                self.send_inject(SimInject::Illumination {
                    night_mode,
                    dimmer_level,
                });
            }
            CarStimulus::WheelSpeed(speed_kph_x10) => {
                self.send_inject(SimInject::Vehicle {
                    speed_kph_x10,
                    steering_deg_x10: 0,
                    gear: if speed_kph_x10 > 0 {
                        VehicleGear::Drive
                    } else {
                        VehicleGear::Park
                    },
                    parking_brake: speed_kph_x10 == 0,
                });
            }
            CarStimulus::TimeObservation(obs) => {
                self.send_inject(SimInject::TimeObservation(obs));
            }
            CarStimulus::GnssFix(fix) => {
                self.send_inject(SimInject::GnssFix(fix));
            }
            CarStimulus::UsbBundle(info) => {
                self.send_inject(SimInject::UsbBundle(info));
            }
            CarStimulus::BtColdBootHydrate(devices) | CarStimulus::BtDevices(devices) => {
                self.send_inject(SimInject::BtDevices(devices));
            }
            CarStimulus::PowertrainThrottle { .. }
            | CarStimulus::PowertrainCoolantBaro { .. }
            | CarStimulus::PowertrainOdometerAmbient { .. }
            | CarStimulus::PowertrainCanBatteryMv(_)
            | CarStimulus::PowertrainFuelLevel(_)
            | CarStimulus::PowertrainEpas { .. } => self.stimulate_powertrain(stim),
            other => {
                unreachable!(
                    "VIP-only extended telemetry stimulus routed to MzdVmBackend: {other:?}"
                )
            }
        }
    }

    fn advance_ms(&mut self, delta_ms: u64) {
        self.clock_offset.fetch_add(delta_ms, Ordering::AcqRel);
        // Wait briefly for the 5 ms loop to process one tick against the new clock offset.
        thread::sleep(Duration::from_millis(20));
    }
}
