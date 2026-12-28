// SPDX-License-Identifier: GPL-3.0-or-later
//! Unit tests for Mazda ADD HUD maneuver icons, distance/speed formatting, UCS-2 pagination, and TX control.

use super::*;

#[test]
fn maneuver_mapping_covers_standard_turn_icons() {
    let standard = [
        ("", 0u8),
        ("NoTurn", 0),
        ("Straight", 1),
        ("Left", 2),
        ("Right", 3),
        ("SlightLeft", 4),
        ("SlightRight", 5),
        ("OnRamp", 6),
        ("EnterMotorway", 6),
        ("OffRampRight", 7),
        ("Arrive", 8),
        ("SharpRight", 9),
        ("UTurnRight", 10),
        ("SharpLeft", 11),
        ("Waypoint", 12),
        ("UTurnLeft", 13),
        ("KeepRight", 14),
        ("KeepLeft", 15),
        ("MergeLeft", 16),
        ("MergeRight", 17),
        ("Ferry", 18),
        ("BoardFerry", 18),
        ("ExitFerry", 19),
        ("LeaveFerry", 19),
        ("OffRampLeft", 30),
        ("ArriveLeft", 33),
        ("ArriveRight", 34),
    ];
    for (name, icon) in standard {
        assert_eq!(map_maneuver_to_dir_icon(name), icon, "maneuver={name}");
    }
}

#[test]
fn maneuver_mapping_covers_roundabout_clock_face_and_exit_codes() {
    // Exact 12-sector RHT and LHT clock-face mapping
    let expected = [
        (180i16, 37u8, 49u8), // S00 6:00 U-turn
        (150, 38, 60),        // S01 5:00
        (120, 39, 59),        // S02 4:00
        (90, 40, 58),         // S03 3:00 right
        (60, 41, 57),         // S04 2:00
        (30, 42, 56),         // S05 1:00
        (0, 43, 55),          // S06 12:00 straight
        (-30, 44, 54),        // S07 11:00
        (-60, 45, 53),        // S08 10:00
        (-90, 46, 52),        // S09 9:00 left
        (-120, 47, 51),       // S10 8:00
        (-150, 48, 50),       // S11 7:00
        (-180, 37, 49),       // S00 wrap
    ];
    for (deg, rht, lht) in expected {
        assert_eq!(
            map_maneuver_to_dir_icon(&format!("RoundaboutAngle:R:{deg}")),
            rht,
            "RHT angle {deg}"
        );
        assert_eq!(
            map_maneuver_to_dir_icon(&format!("RoundaboutAngle:L:{deg}")),
            lht,
            "LHT angle {deg}"
        );
    }

    // RoundaboutExit 4-way fallback (RHT, LHT, and legacy Debug string)
    let exits = [
        ("RoundaboutExit:R:1", 40u8),
        ("RoundaboutExit:R:2", 43),
        ("RoundaboutExit:R:3", 46),
        ("RoundaboutExit:R:4", 37),
        ("RoundaboutExit:L:1", 52),
        ("RoundaboutExit:L:2", 55),
        ("RoundaboutExit:L:3", 58),
        ("RoundaboutExit:L:5", 49),
        ("RoundaboutExit { exit_number: 2 }", 43),
        ("RoundaboutExit { exit_number: 1 }", 40),
    ];
    for (name, icon) in exits {
        assert_eq!(map_maneuver_to_dir_icon(name), icon, "exit={name}");
    }
}

#[test]
fn distance_and_speed_limit_formatting_imperial_and_metric() {
    assert_eq!(format_hud_distance(0, 500, true), (0, HUD_DIST_UNIT_NONE));
    assert_eq!(format_hud_distance(8, 0, true), (0, HUD_DIST_UNIT_NONE));
    assert_eq!(format_hud_distance(33, 0, false), (0, HUD_DIST_UNIT_NONE));

    // Imperial miles (>= 161 m) and feet (< 161 m)
    assert_eq!(format_hud_distance(3, 161, true), (1, HUD_DIST_UNIT_MILES)); // 0.1 mi
    assert_eq!(
        format_hud_distance(3, 1609, true),
        (10, HUD_DIST_UNIT_MILES)
    ); // 1.0 mi
    assert_eq!(
        format_hud_distance(3, 150, true),
        (5000, HUD_DIST_UNIT_FEET)
    ); // 500 ft * 10
    assert_eq!(format_hud_distance(3, 25, true), (800, HUD_DIST_UNIT_FEET)); // 82 ft -> 80 ft * 10
    assert_eq!(format_hud_distance(3, 1, true), (100, HUD_DIST_UNIT_FEET)); // min 10 ft * 10
    assert_eq!(format_hud_distance(3, 0, true), (0, HUD_DIST_UNIT_FEET));

    // Metric km (>= 1000 m) and m (< 1000 m)
    assert_eq!(
        format_hud_distance(2, 1_000, false),
        (10, HUD_DIST_UNIT_KILOMETERS)
    ); // 1.0 km
    assert_eq!(
        format_hud_distance(2, 2_460, false),
        (25, HUD_DIST_UNIT_KILOMETERS)
    ); // 2.5 km
    assert_eq!(
        format_hud_distance(2, 346, false),
        (3500, HUD_DIST_UNIT_METERS)
    ); // 350 m * 10
    assert_eq!(
        format_hud_distance(2, 42, false),
        (400, HUD_DIST_UNIT_METERS)
    ); // 40 m * 10
    assert_eq!(format_hud_distance(2, 1, false), (50, HUD_DIST_UNIT_METERS)); // min 5 m * 10

    // Speed limits
    assert_eq!(format_hud_speed_limit(None, true), (0, HUD_SPEED_UNIT_NONE));
    assert_eq!(
        format_hud_speed_limit(Some(0), true),
        (0, HUD_SPEED_UNIT_NONE)
    );
    assert_eq!(
        format_hud_speed_limit(Some(89), true),
        (55, HUD_SPEED_UNIT_MPH)
    );
    assert_eq!(
        format_hud_speed_limit(Some(105), true),
        (65, HUD_SPEED_UNIT_MPH)
    );
    assert_eq!(
        format_hud_speed_limit(Some(100), false),
        (100, HUD_SPEED_UNIT_KPH)
    );
}

#[test]
fn ucs2_sanitization_transliteration_clamp_and_pagination() {
    // Smart quotes, en/em-dash, NBSP, emoji, control chars, and whitespace collapse
    let s = sanitize_hud_street(Some(
        "  O\u{2019}Hare \u{2014} \u{1F697}Main\u{00A0}\u{00A0}St\x07  ",
    ));
    assert_eq!(String::from_utf16_lossy(&s), "O'Hare - Main St");

    // Latin-1/Greek/Cyrillic allowed; CJK & emoji stripped
    let multi = sanitize_hud_street(Some("Café \u{03A9} \u{041F} 東京 🚗"));
    assert_eq!(String::from_utf16_lossy(&multi), "Café \u{03A9} \u{041F}");

    // 21-char clamp + 5-page pagination
    let long = sanitize_hud_street(Some("1234567890123456789012345"));
    assert_eq!(long.len(), 21);
    let pages = encode_hud_street_pages(&long, 3);
    assert_eq!(pages.len(), 5);
    assert_eq!(
        pages[0],
        HwBusCommand::HudNavStreetPage {
            page_info: (21 << 3) | 1,
            sync_bit: 3,
            chars: [
                b'1' as u16,
                b'2' as u16,
                b'3' as u16,
                b'4' as u16,
                b'5' as u16
            ],
        }
    );
    assert_eq!(
        pages[4],
        HwBusCommand::HudNavStreetPage {
            page_info: (21 << 3) | 5,
            sync_bit: 3,
            chars: [b'1' as u16, 0, 0, 0, 0],
        }
    );

    // Empty string -> exact 1 page with page_info=0x09 and [0; 5]
    let empty_pages = encode_hud_street_pages(&[], 2);
    assert_eq!(
        empty_pages,
        vec![HwBusCommand::HudNavStreetPage {
            page_info: 0x09,
            sync_bit: 2,
            chars: [0; 5],
        }]
    );
}

#[test]
fn hud_tx_controller_handshake_sync_bit_wrap_dedup_and_clear_sequence() {
    let mut ctrl = HudTxController::default();

    // 1. First active display emits 0x0132 DD58 0x01 -> DE5E (sync=1) -> DE5F pages (sync=1).
    let em1 = ctrl.update("Right", 403, Some("Main St"), Some(56), true);
    assert!(!em1.cleared);
    assert_eq!(em1.sync_bit, 1);
    assert_eq!(
        em1.cmds,
        vec![
            HwBusCommand::HudNaviSignal { state: 0x01 },
            HwBusCommand::HudNavPrimary {
                dir_icon: 3,
                dist_x10: 3, // 403 m = 0.2504 mi -> 0.3 mi
                dist_unit: HUD_DIST_UNIT_MILES,
                speed_limit: 35,
                speed_unit: HUD_SPEED_UNIT_MPH,
                sync_bit: 1,
            },
            HwBusCommand::HudNavStreetPage {
                page_info: (7 << 3) | 1,
                sync_bit: 1,
                chars: [
                    b'M' as u16,
                    b'a' as u16,
                    b'i' as u16,
                    b'n' as u16,
                    b' ' as u16
                ],
            },
            HwBusCommand::HudNavStreetPage {
                page_info: (7 << 3) | 2,
                sync_bit: 1,
                chars: [b'S' as u16, b't' as u16, 0, 0, 0],
            },
        ]
    );

    // 2. Identical consecutive update deduplicates to zero frames.
    let dup = ctrl.update("Right", 403, Some("Main St"), Some(56), true);
    assert!(dup.cmds.is_empty());

    // 3. Pure distance countdown tick holds sync_bit=1 and emits ONLY DE5E (no DE5F resend, no 0x0132).
    let tick = ctrl.update("Right", 150, Some("Main St"), Some(56), true);
    assert_eq!(tick.sync_bit, 1);
    assert_eq!(
        tick.cmds,
        vec![HwBusCommand::HudNavPrimary {
            dir_icon: 3,
            dist_x10: 5000,
            dist_unit: HUD_DIST_UNIT_FEET,
            speed_limit: 35,
            speed_unit: HUD_SPEED_UNIT_MPH,
            sync_bit: 1,
        }]
    );

    // 4. Street changes increment sync_bit 2..7 -> wraps 7 -> 1 (NEVER 0 on active updates).
    for (i, expected_sync) in [2u8, 3, 4, 5, 6, 7, 1, 2].into_iter().enumerate() {
        let st = format!("Road {i}");
        let em = ctrl.update("Left", 200, Some(&st), None, true);
        assert_eq!(em.sync_bit, expected_sync);
        assert_eq!(em.cmds.len(), 3); // DE5E + 2 DE5F pages (6 chars)
    }

    // 5. Empty street + dir_icon change bumps sync_bit cleanly (2 -> 3 -> 4).
    let empty1 = ctrl.update("Straight", 300, None, None, false);
    assert_eq!(empty1.sync_bit, 3);
    let empty2 = ctrl.update("Left", 300, None, None, false);
    assert_eq!(empty2.sync_bit, 4);

    // 6. Clear emits exact 3-frame sequence with sync_bit=0, and second clear is a no-op.
    let clr = ctrl.clear();
    assert_eq!(
        clr,
        vec![
            HwBusCommand::HudNavPrimary {
                dir_icon: 0,
                dist_x10: 0,
                dist_unit: 0,
                speed_limit: 0,
                speed_unit: 0,
                sync_bit: 0,
            },
            HwBusCommand::HudNavStreetPage {
                page_info: 0x09,
                sync_bit: 0,
                chars: [0; 5],
            },
            HwBusCommand::HudClearLanes,
        ]
    );
    assert_eq!(ctrl.sync_bit(), 0);
    assert!(!ctrl.is_active());
    assert!(ctrl.clear().is_empty());

    // 7. After power sleep, next active display re-emits 0x0132 DD58 0x01 with sync_bit=1.
    ctrl.on_power_sleep();
    let after_wake = ctrl.update("Arrive", 0, None, None, true);
    assert_eq!(after_wake.sync_bit, 1);
    assert_eq!(
        after_wake.cmds[0],
        HwBusCommand::HudNaviSignal { state: 0x01 }
    );
    assert_eq!(
        after_wake.cmds[1],
        HwBusCommand::HudNavPrimary {
            dir_icon: 8,
            dist_x10: 0,
            dist_unit: HUD_DIST_UNIT_NONE,
            speed_limit: 0,
            speed_unit: HUD_SPEED_UNIT_NONE,
            sync_bit: 1,
        }
    );
}
