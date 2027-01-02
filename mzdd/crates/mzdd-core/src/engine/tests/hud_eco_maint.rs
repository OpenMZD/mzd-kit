// SPDX-License-Identifier: GPL-3.0-or-later
use super::*;
use crate::bus::{HwBusCommand, HwBusEvent};
use crate::prefs::HwPrefs;
use crate::reverse::DualSourceReverse;
use crate::tuner::OemBusTxPolicy;
use mzd_protocol::*;
use std::sync::Arc;

#[test]
fn hud_auto_detect_prefs_persistence_tx_and_safety_auto_clears() {
    use mzd_protocol::HudGuidanceSource;

    let dir = std::env::temp_dir().join(format!("mzd-w27-hud-engine-test-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let prefs_path = dir.join("hw-prefs.cfg");

    // 1. Fresh default engine starts fail-closed (Unsupported, hud_live_tx=false, ZERO TX).
    let rev = Arc::new(DualSourceReverse::new());
    let mut eng = MzdCoreEngine::new(
        EngineConfig {
            hw_prefs_path: Some(prefs_path.clone()),
            region: VehicleRegion::Europe,
            ..EngineConfig::default()
        },
        Arc::clone(&rev),
    );
    assert_eq!(eng.oem.policy.hud_support, CapabilitySupport::Unsupported);
    assert!(!eng.oem.policy.hud_live_tx);
    let (ack_un, out_un) = eng.handle_command(
        HalCommand::SetHudNav {
            source: HudGuidanceSource::Carplay,
            maneuver: "Right".to_string(),
            distance_m: 400,
            road: Some("Main St".to_string()),
            speed_limit_kph: Some(89),
        },
        100,
    );
    assert_eq!(ack_un.status, AckStatus::Unsupported);
    assert!(out_un.bus_tx.is_empty());

    // 2. Passive 0x0124 reports equipped=true + Imperial (dist_unit_cfg=2) -> promotes & persists!
    let det_out = eng.on_bus_events(
        &[HwBusEvent::HudEquipment {
            equipped: Some(true),
            active: None,
            hud_type: None,
            version_status: Some(1),
            dist_unit_cfg: Some(2),
        }],
        200,
    );
    assert!(det_out.persistence.hw_prefs);
    assert_eq!(eng.oem.policy.hud_support, CapabilitySupport::Verified);
    assert!(eng.oem.policy.hud_live_tx);
    assert!(eng.build_hello().has_hud);
    assert!(eng.build_hello().hud_live_tx_enabled);
    eng.export_hw_prefs().save_file_atomic(&prefs_path).unwrap();

    // 3. Cold-boot reload from persisted hw-prefs pre-enables HUD immediately!
    let mut cold = MzdCoreEngine::new(
        EngineConfig {
            hw_prefs_path: Some(prefs_path.clone()),
            region: VehicleRegion::NorthAmerica,
            ..EngineConfig::default()
        },
        Arc::new(DualSourceReverse::new()),
    );
    assert_eq!(cold.oem.policy.hud_support, CapabilitySupport::Verified);
    assert!(cold.oem.policy.hud_live_tx);
    assert!(cold.build_hello().has_hud);
    // Non-HUD 0x0124 demotes back to Unsupported and persists hud_equipped=Some(false)!
    let demote = cold.on_bus_events(
        &[HwBusEvent::HudEquipment {
            equipped: Some(false),
            active: None,
            hud_type: None,
            version_status: Some(0),
            dist_unit_cfg: Some(1),
        }],
        300,
    );
    assert!(demote.persistence.hw_prefs);
    assert_eq!(cold.oem.policy.hud_support, CapabilitySupport::Unsupported);
    assert!(!cold.oem.policy.hud_live_tx);
    assert_eq!(cold.export_hw_prefs().hud_equipped, Some(false));

    // 4. Forced bench override (`hud_live_tx_forced=true`) ignores non-HUD 0x0124 demotion!
    assert_hud_forced_override();

    // 5. SetHudNav from primary Guest (cid=1) emits 0x0132 + DE5E (Imperial from 0x0124!) + DE5F;
    //    secondary CLI (cid=2) disconnect MUST NOT clear primary Guest's HUD!
    assert_hud_nav_tx_and_safety_auto_clears(&mut eng);

    let _ = std::fs::remove_dir_all(&dir);
}

fn assert_hud_forced_override() {
    let mut forced = MzdCoreEngine::new(
        EngineConfig {
            hw: EngineHardwareCaps {
                has_hud: true,
                hud_live_tx_forced: true,
                ..Default::default()
            },
            oem_policy: OemBusTxPolicy {
                hud_support: CapabilitySupport::Verified,
                hud_live_tx: true,
                bcm_live_tx: false,
            },
            ..EngineConfig::default()
        },
        Arc::new(DualSourceReverse::new()),
    );
    let _ = forced.on_bus_events(
        &[HwBusEvent::HudEquipment {
            equipped: Some(false),
            active: None,
            hud_type: None,
            version_status: None,
            dist_unit_cfg: None,
        }],
        350,
    );
    assert!(forced.oem.policy.hud_live_tx);
}

fn assert_hud_nav_tx_and_safety_auto_clears(eng: &mut MzdCoreEngine) {
    use mzd_protocol::HudGuidanceSource;
    let _ = eng.on_guest_count_changed(1, 350);
    let _ = eng.handle_command_from_peer(HalCommand::GuestReady { caps: 0 }, Some(1001), 1, 360);
    let (ack_nav, nav_out) = eng.handle_command_from_peer(
        HalCommand::SetHudNav {
            source: HudGuidanceSource::Carplay,
            maneuver: "Right".to_string(),
            distance_m: 403,
            road: Some("Main St".to_string()),
            speed_limit_kph: Some(89),
        },
        Some(1001),
        1,
        400,
    );
    assert_eq!(ack_nav.status, AckStatus::Ok);
    assert_eq!(nav_out.bus_tx.len(), 4); // 0x0132 + DE5E + 2x DE5F
    assert_eq!(
        nav_out.bus_tx[0],
        HwBusCommand::HudNaviSignal { state: 0x01 }
    );
    assert_eq!(
        nav_out.bus_tx[1],
        HwBusCommand::HudNavPrimary {
            dir_icon: 3,
            dist_x10: 3, // 0.3 mi (Imperial from 0x0124 overrides region=Europe!)
            dist_unit: crate::hud::HUD_DIST_UNIT_MILES,
            speed_limit: 55,
            speed_unit: crate::hud::HUD_SPEED_UNIT_MPH,
            sync_bit: 1,
        }
    );

    // Secondary utility client disconnect preserves active HUD!
    let util_disc = eng.on_peer_disconnected(2, false, true, 1, 450);
    assert!(util_disc.bus_tx.is_empty());
    assert!(eng.hud_tx.is_active());

    // Non-owner ClearHud(Guest) preserves CarPlay's active HUD!
    let (ack_other_clr, other_clr_out) = eng.handle_command_from_peer(
        HalCommand::ClearHud {
            source: HudGuidanceSource::Guest,
        },
        Some(1001),
        1,
        460,
    );
    assert_eq!(ack_other_clr.status, AckStatus::Ok);
    assert!(other_clr_out.bus_tx.is_empty());
    assert!(eng.hud_tx.is_active());

    assert_hud_safety_auto_clears_reverse_acc_and_disconnect(eng);
}

fn assert_hud_safety_auto_clears_reverse_acc_and_disconnect(eng: &mut MzdCoreEngine) {
    use mzd_protocol::HudGuidanceSource;
    // 6. Safety auto-clear (a): Reverse engaged clears HUD with exact 3-frame Clear sequence!
    let rev_out = eng.on_gpio43_edge(true, 500);
    let expected_clear = [
        HwBusCommand::HudNavPrimary {
            dir_icon: 0,
            dist_x10: 0,
            dist_unit: 0,
            speed_limit: 0,
            speed_unit: 0,
            sync_bit: 0,
        },
        HwBusCommand::HudNavStreetPage {
            page_info: crate::hud::HUD_EMPTY_STREET_PAGE_INFO,
            sync_bit: 0,
            chars: [0; 5],
        },
        HwBusCommand::HudClearLanes,
    ];
    assert!(
        rev_out.bus_tx.windows(3).any(|w| w == expected_clear),
        "Reverse must emit exact 3-frame HUD clear sequence: {:?}",
        rev_out.bus_tx
    );
    assert!(!eng.hud_tx.is_active());
    assert_eq!(eng.oem.hud_owner(), None);
    let _ = eng.on_gpio43_edge(false, 600);

    // Re-activate HUD, then test safety auto-clear (b): ACC-OFF clears HUD & resets navi signal!
    let (ack_nav2, _) = eng.handle_command_from_peer(
        HalCommand::SetHudNav {
            source: HudGuidanceSource::Carplay,
            maneuver: "Left".to_string(),
            distance_m: 150,
            road: Some("Oak Ave".to_string()),
            speed_limit_kph: None,
        },
        Some(1001),
        1,
        700,
    );
    assert_eq!(ack_nav2.status, AckStatus::Ok);
    assert!(eng.hud_tx.is_active());
    let acc_off_out = eng.on_gpio106_acc(false, 800);
    assert!(acc_off_out.bus_tx.contains(&HwBusCommand::HudClearLanes));
    assert!(!eng.hud_tx.is_active());
    assert!(!eng.hud_tx.navi_signal_sent());

    // Restore ACC-ON -> re-activate HUD -> test safety auto-clear (c): primary Guest disconnect!
    let _ = eng.on_gpio106_acc(true, 900);
    let (ack_nav3, nav3_out) = eng.handle_command_from_peer(
        HalCommand::SetHudNav {
            source: HudGuidanceSource::Carplay,
            maneuver: "Straight".to_string(),
            distance_m: 1_000,
            road: Some("US-1".to_string()),
            speed_limit_kph: None,
        },
        Some(1001),
        1,
        1_000,
    );
    assert_eq!(ack_nav3.status, AckStatus::Ok);
    assert_eq!(
        nav3_out.bus_tx[0],
        HwBusCommand::HudNaviSignal { state: 0x01 },
        "must re-emit 0x0132 DD58 0x01 after ACC-OFF wake"
    );
    let disc_out = eng.on_peer_disconnected(1, true, false, 0, 1_100);
    assert_eq!(disc_out.bus_tx.len(), 3);
    assert_eq!(disc_out.bus_tx[2], HwBusCommand::HudClearLanes);
    assert!(!eng.hud_tx.is_active());

    let log = dump_flight_log(eng, 1_200);
    assert!(log.contains("hud_hw equipped=Some(true)"), "{log}");
    assert!(
        log.contains("hud_nav_tx icon=3 dist=3u2 spd=55u1 sync=1 street=\"Main St\""),
        "{log}"
    );
    assert!(log.contains("hud_nav_clear reason=reverse"), "{log}");
    assert!(log.contains("hud_nav_clear reason=acc_off"), "{log}");
    assert!(
        log.contains("hud_nav_clear reason=guest_disconnect"),
        "{log}"
    );
}

fn write_sample_hud_prefs_file(prefs_path: &std::path::Path) {
    let mut eng = MzdCoreEngine::new(
        EngineConfig {
            hw_prefs_path: Some(prefs_path.to_path_buf()),
            ..EngineConfig::default()
        },
        Arc::new(DualSourceReverse::new()),
    );
    let _ = eng.on_bus_events(
        &[
            HwBusEvent::BusHello,
            HwBusEvent::HudEquipment {
                equipped: Some(true),
                active: Some(true),
                hud_type: Some(0),
                version_status: Some(1),
                dist_unit_cfg: Some(2),
            },
            HwBusEvent::IgnitionChanged(IgnitionState::Run),
        ],
        100,
    );
    for (idx, (key, val)) in [
        (
            VehicleSettingKey::HudActive,
            VehicleSettingValue::Bool(true),
        ),
        (VehicleSettingKey::HudHeight, VehicleSettingValue::Int(4)),
        (
            VehicleSettingKey::HudAutoBrightness,
            VehicleSettingValue::Bool(false),
        ),
        (
            VehicleSettingKey::HudCalibration,
            VehicleSettingValue::Int(-1),
        ),
        (
            VehicleSettingKey::HudBrightness,
            VehicleSettingValue::Int(-8),
        ),
    ]
    .into_iter()
    .enumerate()
    {
        let (ack, out) = eng.handle_command(
            HalCommand::SetVehicleSetting {
                key_id: key,
                key: String::new(),
                value: val,
            },
            200 + idx as u64 * 10,
        );
        assert_eq!(ack.status, AckStatus::Ok);
        assert!(out.persistence.hw_prefs);
    }
    let (ack_pct, out_pct) = eng.handle_command(HalCommand::SetHudBrightness { percent: 25 }, 300);
    assert_eq!(ack_pct.status, AckStatus::Ok);
    assert!(out_pct.persistence.hw_prefs);
    let exported = eng.export_hw_prefs();
    assert_eq!(exported.hud_active, Some(true));
    assert_eq!(exported.hud_height, Some(4));
    assert_eq!(exported.hud_auto_brightness, Some(false));
    assert_eq!(exported.hud_calibration, Some(-1));
    assert_eq!(exported.hud_brightness, Some(-10));
    exported.save_file_atomic(prefs_path).unwrap();
}

#[test]
fn hud_settings_persist_across_reboot_and_sync_once_on_ig_on() {
    let dir = std::env::temp_dir().join(format!("mzd-hud-persist-test-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let prefs_path = dir.join("hw-prefs.cfg");
    write_sample_hud_prefs_file(&prefs_path);

    // 2. Cold boot from saved hw-prefs.cfg on real HUD car: initial_events immediately report
    //    saved values, and live 0x0124 confirmation unlocks one-shot IG-ON non-Reverse replay!
    let rev = Arc::new(DualSourceReverse::new());
    let mut cold = MzdCoreEngine::new(
        EngineConfig {
            hw_prefs_path: Some(prefs_path),
            ..EngineConfig::default()
        },
        Arc::clone(&rev),
    );
    let init = cold.initial_events(0);
    assert!(init.iter().any(|e| matches!(
        e,
        HalEvent::VehicleSetting {
            key_id: VehicleSettingKey::HudBrightness,
            value: VehicleSettingValue::Int(-10),
            ..
        }
    )));
    assert!(init.iter().any(|e| matches!(
        e,
        HalEvent::VehicleSetting {
            key_id: VehicleSettingKey::HudHeight,
            value: VehicleSettingValue::Int(4),
            ..
        }
    )));

    // Pre-IG-ON (ACC only) & Reverse inhibit 0x0133 boot sync; stale RX cannot overwrite prefs!
    let pre_acc = cold.on_bus_events(
        &[
            HwBusEvent::BusHello,
            HwBusEvent::HudEquipment {
                equipped: Some(true),
                active: Some(false),
                hud_type: Some(0),
                version_status: Some(1),
                dist_unit_cfg: Some(2),
            },
            HwBusEvent::IgnitionChanged(IgnitionState::Acc),
            HwBusEvent::VehicleSettingsRx(crate::bus::VehicleSettingsBusDelta {
                hud_height_raw: Some(14),
                hud_brightness_raw: Some(20),
                ..Default::default()
            }),
        ],
        400,
    );
    assert!(hud_0133_tx(&pre_acc.bus_tx).is_empty());
    assert_eq!(cold.export_hw_prefs().hud_brightness, Some(-10));

    let _ = cold.on_gpio43_edge(true, 450);
    let ig_in_rev = cold.on_bus_events(&[HwBusEvent::IgnitionChanged(IgnitionState::Run)], 500);
    assert!(hud_0133_tx(&ig_in_rev.bus_tx).is_empty());

    // Exiting Reverse under IG-ON fires the exact 5-frame 0x0133 replay strictly once!
    let sync_out = cold.on_gpio43_edge(false, 600);
    assert_eq!(
        hud_0133_tx(&sync_out.bus_tx),
        vec![
            [0xdd, 0x5d, 1],
            [0xdd, 0x5c, 10],
            [0xdd, 0x5f, 1],
            [0xdd, 0x5e, 1],
            [0xdd, 0x60, 10],
        ]
    );
    let log = dump_flight_log(&mut cold, 650);
    assert!(log.contains("hud_prefs_boot_sync count=5"), "{log}");

    // Subsequent IG-ON/BusHello events MUST NOT re-emit duplicate 0x0133 frames.
    let dup = cold.on_bus_events(
        &[
            HwBusEvent::BusHello,
            HwBusEvent::IgnitionChanged(IgnitionState::Run),
        ],
        700,
    );
    assert!(hud_0133_tx(&dup.bus_tx).is_empty());
    let _ = std::fs::remove_dir_all(&dir);
}

fn hud_0133_tx(cmds: &[HwBusCommand]) -> Vec<[u8; 3]> {
    cmds.iter()
        .filter_map(|c| match *c {
            HwBusCommand::SetVehicleSetting {
                msg_id: 0x0133,
                len: 3,
                payload,
            } => Some([payload[0], payload[1], payload[2]]),
            _ => None,
        })
        .collect()
}

#[test]
fn hud_persisted_prefs_require_live_0124_and_never_tx_on_non_hud_or_empty_prefs() {
    use crate::prefs::HwPrefs;

    let dir = std::env::temp_dir().join(format!("mzd-hud-guard-test-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let copied_path = dir.join("copied-hw-prefs.cfg");
    HwPrefs {
        hud_equipped: Some(true),
        hud_active: Some(true),
        hud_brightness: Some(-10),
        ..HwPrefs::default()
    }
    .save_file_atomic(&copied_path)
    .unwrap();

    // Copied SD card booted on a non-HUD car: ZERO 0x0133 TX before live 0x0124, and demoted cleanly.
    let mut non_hud = MzdCoreEngine::new(
        EngineConfig {
            hw_prefs_path: Some(copied_path),
            ..EngineConfig::default()
        },
        Arc::new(DualSourceReverse::new()),
    );
    let pre_live = non_hud.on_bus_events(
        &[
            HwBusEvent::BusHello,
            HwBusEvent::IgnitionChanged(IgnitionState::Run),
        ],
        100,
    );
    assert!(hud_0133_tx(&pre_live.bus_tx).is_empty());
    // Early user 0x0133 commands while still in PersistedOnly MUST be refused (0 speculative TX!).
    let (ack_set, out_set) = non_hud.handle_command(
        HalCommand::SetVehicleSetting {
            key_id: VehicleSettingKey::HudBrightness,
            key: String::new(),
            value: VehicleSettingValue::Int(4),
        },
        104,
    );
    assert_eq!(ack_set.status, AckStatus::BlockedByInterlock);
    assert!(hud_0133_tx(&out_set.bus_tx).is_empty());
    let (ack_pct, out_pct) =
        non_hud.handle_command(HalCommand::SetHudBrightness { percent: 50 }, 106);
    assert_eq!(ack_pct.status, AckStatus::BlockedByInterlock);
    assert!(hud_0133_tx(&out_pct.bus_tx).is_empty());
    let demoted = non_hud.on_bus_events(
        &[HwBusEvent::HudEquipment {
            equipped: Some(false),
            active: None,
            hud_type: None,
            version_status: None,
            dist_unit_cfg: None,
        }],
        110,
    );
    assert!(hud_0133_tx(&demoted.bus_tx).is_empty());
    assert!(!non_hud.oem.settings.has_pending_hud_boot_sync());
    assert!(demoted.persistence.hw_prefs);

    // Legacy hw-prefs.cfg with NO saved HUD settings emits zero 0x0133 frames even after live 0x0124.
    let legacy_path = dir.join("legacy-hw-prefs.cfg");
    HwPrefs {
        hud_equipped: Some(true),
        ..HwPrefs::default()
    }
    .save_file_atomic(&legacy_path)
    .unwrap();
    let mut no_saved = MzdCoreEngine::new(
        EngineConfig {
            hw_prefs_path: Some(legacy_path),
            ..EngineConfig::default()
        },
        Arc::new(DualSourceReverse::new()),
    );
    let quiet = no_saved.on_bus_events(
        &[
            HwBusEvent::BusHello,
            HwBusEvent::HudEquipment {
                equipped: Some(true),
                active: Some(true),
                hud_type: Some(0),
                version_status: Some(1),
                dist_unit_cfg: Some(2),
            },
            HwBusEvent::IgnitionChanged(IgnitionState::Run),
        ],
        200,
    );
    assert!(hud_0133_tx(&quiet.bus_tx).is_empty());
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn maintenance_action_safety_interlocks_and_flight_logging() {
    use mzd_protocol::{
        MaintenanceAction, MAINT_ACTION_POLL_ENGINE_CONF, MAINT_ACTION_RESET_OIL_DETERIORATION,
        MAINT_ACTION_SET_SCHEDULED_DIST,
    };

    let rev = Arc::new(DualSourceReverse::new());
    let mut eng = MzdCoreEngine::new(EngineConfig::default(), rev);

    // 1. Unknown action fails closed with InvalidValue and ZERO bus TX.
    let (ack_unk, out_unk) = eng.handle_command(
        HalCommand::MaintenanceAction(MaintenanceAction {
            action: 9,
            value_u8: 0,
            distance_u32: 0,
        }),
        100,
    );
    assert_eq!(ack_unk.status, AckStatus::InvalidValue);
    assert!(out_unk.bus_tx.is_empty());

    // 2. Reverse inhibits write actions (`InhibitedByReverse`) while allowing read-only poll.
    let _ = eng.on_gpio43_edge(true, 200);
    let (ack_rev_w, out_rev_w) = eng.handle_command(
        HalCommand::MaintenanceAction(MaintenanceAction {
            action: MAINT_ACTION_RESET_OIL_DETERIORATION,
            value_u8: 0,
            distance_u32: 0,
        }),
        210,
    );
    assert_eq!(ack_rev_w.status, AckStatus::InhibitedByReverse);
    assert!(out_rev_w.bus_tx.is_empty());

    let (ack_rev_poll, out_rev_poll) = eng.handle_command(
        HalCommand::MaintenanceAction(MaintenanceAction {
            action: MAINT_ACTION_POLL_ENGINE_CONF,
            value_u8: 0,
            distance_u32: 0,
        }),
        220,
    );
    assert_eq!(ack_rev_poll.status, AckStatus::Ok);
    assert_eq!(
        out_rev_poll.bus_tx,
        vec![HwBusCommand::MaintenanceAction(MaintenanceAction {
            action: MAINT_ACTION_POLL_ENGINE_CONF,
            value_u8: 0,
            distance_u32: 0,
        })]
    );
    let _ = eng.on_gpio43_edge(false, 250);

    // 3. Moving (`speed_kph_x10 > 0`) blocks writes with `BlockedByInterlock` (poll still allowed).
    let _ = eng.on_bus_events(
        &[HwBusEvent::WheelSpeed {
            speed_kph_x10: 50,
            gear: mzd_protocol::VehicleGear::Drive,
        }],
        300,
    );
    let (ack_mv, out_mv) = eng.handle_command(
        HalCommand::MaintenanceAction(MaintenanceAction {
            action: MAINT_ACTION_SET_SCHEDULED_DIST,
            value_u8: 0,
            distance_u32: 10_000,
        }),
        310,
    );
    assert_eq!(ack_mv.status, AckStatus::BlockedByInterlock);
    assert!(out_mv.bus_tx.is_empty());

    let (ack_mv_poll, out_mv_poll) = eng.handle_command(
        HalCommand::MaintenanceAction(MaintenanceAction {
            action: MAINT_ACTION_POLL_ENGINE_CONF,
            value_u8: 0,
            distance_u32: 0,
        }),
        320,
    );
    assert_eq!(ack_mv_poll.status, AckStatus::Ok);
    assert_eq!(out_mv_poll.bus_tx.len(), 1);

    // Stop vehicle -> parked!
    let _ = eng.on_bus_events(
        &[HwBusEvent::WheelSpeed {
            speed_kph_x10: 0,
            gear: mzd_protocol::VehicleGear::Park,
        }],
        350,
    );

    // 4. ACC-OFF / stealth_dark / quiescing block writes with `BlockedByInterlock`.
    assert_maintenance_ig_interlocks_and_param_validation(&mut eng);
}

fn assert_maintenance_acc_and_ig_interlocks(eng: &mut MzdCoreEngine) {
    use mzd_protocol::{
        MaintenanceAction, MAINT_ACTION_POLL_ENGINE_CONF, MAINT_ACTION_RESET_OIL_DETERIORATION,
    };
    let _ = eng.on_gpio106_acc(false, 400);
    let (ack_acc, out_acc) = eng.handle_command(
        HalCommand::MaintenanceAction(MaintenanceAction {
            action: MAINT_ACTION_RESET_OIL_DETERIORATION,
            value_u8: 0,
            distance_u32: 0,
        }),
        410,
    );
    assert_eq!(ack_acc.status, AckStatus::BlockedByInterlock);
    assert!(out_acc.bus_tx.is_empty());
    let _ = eng.on_gpio106_acc(true, 450);

    // 4b. IG1 OFF (`Off`, `Acc`) and cranking (`Start`) MUST fail closed on writes
    //     (`BlockedByInterlock`, 0 bus TX) while read-only `PollEngineConf` stays allowed!
    for (idx, blocked_ign) in [IgnitionState::Off, IgnitionState::Acc, IgnitionState::Start]
        .iter()
        .copied()
        .enumerate()
    {
        let ts = 460 + (idx as u64) * 10;
        let _ = eng.on_bus_events(&[HwBusEvent::IgnitionChanged(blocked_ign)], ts);
        let (ack_ign, out_ign) = eng.handle_command(
            HalCommand::MaintenanceAction(MaintenanceAction {
                action: MAINT_ACTION_RESET_OIL_DETERIORATION,
                value_u8: 0,
                distance_u32: 0,
            }),
            ts + 2,
        );
        assert_eq!(
            ack_ign.status,
            AckStatus::BlockedByInterlock,
            "maintenance write must fail closed in {blocked_ign:?}"
        );
        assert!(out_ign.bus_tx.is_empty());

        let (ack_poll_ign, out_poll_ign) = eng.handle_command(
            HalCommand::MaintenanceAction(MaintenanceAction {
                action: MAINT_ACTION_POLL_ENGINE_CONF,
                value_u8: 0,
                distance_u32: 0,
            }),
            ts + 4,
        );
        assert_eq!(
            ack_poll_ign.status,
            AckStatus::Ok,
            "PollEngineConf must stay allowed in {blocked_ign:?}"
        );
        assert_eq!(out_poll_ign.bus_tx.len(), 1);
    }
}

fn assert_maintenance_ig_interlocks_and_param_validation(eng: &mut MzdCoreEngine) {
    use mzd_protocol::{
        MaintenanceAction, MAINT_ACTION_RESET_AVG_FUEL, MAINT_ACTION_RESET_OIL_CHANGE,
        MAINT_ACTION_RESET_OIL_DETERIORATION, MAINT_ACTION_RESET_SCHEDULED_MAINT,
        MAINT_ACTION_RESET_TIRE_ROTATION, MAINT_ACTION_SET_OIL_MONITOR_MODE,
        MAINT_ACTION_SET_SCHEDULED_DIST, MAINT_ACTION_SET_SCHEDULED_PERIOD, MAINT_SCHED_DIST_MAX,
    };
    assert_maintenance_acc_and_ig_interlocks(eng);

    // Transition to IgnitionState::Run (IG1 ON) so write validation & valid writes execute.
    let _ = eng.on_bus_events(&[HwBusEvent::IgnitionChanged(IgnitionState::Run)], 495);

    // 5. Invalid parameter values rejected fail-closed (`distance > 0x0001_FFFF`,
    //    `period == 31 || > 67`, `oil_mode != 1|2`, reset actions `4..=7` `> 1`).
    for bad in [
        MaintenanceAction {
            action: MAINT_ACTION_SET_SCHEDULED_DIST,
            value_u8: 0,
            distance_u32: MAINT_SCHED_DIST_MAX + 1,
        },
        MaintenanceAction {
            action: MAINT_ACTION_SET_SCHEDULED_PERIOD,
            value_u8: 31,
            distance_u32: 0,
        },
        MaintenanceAction {
            action: MAINT_ACTION_SET_SCHEDULED_PERIOD,
            value_u8: 68,
            distance_u32: 0,
        },
        MaintenanceAction {
            action: MAINT_ACTION_RESET_SCHEDULED_MAINT,
            value_u8: 2,
            distance_u32: 0,
        },
        MaintenanceAction {
            action: MAINT_ACTION_RESET_TIRE_ROTATION,
            value_u8: 2,
            distance_u32: 0,
        },
        MaintenanceAction {
            action: MAINT_ACTION_RESET_OIL_CHANGE,
            value_u8: 2,
            distance_u32: 0,
        },
        MaintenanceAction {
            action: MAINT_ACTION_SET_OIL_MONITOR_MODE,
            value_u8: 0,
            distance_u32: 0,
        },
        MaintenanceAction {
            action: MAINT_ACTION_SET_OIL_MONITOR_MODE,
            value_u8: 3,
            distance_u32: 0,
        },
        MaintenanceAction {
            action: MAINT_ACTION_RESET_AVG_FUEL,
            value_u8: 2,
            distance_u32: 0,
        },
    ] {
        let (ack_bad, out_bad) = eng.handle_command(HalCommand::MaintenanceAction(bad), 500);
        assert_eq!(ack_bad.status, AckStatus::InvalidValue, "for {bad:?}");
        assert!(out_bad.bus_tx.is_empty(), "for {bad:?}");
    }

    // Valid 17-bit max sentinel (`0x0001_FFFF`) succeeds on parked ACC-ON!
    let (ack_dist_max, out_dist_max) = eng.handle_command(
        HalCommand::MaintenanceAction(MaintenanceAction {
            action: MAINT_ACTION_SET_SCHEDULED_DIST,
            value_u8: 0,
            distance_u32: MAINT_SCHED_DIST_MAX,
        }),
        550,
    );
    assert_eq!(ack_dist_max.status, AckStatus::Ok);
    assert_eq!(out_dist_max.bus_tx.len(), 1);

    // 6. Valid parked ACC-ON write queues bus TX and logs loudly in FlightRecorder!
    let (ack_ok, out_ok) = eng.handle_command(
        HalCommand::MaintenanceAction(MaintenanceAction {
            action: MAINT_ACTION_RESET_OIL_DETERIORATION,
            value_u8: 0,
            distance_u32: 0,
        }),
        600,
    );
    assert_eq!(ack_ok.status, AckStatus::Ok);
    assert_eq!(out_ok.bus_tx.len(), 1);

    let log = dump_flight_log(eng, 650);
    assert!(
        log.contains("maint_tx action=ResetOilDeterioration"),
        "flight log must record executed maintenance TX:\n{log}"
    );
}

#[test]
fn ieloop_passive_promotion_persists_and_hydrates_frame1_across_cold_boot() {
    use crate::bus::EcoBusDelta;
    use mzd_protocol::{EEM_VALID_DCDC, EEM_VALID_EQUIP_FLAGS, EEM_VALID_REGEN_EQUIP};

    let dir = std::env::temp_dir().join(format!("mzd-w30-ieloop-prefs-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let prefs_path = dir.join("hw-prefs.cfg");

    // Boot 1 (no persisted hw-prefs.cfg yet): eco_snapshot starts empty.
    let cfg1 = EngineConfig {
        hw_prefs_path: Some(prefs_path.clone()),
        ..EngineConfig::default()
    };
    let mut eng1 = MzdCoreEngine::new(cfg1, Arc::new(DualSourceReverse::new()));
    assert!(eng1.eco.eco_snapshot().is_none());
    assert_eq!(eng1.export_hw_prefs().ieloop_equipped, None);

    // Passive 0x0153 DC-DC proof promotes i-ELOOP and requests hw-prefs persistence once.
    let out1 = eng1.on_bus_events(
        &[HwBusEvent::EcoUpdate(EcoBusDelta {
            dcdc_ctl_start: Some(false),
            dcdc_dir_cnnct_rly: Some(false),
            dcdc_out_u_rq: Some(107),
            dcdc_soc_chrg_over_u_rq: Some(31),
            is_continuous_tick: true,
            ..EcoBusDelta::default()
        })],
        1_000,
    );
    assert!(out1.persistence.hw_prefs);
    assert_eq!(eng1.export_hw_prefs().ieloop_equipped, Some(true));
    let snap1 = eng1.eco.eco_snapshot().expect("eco snapshot armed");
    assert_eq!(snap1.ieloop_equipped(), Some(true));
    assert_ne!(snap1.valid_mask & EEM_VALID_DCDC, 0);
    assert_ne!(snap1.valid_mask & EEM_VALID_REGEN_EQUIP, 0);
    assert_ne!(snap1.valid_mask & EEM_VALID_EQUIP_FLAGS, 0);
    eng1.export_hw_prefs()
        .save_file_atomic(&prefs_path)
        .expect("atomic save hw-prefs.cfg");

    // Boot 2 (cold boot with persisted hw-prefs.cfg): Frame-1 eco_snapshot IMMEDIATELY knows
    // ieloop_equipped=true before ANY 0x0123 BF10 or 0x0153 frame arrives!
    let cfg2 = EngineConfig {
        hw_prefs_path: Some(prefs_path.clone()),
        ..EngineConfig::default()
    };
    let mut eng2 = MzdCoreEngine::new(cfg2, Arc::new(DualSourceReverse::new()));
    let snap2 = eng2
        .eco
        .eco_snapshot()
        .expect("cold boot must pre-hydrate Frame-1 eco_snapshot from hw-prefs.cfg");
    assert_eq!(snap2.ieloop_equipped(), Some(true));
    assert_eq!(snap2.regen_type, 2);
    assert_ne!(snap2.valid_mask & EEM_VALID_REGEN_EQUIP, 0);
    assert_ne!(snap2.valid_mask & EEM_VALID_EQUIP_FLAGS, 0);
    assert_eq!(snap2.istop_equipped(), None);
    let (ack_ready, out_ready) = eng2.handle_command(
        HalCommand::GuestReady {
            caps: mzd_protocol::GUEST_CAP_EXTENDED_TELEMETRY,
        },
        100,
    );
    assert_eq!(ack_ready.status, AckStatus::Ok);
    assert!(out_ready
        .unicast_events
        .iter()
        .any(|e| matches!(e, HalEvent::EnergyEconomy(v) if v.ieloop_equipped() == Some(true))));

    // Subsequent live 0x0153 MUST NOT trigger redundant eMMC hw-prefs writes!
    let out2 = eng2.on_bus_events(
        &[HwBusEvent::EcoUpdate(EcoBusDelta {
            dcdc_ctl_start: Some(true),
            dcdc_dir_cnnct_rly: Some(true),
            dcdc_out_u_rq: Some(170),
            dcdc_soc_chrg_over_u_rq: Some(31),
            is_continuous_tick: true,
            ..EcoBusDelta::default()
        })],
        2_000,
    );
    assert!(!out2.persistence.hw_prefs);

    // SimInject::EnergyEconomy fails closed on real hardware engine, succeeds on sim engine.
    let (ack_hw, _) = eng2.handle_command(
        HalCommand::SimInject(SimInject::EnergyEconomy(snap2)),
        2_100,
    );
    assert_eq!(ack_hw.status, AckStatus::Unsupported);

    #[cfg(feature = "sim")]
    {
        let sim_cfg = EngineConfig {
            allow_sim_inject: true,
            ..EngineConfig::default()
        };
        let mut sim_eng = MzdCoreEngine::new(sim_cfg, Arc::new(DualSourceReverse::new()));
        let (ack_sim, out_sim) = sim_eng.handle_command(
            HalCommand::SimInject(SimInject::EnergyEconomy(snap2)),
            2_100,
        );
        assert_eq!(ack_sim.status, AckStatus::Ok);
        assert!(out_sim
            .hal_events
            .iter()
            .any(|e| matches!(e, HalEvent::EnergyEconomy(v) if *v == snap2)));
    }

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn hud_status_and_vehicle_warnings_engine_lifecycle_owner_replay_and_sim_inject() {
    use mzd_protocol::{HudGuidanceSource, HUD_OWNER_NONE, HUD_TYPE_MONO_COMBINER, HUD_TYPE_NONE};

    let cfg = EngineConfig {
        allow_sim_inject: true,
        ..EngineConfig::default()
    };
    let mut eng = MzdCoreEngine::new(cfg, Arc::new(DualSourceReverse::new()));
    assert!(eng.hud_status().is_empty());
    assert!(eng.vehicle_warnings().is_empty());

    // 1. Ambiguous 0x0134 (active=false, raw_type=0) before 0x0124 does not assert HUD_VALID_TYPE.
    let s1 = eng.on_bus_events(
        &[HwBusEvent::HudEquipment {
            equipped: None,
            active: Some(false),
            hud_type: Some(0),
            version_status: None,
            dist_unit_cfg: None,
        }],
        100,
    );
    assert!(s1.hal_events.iter().any(|e| matches!(
        e,
        HalEvent::HudStatus(h)
            if h.is_active() == Some(false) && h.hud_type().is_none()
    )));

    // 0x0124 confirms unequipped -> hud_type transitions cleanly to HUD_TYPE_NONE.
    let s2 = eng.on_bus_events(
        &[HwBusEvent::HudEquipment {
            equipped: Some(false),
            active: None,
            hud_type: None,
            version_status: None,
            dist_unit_cfg: None,
        }],
        120,
    );
    assert!(s2.hal_events.iter().any(|e| matches!(
        e,
        HalEvent::HudStatus(h)
            if h.is_equipped() == Some(false) && h.hud_type() == Some(HUD_TYPE_NONE)
    )));

    // Equipped car + TSR + SetHudNav + ClearHud tracks owner transitions cleanly.
    let _ = eng.on_bus_events(
        &[
            HwBusEvent::HudEquipment {
                equipped: Some(true),
                active: Some(true),
                hud_type: Some(0),
                version_status: Some(1),
                dist_unit_cfg: Some(2),
            },
            HwBusEvent::TsrStatus {
                tsr_mode: 2,
                tsr_status: 1,
            },
        ],
        150,
    );
    assert_eq!(eng.hud_status().hud_type, HUD_TYPE_MONO_COMBINER);
    assert_eq!(eng.hud_status().tsr(), Some((2, 1)));
    assert_eq!(eng.hud_status().owner, HUD_OWNER_NONE);

    let (ack_nav, out_nav) = eng.handle_command(
        HalCommand::SetHudNav {
            source: HudGuidanceSource::Carplay,
            maneuver: "Left".into(),
            distance_m: 120,
            road: Some("Main St".into()),
            speed_limit_kph: None,
        },
        200,
    );
    assert_eq!(ack_nav.status, AckStatus::Ok);
    assert!(out_nav.hal_events.iter().any(|e| matches!(
        e,
        HalEvent::HudStatus(h)
            if h.owner == HudGuidanceSource::Carplay as u8
                && h.guidance_owner() == Some(HudGuidanceSource::Carplay)
    )));

    let (ack_clr, out_clr) = eng.handle_command(
        HalCommand::ClearHud {
            source: HudGuidanceSource::Carplay,
        },
        220,
    );
    assert_eq!(ack_clr.status, AckStatus::Ok);
    assert!(out_clr.hal_events.iter().any(|e| matches!(
        e,
        HalEvent::HudStatus(h) if h.owner == HUD_OWNER_NONE && h.guidance_owner().is_none()
    )));

    // 2. VehicleWarnings per-source merge, change-only dedup, 1 s Set/Reset debounce, and
    //    selective source clearing (after 5 s settled engine-running allowable gate).
    assert_vehicle_warnings_per_source_merge_and_debounce(&mut eng);

    // 3. Invalid SimInject payloads are silent no-ops; valid SimInject + zero-mask reset work.
    #[cfg(feature = "sim")]
    assert_hud_and_warnings_sim_inject_lifecycle(&mut eng);

    // Verified-policy engine matching `mzd-vm` virtual CMU HUD profile
    #[cfg(feature = "sim")]
    assert_verified_hud_sim_inject_settings_parity(&mut eng);

    // 4. Persisted hw-prefs hud_equipped=Some(false) hydrates initial hud_status cleanly.
    let tmp =
        std::env::temp_dir().join(format!("mzd-engine-hud-prefs-{}.json", std::process::id()));
    let p_cfg = EngineConfig {
        hw_prefs_path: Some(tmp.clone()),
        ..EngineConfig::default()
    };
    let prefs = HwPrefs {
        hud_equipped: Some(false),
        ..HwPrefs::default()
    };
    prefs.save_file_atomic(&tmp).unwrap();
    let hydrated = MzdCoreEngine::new(p_cfg, Arc::new(DualSourceReverse::new()));
    let _ = std::fs::remove_file(&tmp);
    assert_eq!(hydrated.hud_status().is_equipped(), Some(false));
    assert_eq!(hydrated.hud_status().hud_type, HUD_TYPE_NONE);
    assert_eq!(hydrated.hud_status().owner, HUD_OWNER_NONE);
}

fn assert_vehicle_warnings_per_source_merge_and_debounce(eng: &mut MzdCoreEngine) {
    use mzd_protocol::{
        WARN_COOLANT_TEMP_HIGH, WARN_MIL, WARN_OVER_REV, WARN_SRC_0143, WARN_SRC_0157,
        WARN_SRC_0158,
    };
    let _ = eng.on_bus_events(&[HwBusEvent::IgnitionTimer5SecRaw(5)], 290);
    let w1 = eng.on_bus_events(
        &[HwBusEvent::VehicleWarningsUpdate(VehicleWarningsEvent {
            valid_mask: WARN_SRC_0157,
            warning_bits_lo: WARN_MIL,
            ..VehicleWarningsEvent::default()
        })],
        300,
    );
    // First observation records valid_mask while WARN_MIL debounces for 1,000 ms.
    assert_eq!(w1.hal_events.len(), 1);
    assert_eq!(eng.vehicle_warnings().active_warning_bits(), 0);
    let w1_set = eng.tick(1_300);
    assert_eq!(w1_set.hal_events.len(), 1);
    assert_eq!(eng.vehicle_warnings().active_warning_bits(), WARN_MIL);
    // Identical repeat emits zero chatter.
    let w1_dup = eng.on_bus_events(
        &[HwBusEvent::VehicleWarningsUpdate(VehicleWarningsEvent {
            valid_mask: WARN_SRC_0157,
            warning_bits_lo: WARN_MIL,
            ..VehicleWarningsEvent::default()
        })],
        1_310,
    );
    assert!(w1_dup.hal_events.is_empty());
    // Adding 0x0143 + 0x0158 preserves 0x0157 MIL; clearing 0x0157 keeps 0x0143/0x0158!
    let _ = eng.on_bus_events(
        &[
            HwBusEvent::VehicleWarningsUpdate(VehicleWarningsEvent {
                valid_mask: WARN_SRC_0143,
                warning_bits_lo: WARN_COOLANT_TEMP_HIGH,
                coolant_warn_raw: 1,
                ..VehicleWarningsEvent::default()
            }),
            HwBusEvent::VehicleWarningsUpdate(VehicleWarningsEvent {
                valid_mask: WARN_SRC_0158,
                warning_bits_lo: WARN_OVER_REV,
                ..VehicleWarningsEvent::default()
            }),
        ],
        1_320,
    );
    let _ = eng.tick(2_320);
    assert_eq!(
        eng.vehicle_warnings().active_warning_bits(),
        WARN_MIL | WARN_COOLANT_TEMP_HIGH | WARN_OVER_REV
    );
    let _ = eng.on_bus_events(
        &[HwBusEvent::VehicleWarningsUpdate(VehicleWarningsEvent {
            valid_mask: WARN_SRC_0157,
            warning_bits_lo: 0,
            ..VehicleWarningsEvent::default()
        })],
        2_330,
    );
    let _ = eng.tick(3_330);
    assert_eq!(
        eng.vehicle_warnings().active_warning_bits(),
        WARN_COOLANT_TEMP_HIGH | WARN_OVER_REV
    );
}

#[cfg(feature = "sim")]
fn assert_hud_and_warnings_sim_inject_lifecycle(eng: &mut MzdCoreEngine) {
    use mzd_protocol::{HudGuidanceSource, HUD_TYPE_COLOR_COMBINER, WARN_MIL};
    let (_, hud_bad) = eng.handle_command(
        HalCommand::SimInject(SimInject::HudStatus(HudStatusEvent {
            valid_mask: HUD_VALID_TYPE,
            hud_type: 99,
            ..HudStatusEvent::default()
        })),
        400,
    );
    assert!(hud_bad.hal_events.is_empty());

    let (_, hud_ok) = eng.handle_command(
        HalCommand::SimInject(SimInject::HudStatus(HudStatusEvent {
            valid_mask: HUD_VALID_EQUIPPED | HUD_VALID_ACTIVE | HUD_VALID_TYPE | HUD_VALID_OWNER,
            equipped: 1,
            active: 1,
            hud_type: HUD_TYPE_COLOR_COMBINER,
            owner: HudGuidanceSource::Carplay as u8,
            ..HudStatusEvent::default()
        })),
        410,
    );
    assert!(hud_ok.hal_events.iter().any(|e| matches!(
        e,
        HalEvent::HudStatus(h)
            if h.hud_type == HUD_TYPE_COLOR_COMBINER
                && h.guidance_owner() == Some(HudGuidanceSource::Carplay)
    )));
    // Follow-up HwBusEvent::TsrStatus preserves injected equipped/active/type/owner fields,
    // and CmdSetHudNav from a competing source enforces InhibitedByTbtOwner!
    let _ = eng.on_bus_events(
        &[HwBusEvent::TsrStatus {
            tsr_mode: 3,
            tsr_status: 2,
        }],
        415,
    );
    assert_eq!(eng.hud_status().is_equipped(), Some(true));
    assert_eq!(eng.hud_status().is_active(), Some(true));
    assert_eq!(eng.hud_status().hud_type(), Some(HUD_TYPE_COLOR_COMBINER));
    assert_eq!(
        eng.hud_status().guidance_owner(),
        Some(HudGuidanceSource::Carplay)
    );
    assert_eq!(eng.hud_status().tsr(), Some((3, 2)));
    // Auto-dimmed screen MUST NOT wake on a rejected/inhibited SetHudNav (InhibitedByTbtOwner)!
    let _ = eng.on_bus_events(
        &[HwBusEvent::Illumination {
            night_mode: true,
            dimmer_level: 0,
        }],
        416,
    );
    let _ = eng.handle_command(
        HalCommand::SetScreenOffTimeout {
            seconds: 1,
            wake_for_nav: Some(true),
        },
        416,
    );
    let _ = eng.tick(1_417);
    assert!(eng.backlight.is_screen_off());
    let (ack_tbt, tbt_out) = eng.handle_command(
        HalCommand::SetHudNav {
            source: HudGuidanceSource::Guest,
            maneuver: "Right".into(),
            distance_m: 80,
            road: None,
            speed_limit_kph: None,
        },
        1_420,
    );
    assert_eq!(ack_tbt.status, AckStatus::InhibitedByTbtOwner);
    assert!(eng.backlight.is_screen_off());
    assert!(tbt_out.desired_pwm.is_none());
    let _ = eng.handle_command(
        HalCommand::SetScreenOffTimeout {
            seconds: 0,
            wake_for_nav: None,
        },
        1_422,
    );
    let _ = eng.handle_command(HalCommand::SetScreenOff { off: false }, 1_423);

    let (_, warn_bad) = eng.handle_command(
        HalCommand::SimInject(SimInject::VehicleWarnings(VehicleWarningsEvent {
            valid_mask: 1u32 << 20,
            warning_bits_lo: WARN_MIL,
            ..VehicleWarningsEvent::default()
        })),
        420,
    );
    assert!(warn_bad.hal_events.is_empty());

    assert_hud_sim_inject_equipped_toggles_and_reset(eng);
}

#[cfg(feature = "sim")]
fn assert_hud_sim_inject_equipped_toggles_and_reset(eng: &mut MzdCoreEngine) {
    use mzd_protocol::{HUD_OWNER_NONE, HUD_TYPE_NONE};
    // Injecting --equipped off without --type normalizes hud_type to HUD_TYPE_NONE and
    // active to 0, demotes policy + triggers broadcast_hello, and stays HUD_TYPE_NONE across
    // follow-up TSR and real HwBusEvent::HudEquipment(equipped=false).
    let (_, hud_j78) = eng.handle_command(
        HalCommand::SimInject(SimInject::HudStatus(HudStatusEvent {
            valid_mask: HUD_VALID_TYPE,
            hud_type: HUD_TYPE_J78_WINDSHIELD,
            ..HudStatusEvent::default()
        })),
        421,
    );
    assert!(hud_j78.broadcast_hello);
    assert!(eng
        .build_hello()
        .vehicle_settings
        .iter()
        .any(|d| d.key_id == mzd_protocol::VehicleSettingKey::HudTilt));

    let (_, hud_off) = eng.handle_command(
        HalCommand::SimInject(SimInject::HudStatus(HudStatusEvent {
            valid_mask: HUD_VALID_EQUIPPED,
            equipped: 0,
            ..HudStatusEvent::default()
        })),
        422,
    );
    assert!(hud_off.broadcast_hello);
    assert_eq!(eng.hud_status().is_equipped(), Some(false));
    assert_eq!(eng.hud_status().is_active(), Some(false));
    assert_eq!(eng.hud_status().hud_type(), Some(HUD_TYPE_NONE));
    assert_eq!(eng.hud_status().owner, HUD_OWNER_NONE);
    assert!(!eng.build_hello().has_hud);
    let _ = eng.on_bus_events(
        &[
            HwBusEvent::TsrStatus {
                tsr_mode: 2,
                tsr_status: 2,
            },
            HwBusEvent::HudEquipment {
                equipped: Some(false),
                active: None,
                hud_type: None,
                version_status: None,
                dist_unit_cfg: None,
            },
        ],
        424,
    );
    assert_eq!(eng.hud_status().hud_type(), Some(HUD_TYPE_NONE));

    // Re-enable equipped=on -> hello flips back on, clears stale HUD_TYPE_NONE override,
    // and does NOT spuriously re-promote J78 HudTilt after --equipped off!
    let (_, hud_re_on) = eng.handle_command(
        HalCommand::SimInject(SimInject::HudStatus(HudStatusEvent {
            valid_mask: HUD_VALID_EQUIPPED,
            equipped: 1,
            ..HudStatusEvent::default()
        })),
        426,
    );
    assert!(hud_re_on.broadcast_hello && eng.build_hello().has_hud);
    assert_eq!(eng.hud_status().hud_type(), None);
    assert!(!eng
        .build_hello()
        .vehicle_settings
        .iter()
        .any(|d| d.key_id == mzd_protocol::VehicleSettingKey::HudTilt));

    let (_, hud_rst) = eng.handle_command(
        HalCommand::SimInject(SimInject::HudStatus(HudStatusEvent::default())),
        430,
    );
    let (_, warn_rst) = eng.handle_command(
        HalCommand::SimInject(SimInject::VehicleWarnings(VehicleWarningsEvent::default())),
        440,
    );
    assert!(hud_rst.hal_events.is_empty() && eng.hud_status().is_empty());
    assert!(hud_rst.broadcast_hello && !eng.build_hello().has_hud);
    assert!(warn_rst.hal_events.is_empty() && eng.vehicle_warnings().is_empty());
}

#[cfg(feature = "sim")]
const BASE_HUD_SETTING_KEYS: [mzd_protocol::VehicleSettingKey; 5] = [
    mzd_protocol::VehicleSettingKey::HudHeight,
    mzd_protocol::VehicleSettingKey::HudBrightness,
    mzd_protocol::VehicleSettingKey::HudActive,
    mzd_protocol::VehicleSettingKey::HudAutoBrightness,
    mzd_protocol::VehicleSettingKey::HudCalibration,
];

#[cfg(feature = "sim")]
fn has_all_base_hud_settings(h: &HalHello) -> bool {
    BASE_HUD_SETTING_KEYS
        .iter()
        .all(|k| h.vehicle_settings.iter().any(|d| d.key_id == *k))
}

#[cfg(feature = "sim")]
fn has_any_hud_setting(h: &HalHello) -> bool {
    BASE_HUD_SETTING_KEYS
        .iter()
        .chain(std::iter::once(&mzd_protocol::VehicleSettingKey::HudTilt))
        .any(|k| h.vehicle_settings.iter().any(|d| d.key_id == *k))
}

#[cfg(feature = "sim")]
fn assert_verified_hud_sim_inject_settings_parity(eng: &mut MzdCoreEngine) {
    use mzd_protocol::HUD_TYPE_NONE;
    let mut v_cfg = EngineConfig {
        hw: EngineHardwareCaps {
            has_hud: true,
            ..Default::default()
        },
        allow_sim_inject: true,
        ..EngineConfig::default()
    };
    v_cfg.oem_policy.hud_support = CapabilitySupport::Verified;
    v_cfg.oem_policy.hud_live_tx = true;
    let mut v_eng = MzdCoreEngine::new(v_cfg, Arc::new(DualSourceReverse::new()));
    let _ = v_eng.on_bus_events(
        &[HwBusEvent::VehicleSettingsRx(
            crate::bus::VehicleSettingsBusDelta {
                hud_height_raw: Some(15),
                ..crate::bus::VehicleSettingsBusDelta::default()
            },
        )],
        10,
    );
    let (_, v_j78_only) = v_eng.handle_command(
        HalCommand::SimInject(SimInject::HudStatus(HudStatusEvent {
            valid_mask: HUD_VALID_TYPE,
            hud_type: HUD_TYPE_J78_WINDSHIELD,
            ..HudStatusEvent::default()
        })),
        15,
    );
    assert!(v_j78_only.broadcast_hello && v_eng.build_hello().has_hud);
    let v_j78_hello = v_eng.build_hello();
    assert!(has_all_base_hud_settings(&v_j78_hello));
    assert!(v_j78_hello
        .vehicle_settings
        .iter()
        .any(|d| d.key_id == mzd_protocol::VehicleSettingKey::HudTilt));

    let (_, v_none_type) = v_eng.handle_command(
        HalCommand::SimInject(SimInject::HudStatus(HudStatusEvent {
            valid_mask: HUD_VALID_TYPE,
            hud_type: HUD_TYPE_NONE,
            ..HudStatusEvent::default()
        })),
        18,
    );
    assert!(v_none_type.broadcast_hello && v_eng.build_hello().has_hud);
    let v_none_hello = v_eng.build_hello();
    assert!(has_all_base_hud_settings(&v_none_hello));
    assert!(!v_none_hello
        .vehicle_settings
        .iter()
        .any(|d| d.key_id == mzd_protocol::VehicleSettingKey::HudTilt));

    assert_verified_hud_off_reset_and_tsr_isolation(&mut v_eng, eng);
}

#[cfg(feature = "sim")]
fn assert_verified_hud_off_reset_and_tsr_isolation(
    v_eng: &mut MzdCoreEngine,
    eng: &mut MzdCoreEngine,
) {
    let _ = v_eng.handle_command(
        HalCommand::SimInject(SimInject::HudStatus(HudStatusEvent {
            valid_mask: HUD_VALID_EQUIPPED | HUD_VALID_TYPE,
            equipped: 1,
            hud_type: HUD_TYPE_J78_WINDSHIELD,
            ..HudStatusEvent::default()
        })),
        20,
    );
    assert!(v_eng
        .build_hello()
        .vehicle_settings
        .iter()
        .any(|d| d.key_id == mzd_protocol::VehicleSettingKey::HudTilt));
    let (_, v_off) = v_eng.handle_command(
        HalCommand::SimInject(SimInject::HudStatus(HudStatusEvent {
            valid_mask: HUD_VALID_EQUIPPED,
            equipped: 0,
            ..HudStatusEvent::default()
        })),
        30,
    );
    assert!(v_off.broadcast_hello && !v_eng.build_hello().has_hud);
    assert!(!has_any_hud_setting(&v_eng.build_hello()));
    let (_, v_rst) = v_eng.handle_command(
        HalCommand::SimInject(SimInject::HudStatus(HudStatusEvent::default())),
        40,
    );
    assert!(v_rst.broadcast_hello && v_eng.build_hello().has_hud);
    assert!(has_all_base_hud_settings(&v_eng.build_hello()));
    assert!(!v_eng
        .build_hello()
        .vehicle_settings
        .iter()
        .any(|d| d.key_id == mzd_protocol::VehicleSettingKey::HudTilt));
    assert!(v_rst.hal_events.iter().any(|e| matches!(
        e,
        HalEvent::VehicleSetting {
            key_id: mzd_protocol::VehicleSettingKey::HudHeight,
            ..
        }
    )));
    // Follow-up HwBusEvent::TsrStatus after --reset MUST NOT resurrect cleared equipped/active/type/owner!
    let _ = eng.on_bus_events(
        &[HwBusEvent::TsrStatus {
            tsr_mode: 1,
            tsr_status: 1,
        }],
        445,
    );
    assert_eq!(eng.hud_status().is_equipped(), None);
    assert_eq!(eng.hud_status().is_active(), None);
    assert_eq!(eng.hud_status().hud_type(), None);
    assert_eq!(eng.hud_status().guidance_owner(), None);
    assert_eq!(eng.hud_status().tsr(), Some((1, 1)));
}

#[test]
fn non_hud_vehicle_wakes_auto_off_display_on_approaching_nav_and_clears_on_clear_hud() {
    use mzd_protocol::HudGuidanceSource;

    // Default EngineConfig has hud_support = Unsupported, hud_live_tx = false (non-HUD vehicle).
    let mut eng = MzdCoreEngine::new(EngineConfig::default(), Arc::new(DualSourceReverse::new()));
    let _ = eng.on_bus_events(
        &[HwBusEvent::Illumination {
            night_mode: true,
            dimmer_level: 0,
        }],
        1_000,
    );
    let _ = eng.handle_command(
        HalCommand::SetScreenOffTimeout {
            seconds: 10,
            wake_for_nav: Some(true),
        },
        1_000,
    );
    let _ = eng.tick(11_000);
    let _ = eng.tick(11_000 + crate::backlight::DIM_FADE_MS);
    assert!(eng.backlight.is_screen_off());

    // Highway cruise (> 500 m) keeps AutoOff display asleep even on non-HUD car.
    let (ack_far, out_far) = eng.handle_command(
        HalCommand::SetHudNav {
            source: HudGuidanceSource::Carplay,
            maneuver: "Right".into(),
            distance_m: 3_000,
            road: None,
            speed_limit_kph: None,
        },
        12_000,
    );
    assert_eq!(ack_far.status, AckStatus::Unsupported);
    assert!(eng.backlight.is_screen_off());
    assert!(out_far.desired_pwm.is_none());

    // Approaching turn (<= 500 m) wakes 7" display even though HUD hardware is Unsupported!
    let (ack_near, out_near) = eng.handle_command(
        HalCommand::SetHudNav {
            source: HudGuidanceSource::Carplay,
            maneuver: "Right".into(),
            distance_m: 300,
            road: None,
            speed_limit_kph: None,
        },
        13_000,
    );
    assert_eq!(ack_near.status, AckStatus::Unsupported);
    assert!(!eng.backlight.is_screen_off());
    assert!(out_near.desired_pwm.is_some());

    // Auto-dim again, verify OffRoute wakes once, ClearHud resets edge, and second OffRoute wakes!
    let _ = eng.tick(23_000);
    let _ = eng.tick(23_000 + crate::backlight::DIM_FADE_MS);
    assert!(eng.backlight.is_screen_off());
    let (ack_or1, _) = eng.handle_command(
        HalCommand::SetHudNav {
            source: HudGuidanceSource::Carplay,
            maneuver: "OffRoute".into(),
            distance_m: 0,
            road: None,
            speed_limit_kph: None,
        },
        24_000,
    );
    assert_eq!(ack_or1.status, AckStatus::Unsupported);
    assert!(!eng.backlight.is_screen_off());

    let _ = eng.tick(34_000);
    let _ = eng.tick(34_000 + crate::backlight::DIM_FADE_MS);
    assert!(eng.backlight.is_screen_off());
    let (ack_clr, _) = eng.handle_command(
        HalCommand::ClearHud {
            source: HudGuidanceSource::Carplay,
        },
        35_000,
    );
    assert_eq!(ack_clr.status, AckStatus::Unsupported);
    let (ack_or2, _) = eng.handle_command(
        HalCommand::SetHudNav {
            source: HudGuidanceSource::Carplay,
            maneuver: "OffRoute".into(),
            distance_m: 0,
            road: None,
            speed_limit_kph: None,
        },
        36_000,
    );
    assert_eq!(ack_or2.status, AckStatus::Unsupported);
    assert!(!eng.backlight.is_screen_off());
}
