// SPDX-License-Identifier: GPL-3.0-or-later
//! Top-level `HalEvent`, `SimInject`, `HalCommand`, and `HalFrame` enums.

use super::*;
use crate::dmabuf::CameraSignalState;
use crate::input::MzdInputEvent;
use crate::layer1_ext::{BtPairingEndReason, DisplayPowerMode};
use std::collections::BTreeMap;

/// Capture preference at boot. Auto selects progressive only after a prior camera lock.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[repr(u8)]
pub enum CameraMode {
    #[default]
    Standard = 1,
    Progressive = 2,
    Auto = 3,
}

impl TryFrom<u8> for CameraMode {
    type Error = ProtocolError;
    fn try_from(raw: u8) -> Result<Self, Self::Error> {
        match raw {
            1 => Ok(Self::Standard),
            2 => Ok(Self::Progressive),
            3 => Ok(Self::Auto),
            _ => Err(ProtocolError::InvalidField("camera_mode")),
        }
    }
}

/// Only persistent mode permits a next-boot change.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum CameraModeAccess {
    Persistent = 1,
    Volatile = 2,
    Override = 3,
}

impl TryFrom<u8> for CameraModeAccess {
    type Error = ProtocolError;
    fn try_from(raw: u8) -> Result<Self, Self::Error> {
        match raw {
            1 => Ok(Self::Persistent),
            2 => Ok(Self::Volatile),
            3 => Ok(Self::Override),
            _ => Err(ProtocolError::InvalidField("camera_mode.access")),
        }
    }
}

/// Delivered only to Guests opting in through GUEST_CAP_CAMERA_MODE.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CameraModeStatus {
    pub boot: CameraMode,
    /// Negotiated path only. None means unavailable or simulated.
    pub actual: Option<CameraMode>,
    pub next: CameraMode,
    pub access: CameraModeAccess,
}

/// Low-rate events emitted by `mzdd` on `/run/mzd/hal.sock`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HalEvent {
    CameraMode(CameraModeStatus),
    Reverse {
        engaged: bool,
        source: ReverseSource,
    },
    Camera {
        signal: CameraSignalState,
        standard: VideoStandard,
        power_good: bool,
    },
    Audio {
        active_stream: AudioStream,
        latched_stream: AudioStream,
        volume: u8,
        media_volume: u8,
        nav_volume: u8,
        call_volume: u8,
        max_volume: u8,
        muted: bool,
        ducked: bool,
        mic_enabled: bool,
        bose_amp: bool,
        /// `true` when external vehicle audio hardware (TAU / speakers) is awake and confirmed
        /// online; `false` on a no-TAU bench or while powered down / pre-waking / quiescing.
        ///
        /// Legacy compatibility: when decoding `EvtAudio` from a pre-`0.4.9` v1 daemon that omits
        /// `AUDIO_FLAG_HAS_OUTPUT_READY` (bit 4 == 0), this field decodes unconditionally as
        /// `true`. Rust guests requiring Stealth Pre-Wake / Quiescing parity against older v1
        /// daemons should combine `display_power_mode.is_awake() && audio_output_ready` or read
        /// `MzdStateShm::is_audio_output_ready()` (matching C11 `mzd_evt_audio_output_ready()`).
        audio_output_ready: bool,
        eq: BTreeMap<AudioEqParam, i8>,
    },
    Display {
        backlight_pct: u8,
        scrim_alpha: u8,
        night_mode: bool,
        screen_off: bool,
        drm_failover: bool,
        reverse_override: bool,
        last_wake: Option<String>,
    },
    Power {
        acc_on: bool,
        ignition: IgnitionState,
        battery_mv: Option<u16>,
        prewake_active: bool,
        stealth_dark: bool,
        quiescing: bool,
        power_hold_active: bool,
        battery_fresh: bool,
        power_phase: PowerPhase,
        display_power_mode: DisplayPowerMode,
    },
    DoorUnlockWake,
    ShutdownRequested {
        reason: ShutdownReason,
        deadline_ms: u32,
    },
    WatchdogHeartbeat {
        seq: u32,
        uptime_ms: u64,
    },
    Vehicle {
        speed_kph_x10: u16,
        gear: VehicleGear,
        parking_brake: bool,
        steering_deg_x10: i16,
        night_mode: bool,
        dimmer_level: u8,
    },
    TunerState {
        state: TunerState,
        freq_khz: u32,
    },
    Tuner {
        band: RadioBand,
        freq_khz: u32,
        station: Option<String>,
        radio_text: Option<String>,
        pty: Option<String>,
        stereo: bool,
        signal: u8,
        hd_subchannel: Option<u8>,
    },
    Bluetooth {
        adapter_name: String,
        discoverable: bool,
        remaining_s: u16,
        pairable: bool,
        /// `true` strictly once `bluetoothd` is online, initial `GetManagedObjects` succeeded,
        /// and `fault.is_none()`. Allows Layer-2 guests to reconcile persisted paired-phone lists
        /// deterministically without wall-clock grace heuristics.
        bt_ready: bool,
        devices: Vec<BluetoothDevice>,
        fault: Option<String>,
    },
    BtSspRequest {
        address: String,
        name: String,
        passkey: u32,
    },
    BtSspCleared,
    BtDeviceBonded {
        mac: String,
        name: String,
        connected: bool,
        repaired: bool,
    },
    BtPairingEnded {
        reason: BtPairingEndReason,
    },
    VehicleSetting {
        key_id: VehicleSettingKey,
        key: String,
        value: VehicleSettingValue,
    },
    Lifecycle {
        storage: GuestStorageBacking,
        can_reboot_stock: bool,
        can_uninstall: bool,
        usb_update_ready: bool,
        first_boot_notice: bool,
        interlock_block: InterlockBlock,
    },
    VolumeUi(VolumeUiEvent),
    YieldDrmMaster {
        reason: DrmYieldReason,
        deadline_ms: u16,
    },
    FlightRecorder {
        chunk_index: u16,
        total_chunks: u16,
        total_entries: u32,
        dropped_entries: u32,
        text: String,
    },
    TimeObservation(TimeObservation),
    UsbBundleReady(UsbBundleInfo),
    Powertrain(PowertrainTelemetry),
    GnssFix(GnssFixObservation),
    VehicleCapabilities(VehicleCapabilitiesEvent),
    KeylessAndDriver(KeylessDriverEvent),
    BodyLightingWipers(BodyLightingWipersEvent),
    SafetyAndAdas(SafetyAdasEvent),
    ParkingSensors(ParkingSensorsEvent),
    VehicleDynamics(VehicleDynamicsEvent),
    EnergyEconomy(EnergyEconomyEvent),
    HudStatus(HudStatusEvent),
    Maintenance(MaintenanceEvent),
    VehicleWarnings(VehicleWarningsEvent),
    VehicleClock(VehicleClockEvent),
}

impl HalEvent {
    /// Returns `true` for additive extended telemetry events (`EvtVehicleCapabilities` `0x0018`,
    /// `EvtKeylessAndDriver` `0x0019`, `EvtBodyLightingWipers` `0x001A`, `EvtSafetyAndAdas`
    /// `0x001B`, `EvtParkingSensors` `0x001C`, `EvtVehicleDynamics` `0x001D`, `EvtEnergyEconomy`
    /// `0x001E`, `EvtHudStatus` `0x0020`, `EvtMaintenance` `0x0021`, `EvtVehicleWarnings`
    /// `0x0022`, `EvtVehicleClock` `0x0025`) that MUST ONLY be delivered to clients that opted in
    /// via `CmdGuestReady { caps }` with [`GUEST_CAP_EXTENDED_TELEMETRY`] set.
    #[inline]
    pub const fn requires_extended_telemetry(&self) -> bool {
        matches!(
            self,
            Self::VehicleCapabilities(_)
                | Self::KeylessAndDriver(_)
                | Self::BodyLightingWipers(_)
                | Self::SafetyAndAdas(_)
                | Self::ParkingSensors(_)
                | Self::VehicleDynamics(_)
                | Self::EnergyEconomy(_)
                | Self::HudStatus(_)
                | Self::Maintenance(_)
                | Self::VehicleWarnings(_)
                | Self::VehicleClock(_)
        )
    }

    /// Required `CmdGuestReady { caps }` bitmask for delivering this event (`0` for base events).
    #[inline]
    pub const fn required_guest_cap(&self) -> u32 {
        if matches!(self, Self::CameraMode(_)) {
            GUEST_CAP_CAMERA_MODE
        } else if self.requires_extended_telemetry() {
            GUEST_CAP_EXTENDED_TELEMETRY
        } else if matches!(
            self,
            Self::BtDeviceBonded { .. } | Self::BtPairingEnded { .. }
        ) {
            GUEST_CAP_BT_PAIRING_EVENTS
        } else if matches!(self, Self::TunerState { .. }) {
            GUEST_CAP_TUNER_STATE
        } else {
            0
        }
    }
}

/// Simulator-only hardware injection event (`0x0F00`, honored ONLY by `mzd-vm`;
/// real in-car `mzdd` ALWAYS fails closed with [`AckStatus::Unsupported`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SimInject {
    Reverse {
        engaged: bool,
        source: ReverseSource,
    },
    Acc {
        on: bool,
        ignition: IgnitionState,
    },
    DoorUnlockWake,
    BatteryMv {
        mv: u16,
    },
    Vehicle {
        speed_kph_x10: u16,
        steering_deg_x10: i16,
        gear: VehicleGear,
        parking_brake: bool,
    },
    Illumination {
        night_mode: bool,
        dimmer_level: u8,
    },
    Input(MzdInputEvent),
    Tuner {
        band: RadioBand,
        freq_khz: u32,
        signal: u8,
        stereo: bool,
        station: Option<String>,
        radio_text: Option<String>,
    },
    AmpProfile {
        bose_amp: bool,
    },
    CameraSignal {
        signal: CameraSignalState,
        standard: VideoStandard,
        power_good: bool,
    },
    TimeObservation(TimeObservation),
    UsbBundle(UsbBundleInfo),
    Powertrain(PowertrainTelemetry),
    GnssFix(GnssFixObservation),
    EnergyEconomy(EnergyEconomyEvent),
    Maintenance(MaintenanceEvent),
    BtSsp {
        address: String,
        name: String,
        passkey: u32,
        clear: bool,
    },
    BtDevices(Vec<BluetoothDevice>),
    KeylessAndDriver(KeylessDriverEvent),
    BodyLightingWipers(BodyLightingWipersEvent),
    SafetyAndAdas(SafetyAdasEvent),
    VehicleClock(VehicleClockEvent),
    VehicleCapabilities(VehicleCapabilitiesEvent),
    ParkingSensors(ParkingSensorsEvent),
    VehicleDynamics(VehicleDynamicsEvent),
    HudStatus(HudStatusEvent),
    VehicleWarnings(VehicleWarningsEvent),
    AudioOutputReady {
        ready: bool,
    },
}

/// Low-rate commands sent by Guest UI / `mzdctl` to `mzdd` on `/run/mzd/hal.sock`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HalCommand {
    SetVolume {
        level: u8,
        /// `None` targets the active latched stream; `Some(s)` targets stream `s` directly.
        stream: Option<AudioStream>,
    },
    AdjustVolume {
        delta: i32,
    },
    SetMute {
        muted: bool,
    },
    SetAudioFocus {
        stream: AudioStream,
        active: bool,
    },
    SetVolumeHudHold {
        active: bool,
    },
    SetEq {
        param: AudioEqParam,
        value: i8,
    },
    SetBrightness {
        percent: u8,
    },
    SetBrightnessStep {
        step: i8,
    },
    SetNightMode {
        mode: NightModePolicy,
    },
    SetScreenOff {
        off: bool,
    },
    SetScreenOffTimeout {
        seconds: u16,
        wake_for_nav: Option<bool>,
    },
    ClaimDrmMaster,
    SetNightTrimStep {
        step: i8,
    },
    DrmYielded,
    /// Transient hardware LVDS backlight PWM multiplier (`0..=100%`) with optional perceptual gamma-2.0
    /// ramp (`0..=3000 ms`). Never mutates user Day/Night preferences or `HwPrefs`, and is
    /// unconditionally bypassed by FMVSS 111 Reverse (`0 ms`) and reset to `100%` on disconnect.
    SetBacklightScale {
        scale_pct: u8,
        ramp_ms: u16,
    },
    TuneRadio {
        band: RadioBand,
        freq_khz: u32,
    },
    /// Return from native tuning to CMU media. Await EvtTunerState::Released.
    ReleaseTuner,
    SeekRadio {
        up: bool,
    },
    SetHudNav {
        source: HudGuidanceSource,
        maneuver: String,
        distance_m: u32,
        road: Option<String>,
        speed_limit_kph: Option<u16>,
    },
    SetHudBrightness {
        percent: u8,
    },
    ClearHud {
        source: HudGuidanceSource,
    },
    SetVehicleSetting {
        key_id: VehicleSettingKey,
        key: String,
        value: VehicleSettingValue,
    },
    MaintenanceAction(MaintenanceAction),
    BtStartPairing,
    BtCancelPairing,
    BtRespondSsp {
        address: String,
        accepted: bool,
    },
    BtConnect {
        address: String,
    },
    BtDisconnect {
        address: String,
    },
    BtForget {
        address: String,
    },
    BtClearAll,
    SetRadioCoex {
        wifi_priority: bool,
    },
    /// Local AP (`wlan0`) STA eviction (`0x0158`): client IPv4 `192.168.100.100..=200`, or `0.0.0.0` for all non-service STAs.
    EvictWifiSta {
        ipv4: [u8; 4],
    },
    PowerHold {
        hold: bool,
    },
    GuestReady {
        caps: u32,
    },
    PowerdownReady,
    GuestHeartbeat {
        seq: u32,
    },
    SyncGuestStorage,
    RebootStock,
    Uninstall,
    UsbUpdate {
        mode: UsbUpdateMode,
    },
    DumpFlightRecorder,
    EnterBootMenu,
    /// Zero-side-effect utility ping (`0x016A`) identifying read-only CLI peers.
    Ping,
    CameraTestPattern {
        enabled: bool,
    },
    SetCameraMode {
        mode: CameraMode,
    },
    /// Simulator-only signal injection (`0x0F00`); real `mzdd` ALWAYS replies `Unsupported`.
    SimInject(SimInject),
}

/// Decoded binary frame exchanged over `/run/mzd/hal.sock`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HalFrame {
    Hello(Box<HalHello>),
    Event(HalEvent),
    Command {
        id: u32,
        want_ack: bool,
        cmd: HalCommand,
    },
    Ack {
        id: u32,
        ack: HalAck,
    },
}
