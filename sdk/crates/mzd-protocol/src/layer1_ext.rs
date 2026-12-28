// SPDX-License-Identifier: GPL-3.0-or-later
//! Additive, backwards-compatible `PROTOCOL_V1` extensions:
//! - Normalized Layer-1 [`DisplayPowerMode`] (`Awake | StealthDark | Quiescing`)
//! - Authoritative Bluetooth pairing edge codecs (`EvtBtDeviceBonded` `0x0023`, `EvtBtPairingEnded` `0x0024`)
//! - Authoritative `VEH_SETTING_DESC` (`0x0005`) per-trim bounds (`min_val`, `max_val`)
//! - Canonical Mazda ADD HUD brightness normalization (`-20..=+20 <-> 0..=100%`)

use crate::hal::{
    tlv_tags, CapabilitySupport, PowerPhase, ProtocolError, VehicleSettingDescriptor,
    VehicleSettingKey, VehicleSettingValue,
};
use crate::tlv::{push_tlv, push_tlv_str, tlv_as_str, TlvIter};

/// Flag bit on `struct mzd_evt_power::flags` (`MZD_POWER_FLAG_HAS_DISPLAY_MODE` in `mzd.h`)
/// indicating byte 5 carries an authoritative [`DisplayPowerMode`] value.
pub const POWER_FLAG_HAS_DISPLAY_MODE: u8 = 1 << 6;

/// Flag bit on `struct mzd_tlv_veh_setting_desc_hdr::flags`
/// (`MZD_VEH_SETTING_DESC_FLAG_HAS_BOUNDS` in `mzd.h`) indicating bytes `6..=7` carry
/// authoritative signed `i8` `(min_val, max_val)` trim bounds.
pub const VEH_SETTING_DESC_FLAG_HAS_BOUNDS: u8 = 1 << 0;

/// Flag bits on `struct mzd_evt_bt_device_bonded::flags` (`MZD_BT_BOND_FLAG_*` in `mzd.h`).
pub const BT_BOND_FLAG_CONNECTED: u8 = 1 << 0;
pub const BT_BOND_FLAG_REPAIRED: u8 = 1 << 1;

/// Minimum signed Mazda ADD HUD manual brightness step (`-20`, `0%`, wire byte `0`).
pub const HUD_BRIGHTNESS_STEP_MIN: i32 = -20;
/// Maximum signed Mazda ADD HUD manual brightness step (`+20`, `100%`, wire byte `40`).
pub const HUD_BRIGHTNESS_STEP_MAX: i32 = 20;
/// Maximum unsigned Mazda ADD HUD manual brightness wire byte (`40`, corresponding to `+20`).
pub const HUD_BRIGHTNESS_WIRE_MAX: u8 = 40;

/// Normalized Layer-1 display power mode (`MZD_DISPLAY_POWER_*` in `sdk/include/mzd.h`).
///
/// Absorbs starter-crank `PowerPhase::AccOffDebounce` ride-through below the API so Layer-2
/// Guests never re-derive display wake/sleep from raw power flags:
/// - `Awake` (`0`): Normal running display power, including transient `< 3 s` starter-crank
///   `AccOffDebounce` dips (`stealth_dark == false`).
/// - `StealthDark` (`1`): Door-open stealth pre-wake dark phase (backlight 0, audio muted,
///   ready for zero-flash ACC-ON reveal).
/// - `Quiescing` (`2`): Post-drive `PowerHold`, shutdown `Quiescing`, or `PoweringDown`
///   (display dark / storage flush / teardown).
///
/// FMVSS 111 Reverse remains orthogonal (`state.shm.is_reverse()` / `EvtReverse` /
/// `EvtDisplay::reverse_override`) and always takes immediate precedence over display power mode.
#[repr(u8)]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub enum DisplayPowerMode {
    #[default]
    Awake = 0,
    StealthDark = 1,
    Quiescing = 2,
}

impl DisplayPowerMode {
    #[inline]
    pub const fn is_awake(self) -> bool {
        matches!(self, Self::Awake)
    }

    /// Derive a normalized [`DisplayPowerMode`] from legacy `EvtPower` / `MzdStateShm` fields when
    /// reading from a daemon that did not set `POWER_FLAG_HAS_DISPLAY_MODE` /
    /// `MzdFlags::HAS_DISPLAY_POWER_MODE`.
    #[inline]
    pub const fn derive_from_power_fields(
        stealth_dark: bool,
        quiescing: bool,
        phase: PowerPhase,
    ) -> Self {
        if quiescing
            || matches!(
                phase,
                PowerPhase::PowerHold | PowerPhase::Quiescing | PowerPhase::PoweringDown
            )
        {
            Self::Quiescing
        } else if stealth_dark || matches!(phase, PowerPhase::PreWake) {
            Self::StealthDark
        } else {
            Self::Awake
        }
    }
}

impl TryFrom<u8> for DisplayPowerMode {
    type Error = u8;
    fn try_from(v: u8) -> Result<Self, u8> {
        match v {
            0 => Ok(Self::Awake),
            1 => Ok(Self::StealthDark),
            2 => Ok(Self::Quiescing),
            other => Err(other),
        }
    }
}

/// Authoritative reason a Layer-1 Bluetooth pairing window ended (`MZD_BT_PAIR_END_*` in `mzd.h`).
#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum BtPairingEndReason {
    Bonded = 0,
    Cancelled = 1,
    TimedOut = 2,
    Fault = 3,
}

impl TryFrom<u8> for BtPairingEndReason {
    type Error = u8;
    fn try_from(v: u8) -> Result<Self, u8> {
        match v {
            0 => Ok(Self::Bonded),
            1 => Ok(Self::Cancelled),
            2 => Ok(Self::TimedOut),
            3 => Ok(Self::Fault),
            other => Err(other),
        }
    }
}

/// Convert `0..=100%` ADD HUD brightness onto Mazda's canonical signed `-20..=+20` step range
/// (clamping inputs `> 100` to `100`, half-up integer rounding).
#[inline]
pub const fn hud_brightness_pct_to_step(percent: u8) -> i32 {
    let pct = if percent > 100 { 100 } else { percent };
    (((pct as u16 * 40 + 50) / 100) as i32) - 20
}

/// Checked conversion of `0..=100%` ADD HUD brightness onto Mazda's signed `-20..=+20` step range
/// (returns `None` for values `> 100`).
#[inline]
pub const fn hud_brightness_pct_to_step_checked(percent: u8) -> Option<i32> {
    if percent > 100 {
        None
    } else {
        Some(hud_brightness_pct_to_step(percent))
    }
}

/// Convert Mazda's signed `-20..=+20` ADD HUD manual brightness step onto `0..=100%`
/// (clamping inputs outside `-20..=+20`, half-up integer rounding).
#[inline]
pub const fn hud_brightness_step_to_pct(step: i32) -> u8 {
    let s = if step < HUD_BRIGHTNESS_STEP_MIN {
        HUD_BRIGHTNESS_STEP_MIN
    } else if step > HUD_BRIGHTNESS_STEP_MAX {
        HUD_BRIGHTNESS_STEP_MAX
    } else {
        step
    };
    (((s + 20) * 100 + 20) / 40) as u8
}

/// Encode a canonical signed `-20..=+20` ADD HUD brightness step to wire byte `0..=40` (`step + 20`).
#[inline]
pub const fn hud_brightness_step_to_wire(step: i32) -> Option<u8> {
    if step < HUD_BRIGHTNESS_STEP_MIN || step > HUD_BRIGHTNESS_STEP_MAX {
        None
    } else {
        Some((step + 20) as u8)
    }
}

/// Decode an ADD HUD brightness wire byte `0..=40` (`0x0161`) to canonical signed `-20..=+20`.
#[inline]
pub const fn hud_brightness_wire_to_step(wire: u8) -> Option<i32> {
    if wire > HUD_BRIGHTNESS_WIRE_MAX {
        None
    } else {
        Some(wire as i32 - 20)
    }
}

pub(crate) fn encode_veh_setting_desc(
    out: &mut Vec<u8>,
    vs: &VehicleSettingDescriptor,
) -> Result<(), ProtocolError> {
    let resolved_id = if vs.key_id != VehicleSettingKey::Custom {
        vs.key_id
    } else {
        VehicleSettingKey::from_key_str(&vs.key)
    };
    let resolved_key = if !vs.key.is_empty() {
        vs.key.as_str()
    } else {
        resolved_id.as_str()
    };
    let id_bytes = (resolved_id as u16).to_le_bytes();
    let (flags, min_byte, max_byte) = match (vs.min_value, vs.max_value) {
        (Some(min_v), Some(max_v)) => {
            if min_v > max_v {
                return Err(ProtocolError::InvalidField("veh_setting.bounds"));
            }
            (VEH_SETTING_DESC_FLAG_HAS_BOUNDS, min_v as u8, max_v as u8)
        }
        (None, None) => (0, 0, 0),
        _ => return Err(ProtocolError::InvalidField("veh_setting.bounds")),
    };
    let mut entry = Vec::with_capacity(8 + resolved_key.len());
    entry.push(vs.support as u8);
    entry.push(vs.value_kind);
    entry.push(u8::from(vs.live_tx));
    entry.push(flags);
    entry.extend_from_slice(&id_bytes);
    entry.push(min_byte);
    entry.push(max_byte);
    entry.extend_from_slice(resolved_key.as_bytes());
    push_tlv(out, tlv_tags::VEH_SETTING_DESC, &entry)?;
    Ok(())
}

pub(crate) fn decode_veh_setting_desc(
    val: &[u8],
) -> Result<VehicleSettingDescriptor, ProtocolError> {
    if val.len() < 8 {
        return Err(ProtocolError::Truncated);
    }
    let raw_id = u16::from_le_bytes([val[4], val[5]]);
    let raw_key = tlv_as_str(&val[8..])?;
    let (key_id, key) = match VehicleSettingKey::try_from(raw_id) {
        Ok(VehicleSettingKey::Custom) => {
            if raw_key.is_empty() {
                (VehicleSettingKey::Custom, String::new())
            } else {
                (VehicleSettingKey::from_key_str(raw_key), raw_key.to_owned())
            }
        }
        Ok(known) => {
            let key = if !raw_key.is_empty() {
                raw_key.to_owned()
            } else {
                known.as_str().to_owned()
            };
            (known, key)
        }
        Err(_) if !raw_key.is_empty() => (VehicleSettingKey::Custom, raw_key.to_owned()),
        Err(_) => return Err(ProtocolError::InvalidField("veh_setting.key_id")),
    };
    let (min_value, max_value) = if (val[3] & VEH_SETTING_DESC_FLAG_HAS_BOUNDS) != 0 {
        let min_v = val[6] as i8;
        let max_v = val[7] as i8;
        if min_v > max_v {
            return Err(ProtocolError::InvalidField("veh_setting.bounds"));
        }
        (Some(min_v), Some(max_v))
    } else {
        (None, None)
    };
    Ok(VehicleSettingDescriptor {
        key_id,
        support: CapabilitySupport::try_from(val[0])
            .map_err(|_| ProtocolError::InvalidField("veh_setting.support"))?,
        value_kind: val[1],
        live_tx: val[2] != 0,
        min_value,
        max_value,
        key,
    })
}

pub(crate) fn encode_bt_device_bonded(
    mac: &str,
    name: &str,
    connected: bool,
    repaired: bool,
) -> Result<Vec<u8>, ProtocolError> {
    if mac.trim().is_empty() {
        return Err(ProtocolError::InvalidField("bt_device_bonded.mac"));
    }
    let mut flags = 0u8;
    if connected {
        flags |= BT_BOND_FLAG_CONNECTED;
    }
    if repaired {
        flags |= BT_BOND_FLAG_REPAIRED;
    }
    let mut p = Vec::with_capacity(48);
    p.extend_from_slice(&[flags, 0, 0, 0]);
    push_tlv_str(&mut p, tlv_tags::BT_ADDRESS, mac)?;
    if !name.is_empty() {
        push_tlv_str(&mut p, tlv_tags::BT_NAME, name)?;
    }
    Ok(p)
}

pub(crate) fn decode_bt_device_bonded(
    payload: &[u8],
) -> Result<(String, String, bool, bool), ProtocolError> {
    if payload.len() < 4 {
        return Err(ProtocolError::Truncated);
    }
    let flags = payload[0];
    let mut mac = String::new();
    let mut name = String::new();
    for item in TlvIter::new(&payload[4..]) {
        let (tag, val) = item?;
        match tag {
            tlv_tags::BT_ADDRESS => mac = tlv_as_str(val)?.to_owned(),
            tlv_tags::BT_NAME => name = tlv_as_str(val)?.to_owned(),
            _ => {}
        }
    }
    if mac.trim().is_empty() {
        return Err(ProtocolError::InvalidField("bt_device_bonded.mac"));
    }
    Ok((
        mac,
        name,
        (flags & BT_BOND_FLAG_CONNECTED) != 0,
        (flags & BT_BOND_FLAG_REPAIRED) != 0,
    ))
}

#[inline]
pub(crate) const fn encode_bt_pairing_ended(reason: BtPairingEndReason) -> [u8; 4] {
    [reason as u8, 0, 0, 0]
}

#[inline]
pub(crate) fn decode_bt_pairing_ended(payload: &[u8]) -> Result<BtPairingEndReason, ProtocolError> {
    if payload.len() < 4 {
        return Err(ProtocolError::Truncated);
    }
    BtPairingEndReason::try_from(payload[0])
        .map_err(|_| ProtocolError::InvalidField("bt_pairing_ended.reason"))
}

impl VehicleSettingKey {
    /// Canonical `(min_val, max_val)` descriptor bounds for this key (`(0, 1)` for booleans).
    pub const fn default_bounds(self) -> (i32, i32) {
        match self {
            Self::Custom => (i32::MIN, i32::MAX),
            Self::WalkAwayLock
            | Self::ThreeBlinkTurnSignal
            | Self::RainSensingWipers
            | Self::BsmEnabled
            | Self::FuelTripASync
            | Self::HighBeamControl
            | Self::HudActive
            | Self::HudAutoBrightness
            | Self::DistanceUnitMiles
            | Self::TempUnitFahrenheit
            | Self::DrlEnabled
            | Self::LeavingHomeLight
            | Self::AfsEnabled => (0, 1),
            Self::AutoHeadlightSensitivity => (1, 5),
            Self::HudHeight => (-13, 13),
            Self::InteriorLightTimeoutSec => (7, 60),
            Self::AutoRelockTimeSec => (30, 90),
            Self::DoorLockMode => (0, 5),
            Self::HudBrightness => (-20, 20),
            Self::HudTilt => (-3, 3),
            Self::InteriorLightDoorOpenMin => (10, 60),
            Self::HeadlightOffTimerSec | Self::ComingHomeLightSec => (0, 120),
            Self::KeylessUnlockMode | Self::TurnSignalVolume => (0, 1),
            Self::KeylessBeepVolume => (0, 3),
            Self::HeadlightOnWarningVol
            | Self::BsmVolume
            | Self::LdwsAlertSound
            | Self::LdwsVolume => (0, 2),
            Self::HudCalibration => (-2, 2),
        }
    }

    /// Discrete allowed integer values for non-contiguous settings, or `None` for booleans and
    /// contiguous integer ranges (which use [`Self::default_bounds`]).
    pub const fn discrete_values(self) -> Option<&'static [i32]> {
        match self {
            Self::InteriorLightTimeoutSec => Some(&[7, 15, 30, 60]),
            Self::AutoRelockTimeSec => Some(&[30, 60, 90]),
            Self::InteriorLightDoorOpenMin => Some(&[10, 30, 60]),
            Self::HeadlightOffTimerSec | Self::ComingHomeLightSec => Some(&[0, 30, 60, 90, 120]),
            _ => None,
        }
    }

    /// Step `current` by `delta` steps (clamped at endpoints), always returning a value that
    /// satisfies [`Self::validate_value`] for typed keys (`1..=31`).
    pub fn step_value(
        self,
        current: VehicleSettingValue,
        delta: i32,
        door_lock_max: Option<i32>,
    ) -> VehicleSettingValue {
        if self == Self::Custom {
            return match current {
                VehicleSettingValue::Bool(b) => {
                    VehicleSettingValue::Bool(if delta != 0 { !b } else { b })
                }
                VehicleSettingValue::Int(v) => VehicleSettingValue::Int(v.saturating_add(delta)),
            };
        }
        if self.is_bool() {
            let cur = match current {
                VehicleSettingValue::Bool(b) => b,
                VehicleSettingValue::Int(v) => v != 0,
            };
            return VehicleSettingValue::Bool(if delta != 0 { !cur } else { cur });
        }
        let cur_i = match current {
            VehicleSettingValue::Int(v) => v,
            VehicleSettingValue::Bool(b) => i32::from(b),
        };
        if let Some(vals) = self.discrete_values() {
            let mut idx = 0usize;
            let mut best_dist = cur_i.abs_diff(vals[0]);
            for (i, &val) in vals.iter().enumerate().skip(1) {
                let d = cur_i.abs_diff(val);
                if d < best_dist {
                    best_dist = d;
                    idx = i;
                }
            }
            let next_idx = if delta >= 0 {
                idx.saturating_add(delta as usize).min(vals.len() - 1)
            } else {
                idx.saturating_sub(delta.unsigned_abs() as usize)
            };
            return VehicleSettingValue::Int(vals[next_idx]);
        }
        let (min_v, mut max_v) = self.default_bounds();
        if self == Self::DoorLockMode {
            max_v = door_lock_max.unwrap_or(5).clamp(0, 5);
        }
        let clamped_cur = cur_i.clamp(min_v, max_v);
        let next = clamped_cur.saturating_add(delta).clamp(min_v, max_v);
        VehicleSettingValue::Int(next)
    }

    /// Validate a [`VehicleSettingValue`] against this key's canonical kind, bounds, and discrete
    /// allowed set (including dynamic `DoorLockMode` variant ceiling `door_lock_max`).
    pub fn validate_value(
        self,
        value: VehicleSettingValue,
        door_lock_max: Option<i32>,
    ) -> Result<(), &'static str> {
        if self == Self::Custom {
            return Err("custom setting key requires descriptor validation");
        }
        if self.is_bool() {
            return match value {
                VehicleSettingValue::Bool(_) => Ok(()),
                VehicleSettingValue::Int(_) => Err("vehicle setting expects boolean value"),
            };
        }
        let VehicleSettingValue::Int(v) = value else {
            return Err("vehicle setting expects integer value");
        };
        let valid = match self {
            Self::AutoHeadlightSensitivity => (1..=5).contains(&v),
            Self::HudHeight => (-13..=13).contains(&v),
            Self::InteriorLightTimeoutSec => matches!(v, 7 | 15 | 30 | 60),
            Self::AutoRelockTimeSec => matches!(v, 30 | 60 | 90),
            Self::DoorLockMode => {
                let max = door_lock_max.unwrap_or(5).clamp(0, 5);
                (0..=max).contains(&v)
            }
            Self::HudBrightness => (-20..=20).contains(&v),
            Self::HudTilt => (-3..=3).contains(&v),
            Self::InteriorLightDoorOpenMin => matches!(v, 10 | 30 | 60),
            Self::HeadlightOffTimerSec | Self::ComingHomeLightSec => {
                matches!(v, 0 | 30 | 60 | 90 | 120)
            }
            Self::KeylessUnlockMode | Self::TurnSignalVolume => matches!(v, 0 | 1),
            Self::KeylessBeepVolume => (0..=3).contains(&v),
            Self::HeadlightOnWarningVol
            | Self::BsmVolume
            | Self::LdwsAlertSound
            | Self::LdwsVolume => (0..=2).contains(&v),
            Self::HudCalibration => (-2..=2).contains(&v),
            _ => false,
        };
        if valid {
            Ok(())
        } else {
            Err("vehicle setting value out of allowed range")
        }
    }

    /// Build a verified [`VehicleSettingDescriptor`] for a typed key (`1..=31`) with canonical
    /// default bounds (`None` for [`Self::Custom`]).
    pub fn verified_descriptor(self, live_tx: bool) -> VehicleSettingDescriptor {
        let (min_value, max_value) = if self == Self::Custom {
            (None, None)
        } else {
            let (lo, hi) = self.default_bounds();
            (Some(lo as i8), Some(hi as i8))
        };
        VehicleSettingDescriptor {
            key_id: self,
            key: self.as_str().to_owned(),
            support: CapabilitySupport::Verified,
            value_kind: if self.is_bool() { 0 } else { 1 },
            live_tx,
            min_value,
            max_value,
        }
    }

    /// Build a verified [`VehicleSettingDescriptor`] with explicit trim-specific `(min, max)` bounds
    /// (e.g. `DoorLockMode` `0..=2` MT, `0..=4` AT5, `0..=5` AT6).
    pub fn verified_descriptor_with_bounds(
        self,
        live_tx: bool,
        min: i8,
        max: i8,
    ) -> VehicleSettingDescriptor {
        let mut desc = self.verified_descriptor(live_tx);
        desc.min_value = Some(min);
        desc.max_value = Some(max);
        desc
    }
}
