// SPDX-License-Identifier: GPL-3.0-or-later
//! HAL v1 wire header, flags, TLV tag constants, opcodes, and protocol errors.

use crate::tlv::TlvError;
use std::io;
use std::mem::{offset_of, size_of};

/// Magic + protocol version word: `'M' (0x4D) << 8 | 0x01`.
pub const MZD_HAL_MAGIC_VER: u16 = 0x4D01;
/// Fixed header size in bytes (`struct mzd_hal_hdr`).
pub const MZD_HAL_HDR_SIZE: usize = 16;

/// Guest capability flag (`CmdGuestReady::caps`): Guest explicitly opts in to owning Reverse
/// camera rendering itself (true zero-interference opt-out — Layer 1 does NOT send
/// `EvtYieldDrmMaster(Reverse)`, does NOT evict the Guest, and does NOT claim DRM failover even if
/// the Guest crashes or disconnects, while still exposing `REVERSE_ACTIVE` + `EvtReverse` and
/// holding power/backlight floors). Fail-safe default is `0` (`mzdd` takes DRM master on Reverse
/// and returns it on exit).
pub const GUEST_CAP_REVERSE_RENDER: u32 = 1 << 0;

/// Guest capability flag (`CmdGuestReady::caps`): Guest explicitly opts in to owning the USB OS
/// bundle prompt / update UI itself (`EvtUsbBundleReady` `0x0015` is delivered with ZERO DRM
/// interference — Layer 1 never emits `EvtYieldDrmMaster(BootPrompt)` and never spawns the hosted
/// `mzd-boot usb-prompt` overlay). Fail-safe default is `0` (`mzdd` cooperatively prompts when
/// parked and non-Reverse, without ever killing an uncooperative Guest).
pub const GUEST_CAP_BOOT_UI: u32 = 1 << 1;

/// Guest capability flag (`CmdGuestReady::caps`): Guest explicitly opts in to receiving additive
/// extended telemetry events (`EvtVehicleCapabilities` `0x0018`, `EvtKeylessAndDriver` `0x0019`,
/// `EvtBodyLightingWipers` `0x001A`, `EvtSafetyAndAdas` `0x001B`, `EvtParkingSensors` `0x001C`,
/// `EvtVehicleDynamics` `0x001D`, `EvtEnergyEconomy` `0x001E`, `EvtHudStatus` `0x0020`,
/// `EvtMaintenance` `0x0021`, `EvtVehicleWarnings` `0x0022`, `EvtVehicleClock` `0x0025`).
///
/// Backward-compatibility invariant: `mzdd` and `mzd-vm` MUST NEVER deliver extended telemetry
/// opcodes (`0x0018..=0x001E`, `0x0020`, `0x0021`, `0x0022`, `0x0025`) to clients that have not
/// declared `GUEST_CAP_EXTENDED_TELEMETRY`, guaranteeing zero unknown opcodes on older Guests.
pub const GUEST_CAP_EXTENDED_TELEMETRY: u32 = 1 << 2;

/// Guest capability flag (`CmdGuestReady::caps`): Guest opts in to authoritative Bluetooth pairing
/// edge events (`EvtBtDeviceBonded` `0x0023` and `EvtBtPairingEnded` `0x0024`), shielding earlier
/// `PROTOCOL_V1` Guests from unknown opcodes while keeping `EvtBluetooth` (`0x000C`) intact.
pub const GUEST_CAP_BT_PAIRING_EVENTS: u32 = 1 << 3;

/// Opt in per connection to tuner ownership replay and transitions (EvtTunerState).
pub const GUEST_CAP_TUNER_STATE: u32 = 1 << 4;

/// Guest capability flag (`CmdGuestReady::caps`): Guest wants the events of the car's CD drive
/// (`EvtDisc` `0x0030`, `EvtDiscNames` `0x0031`, `EvtDiscList` `0x0032`).
///
/// Like the extended telemetry, they are never sent to clients that did not ask for them.
pub const GUEST_CAP_DISC: u32 = 1 << 6;

/// Guest capability flag (`CmdGuestReady::caps`): Guest wants to know about HD Radio
/// (`EvtHdRadio` `0x0033`), which is never sent to clients that did not ask for it.
pub const GUEST_CAP_HD_RADIO: u32 = 1 << 7;

/// Guest capability flag (`CmdGuestReady::caps`): Guest wants to know what the tuner looks for and finds
/// (`EvtRadioSearch` `0x0034`), which is never sent to clients that did not ask for it.
pub const GUEST_CAP_RADIO_SEARCH: u32 = 1 << 8;

/// Bitmask flags for [`MzdHalHdr::flags`].
pub struct HalFlags;

impl HalFlags {
    pub const CMD: u16 = 1 << 0;
    pub const EVENT: u16 = 1 << 1;
    pub const ACK: u16 = 1 << 2;
    pub const WANT_ACK: u16 = 1 << 3;
    pub const PERSISTED: u16 = 1 << 4;
}

/// Netlink-style 4-byte-aligned TLV tags used inside `/run/mzd/hal.sock` payloads.
pub mod tlv_tags {
    pub const DETAIL_TEXT: u16 = 0x0001;
    pub const BOARD_ID: u16 = 0x0002;
    pub const GUEST_STORAGE_PATH: u16 = 0x0003;
    pub const AUDIO_EQ_DESC: u16 = 0x0004;
    pub const VEH_SETTING_DESC: u16 = 0x0005;
    pub const LAST_WAKE: u16 = 0x0006;
    pub const STATION_NAME: u16 = 0x0007;
    pub const RADIO_TEXT: u16 = 0x0008;
    pub const PTY_TEXT: u16 = 0x0009;
    pub const BT_ADAPTER_NAME: u16 = 0x000A;
    pub const BT_DEVICE: u16 = 0x000B;
    pub const BT_FAULT: u16 = 0x000C;
    pub const BT_ADDRESS: u16 = 0x000D;
    pub const BT_NAME: u16 = 0x000E;
    pub const SETTING_KEY: u16 = 0x000F;
    pub const HUD_MANEUVER: u16 = 0x0010;
    pub const HUD_ROAD: u16 = 0x0011;
    pub const EQ_ENTRY: u16 = 0x0012;
    pub const FLIGHT_LOG: u16 = 0x0013;
    pub const BUNDLE_NAME: u16 = 0x0014;
    pub const BUNDLE_BOARD: u16 = 0x0015;
    pub const BUNDLE_SHA256: u16 = 0x0016;
    pub const BUNDLE_PATH: u16 = 0x0017;
    pub const BUNDLE_VERSION: u16 = 0x0018;
    pub const NMEA_SENTENCE: u16 = 0x0019;
    pub const DISC_TITLE: u16 = 0x001A;
    pub const DISC_FOLDER: u16 = 0x001B;
    pub const DISC_TRACK: u16 = 0x001C;
    pub const DISC_ARTIST: u16 = 0x001D;
    pub const DISC_ENTRY: u16 = 0x001E;
    pub const HD_TITLE: u16 = 0x001F;
    pub const HD_ARTIST: u16 = 0x0020;
    pub const HD_ALBUM: u16 = 0x0021;
    /// `freq_khz:u32`, then the name of the station, if it is known.
    pub const RADIO_STATION: u16 = 0x0022;
}

/// Exact 16-byte binary frame header (`struct mzd_hal_hdr` in `sdk/include/mzd.h`).
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MzdHalHdr {
    pub magic_ver: u16,
    pub op: u16,
    pub flags: u16,
    pub status: u16,
    pub id: u32,
    pub payload_len: u32,
}

const _: () = {
    assert!(size_of::<MzdHalHdr>() == MZD_HAL_HDR_SIZE);
    assert!(offset_of!(MzdHalHdr, magic_ver) == 0);
    assert!(offset_of!(MzdHalHdr, op) == 2);
    assert!(offset_of!(MzdHalHdr, flags) == 4);
    assert!(offset_of!(MzdHalHdr, status) == 6);
    assert!(offset_of!(MzdHalHdr, id) == 8);
    assert!(offset_of!(MzdHalHdr, payload_len) == 12);
};

impl MzdHalHdr {
    #[inline]
    pub const fn new(op: u16, flags: u16, status: u16, id: u32, payload_len: u32) -> Self {
        Self {
            magic_ver: MZD_HAL_MAGIC_VER,
            op,
            flags,
            status,
            id,
            payload_len,
        }
    }

    #[inline]
    pub fn to_le_bytes(self) -> [u8; MZD_HAL_HDR_SIZE] {
        let mut out = [0u8; MZD_HAL_HDR_SIZE];
        out[0..2].copy_from_slice(&self.magic_ver.to_le_bytes());
        out[2..4].copy_from_slice(&self.op.to_le_bytes());
        out[4..6].copy_from_slice(&self.flags.to_le_bytes());
        out[6..8].copy_from_slice(&self.status.to_le_bytes());
        out[8..12].copy_from_slice(&self.id.to_le_bytes());
        out[12..16].copy_from_slice(&self.payload_len.to_le_bytes());
        out
    }

    #[inline]
    pub fn from_le_bytes(raw: &[u8; MZD_HAL_HDR_SIZE]) -> Self {
        Self {
            magic_ver: u16::from_le_bytes([raw[0], raw[1]]),
            op: u16::from_le_bytes([raw[2], raw[3]]),
            flags: u16::from_le_bytes([raw[4], raw[5]]),
            status: u16::from_le_bytes([raw[6], raw[7]]),
            id: u32::from_le_bytes([raw[8], raw[9], raw[10], raw[11]]),
            payload_len: u32::from_le_bytes([raw[12], raw[13], raw[14], raw[15]]),
        }
    }
}

/// Wire opcodes for `/run/mzd/hal.sock` (`MZD_OP_*` in `sdk/include/mzd.h`).
#[repr(u16)]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum HalOpcode {
    // Events (`mzdd` -> Guest)
    EvtHello = 0x0001,
    EvtReverse = 0x0002,
    EvtCamera = 0x0003,
    EvtAudio = 0x0004,
    EvtDisplay = 0x0005,
    EvtPower = 0x0006,
    EvtDoorUnlockWake = 0x0007,
    EvtShutdownRequested = 0x0008,
    EvtWatchdogHeartbeat = 0x0009,
    EvtVehicle = 0x000A,
    EvtTuner = 0x000B,
    EvtBluetooth = 0x000C,
    EvtBtSspRequest = 0x000D,
    EvtBtSspCleared = 0x000E,
    EvtVehicleSetting = 0x000F,
    EvtLifecycle = 0x0010,
    EvtVolumeUi = 0x0011,
    EvtYieldDrmMaster = 0x0012,
    EvtFlightRecorder = 0x0013,
    EvtTimeObservation = 0x0014,
    EvtUsbBundleReady = 0x0015,
    EvtPowertrain = 0x0016,
    EvtGnssFix = 0x0017,
    EvtVehicleCapabilities = 0x0018,
    EvtKeylessAndDriver = 0x0019,
    EvtBodyLightingWipers = 0x001A,
    EvtSafetyAndAdas = 0x001B,
    EvtParkingSensors = 0x001C,
    EvtVehicleDynamics = 0x001D,
    EvtEnergyEconomy = 0x001E,
    EvtHudStatus = 0x0020,
    EvtMaintenance = 0x0021,
    EvtVehicleWarnings = 0x0022,
    EvtBtDeviceBonded = 0x0023,
    EvtBtPairingEnded = 0x0024,
    EvtVehicleClock = 0x0025,
    EvtTunerState = 0x0026,
    EvtDisc = 0x0030,
    EvtDiscNames = 0x0031,
    EvtDiscList = 0x0032,
    EvtHdRadio = 0x0033,
    EvtRadioSearch = 0x0034,
    Ack = 0x00FF,

    // Commands (Guest -> `mzdd`)
    CmdSetVolume = 0x0100,
    CmdAdjustVolume = 0x0101,
    CmdSetMute = 0x0102,
    CmdSetAudioFocus = 0x0103,
    CmdSetVolumeHudHold = 0x0104,
    CmdSetEq = 0x0105,
    CmdSetMediaSource = 0x0106,
    CmdSetBrightness = 0x0110,
    CmdSetBrightnessStep = 0x0111,
    CmdSetNightMode = 0x0112,
    CmdSetScreenOff = 0x0113,
    CmdSetScreenOffTimeout = 0x0114,
    CmdClaimDrmMaster = 0x0115,
    CmdSetNightTrimStep = 0x0116,
    CmdDrmYielded = 0x0117,
    CmdSetBacklightScale = 0x0119,
    // 0x0118 reserved (retired CmdReversePresented in v0.4.0: CAP_REVERSE_RENDER=1 Guests are trusted)
    CmdTuneRadio = 0x0120,
    CmdSeekRadio = 0x0121,
    CmdReleaseTuner = 0x0122,
    CmdHdRadio = 0x0124,
    CmdRadioSearch = 0x0123,
    CmdSetHudNav = 0x0130,
    CmdSetHudBrightness = 0x0131,
    CmdClearHud = 0x0132,
    CmdSetVehicleSetting = 0x0140,
    CmdMaintenanceAction = 0x0142,
    CmdBtStartPairing = 0x0150,
    CmdBtCancelPairing = 0x0151,
    CmdBtRespondSsp = 0x0152,
    CmdBtConnect = 0x0153,
    CmdBtDisconnect = 0x0154,
    CmdBtForget = 0x0155,
    CmdBtClearAll = 0x0156,
    CmdSetRadioCoex = 0x0157,
    CmdEvictWifiSta = 0x0158,
    CmdPowerHold = 0x0160,
    CmdGuestReady = 0x0161,
    CmdPowerdownReady = 0x0162,
    CmdGuestHeartbeat = 0x0163,
    CmdSyncGuestStorage = 0x0164,
    CmdRebootStock = 0x0165,
    CmdUninstall = 0x0166,
    CmdUsbUpdate = 0x0167,
    CmdDumpFlightRecorder = 0x0168,
    CmdEnterBootMenu = 0x0169,
    CmdPing = 0x016A,
    CmdCameraTestPattern = 0x0170,
    CmdDisc = 0x0180,

    // Simulator-only injection (real `mzdd` ALWAYS returns `AckStatus::Unsupported`)
    CmdSimInject = 0x0F00,
}

impl TryFrom<u16> for HalOpcode {
    type Error = u16;
    fn try_from(v: u16) -> Result<Self, u16> {
        match v {
            0x0001 => Ok(Self::EvtHello),
            0x0002 => Ok(Self::EvtReverse),
            0x0003 => Ok(Self::EvtCamera),
            0x0004 => Ok(Self::EvtAudio),
            0x0005 => Ok(Self::EvtDisplay),
            0x0006 => Ok(Self::EvtPower),
            0x0007 => Ok(Self::EvtDoorUnlockWake),
            0x0008 => Ok(Self::EvtShutdownRequested),
            0x0009 => Ok(Self::EvtWatchdogHeartbeat),
            0x000A => Ok(Self::EvtVehicle),
            0x000B => Ok(Self::EvtTuner),
            0x000C => Ok(Self::EvtBluetooth),
            0x000D => Ok(Self::EvtBtSspRequest),
            0x000E => Ok(Self::EvtBtSspCleared),
            0x000F => Ok(Self::EvtVehicleSetting),
            0x0010 => Ok(Self::EvtLifecycle),
            0x0011 => Ok(Self::EvtVolumeUi),
            0x0012 => Ok(Self::EvtYieldDrmMaster),
            0x0013 => Ok(Self::EvtFlightRecorder),
            0x0014 => Ok(Self::EvtTimeObservation),
            0x0015 => Ok(Self::EvtUsbBundleReady),
            0x0016 => Ok(Self::EvtPowertrain),
            0x0017 => Ok(Self::EvtGnssFix),
            0x0018 => Ok(Self::EvtVehicleCapabilities),
            0x0019 => Ok(Self::EvtKeylessAndDriver),
            0x001A => Ok(Self::EvtBodyLightingWipers),
            0x001B => Ok(Self::EvtSafetyAndAdas),
            0x001C => Ok(Self::EvtParkingSensors),
            0x001D => Ok(Self::EvtVehicleDynamics),
            0x001E => Ok(Self::EvtEnergyEconomy),
            0x0020 => Ok(Self::EvtHudStatus),
            0x0021 => Ok(Self::EvtMaintenance),
            0x0022 => Ok(Self::EvtVehicleWarnings),
            0x0023 => Ok(Self::EvtBtDeviceBonded),
            0x0024 => Ok(Self::EvtBtPairingEnded),
            0x0025 => Ok(Self::EvtVehicleClock),
            0x0026 => Ok(Self::EvtTunerState),
            0x0030 => Ok(Self::EvtDisc),
            0x0031 => Ok(Self::EvtDiscNames),
            0x0032 => Ok(Self::EvtDiscList),
            0x0033 => Ok(Self::EvtHdRadio),
            0x0034 => Ok(Self::EvtRadioSearch),
            0x00FF => Ok(Self::Ack),
            0x0100 => Ok(Self::CmdSetVolume),
            0x0101 => Ok(Self::CmdAdjustVolume),
            0x0102 => Ok(Self::CmdSetMute),
            0x0103 => Ok(Self::CmdSetAudioFocus),
            0x0104 => Ok(Self::CmdSetVolumeHudHold),
            0x0105 => Ok(Self::CmdSetEq),
            0x0106 => Ok(Self::CmdSetMediaSource),
            0x0110 => Ok(Self::CmdSetBrightness),
            0x0111 => Ok(Self::CmdSetBrightnessStep),
            0x0112 => Ok(Self::CmdSetNightMode),
            0x0113 => Ok(Self::CmdSetScreenOff),
            0x0114 => Ok(Self::CmdSetScreenOffTimeout),
            0x0115 => Ok(Self::CmdClaimDrmMaster),
            0x0116 => Ok(Self::CmdSetNightTrimStep),
            0x0117 => Ok(Self::CmdDrmYielded),
            0x0119 => Ok(Self::CmdSetBacklightScale),
            0x0120 => Ok(Self::CmdTuneRadio),
            0x0121 => Ok(Self::CmdSeekRadio),
            0x0122 => Ok(Self::CmdReleaseTuner),
            0x0124 => Ok(Self::CmdHdRadio),
            0x0123 => Ok(Self::CmdRadioSearch),
            0x0130 => Ok(Self::CmdSetHudNav),
            0x0131 => Ok(Self::CmdSetHudBrightness),
            0x0132 => Ok(Self::CmdClearHud),
            0x0140 => Ok(Self::CmdSetVehicleSetting),
            0x0142 => Ok(Self::CmdMaintenanceAction),
            0x0150 => Ok(Self::CmdBtStartPairing),
            0x0151 => Ok(Self::CmdBtCancelPairing),
            0x0152 => Ok(Self::CmdBtRespondSsp),
            0x0153 => Ok(Self::CmdBtConnect),
            0x0154 => Ok(Self::CmdBtDisconnect),
            0x0155 => Ok(Self::CmdBtForget),
            0x0156 => Ok(Self::CmdBtClearAll),
            0x0157 => Ok(Self::CmdSetRadioCoex),
            0x0158 => Ok(Self::CmdEvictWifiSta),
            0x0160 => Ok(Self::CmdPowerHold),
            0x0161 => Ok(Self::CmdGuestReady),
            0x0162 => Ok(Self::CmdPowerdownReady),
            0x0163 => Ok(Self::CmdGuestHeartbeat),
            0x0164 => Ok(Self::CmdSyncGuestStorage),
            0x0165 => Ok(Self::CmdRebootStock),
            0x0166 => Ok(Self::CmdUninstall),
            0x0167 => Ok(Self::CmdUsbUpdate),
            0x0168 => Ok(Self::CmdDumpFlightRecorder),
            0x0169 => Ok(Self::CmdEnterBootMenu),
            0x016A => Ok(Self::CmdPing),
            0x0170 => Ok(Self::CmdCameraTestPattern),
            0x0180 => Ok(Self::CmdDisc),
            0x0F00 => Ok(Self::CmdSimInject),
            other => Err(other),
        }
    }
}

/// Fail-closed protocol errors returned by the binary codec and socket transport.
#[derive(Debug, thiserror::Error)]
pub enum ProtocolError {
    #[error("I/O error: {0}")]
    Io(#[from] io::Error),
    #[error("TLV error: {0}")]
    Tlv(#[from] TlvError),
    #[error("invalid HAL magic/version 0x{actual:04X} (expected 0x{expected:04X})")]
    BadMagic { expected: u16, actual: u16 },
    #[error("HAL payload too large ({actual} > {max} bytes)")]
    PayloadTooLarge { max: usize, actual: usize },
    #[error("truncated HAL binary frame")]
    Truncated,
    #[error("unknown HAL opcode 0x{0:04X}")]
    UnknownOpcode(u16),
    #[error("invalid HAL field value: {0}")]
    InvalidField(&'static str),
}
