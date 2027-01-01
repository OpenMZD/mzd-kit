// SPDX-License-Identifier: GPL-3.0-or-later
//! Public configuration, event, and step-output types for [`super::MzdCoreEngine`].

use crate::audio::AudioHwTarget;
use crate::bus::HwBusCommand;
use crate::power::PowerConfig;
use crate::tuner::OemBusTxPolicy;
use mzd_protocol::{
    AckStatus, BluetoothDevice, CarKey, GuestStorageBacking, HalAck, HalEvent, InputKind,
    InputPhase, MzdInputEvent, RotaryId, UsbBundleInfo, UsbUpdateMode, VehicleRegion,
};
use std::path::PathBuf;

/// Default Bluetooth adapter alias when no CLI/env/file/OS name override is configured.
pub const DEFAULT_BT_ADAPTER_NAME: &str = "Mazda Connect";

/// Active rendering mode for `mzdd`'s DRM-master failover / hosted prompt ownership.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum DrmFailoverMode {
    #[default]
    Off,
    ReverseCamera,
    CrashLoopBanner {
        crashes: u8,
    },
    /// Layer 1 holds DRM master to host `/bin/mzd-boot usb-prompt --stdin-keys --no-hw-io`.
    /// Note: `DrmFailoverController` stays dormant (`MODE_OFF`) while `BootPromptHost` owns DRM.
    BootPrompt,
}

/// Completion outcome reported by `BootPromptHost` when `/bin/mzd-boot usb-prompt` exits.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BootPromptOutcome {
    Dismissed,
    TryLive,
    InstallFastBoot,
    Preempted,
    Error,
}

/// Verified USB OS update / try-live execution request emitted by [`super::MzdCoreEngine`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UsbUpdateRequest {
    pub mode: UsbUpdateMode,
    pub bundle: UsbBundleInfo,
}

/// Exclusive OS/boot lifecycle handoff requested by [`super::MzdCoreEngine`] for the host supervisor.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LifecycleRequest {
    BootMenu,
    RebootStock,
    Uninstall,
    UsbUpdate(UsbUpdateRequest),
}

impl LifecycleRequest {
    #[inline]
    const fn priority(&self) -> u8 {
        match self {
            Self::BootMenu => 4,
            Self::RebootStock => 3,
            Self::Uninstall => 2,
            Self::UsbUpdate(_) => 1,
        }
    }

    /// Merge `src` into `dst`, preserving strict lifecycle precedence
    /// (`BootMenu > RebootStock > Uninstall > UsbUpdate`, with latest `UsbUpdate` winning ties).
    pub fn merge_into(dst: &mut Option<Self>, src: Option<Self>) {
        let Some(incoming) = src else {
            return;
        };
        let replace = match dst {
            None => true,
            Some(existing) => {
                incoming.priority() > existing.priority()
                    || (incoming.priority() == existing.priority()
                        && matches!(incoming, Self::UsbUpdate(_)))
            }
        };
        if replace {
            *dst = Some(incoming);
        }
    }
}

/// Durability / persistence side effects requested by a single engine step.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct StepPersistence {
    pub hw_prefs: bool,
    pub guest_storage_sync: bool,
}

impl StepPersistence {
    #[inline]
    pub const fn any(&self) -> bool {
        self.hw_prefs || self.guest_storage_sync
    }
}

/// Asynchronous Bluetooth controller command emitted by [`super::MzdCoreEngine`] for the host BlueZ
/// D-Bus worker (ignored in pure in-memory / simulator harnesses without a live BT backend).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BtHwCommand {
    StartPairing { timeout_s: u16 },
    CancelPairing,
    RespondSsp { address: String, accepted: bool },
    Connect { address: String },
    Disconnect { address: String },
    Forget { address: String },
    ClearAll,
}

/// Authoritative Bluetooth adapter/device state update pushed from the host BlueZ D-Bus worker
/// into [`super::MzdCoreEngine::on_bt_backend_update`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BtBackendUpdate {
    AdapterName(String),
    AdapterState {
        discoverable: bool,
        pairable: bool,
    },
    Devices(Vec<BluetoothDevice>),
    DeviceConnected {
        address: String,
        connected: bool,
    },
    /// BlueZ `Agent1` authorized a pairing/service request (including same-phone re-pairing for an
    /// already-known MAC via `JustWorksRepairing`).
    DeviceAuthorized {
        address: String,
        name: String,
    },
    SspRequested {
        address: String,
        name: String,
        passkey: u32,
    },
    SspCancelled,
    Fault(Option<String>),
    /// Authoritative BlueZ D-Bus readiness transition emitted by the host Bluetooth worker:
    /// `true` strictly AFTER `bluetoothd` is online, initial `GetManagedObjects` succeeded,
    /// and the initial `Devices`/`AdapterState` snapshot has been delivered; `false` before
    /// bootstrap completes or whenever BlueZ/adapter/D-Bus disconnects.
    Ready(bool),
}

/// Hardware source of the first VIP Commander event observed since `mzdd` boot.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FirstCommanderKind {
    /// Center-console Commander rotary dial (`0x0086` CW / `0x0087` CCW).
    Rotary { delta: i16 },
    /// Center-console Commander cluster key (`CommanderPush`/`Up`/`Down`/`Left`/`Right`,
    /// `Nav`, `Home`, `Music`, `Back`, `Favorites`).
    Button { key: CarKey, pressed: bool },
}

/// One-shot diagnostic latch recording the first VIP Commander rotary or button event observed
/// since `mzdd` boot, capturing exact `/run/mzd/input.sock` readiness and display stealth/blank
/// state at arrival time (zero heap allocations on all subsequent frames).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FirstCommanderRx {
    pub mono_ms: u64,
    pub kind: FirstCommanderKind,
    pub input_client_connected: bool,
    pub stealth_dark: bool,
    pub screen_off: bool,
}

impl FirstCommanderRx {
    pub fn format_summary(&self) -> String {
        match self.kind {
            FirstCommanderKind::Rotary { delta } => format!(
                "first_commander_rx type=rotary delta={delta:+} input_connected={} stealth_dark={} screen_off={}",
                self.input_client_connected, self.stealth_dark, self.screen_off
            ),
            FirstCommanderKind::Button { key, pressed } => format!(
                "first_commander_rx type=button key={key:?} pressed={pressed} input_connected={} stealth_dark={} screen_off={}",
                self.input_client_connected, self.stealth_dark, self.screen_off
            ),
        }
    }
}

#[inline]
pub(super) fn classify_commander_input(ev: &MzdInputEvent) -> Option<FirstCommanderKind> {
    match InputKind::try_from(ev.kind) {
        Ok(InputKind::Rotary) if ev.code == RotaryId::Commander as u8 => {
            Some(FirstCommanderKind::Rotary { delta: ev.x })
        }
        Ok(InputKind::Button) => {
            let key = CarKey::try_from(ev.code).ok()?;
            let is_commander_key = matches!(
                key,
                CarKey::CommanderPush
                    | CarKey::CommanderUp
                    | CarKey::CommanderDown
                    | CarKey::CommanderLeft
                    | CarKey::CommanderRight
                    | CarKey::Nav
                    | CarKey::Home
                    | CarKey::Music
                    | CarKey::Back
                    | CarKey::Favorites
            );
            is_commander_key.then_some(FirstCommanderKind::Button {
                key,
                pressed: ev.phase == InputPhase::Down as u8,
            })
        }
        _ => None,
    }
}

/// Side effects requested by [`super::MzdCoreEngine`] for the host server & Linux I/O workers.
#[must_use = "EngineStepOutput carries bus_tx, hal_events, and lifecycle requests that must be dispatched"]
#[derive(Debug, Default)]
pub struct EngineStepOutput {
    /// True whenever runtime capabilities (`verified_bcm_mask`, `vehicle_settings`, `hud_support`,
    /// `hud_live_tx`) changed and `MzdRuntimeServer` must broadcast a fresh `HalFrame::Hello` to
    /// all connected clients BEFORE draining `hal_events`.
    pub broadcast_hello: bool,
    /// A state.shm flag changed without a corresponding HAL event (e.g. AUX removal).
    pub state_changed: bool,
    pub hal_events: Vec<HalEvent>,
    /// Unicast events sent strictly to the requesting client BEFORE `Ack` (e.g. `EvtFlightRecorder`).
    pub unicast_events: Vec<HalEvent>,
    pub input_events: Vec<MzdInputEvent>,
    pub bus_tx: Vec<HwBusCommand>,
    pub bt_commands: Vec<BtHwCommand>,
    pub audio_hw: Option<AudioHwTarget>,
    pub desired_pwm: Option<u16>,
    pub lvds_wake_requested: bool,
    pub persistence: StepPersistence,
    pub healthy_file_state: Option<bool>,
    pub radio_coex_wifi_priority: Option<bool>,
    /// Queued local AP (`wlan0`) STA eviction targets (`[0,0,0,0]` = all non-service STAs,
    /// `192.168.100.100..=200` = targeted AP client IPv4).
    pub wifi_sta_evicts: Vec<[u8; 4]>,
    pub evict_guest_pid: Option<libc::pid_t>,
    pub lifecycle_request: Option<LifecycleRequest>,
    /// 1-byte ASCII Commander tokens (`+`/`-`/`u`/`d`/`l`/`r`/`p`/`o`/`b`) forwarded to
    /// `mzd-boot usb-prompt --stdin-keys` while `DrmFailoverMode::BootPrompt` is active.
    pub boot_prompt_keys: Vec<u8>,
    pub drm_failover_changed: Option<bool>,
    pub drm_failover_mode: Option<DrmFailoverMode>,
    /// One-shot latch emitted strictly on the first VIP Commander rotary/button RX since boot.
    pub first_commander_rx: Option<FirstCommanderRx>,
    /// Concise edge-triggered power/crank diagnostic lines mirrored to `mzdd` stderr (`mzdd.log`).
    pub power_logs: Vec<String>,
}

impl EngineStepOutput {
    /// True when this step produced IPC, SHM, or persistence outputs that must be dispatched by
    /// `MzdRuntimeServer::dispatch_outputs_at()`.
    pub fn has_ipc_outputs(&self) -> bool {
        self.state_changed
            || self.broadcast_hello
            || !self.hal_events.is_empty()
            || !self.input_events.is_empty()
            || self.drm_failover_changed.is_some()
            || self.drm_failover_mode.is_some()
            || self.healthy_file_state.is_some()
            || self.persistence.any()
    }
}

/// Static hardware equipment overrides declared at engine startup.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EngineHardwareCaps {
    pub has_backup_camera: bool,
    pub has_hud: bool,
    /// Opt-in bench/testing override (`MZD_HUD_LIVE_TX=1`) preventing passive non-HUD `0x0124`
    /// frames from demoting `oem.policy.hud_live_tx`. Strictly `false` by default in production.
    pub hud_live_tx_forced: bool,
}

impl Default for EngineHardwareCaps {
    fn default() -> Self {
        Self {
            has_backup_camera: true,
            has_hud: false,
            hud_live_tx_forced: false,
        }
    }
}

/// Boot-mode & Two-Stage flash/reboot lifecycle capabilities discovered at daemon startup.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct BootLifecycleConfig {
    /// Set `true` when any valid Stock reboot path exists (`live_usb`, Path A `mmcblk0p3`, or
    /// verified Split-TOOB `stock_backup`). `HalCommand::RebootStock` fails closed with
    /// `AckStatus::Unsupported` when neither `can_reboot_stock`, `stock_backup_verified`, nor
    /// `live_usb` is true.
    pub can_reboot_stock: bool,
    /// Set `true` when `/proc/cmdline` contains exact `mzd_boot.live_usb=1` (Live-USB `Try` mode).
    /// Publishes `MzdFlags::LIVE_USB` (`1 << 21`) and suppresses USB bundle detection/prompts.
    pub live_usb: bool,
    /// When `Some(installed)`, explicitly reflects whether Two-Stage `/dev/mmcblk0p4` OS metadata
    /// is present on this hardware so `CmdUninstall` and `CmdUsbUpdate(Install)` fail closed with
    /// `AckStatus::Unsupported` instead of returning `AckStatus::Ok` on non-Two-Stage boots.
    /// `None` defers to `stock_backup_verified` (simulator and unit-test default).
    pub two_stage_installed: Option<bool>,
    /// Set `true` when `/run/mzd-boot/menu-ran` exists at startup so `mzdd` never double-runs
    /// `mzd-boot menu`.
    pub boot_menu_already_ran: bool,
}

/// Configuration for [`super::MzdCoreEngine`].
#[derive(Debug, Clone)]
pub struct EngineConfig {
    pub board_id: String,
    pub bt_adapter_name: String,
    pub bose_amp: bool,
    pub hw: EngineHardwareCaps,
    pub region: VehicleRegion,
    pub boot1_bytes: u64,
    pub allow_sim_inject: bool,
    /// Enable the normalized virtual CMU simulator profile (`mzd-vm`): instant `SimInject::Acc`
    /// quiesce, realistic parked US Mazda3 GT baseline snapshots, simulator loopback for
    /// maintenance/unit settings, and non-blocking utility/injector client DRM handling.
    /// Strictly `false` on real in-car hardware.
    pub virtual_cmu_profile: bool,
    pub guest_storage_path: String,
    pub guest_storage_backing: GuestStorageBacking,
    pub guest_storage_quota_bytes: u64,
    pub hw_prefs_path: Option<PathBuf>,
    pub power: PowerConfig,
    pub oem_policy: OemBusTxPolicy,
    pub stock_backup_verified: bool,
    pub boot: BootLifecycleConfig,
    /// Optional board-HAL single-source wire-hex formatter for outbound [`HwBusCommand`]s
    /// (e.g. `0187:a04d0201`), recorded in the flight recorder without leaking board wire bytes
    /// into board-neutral `mzdd-core`.
    pub bus_tx_wire_fmt: Option<fn(HwBusCommand) -> String>,
}

impl Default for EngineConfig {
    fn default() -> Self {
        Self {
            board_id: "mazda-gen1-cmu".to_string(),
            bt_adapter_name: DEFAULT_BT_ADAPTER_NAME.to_string(),
            bose_amp: true,
            hw: EngineHardwareCaps::default(),
            region: VehicleRegion::Unknown,
            boot1_bytes: 0,
            allow_sim_inject: false,
            virtual_cmu_profile: false,
            guest_storage_path: "/var/lib/mzd/guest/default".to_string(),
            guest_storage_backing: GuestStorageBacking::Memory,
            guest_storage_quota_bytes: 16 * 1024 * 1024,
            hw_prefs_path: None,
            power: PowerConfig::default(),
            oem_policy: OemBusTxPolicy::default(),
            stock_backup_verified: false,
            boot: BootLifecycleConfig::default(),
            bus_tx_wire_fmt: None,
        }
    }
}

pub(super) fn ok_ack(detail: &str, persisted: bool) -> HalAck {
    HalAck {
        status: AckStatus::Ok,
        detail: detail.to_string(),
        persisted,
    }
}

pub(super) fn err_ack(status: AckStatus, detail: &str) -> HalAck {
    HalAck {
        status,
        detail: detail.to_string(),
        persisted: false,
    }
}
