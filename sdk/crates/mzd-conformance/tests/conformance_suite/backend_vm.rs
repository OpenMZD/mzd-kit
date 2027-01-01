// SPDX-License-Identifier: GPL-3.0-or-later
//! Backend 2: `mzd-vm`'s pure API-level mock (`SimServerHandle`).

use super::client_helpers::{drain_connect_burst, wait_for_ack};
use super::{unique_run_dir, CarStimulus, ConformanceBackend};
use mzd_protocol::{
    endpoint_path, AckStatus, BodyLightingWipersEvent, CarKey, HalClient, HalCommand,
    HudStatusEvent, IgnitionState, KeylessDriverEvent, MzdInputEvent, ParkingSensorsEvent,
    PowertrainTelemetry, ReverseSource, RotaryId, SafetyAdasEvent, SimInject,
    VehicleCapabilitiesEvent, VehicleClockEvent, VehicleDynamicsEvent, VehicleGear,
    VehicleWarningsEvent, BODY_VALID_DOORS, BODY_VALID_LIGHTS_WIPERS, BODY_VALID_STOP_HAZARD,
    DOOR_AJAR_PASSENGER, DYNAMICS_VALID_BRAKE_PRESSURE, DYNAMICS_VALID_LAT_ACCEL,
    DYNAMICS_VALID_LONG_ACCEL, DYNAMICS_VALID_YAW, EXT_LAMP_HIGH_BEAM, EXT_LAMP_STOP,
    HAL_SOCK_FILE, HUD_OWNER_NONE, HUD_TYPE_COLOR_COMBINER, HUD_VALID_ACTIVE, HUD_VALID_EQUIPPED,
    HUD_VALID_OWNER, HUD_VALID_TSR, HUD_VALID_TYPE, KEYLESS_VALID_START_KEY, KEYLESS_VALID_STATUS,
    KEY_FLAG_GREEN, OCCUPANT_BUCKLE_DRIVER, PARKING_STATUS_ACTIVE, PARKING_STATUS_DISP_REQ,
    PARKING_VALID_SONAR_0114, PARKING_VALID_VIEW_0102, SAFETY_VALID_BSM, SAFETY_VALID_RCM,
    SAFETY_VALID_TPMS, VEHICLE_CLOCK_FLAG_HAS_GRT, VEHICLE_CLOCK_FLAG_HAS_IG_TIMER,
    VEHICLE_CLOCK_FLAG_HAS_POWER_MODE, VEH_CAP_BLK_BF07, VEH_CAP_BLK_BF10, VEH_CAP_BLK_C103,
    VEH_CAP_BLK_C104, VEH_CAP_BLK_HEC_0134, VEH_CAP_BLK_WIPER_0101, VEH_CAP_FEAT_AUTO_LIGHT_OFF,
    VEH_CAP_FEAT_BOSE, VEH_CAP_FEAT_BSM, VEH_CAP_FEAT_HUD_ACTIVE, VEH_CAP_FEAT_IELOOP,
    VEH_CAP_FEAT_LHD, WARN_BMS, WARN_EPB_MALFUNCTION, WARN_LOW_FUEL, WARN_MIL, WARN_OVER_REV,
    WARN_SRC_0102, WARN_SRC_0106, WARN_SRC_0143, WARN_SRC_0157, WARN_SRC_0158, WARN_TPMS,
};
use mzd_protocol::{DiscKind, SimDisc};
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
            .expect("start mzd-vm API mock");

        let mut injector =
            HalClient::connect(&endpoint_path(&run_dir, HAL_SOCK_FILE)).expect("connect injector");
        injector.set_nonblocking(true).expect("nb");
        // Drain connect burst on injector client cleanly.
        let _ = drain_connect_burst(&mut injector);

        Self {
            run_dir,
            _handle: handle,
            clock_offset,
            injector,
            inj_id: 50_000,
        }
    }

    fn send_inject(&mut self, inj: SimInject) {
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

    fn stimulate_extended_tier1(&mut self, stim: CarStimulus) {
        match stim {
            CarStimulus::KeylessStartGreen { driver_id } => {
                self.send_inject(SimInject::KeylessAndDriver(KeylessDriverEvent {
                    valid_mask: KEYLESS_VALID_STATUS | KEYLESS_VALID_START_KEY,
                    engine_start_key: u16::from(driver_id),
                    key_flags: KEY_FLAG_GREEN,
                    ..KeylessDriverEvent::default()
                }));
            }
            CarStimulus::BodyPassengerDoorHighBeamStop => {
                self.send_inject(SimInject::BodyLightingWipers(BodyLightingWipersEvent {
                    valid_mask: BODY_VALID_DOORS
                        | BODY_VALID_LIGHTS_WIPERS
                        | BODY_VALID_STOP_HAZARD,
                    doors_ajar_mask: DOOR_AJAR_PASSENGER,
                    exterior_lamp_mask: EXT_LAMP_HIGH_BEAM | EXT_LAMP_STOP,
                    headlight_mode: 3,
                    ..BodyLightingWipersEvent::default()
                }));
            }
            CarStimulus::SafetyBuckledBsmLeftTpms => {
                self.send_inject(SimInject::SafetyAndAdas(SafetyAdasEvent {
                    valid_mask: SAFETY_VALID_RCM | SAFETY_VALID_BSM | SAFETY_VALID_TPMS,
                    occupant_flags: OCCUPANT_BUCKLE_DRIVER,
                    pad_ind: 2,
                    ocs_status: 1,
                    bsm_warn_left: 1,
                    bsm_status: 2,
                    rcta_status: 1,
                    tpms_lamp: 1,
                    tpms_display: 1,
                    ..SafetyAdasEvent::default()
                }));
            }
            CarStimulus::VehicleClock {
                global_real_time_ds,
                ig_on_timer_s,
                power_mode_raw,
            } => {
                self.send_inject(SimInject::VehicleClock(VehicleClockEvent {
                    observed_mono_ms: 0,
                    global_real_time_ds,
                    ig_on_timer_s,
                    flags: VEHICLE_CLOCK_FLAG_HAS_GRT
                        | VEHICLE_CLOCK_FLAG_HAS_IG_TIMER
                        | VEHICLE_CLOCK_FLAG_HAS_POWER_MODE,
                    power_mode_raw,
                }));
            }
            _ => unreachable!("non-tier1 stimulus routed to stimulate_extended_tier1"),
        }
    }

    fn stimulate_extended_tier2(&mut self, stim: CarStimulus) {
        match stim {
            CarStimulus::VehicleCapabilitiesTrim => {
                self.send_inject(SimInject::VehicleCapabilities(VehicleCapabilitiesEvent {
                    observed_blocks_mask: VEH_CAP_BLK_BF07
                        | VEH_CAP_BLK_BF10
                        | VEH_CAP_BLK_C103
                        | VEH_CAP_BLK_C104
                        | VEH_CAP_BLK_HEC_0134
                        | VEH_CAP_BLK_WIPER_0101,
                    feature_flags: VEH_CAP_FEAT_BOSE
                        | VEH_CAP_FEAT_BSM
                        | VEH_CAP_FEAT_IELOOP
                        | VEH_CAP_FEAT_HUD_ACTIVE
                        | VEH_CAP_FEAT_AUTO_LIGHT_OFF
                        | VEH_CAP_FEAT_LHD,
                    vehicle_type: 0x0036,
                    tire_circumference_mm: 1981,
                    brand: 0x07,
                    body_style: 0x13,
                    fuel_capability: 0,
                    gearbox_type: 0x02,
                    amp_type: 2,
                    bsm_type: 2,
                    regen_type: 2,
                    ..VehicleCapabilitiesEvent::default()
                }));
            }
            CarStimulus::ParkingSensorsZoneAlert => {
                self.send_inject(SimInject::ParkingSensors(ParkingSensorsEvent {
                    valid_mask: PARKING_VALID_SONAR_0114 | PARKING_VALID_VIEW_0102,
                    status_flags: PARKING_STATUS_ACTIVE | PARKING_STATUS_DISP_REQ,
                    sys_variation: 2,
                    zones: [1, 2, 3, 4, 5, 6],
                    camera_view_status: 5,
                    view_system_status: 4,
                }));
            }
            CarStimulus::VehicleDynamicsTurnAndBrake => {
                self.send_inject(SimInject::VehicleDynamics(VehicleDynamicsEvent {
                    valid_mask: DYNAMICS_VALID_YAW
                        | DYNAMICS_VALID_LONG_ACCEL
                        | DYNAMICS_VALID_BRAKE_PRESSURE
                        | DYNAMICS_VALID_LAT_ACCEL,
                    yaw_rate_sum_raw: 10_152,
                    long_accel_raw: 3955,
                    brake_pressure_raw: 152,
                    lat_accel_raw: 3918,
                    yaw_rate_deg_s_x10: -6,
                    lat_accel_cm_s2: -82,
                    long_accel_cm_s2: -45,
                    brake_pressure_kpa: -19,
                    yaw_sample_count: 5,
                    long_accel_qf: 3,
                    brake_pressure_qf: 3,
                    lat_accel_qf: 3,
                }));
            }
            CarStimulus::HudStatusAndTsr => {
                self.send_inject(SimInject::HudStatus(HudStatusEvent {
                    valid_mask: HUD_VALID_EQUIPPED
                        | HUD_VALID_ACTIVE
                        | HUD_VALID_TYPE
                        | HUD_VALID_TSR
                        | HUD_VALID_OWNER,
                    equipped: 1,
                    active: 1,
                    hud_type: HUD_TYPE_COLOR_COMBINER,
                    owner: HUD_OWNER_NONE,
                    tsr_mode: 2,
                    tsr_status: 1,
                }));
            }
            CarStimulus::VehicleWarningsMultiSource => {
                self.send_inject(SimInject::VehicleWarnings(VehicleWarningsEvent {
                    valid_mask: WARN_SRC_0157
                        | WARN_SRC_0106
                        | WARN_SRC_0143
                        | WARN_SRC_0102
                        | WARN_SRC_0158,
                    warning_bits_lo: WARN_MIL
                        | WARN_BMS
                        | WARN_LOW_FUEL
                        | WARN_TPMS
                        | WARN_EPB_MALFUNCTION
                        | WARN_OVER_REV,
                    coolant_warn_raw: 3,
                    tpms_state_raw: 2,
                    epb_disp_raw: 1,
                }));
            }
            _ => unreachable!("non-tier2 stimulus routed to stimulate_extended_tier2"),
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
            CarStimulus::DiscReady => {
                self.send_inject(SimInject::Disc(SimDisc::Insert(DiscKind::Audio)));
                self.advance_ms(2_000);
            }
            CarStimulus::DiscPlays => self.advance_ms(1_000),
            CarStimulus::DiscEjected => self.send_inject(SimInject::Disc(SimDisc::Eject)),
            // The tuner of the simulator finds it by itself.
            CarStimulus::Hd2Plays => self.advance_ms(5_000),
            CarStimulus::AmplifierReady => {}
            CarStimulus::StationsListed => self.advance_ms(6_000),
            CarStimulus::AuxPlug(connected) => self.send_inject(SimInject::Aux { connected }),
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
            CarStimulus::PowertrainThrottle { .. }
            | CarStimulus::PowertrainCoolantBaro { .. }
            | CarStimulus::PowertrainOdometerAmbient { .. }
            | CarStimulus::PowertrainCanBatteryMv(_)
            | CarStimulus::PowertrainFuelLevel(_)
            | CarStimulus::PowertrainEpas { .. } => self.stimulate_powertrain(stim),
            CarStimulus::KeylessStartGreen { .. }
            | CarStimulus::BodyPassengerDoorHighBeamStop
            | CarStimulus::SafetyBuckledBsmLeftTpms
            | CarStimulus::VehicleClock { .. } => self.stimulate_extended_tier1(stim),
            CarStimulus::VehicleCapabilitiesTrim
            | CarStimulus::ParkingSensorsZoneAlert
            | CarStimulus::VehicleDynamicsTurnAndBrake
            | CarStimulus::HudStatusAndTsr
            | CarStimulus::VehicleWarningsMultiSource => self.stimulate_extended_tier2(stim),
        }
    }

    fn advance_ms(&mut self, delta_ms: u64) {
        self.clock_offset.fetch_add(delta_ms, Ordering::AcqRel);
        // Wait briefly for the 5 ms mock loop to process one tick against the new clock offset.
        thread::sleep(Duration::from_millis(20));
    }
}
