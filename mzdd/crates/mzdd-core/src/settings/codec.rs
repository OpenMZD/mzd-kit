// SPDX-License-Identifier: GPL-3.0-or-later
//! Bidirectional Mazda Gen-1 BCM/SSU/HEC/FSC2/HUD/Units wire <-> [`VehicleSettingValue`] codecs.

use super::{
    DoorLockVariant, MSG_CMU_CONTROL_TX, MSG_FSC2_CUSTOMIZE_TX, MSG_HEC_CUSTOMIZE_TX,
    MSG_HUD_SETTINGS_TX, MSG_RBCM_CUSTOMIZE_TX, MSG_SSU_CUSTOMIZE_TX,
};
use crate::bus::HwBusCommand;
use mzd_protocol::{
    hud_brightness_pct_to_step_checked, hud_brightness_step_to_wire, hud_brightness_wire_to_step,
    VehicleSettingKey, VehicleSettingValue,
};

/// Exact live availability predicate (`((raw - 1) & 0xFF) <= 253`, i.e. `1..=254`;
/// `0x00` = uninitialized/absent, `0xFF` = SNA).
#[inline]
pub const fn is_status_supported(raw: u8) -> bool {
    raw >= 1 && raw <= 254
}

/// Decode a `DoorLockMode` wire byte for a known [`DoorLockVariant`].
pub const fn decode_door_lock_wire(variant: DoorLockVariant, raw: u8) -> Option<i32> {
    match variant {
        DoorLockVariant::At6 => match raw {
            1 => Some(0),
            2 => Some(1),
            3 => Some(2),
            4 => Some(3),
            5 => Some(4),
            0x0a => Some(5),
            _ => None,
        },
        DoorLockVariant::At5 => match raw {
            1..=5 => Some((raw - 1) as i32),
            _ => None,
        },
        DoorLockVariant::Mt => match raw {
            1..=3 => Some((raw - 1) as i32),
            _ => None,
        },
    }
}

/// Encode a `DoorLockMode` logical integer (`0..=5`, `0..=4`, or `0..=2`) to its RBCM wire byte.
pub const fn encode_door_lock_wire(variant: DoorLockVariant, mode: i32) -> Option<u8> {
    match variant {
        DoorLockVariant::At6 => match mode {
            0 => Some(1),
            1 => Some(2),
            2 => Some(3),
            3 => Some(4),
            4 => Some(5),
            5 => Some(0x0a),
            _ => None,
        },
        DoorLockVariant::At5 => match mode {
            0..=4 => Some((mode + 1) as u8),
            _ => None,
        },
        DoorLockVariant::Mt => match mode {
            0..=2 => Some((mode + 1) as u8),
            _ => None,
        },
    }
}

/// Map `CmdSetHudBrightness { percent: 0..=100 }` onto Mazda ADD HUD manual brightness step
/// (`-20..=+20`) and wire byte (`0..=40`, `wire = step + 20`) via the canonical `mzd-protocol` SSOT.
pub const fn hud_brightness_pct_to_step(percent: u8) -> Option<(i32, u8)> {
    let Some(step) = hud_brightness_pct_to_step_checked(percent) else {
        return None;
    };
    let Some(wire) = hud_brightness_step_to_wire(step) else {
        return None;
    };
    Some((step, wire))
}

#[inline]
pub(super) const fn decode_bool_1_2(raw: u8) -> Option<VehicleSettingValue> {
    match raw {
        1 => Some(VehicleSettingValue::Bool(false)),
        2 => Some(VehicleSettingValue::Bool(true)),
        _ => None,
    }
}

#[inline]
const fn encode_bool_1_2(val: VehicleSettingValue) -> Option<u8> {
    match val {
        VehicleSettingValue::Bool(false) => Some(1),
        VehicleSettingValue::Bool(true) => Some(2),
        VehicleSettingValue::Int(_) => None,
    }
}

#[inline]
const fn as_int(val: VehicleSettingValue) -> Option<i32> {
    match val {
        VehicleSettingValue::Int(v) => Some(v),
        VehicleSettingValue::Bool(_) => None,
    }
}

#[inline]
const fn encode_0_to_n_plus_1(val: VehicleSettingValue, max: i32) -> Option<u8> {
    let Some(v) = as_int(val) else {
        return None;
    };
    if v >= 0 && v <= max {
        Some((v + 1) as u8)
    } else {
        None
    }
}

#[inline]
const fn encode_headlight_timer_wire(val: VehicleSettingValue) -> Option<u8> {
    match as_int(val) {
        Some(0) => Some(1),
        Some(30) => Some(2),
        Some(60) => Some(3),
        Some(90) => Some(4),
        Some(120) => Some(5),
        _ => None,
    }
}

#[inline]
const fn make_group6_cmd(
    msg_id: u16,
    grp_hi: u8,
    grp_lo: u8,
    item: [u8; 2],
    val: u8,
) -> HwBusCommand {
    HwBusCommand::SetVehicleSetting {
        msg_id,
        len: 6,
        payload: [grp_hi, grp_lo, 0x01, item[0], item[1], val, 0, 0],
    }
}

#[inline]
pub(super) const fn make_ctrl3_cmd(msg_id: u16, item: [u8; 2], val: u8) -> HwBusCommand {
    HwBusCommand::SetVehicleSetting {
        msg_id,
        len: 3,
        payload: [item[0], item[1], val, 0, 0, 0, 0, 0],
    }
}

/// Decode a raw ECU wire byte into a canonical [`VehicleSettingValue`] for any typed key (`1..=31`).
pub fn decode_setting_wire(
    key: VehicleSettingKey,
    raw: u8,
    door_lock_variant: Option<DoorLockVariant>,
) -> Option<VehicleSettingValue> {
    match key {
        VehicleSettingKey::Custom => None,
        VehicleSettingKey::WalkAwayLock
        | VehicleSettingKey::ThreeBlinkTurnSignal
        | VehicleSettingKey::RainSensingWipers
        | VehicleSettingKey::BsmEnabled
        | VehicleSettingKey::FuelTripASync
        | VehicleSettingKey::HighBeamControl
        | VehicleSettingKey::DistanceUnitMiles
        | VehicleSettingKey::TempUnitFahrenheit
        | VehicleSettingKey::DrlEnabled
        | VehicleSettingKey::LeavingHomeLight
        | VehicleSettingKey::AfsEnabled => decode_bool_1_2(raw),
        VehicleSettingKey::AutoHeadlightSensitivity => (1..=5)
            .contains(&raw)
            .then_some(VehicleSettingValue::Int(i32::from(raw))),
        VehicleSettingKey::HudHeight => (1..=27)
            .contains(&raw)
            .then_some(VehicleSettingValue::Int(14 - i32::from(raw))),
        VehicleSettingKey::InteriorLightTimeoutSec => match raw {
            1 => Some(VehicleSettingValue::Int(15)),
            2 => Some(VehicleSettingValue::Int(7)),
            3 => Some(VehicleSettingValue::Int(30)),
            4 => Some(VehicleSettingValue::Int(60)),
            _ => None,
        },
        VehicleSettingKey::AutoRelockTimeSec => match raw {
            1 => Some(VehicleSettingValue::Int(30)),
            2 => Some(VehicleSettingValue::Int(60)),
            3 => Some(VehicleSettingValue::Int(90)),
            _ => None,
        },
        VehicleSettingKey::DoorLockMode => door_lock_variant
            .and_then(|v| decode_door_lock_wire(v, raw))
            .map(VehicleSettingValue::Int),
        VehicleSettingKey::HudBrightness => {
            hud_brightness_wire_to_step(raw).map(VehicleSettingValue::Int)
        }
        VehicleSettingKey::HudTilt => {
            (raw <= 6).then_some(VehicleSettingValue::Int(i32::from(raw) - 3))
        }
        VehicleSettingKey::InteriorLightDoorOpenMin => match raw {
            1 => Some(VehicleSettingValue::Int(30)),
            2 => Some(VehicleSettingValue::Int(60)),
            3 => Some(VehicleSettingValue::Int(10)),
            _ => None,
        },
        VehicleSettingKey::HeadlightOffTimerSec | VehicleSettingKey::ComingHomeLightSec => {
            match raw {
                1 => Some(VehicleSettingValue::Int(0)),
                2 => Some(VehicleSettingValue::Int(30)),
                3 => Some(VehicleSettingValue::Int(60)),
                4 => Some(VehicleSettingValue::Int(90)),
                5 => Some(VehicleSettingValue::Int(120)),
                _ => None,
            }
        }
        VehicleSettingKey::KeylessUnlockMode | VehicleSettingKey::TurnSignalVolume => match raw {
            1 => Some(VehicleSettingValue::Int(0)),
            2 => Some(VehicleSettingValue::Int(1)),
            _ => None,
        },
        VehicleSettingKey::KeylessBeepVolume => match raw {
            1..=4 => Some(VehicleSettingValue::Int(i32::from(raw - 1))),
            _ => None,
        },
        VehicleSettingKey::HeadlightOnWarningVol
        | VehicleSettingKey::BsmVolume
        | VehicleSettingKey::LdwsAlertSound
        | VehicleSettingKey::LdwsVolume => match raw {
            1..=3 => Some(VehicleSettingValue::Int(i32::from(raw - 1))),
            _ => None,
        },
        VehicleSettingKey::HudActive => match raw {
            0 => Some(VehicleSettingValue::Bool(false)),
            1 => Some(VehicleSettingValue::Bool(true)),
            _ => None,
        },
        // INVERTED `0=Auto (true), 1=Manual (false)`
        VehicleSettingKey::HudAutoBrightness => match raw {
            0 => Some(VehicleSettingValue::Bool(true)),
            1 => Some(VehicleSettingValue::Bool(false)),
            _ => None,
        },
        VehicleSettingKey::HudCalibration => {
            (raw <= 4).then_some(VehicleSettingValue::Int(i32::from(raw) - 2))
        }
    }
}

fn encode_rbcm_tx(
    key: VehicleSettingKey,
    value: VehicleSettingValue,
    door_lock_variant: Option<DoorLockVariant>,
) -> Option<HwBusCommand> {
    let (item, wire) = match key {
        VehicleSettingKey::DoorLockMode => {
            let variant = door_lock_variant?;
            (
                variant.tx_item_pid(),
                encode_door_lock_wire(variant, as_int(value)?)?,
            )
        }
        VehicleSettingKey::InteriorLightTimeoutSec => {
            let wire = match as_int(value)? {
                15 => 1,
                7 => 2,
                30 => 3,
                60 => 4,
                _ => return None,
            };
            ([0xdd, 0x13], wire)
        }
        VehicleSettingKey::InteriorLightDoorOpenMin => {
            let wire = match as_int(value)? {
                30 => 1,
                60 => 2,
                10 => 3,
                _ => return None,
            };
            ([0xdd, 0x14], wire)
        }
        VehicleSettingKey::HeadlightOffTimerSec => {
            ([0xdd, 0x15], encode_headlight_timer_wire(value)?)
        }
        VehicleSettingKey::ThreeBlinkTurnSignal => ([0xdd, 0x16], encode_bool_1_2(value)?),
        VehicleSettingKey::RainSensingWipers => ([0xdd, 0x17], encode_bool_1_2(value)?),
        VehicleSettingKey::AutoHeadlightSensitivity => {
            let v = as_int(value)?;
            if !(1..=5).contains(&v) {
                return None;
            }
            ([0xdd, 0x18], v as u8)
        }
        VehicleSettingKey::DrlEnabled => ([0xdd, 0x19], encode_bool_1_2(value)?),
        VehicleSettingKey::ComingHomeLightSec => {
            ([0xda, 0x22], encode_headlight_timer_wire(value)?)
        }
        VehicleSettingKey::LeavingHomeLight => ([0xda, 0x23], encode_bool_1_2(value)?),
        _ => return None,
    };
    Some(make_group6_cmd(
        MSG_RBCM_CUSTOMIZE_TX,
        0xdd,
        0x11,
        item,
        wire,
    ))
}

fn encode_ssu_tx(key: VehicleSettingKey, value: VehicleSettingValue) -> Option<HwBusCommand> {
    let (item, wire) = match key {
        VehicleSettingKey::WalkAwayLock => ([0xdd, 0x84], encode_bool_1_2(value)?),
        VehicleSettingKey::AutoRelockTimeSec => {
            let wire = match as_int(value)? {
                30 => 1,
                60 => 2,
                90 => 3,
                _ => return None,
            };
            ([0xdd, 0x85], wire)
        }
        VehicleSettingKey::KeylessUnlockMode => ([0xdd, 0x86], encode_0_to_n_plus_1(value, 1)?),
        VehicleSettingKey::KeylessBeepVolume => ([0xdd, 0x87], encode_0_to_n_plus_1(value, 3)?),
        _ => return None,
    };
    Some(make_group6_cmd(
        MSG_SSU_CUSTOMIZE_TX,
        0xdd,
        0x83,
        item,
        wire,
    ))
}

fn encode_hec_tx(key: VehicleSettingKey, value: VehicleSettingValue) -> Option<HwBusCommand> {
    let (item, wire) = match key {
        VehicleSettingKey::HeadlightOnWarningVol => ([0xdd, 0x78], encode_0_to_n_plus_1(value, 2)?),
        VehicleSettingKey::LdwsAlertSound => ([0xdd, 0x79], encode_0_to_n_plus_1(value, 2)?),
        VehicleSettingKey::TurnSignalVolume => ([0xdd, 0x7a], encode_0_to_n_plus_1(value, 1)?),
        VehicleSettingKey::LdwsVolume => ([0xdd, 0x7d], encode_0_to_n_plus_1(value, 2)?),
        VehicleSettingKey::BsmVolume => ([0xdd, 0x7e], encode_0_to_n_plus_1(value, 2)?),
        VehicleSettingKey::FuelTripASync => ([0xdd, 0x80], encode_bool_1_2(value)?),
        VehicleSettingKey::BsmEnabled => ([0xd9, 0x36], encode_bool_1_2(value)?),
        VehicleSettingKey::AfsEnabled => ([0xdf, 0x51], encode_bool_1_2(value)?),
        _ => return None,
    };
    Some(make_group6_cmd(
        MSG_HEC_CUSTOMIZE_TX,
        0xdd,
        0x76,
        item,
        wire,
    ))
}

fn encode_hud_tx(key: VehicleSettingKey, value: VehicleSettingValue) -> Option<HwBusCommand> {
    let (item, wire) = match key {
        VehicleSettingKey::HudHeight => {
            let h = as_int(value)?;
            if !(-13..=13).contains(&h) {
                return None;
            }
            ([0xdd, 0x5c], (14 - h) as u8)
        }
        VehicleSettingKey::HudActive => {
            let VehicleSettingValue::Bool(on) = value else {
                return None;
            };
            ([0xdd, 0x5d], u8::from(on))
        }
        VehicleSettingKey::HudCalibration => {
            let c = as_int(value)?;
            if !(-2..=2).contains(&c) {
                return None;
            }
            ([0xdd, 0x5e], (c + 2) as u8)
        }
        VehicleSettingKey::HudAutoBrightness => {
            let VehicleSettingValue::Bool(auto) = value else {
                return None;
            };
            ([0xdd, 0x5f], u8::from(!auto))
        }
        VehicleSettingKey::HudBrightness => {
            ([0xdd, 0x60], hud_brightness_step_to_wire(as_int(value)?)?)
        }
        VehicleSettingKey::HudTilt => {
            let r = as_int(value)?;
            if !(-3..=3).contains(&r) {
                return None;
            }
            ([0xd9, 0x1c], (r + 3) as u8)
        }
        _ => return None,
    };
    Some(make_ctrl3_cmd(MSG_HUD_SETTINGS_TX, item, wire))
}

/// Encode a canonical [`VehicleSettingKey`] + [`VehicleSettingValue`] into its exact verbatim
/// Mazda Gen-1 VIP SPI TX command (`0x0129`, `0x0135`, `0x012F`, `0x0127`, `0x0133`, or `0x0131`).
pub fn encode_setting_tx(
    key: VehicleSettingKey,
    value: VehicleSettingValue,
    door_lock_variant: Option<DoorLockVariant>,
) -> Option<HwBusCommand> {
    match key {
        VehicleSettingKey::Custom => None,
        VehicleSettingKey::DoorLockMode
        | VehicleSettingKey::InteriorLightTimeoutSec
        | VehicleSettingKey::InteriorLightDoorOpenMin
        | VehicleSettingKey::HeadlightOffTimerSec
        | VehicleSettingKey::ThreeBlinkTurnSignal
        | VehicleSettingKey::RainSensingWipers
        | VehicleSettingKey::AutoHeadlightSensitivity
        | VehicleSettingKey::DrlEnabled
        | VehicleSettingKey::ComingHomeLightSec
        | VehicleSettingKey::LeavingHomeLight => encode_rbcm_tx(key, value, door_lock_variant),
        VehicleSettingKey::WalkAwayLock
        | VehicleSettingKey::AutoRelockTimeSec
        | VehicleSettingKey::KeylessUnlockMode
        | VehicleSettingKey::KeylessBeepVolume => encode_ssu_tx(key, value),
        VehicleSettingKey::HeadlightOnWarningVol
        | VehicleSettingKey::LdwsAlertSound
        | VehicleSettingKey::TurnSignalVolume
        | VehicleSettingKey::LdwsVolume
        | VehicleSettingKey::BsmVolume
        | VehicleSettingKey::FuelTripASync
        | VehicleSettingKey::BsmEnabled
        | VehicleSettingKey::AfsEnabled => encode_hec_tx(key, value),
        VehicleSettingKey::HighBeamControl => Some(make_group6_cmd(
            MSG_FSC2_CUSTOMIZE_TX,
            0xdd,
            0x0a,
            [0xdd, 0x0b],
            encode_bool_1_2(value)?,
        )),
        VehicleSettingKey::HudHeight
        | VehicleSettingKey::HudActive
        | VehicleSettingKey::HudCalibration
        | VehicleSettingKey::HudAutoBrightness
        | VehicleSettingKey::HudBrightness
        | VehicleSettingKey::HudTilt => encode_hud_tx(key, value),
        VehicleSettingKey::DistanceUnitMiles => Some(make_ctrl3_cmd(
            MSG_CMU_CONTROL_TX,
            [0xdd, 0x4c],
            encode_bool_1_2(value)?,
        )),
        VehicleSettingKey::TempUnitFahrenheit => Some(make_ctrl3_cmd(
            MSG_CMU_CONTROL_TX,
            [0xdd, 0x4e],
            encode_bool_1_2(value)?,
        )),
    }
}
