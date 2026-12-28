// SPDX-License-Identifier: GPL-3.0-or-later
//! Unit tests for `VehicleSettingsController` wire codecs, trim bounds, interlocks, and echo guard.

use super::*;
use crate::bus::{HwBusCommand, VehicleSettingsBusDelta};
use mzd_protocol::{
    AckStatus, HalEvent, VehicleSettingKey,
    VehicleSettingValue::{Bool, Int},
};

const fn parked_ctx(now_ms: u64) -> SettingWriteContext {
    SettingWriteContext {
        reverse_active: false,
        ignition_active: true,
        is_parked: true,
        now_ms,
    }
}

#[test]
fn non_monotonic_luts_and_door_lock_variants_round_trip_wire_encodings() {
    for (wire, val) in [(1u8, 15i32), (2, 7), (3, 30), (4, 60)] {
        assert_eq!(
            decode_setting_wire(VehicleSettingKey::InteriorLightTimeoutSec, wire, None),
            Some(Int(val))
        );
        assert_eq!(
            encode_setting_tx(VehicleSettingKey::InteriorLightTimeoutSec, Int(val), None),
            Some(HwBusCommand::SetVehicleSetting {
                msg_id: MSG_RBCM_CUSTOMIZE_TX,
                len: 6,
                payload: [0xdd, 0x11, 0x01, 0xdd, 0x13, wire, 0, 0],
            })
        );
    }
    assert_eq!(
        encode_setting_tx(VehicleSettingKey::InteriorLightTimeoutSec, Int(10), None),
        None
    );

    for (wire, val) in [(1u8, 30i32), (2, 60), (3, 10)] {
        assert_eq!(
            decode_setting_wire(VehicleSettingKey::InteriorLightDoorOpenMin, wire, None),
            Some(Int(val))
        );
        assert_eq!(
            encode_setting_tx(VehicleSettingKey::InteriorLightDoorOpenMin, Int(val), None),
            Some(HwBusCommand::SetVehicleSetting {
                msg_id: MSG_RBCM_CUSTOMIZE_TX,
                len: 6,
                payload: [0xdd, 0x11, 0x01, 0xdd, 0x14, wire, 0, 0],
            })
        );
    }

    for (mode, wire) in [(0, 1u8), (1, 2), (2, 3), (3, 4), (4, 5), (5, 0x0a)] {
        assert_eq!(
            decode_door_lock_wire(DoorLockVariant::At6, wire),
            Some(mode)
        );
        assert_eq!(
            encode_setting_tx(
                VehicleSettingKey::DoorLockMode,
                Int(mode),
                Some(DoorLockVariant::At6)
            ),
            Some(HwBusCommand::SetVehicleSetting {
                msg_id: MSG_RBCM_CUSTOMIZE_TX,
                len: 6,
                payload: [0xdd, 0x11, 0x01, 0xda, 0x24, wire, 0, 0],
            })
        );
    }
    assert_eq!(decode_door_lock_wire(DoorLockVariant::At6, 6), None);
    assert_eq!(
        encode_setting_tx(
            VehicleSettingKey::DoorLockMode,
            Int(5),
            Some(DoorLockVariant::At5)
        ),
        None
    );
    assert_eq!(
        encode_setting_tx(
            VehicleSettingKey::DoorLockMode,
            Int(3),
            Some(DoorLockVariant::Mt)
        ),
        None
    );
    assert_eq!(
        encode_setting_tx(
            VehicleSettingKey::DoorLockMode,
            Int(2),
            Some(DoorLockVariant::Mt)
        ),
        Some(HwBusCommand::SetVehicleSetting {
            msg_id: MSG_RBCM_CUSTOMIZE_TX,
            len: 6,
            payload: [0xdd, 0x11, 0x01, 0xdd, 0x1a, 3, 0, 0],
        })
    );
}

#[test]
fn hud_units_and_bonus_keys_round_trip_wire_encodings() {
    for h in -13..=13 {
        let wire = (14 - h) as u8;
        assert_eq!(
            decode_setting_wire(VehicleSettingKey::HudHeight, wire, None),
            Some(Int(h))
        );
        assert_eq!(
            encode_setting_tx(VehicleSettingKey::HudHeight, Int(h), None),
            Some(HwBusCommand::SetVehicleSetting {
                msg_id: MSG_HUD_SETTINGS_TX,
                len: 3,
                payload: [0xdd, 0x5c, wire, 0, 0, 0, 0, 0],
            })
        );
    }
    assert_eq!(
        decode_setting_wire(VehicleSettingKey::HudAutoBrightness, 0, None),
        Some(Bool(true))
    );
    assert_eq!(
        decode_setting_wire(VehicleSettingKey::HudAutoBrightness, 1, None),
        Some(Bool(false))
    );
    assert_eq!(
        encode_setting_tx(VehicleSettingKey::HudAutoBrightness, Bool(true), None),
        Some(HwBusCommand::SetVehicleSetting {
            msg_id: MSG_HUD_SETTINGS_TX,
            len: 3,
            payload: [0xdd, 0x5f, 0, 0, 0, 0, 0, 0],
        })
    );
    assert_eq!(
        encode_setting_tx(VehicleSettingKey::HudAutoBrightness, Bool(false), None),
        Some(HwBusCommand::SetVehicleSetting {
            msg_id: MSG_HUD_SETTINGS_TX,
            len: 3,
            payload: [0xdd, 0x5f, 1, 0, 0, 0, 0, 0],
        })
    );
    assert_eq!(hud_brightness_pct_to_step(0), Some((-20, 0)));
    assert_eq!(hud_brightness_pct_to_step(50), Some((0, 20)));
    assert_eq!(hud_brightness_pct_to_step(100), Some((20, 40)));
    assert_eq!(hud_brightness_pct_to_step(101), None);
    assert_eq!(
        encode_setting_tx(VehicleSettingKey::HudCalibration, Int(-2), None),
        Some(HwBusCommand::SetVehicleSetting {
            msg_id: MSG_HUD_SETTINGS_TX,
            len: 3,
            payload: [0xdd, 0x5e, 0, 0, 0, 0, 0, 0],
        })
    );
    assert_eq!(
        encode_setting_tx(VehicleSettingKey::HudTilt, Int(3), None),
        Some(HwBusCommand::SetVehicleSetting {
            msg_id: MSG_HUD_SETTINGS_TX,
            len: 3,
            payload: [0xd9, 0x1c, 6, 0, 0, 0, 0, 0],
        })
    );
    assert_eq!(
        encode_setting_tx(VehicleSettingKey::DistanceUnitMiles, Bool(false), None),
        Some(HwBusCommand::SetVehicleSetting {
            msg_id: MSG_CMU_CONTROL_TX,
            len: 3,
            payload: [0xdd, 0x4c, 1, 0, 0, 0, 0, 0],
        })
    );
    assert_eq!(
        encode_setting_tx(VehicleSettingKey::TempUnitFahrenheit, Bool(true), None),
        Some(HwBusCommand::SetVehicleSetting {
            msg_id: MSG_CMU_CONTROL_TX,
            len: 3,
            payload: [0xdd, 0x4e, 2, 0, 0, 0, 0, 0],
        })
    );
    assert_eq!(
        encode_setting_tx(VehicleSettingKey::DrlEnabled, Bool(true), None),
        Some(HwBusCommand::SetVehicleSetting {
            msg_id: MSG_RBCM_CUSTOMIZE_TX,
            len: 6,
            payload: [0xdd, 0x11, 0x01, 0xdd, 0x19, 2, 0, 0],
        })
    );
    assert_eq!(
        encode_setting_tx(VehicleSettingKey::ComingHomeLightSec, Int(90), None),
        Some(HwBusCommand::SetVehicleSetting {
            msg_id: MSG_RBCM_CUSTOMIZE_TX,
            len: 6,
            payload: [0xdd, 0x11, 0x01, 0xda, 0x22, 4, 0, 0],
        })
    );
    assert_eq!(
        encode_setting_tx(VehicleSettingKey::LeavingHomeLight, Bool(true), None),
        Some(HwBusCommand::SetVehicleSetting {
            msg_id: MSG_RBCM_CUSTOMIZE_TX,
            len: 6,
            payload: [0xdd, 0x11, 0x01, 0xda, 0x23, 2, 0, 0],
        })
    );
    assert_eq!(
        encode_setting_tx(VehicleSettingKey::AfsEnabled, Bool(true), None),
        Some(HwBusCommand::SetVehicleSetting {
            msg_id: MSG_HEC_CUSTOMIZE_TX,
            len: 6,
            payload: [0xdd, 0x76, 0x01, 0xdf, 0x51, 2, 0, 0],
        })
    );
    assert_eq!(VehicleSettingKey::AfsEnabled.mask_bit(), 1u32 << 31);
}

#[test]
fn echo_guard_450ms_suppresses_stale_rx_releases_early_on_match_and_reconciles_on_expiry() {
    let mut ctrl = VehicleSettingsController::new(true, false);
    let init = ctrl.on_rx(
        &VehicleSettingsBusDelta {
            ssu_walk_away_lock: Some(2),
            ..VehicleSettingsBusDelta::default()
        },
        1_000,
    );
    assert!(init.hello_changed);
    assert_eq!(
        ctrl.cached_value(VehicleSettingKey::WalkAwayLock),
        Some(Bool(true))
    );

    let (k, _, cmd) = ctrl
        .try_write(
            VehicleSettingKey::WalkAwayLock,
            "",
            Bool(false),
            parked_ctx(2_000),
        )
        .unwrap();
    assert_eq!(k, VehicleSettingKey::WalkAwayLock);
    assert_eq!(
        cmd,
        HwBusCommand::SetVehicleSetting {
            msg_id: MSG_SSU_CUSTOMIZE_TX,
            len: 6,
            payload: [0xdd, 0x83, 0x01, 0xdd, 0x84, 1, 0, 0],
        }
    );

    let stale1 = ctrl.on_rx(
        &VehicleSettingsBusDelta {
            ssu_walk_away_lock: Some(2),
            ..VehicleSettingsBusDelta::default()
        },
        2_100,
    );
    assert!(stale1.events.is_empty());
    assert_eq!(
        ctrl.cached_value(VehicleSettingKey::WalkAwayLock),
        Some(Bool(false))
    );

    let stale2 = ctrl.on_rx(
        &VehicleSettingsBusDelta {
            ssu_walk_away_lock: Some(2),
            ..VehicleSettingsBusDelta::default()
        },
        2_449,
    );
    assert!(stale2.events.is_empty());

    let expired = ctrl.on_rx(
        &VehicleSettingsBusDelta {
            ssu_walk_away_lock: Some(2),
            ..VehicleSettingsBusDelta::default()
        },
        2_450,
    );
    assert_eq!(expired.events.len(), 1);
    assert_eq!(
        ctrl.cached_value(VehicleSettingKey::WalkAwayLock),
        Some(Bool(true))
    );

    let _ = ctrl
        .try_write(
            VehicleSettingKey::WalkAwayLock,
            "",
            Bool(false),
            parked_ctx(3_000),
        )
        .unwrap();
    let matched = ctrl.on_rx(
        &VehicleSettingsBusDelta {
            ssu_walk_away_lock: Some(1),
            ..VehicleSettingsBusDelta::default()
        },
        3_100,
    );
    assert!(matched.events.is_empty());
    let next_change = ctrl.on_rx(
        &VehicleSettingsBusDelta {
            ssu_walk_away_lock: Some(2),
            ..VehicleSettingsBusDelta::default()
        },
        3_150,
    );
    assert_eq!(next_change.events.len(), 1);
}

#[test]
fn rapid_multi_step_and_hud_brightness_echo_guard_and_door_lock_trim_bounds() {
    let mut ctrl = VehicleSettingsController::new(true, true);
    let _ = ctrl.sync_hud_equipment(true, Some(0), true, 100);
    let _ = ctrl.on_rx(
        &VehicleSettingsBusDelta {
            hud_height_raw: Some(16),     // 14 - 16 = -2
            hud_brightness_raw: Some(10), // 10 - 20 = -10
            rbcm_mt_door_lock: Some(2),   // MT mode 1, bounds 0..=2
            ..VehicleSettingsBusDelta::default()
        },
        200,
    );

    // Exact per-trim DoorLockMode bounds advertised in descriptors (MT = 0..=2).
    let mt_desc = ctrl
        .descriptors()
        .into_iter()
        .find(|d| d.key_id == VehicleSettingKey::DoorLockMode)
        .expect("DoorLockMode descriptor");
    assert_eq!((mt_desc.min_value, mt_desc.max_value), (Some(0), Some(2)));

    // Discovering AT5 updates bounds (0..=4) and triggers hello_changed!
    let at5 = ctrl.on_rx(
        &VehicleSettingsBusDelta {
            rbcm_at5_door_lock: Some(3),
            ..VehicleSettingsBusDelta::default()
        },
        250,
    );
    assert!(at5.hello_changed);
    let at5_desc = ctrl
        .descriptors()
        .into_iter()
        .find(|d| d.key_id == VehicleSettingKey::DoorLockMode)
        .unwrap();
    assert_eq!((at5_desc.min_value, at5_desc.max_value), (Some(0), Some(4)));

    // Rapid multi-step HudHeight (-2 -> -1 -> 0 -> +1) suppresses stale -2 RX across extended guard.
    for (step, ts) in [(-1, 1_000u64), (0, 1_120), (1, 1_240)] {
        let _ = ctrl
            .try_write(VehicleSettingKey::HudHeight, "", Int(step), parked_ctx(ts))
            .unwrap();
        let stale = ctrl.on_rx(
            &VehicleSettingsBusDelta {
                hud_height_raw: Some(16), // stale -2
                ..VehicleSettingsBusDelta::default()
            },
            ts + 40,
        );
        assert!(stale.events.is_empty());
        assert_eq!(
            ctrl.cached_value(VehicleSettingKey::HudHeight),
            Some(Int(step))
        );
    }
    // Stale RX at 1_240 + 449 still suppressed; matching +1 (wire 13) releases early!
    assert!(ctrl
        .on_rx(
            &VehicleSettingsBusDelta {
                hud_height_raw: Some(16),
                ..VehicleSettingsBusDelta::default()
            },
            1_689,
        )
        .events
        .is_empty());
    assert!(ctrl
        .on_rx(
            &VehicleSettingsBusDelta {
                hud_height_raw: Some(13),
                ..VehicleSettingsBusDelta::default()
            },
            1_690,
        )
        .events
        .is_empty());

    // CmdSetHudBrightness 75% (+10, wire 30) sets 450 ms echo guard, cleared by clear_pending_tx().
    let (cmd, ev) = ctrl.record_hud_brightness_pct_tx(75, 2_000).unwrap();
    assert_eq!(
        cmd,
        HwBusCommand::SetVehicleSetting {
            msg_id: MSG_HUD_SETTINGS_TX,
            len: 3,
            payload: [0xdd, 0x60, 30, 0, 0, 0, 0, 0],
        }
    );
    assert!(matches!(
        ev,
        Some(HalEvent::VehicleSetting {
            key_id: VehicleSettingKey::HudBrightness,
            value: Int(10),
            ..
        })
    ));
    assert!(ctrl
        .on_rx(
            &VehicleSettingsBusDelta {
                hud_brightness_raw: Some(10),
                ..VehicleSettingsBusDelta::default()
            },
            2_200,
        )
        .events
        .is_empty());
    ctrl.clear_pending_tx();
    let after_clear = ctrl.on_rx(
        &VehicleSettingsBusDelta {
            hud_brightness_raw: Some(10),
            ..VehicleSettingsBusDelta::default()
        },
        2_250,
    );
    assert_eq!(after_clear.events.len(), 1);
    assert_eq!(
        ctrl.cached_value(VehicleSettingKey::HudBrightness),
        Some(Int(-10))
    );
}

#[test]
fn unit_inhibit_whud_tilt_gating_kill_switch_and_key_mismatch_fail_closed() {
    let mut ctrl = VehicleSettingsController::new(false, true);
    let s1 = ctrl.on_rx(
        &VehicleSettingsBusDelta {
            dist_unit_cfg: Some(2),
            dist_unit_actl: Some(0),
            temp_unit_cfg: Some(1),
            temp_unit_actl: Some(1),
            ..VehicleSettingsBusDelta::default()
        },
        100,
    );
    assert!(s1.hello_changed);
    assert_ne!(
        ctrl.verified_bcm_mask() & VehicleSettingKey::DistanceUnitMiles.mask_bit(),
        0
    );
    assert_eq!(
        ctrl.verified_bcm_mask() & VehicleSettingKey::TempUnitFahrenheit.mask_bit(),
        0
    );
    assert_eq!(
        ctrl.try_write(
            VehicleSettingKey::DistanceUnitMiles,
            "",
            Bool(false),
            SettingWriteContext {
                reverse_active: false,
                ignition_active: true,
                is_parked: false,
                now_ms: 110,
            }
        ),
        Err((
            AckStatus::DisabledByPolicy,
            "vehicle setting live TX disabled by policy"
        ))
    );
    let s2 = ctrl.on_rx(
        &VehicleSettingsBusDelta {
            dist_unit_actl: Some(1),
            ..VehicleSettingsBusDelta::default()
        },
        120,
    );
    assert!(s2.hello_changed);
    assert_eq!(
        ctrl.verified_bcm_mask() & VehicleSettingKey::DistanceUnitMiles.mask_bit(),
        0
    );

    ctrl.sync_policy(true, true);
    let h1 = ctrl.sync_hud_equipment(true, Some(0), true, 125);
    assert!(h1.hello_changed);
    assert_eq!(
        ctrl.verified_bcm_mask() & VehicleSettingKey::HudTilt.mask_bit(),
        0
    );
    let r0 = ctrl.on_rx(
        &VehicleSettingsBusDelta {
            hud_rotation_raw: Some(0),
            ..VehicleSettingsBusDelta::default()
        },
        130,
    );
    assert!(!r0.hello_changed);
    let r_whud = ctrl.sync_hud_equipment(true, Some(2), true, 135);
    assert!(r_whud.hello_changed);
    assert_ne!(
        ctrl.verified_bcm_mask() & VehicleSettingKey::HudTilt.mask_bit(),
        0
    );
    assert_eq!(ctrl.cached_value(VehicleSettingKey::HudTilt), Some(Int(-3)));
    assert_eq!(
        ctrl.try_write(
            VehicleSettingKey::HudHeight,
            "hud_tilt",
            Int(0),
            parked_ctx(140)
        ),
        Err((
            AckStatus::BadRequest,
            "vehicle setting key_id and key string mismatch"
        ))
    );
}

#[test]
fn pre_discovery_0134_and_1byte_hud_readbacks_hydrate_on_0124_equipped_and_ignore_when_unequipped()
{
    let mut ctrl = VehicleSettingsController::new(true, true);
    let pre = ctrl.on_rx(
        &VehicleSettingsBusDelta {
            hud_active: Some(false),
            hud_type: Some(0),
            hud_height_raw: Some(11),
            hud_brightness_raw: Some(25),
            hud_calibration_raw: Some(3),
            hud_auto_brightness_raw: Some(1),
            ..VehicleSettingsBusDelta::default()
        },
        200,
    );
    assert!(!pre.hello_changed);
    assert!(pre.events.is_empty());
    assert_eq!(ctrl.verified_bcm_mask(), 0);

    let prom = ctrl.sync_hud_equipment(true, None, true, 300);
    assert!(prom.hello_changed);
    assert_eq!(
        ctrl.cached_value(VehicleSettingKey::HudActive),
        Some(Bool(false))
    );
    assert_eq!(
        ctrl.cached_value(VehicleSettingKey::HudHeight),
        Some(Int(3))
    );
    assert_eq!(
        ctrl.cached_value(VehicleSettingKey::HudBrightness),
        Some(Int(5))
    );
    assert_eq!(
        ctrl.cached_value(VehicleSettingKey::HudCalibration),
        Some(Int(1))
    );
    assert_eq!(
        ctrl.cached_value(VehicleSettingKey::HudAutoBrightness),
        Some(Bool(false))
    );
    assert_eq!(prom.events.len(), 5);

    let mut no_hud = VehicleSettingsController::new(true, false);
    let _ = no_hud.on_rx(
        &VehicleSettingsBusDelta {
            hud_active: Some(false),
            hud_type: Some(0),
            hud_height_raw: Some(14),
            ..VehicleSettingsBusDelta::default()
        },
        400,
    );
    let dem = no_hud.sync_hud_equipment(false, None, false, 500);
    assert!(!dem.hello_changed);
    assert!(dem.events.is_empty());
    assert_eq!(no_hud.verified_bcm_mask(), 0);
}
