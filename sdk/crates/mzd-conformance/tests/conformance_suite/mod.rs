// SPDX-License-Identifier: GPL-3.0-or-later
//! Shared harness types and backend trait for the `/run/mzd/*` Contract Conformance Suite.

pub mod backend_mzdd;
pub mod backend_vm;
pub mod client_helpers;
pub mod scenarios_core;
pub mod scenarios_display_power;
pub mod scenarios_hw_quirks;
pub mod scenarios_media;
pub mod scenarios_telemetry;
pub mod scenarios_usb_boot;

use mzd_protocol::{CarKey, GnssFixObservation, TimeObservation, UsbBundleInfo};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

static TMP_SEQ: AtomicU64 = AtomicU64::new(0);

pub fn unique_run_dir() -> PathBuf {
    let n = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let dir = PathBuf::from(format!("/tmp/mzdc-{}-{n}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).expect("mkdir conformance run_dir");
    dir
}

/// Abstract car-level stimulus translated by each backend driver into either real Mazda3 VIP/GPIO
/// hardware signals (`mzdd-core`) or normalized API-level `CmdSimInject` calls (`mzd-vm`).
#[derive(Debug, Clone)]
pub enum CarStimulus {
    VolumeKnob(i16),
    SwcVolUpTap,
    SwcVolDownTap,
    SwcMuteTap,
    CommanderRotary(i16),
    ButtonTap(CarKey),
    Reverse(bool),
    AccOffGenuine,
    AccOn,
    AmpProfile {
        bose_amp: bool,
    },
    Illumination {
        night_mode: bool,
        dimmer_level: u8,
    },
    WheelSpeed(u16),
    TimeObservation(TimeObservation),
    GnssFix(GnssFixObservation),
    UsbBundle(UsbBundleInfo),
    PowertrainThrottle {
        pcm_speed_kph_x100: u16,
        rpm: u16,
        accel_pedal_raw: u16,
    },
    PowertrainCoolantBaro {
        coolant_temp_c: i16,
        baro_kpa: u16,
    },
    PowertrainOdometerAmbient {
        odometer_km: u32,
        ambient_temp_c: i16,
    },
    PowertrainCanBatteryMv(u16),
    PowertrainFuelLevel(u8),
    PowertrainEpas {
        steering_deg_x10: Option<i16>,
        assist_power: u8,
        steering_torque: i8,
    },
    KeylessStartGreen {
        driver_id: u8,
    },
    BodyPassengerDoorHighBeamStop,
    SafetyBuckledBsmLeftTpms,
    VehicleClock {
        global_real_time_ds: u32,
        ig_on_timer_s: u16,
        power_mode_raw: u8,
    },
    VehicleCapabilitiesTrim,
    ParkingSensorsZoneAlert,
    VehicleDynamicsTurnAndBrake,
    HudStatusAndTsr,
    VehicleWarningsMultiSource,
    /// An audio CD has been read and waits.
    DiscReady,
    /// The drive follows a `Play`.
    DiscPlays,
    DiscEjected,
    /// The tuner has found HD2 of a station that also has HD1 and HD3.
    Hd2Plays,
    /// The amplifier and the tuner are awake.
    AmplifierReady,
    /// The tuner has listed the strongest stations, among them 89.9 `MZD-FM` and 101.1 `FAR FM`.
    StationsListed,
    /// Something is plugged into the AUX jack, or nothing any more.
    AuxPlug(bool),
}

pub trait ConformanceBackend {
    fn simulates_tuner(&self) -> bool;
    fn name(&self) -> &'static str;
    fn run_dir(&self) -> &Path;
    fn stimulate(&mut self, stim: CarStimulus);
    fn advance_ms(&mut self, delta_ms: u64);
}
