// SPDX-License-Identifier: GPL-3.0-or-later
use super::*;
use crate::bus::{HwBusCommand, HwBusEvent};
use crate::power::{ACC_OFF_DEBOUNCE_MS, SAFE_SHUTDOWN_CRANK_DEBOUNCE_MS};
use crate::reverse::DualSourceReverse;
use mzd_protocol::*;
use std::sync::Arc;

#[test]
fn warning_allowable_gating_boot_koeo_5s_fallback_shutdown_trim_and_sim_isolation() {
    let mut eng = MzdCoreEngine::new(
        EngineConfig {
            allow_sim_inject: true,
            ..EngineConfig::default()
        },
        Arc::new(DualSourceReverse::new()),
    );
    assert_warning_boot_fail_closed(&mut eng);
    assert_warning_koeo_5s_unlock(&mut eng);
    assert_warning_running_5s_and_charging_debounce(&mut eng);
    assert_warning_trim_gasoline_and_chassis_gates(&mut eng);
    assert_warning_trim_restore_and_hev_gates(&mut eng);
    assert_warning_stall_keyoff_and_acc_clear(&mut eng);
    assert_warning_debounce_edge_cases(&mut eng);
    assert_warning_sim_inject_bypass_and_reclaim(&mut eng);
}

fn boot_seed_warning_events() -> [HwBusEvent; 6] {
    [
        HwBusEvent::VehicleWarningsUpdate(VehicleWarningsEvent {
            valid_mask: WARN_SRC_0157,
            warning_bits_lo: WARN_MIL
                | WARN_BATTERY_CHARGING
                | WARN_FUEL_CAP_OFF
                | WARN_OIL_PRESSURE
                | WARN_DPF
                | WARN_GLOWPLUG
                | WARN_FUEL_FILTER
                | WARN_SEDIMENT
                | WARN_OIL_LEVEL,
            ..VehicleWarningsEvent::default()
        }),
        HwBusEvent::VehicleWarningsUpdate(VehicleWarningsEvent {
            valid_mask: WARN_SRC_0106,
            warning_bits_lo: WARN_REGEN_BRK_FAIL,
            ..VehicleWarningsEvent::default()
        }),
        HwBusEvent::VehicleWarningsUpdate(VehicleWarningsEvent {
            valid_mask: WARN_SRC_0143,
            warning_bits_lo: WARN_LOW_FUEL | WARN_TPMS | WARN_AWD_4X4,
            coolant_warn_raw: 3, // blue cold-coolant indicator must remain visible!
            tpms_state_raw: 4,
            ..VehicleWarningsEvent::default()
        }),
        HwBusEvent::VehicleWarningsUpdate(VehicleWarningsEvent {
            valid_mask: WARN_SRC_0102,
            warning_bits_lo: WARN_EPB_MALFUNCTION,
            epb_disp_raw: 1,
            ..VehicleWarningsEvent::default()
        }),
        HwBusEvent::SafetyAdasUpdate(SafetyAdasEvent {
            valid_mask: SAFETY_VALID_RCM
                | SAFETY_VALID_SCBS
                | SAFETY_VALID_SMARTBRAKE
                | SAFETY_VALID_CCM
                | SAFETY_VALID_TPMS,
            occupant_flags: OCCUPANT_BUCKLE_DRIVER,
            scbs_status: 1,
            tpms_display: 2,
            adas_lamps_acc_ldw_hbc: [0, 3, 0],
            adas_fault_flags: ADAS_FAULT_SCBS_UNAVAIL
                | ADAS_FAULT_CAM_OVERTEMP
                | ADAS_FAULT_ACC_FAIL
                | ADAS_FAULT_PCS_FAIL
                | ADAS_FAULT_DRSS_FAIL
                | ADAS_FAULT_RADAR_BLOCKED,
            ..SafetyAdasEvent::default()
        }),
        HwBusEvent::BodyLightingWipersUpdate(BodyLightingWipersEvent {
            valid_mask: BODY_VALID_DOORS | BODY_VALID_LIGHTS_WIPERS | BODY_VALID_FBCM,
            doors_ajar_mask: DOOR_AJAR_DRIVER,
            exterior_lamp_mask: EXT_LAMP_HIGH_BEAM | EXT_LAMP_HEADLIGHT_FAULT,
            washer_fluid_level: 1,
            brake_fluid_level: 1,
            oil_pressure_warn: 1,
            ..BodyLightingWipersEvent::default()
        }),
    ]
}

fn assert_warning_boot_fail_closed(eng: &mut MzdCoreEngine) {
    // 1. Boot fail-closed: pre-5 s bulb-check and KOEO frames across 0x0022, 0x001B, 0x001A
    //    must suppress all warning bits/fields while preserving blue cold-coolant (raw=3) and
    //    instant non-fault telemetry (doors, high beam, driver seatbelt).
    let out_boot = eng.on_bus_events(&boot_seed_warning_events(), 100);
    assert_eq!(eng.vehicle_warnings().active_warning_bits(), 0);
    assert!(eng.vehicle_warnings().is_coolant_cold());
    assert_eq!(eng.vehicle_warnings().tpms_state_raw, 0);
    assert_eq!(eng.vehicle_warnings().epb_disp_raw, 0);
    let safety_boot = out_boot
        .hal_events
        .iter()
        .rev()
        .find_map(|e| match e {
            HalEvent::SafetyAndAdas(s) => Some(*s),
            _ => None,
        })
        .unwrap();
    assert_eq!(safety_boot.driver_seatbelt_buckled(), Some(true));
    assert_eq!(safety_boot.adas_fault_flags, 0);
    assert_eq!(safety_boot.tpms_display, 0);
    let body_boot = out_boot
        .hal_events
        .iter()
        .rev()
        .find_map(|e| match e {
            HalEvent::BodyLightingWipers(b) => Some(*b),
            _ => None,
        })
        .unwrap();
    assert!(body_boot.driver_door_ajar());
    assert!(body_boot.is_high_beam());
    assert_eq!(body_boot.washer_fluid_level, 0);
    assert_eq!(body_boot.brake_fluid_level, 0);
    assert_eq!(body_boot.oil_pressure_warn, 0);
    assert_eq!(body_boot.exterior_lamp_mask & EXT_LAMP_HEADLIGHT_FAULT, 0);

    // Also confirm red overheat coolant_warn_raw (2) is suppressed before 5 s, then restored.
    let _ = eng.on_bus_events(
        &[HwBusEvent::VehicleWarningsUpdate(VehicleWarningsEvent {
            valid_mask: WARN_SRC_0143,
            warning_bits_lo: WARN_COOLANT_TEMP_HIGH | WARN_LOW_FUEL | WARN_TPMS | WARN_AWD_4X4,
            coolant_warn_raw: 2,
            tpms_state_raw: 4,
            ..VehicleWarningsEvent::default()
        })],
        150,
    );
    assert_eq!(eng.vehicle_warnings().coolant_warn_raw, 0);
    assert!(!eng.vehicle_warnings().is_coolant_overheat());
}

fn assert_warning_koeo_5s_unlock(eng: &mut MzdCoreEngine) {
    // 2. KOEO (`0x0118[9] = 4`, then `0x0167 [01 04]` at 5 s):
    //    - Arms 1,000 ms Set debounce on IG-ON warnings across 0x0022, 0x001B, 0x001A
    //      (suppressed at 999 ms, active at 1,000 ms).
    //    - Keeps all 4 engine-running 0x0157 telltales + Body.oil_pressure_warn suppressed!
    let _ = eng.on_bus_events(&[HwBusEvent::IgnitionCtrlRaw(4)], 200);
    assert_eq!(eng.vehicle_warnings().active_warning_bits(), 0);

    let _ = eng.on_bus_events(&[HwBusEvent::IgnitionTimer5SecRaw(4)], 5_200);
    // Still inside 1,000 ms Set debounce at 5,200 + 999 = 6,199 ms!
    let _ = eng.tick(6_199);
    assert_eq!(eng.vehicle_warnings().active_warning_bits(), 0);
    assert_eq!(eng.safety_adas().adas_fault_flags, 0);
    assert_eq!(eng.safety_adas().tpms_display, 0);
    assert_eq!(eng.body_lighting_wipers().washer_fluid_level, 0);
    let out_koeo_5s = eng.tick(6_200);
    let vw_koeo = eng.vehicle_warnings();
    assert_eq!(
        vw_koeo.active_warning_bits()
            & (WARN_MIL | WARN_BATTERY_CHARGING | WARN_FUEL_CAP_OFF | WARN_OIL_PRESSURE),
        0,
        "KOEO must keep engine-running 0x0157 warnings suppressed even past 5 s"
    );
    assert!(vw_koeo.has_warning(
        WARN_COOLANT_TEMP_HIGH
            | WARN_LOW_FUEL
            | WARN_TPMS
            | WARN_AWD_4X4
            | WARN_EPB_MALFUNCTION
            | WARN_REGEN_BRK_FAIL
            | WARN_DPF
            | WARN_OIL_LEVEL
    ));
    assert_eq!(vw_koeo.coolant_warn_raw, 2);
    assert_eq!(vw_koeo.tpms_state_raw, 4);
    assert_eq!(vw_koeo.epb_disp_raw, 1);
    let safety_koeo = out_koeo_5s
        .hal_events
        .iter()
        .find_map(|e| match e {
            HalEvent::SafetyAndAdas(s) => Some(*s),
            _ => None,
        })
        .expect("KOEO 5 s + 1 s Set debounce must unlock cached SafetyAndAdas faults");
    assert_eq!(
        safety_koeo.adas_fault_flags,
        ADAS_FAULT_SCBS_UNAVAIL
            | ADAS_FAULT_CAM_OVERTEMP
            | ADAS_FAULT_ACC_FAIL
            | ADAS_FAULT_PCS_FAIL
            | ADAS_FAULT_DRSS_FAIL
            | ADAS_FAULT_RADAR_BLOCKED
    );
    assert_eq!(safety_koeo.tpms_display, 2);
    let body_koeo = out_koeo_5s
        .hal_events
        .iter()
        .find_map(|e| match e {
            HalEvent::BodyLightingWipers(b) => Some(*b),
            _ => None,
        })
        .expect("KOEO 5 s + 1 s Set debounce must unlock cached Body faults");
    assert_eq!(body_koeo.washer_fluid_level, 1);
    assert_eq!(body_koeo.brake_fluid_level, 1);
    assert_ne!(body_koeo.exterior_lamp_mask & EXT_LAMP_HEADLIGHT_FAULT, 0);
    assert_eq!(
        body_koeo.oil_pressure_warn, 0,
        "KOEO must keep FBCM oil_pressure_warn suppressed"
    );

    // Stale 0x0167=5 arriving while current ig_raw is KOEO (4) must NOT unlock engine-running!
    let _ = eng.on_bus_events(&[HwBusEvent::IgnitionTimer5SecRaw(5)], 6_300);
    let _ = eng.tick(12_000);
    assert_eq!(
        eng.vehicle_warnings().active_warning_bits() & WARN_BATTERY_CHARGING,
        0
    );
}

fn assert_warning_running_5s_and_charging_debounce(eng: &mut MzdCoreEngine) {
    // 3. Transition KOEO (4) -> Start (6) -> Running (5) without a second 0x0167:
    //    monotonic 5,000 ms fallback unlocks engine-running allowable gate cleanly, and any
    //    interruption (`5 -> 4 -> 5`) resets the 5,000 ms dwell timer. Once allowable,
    //    MIL/FuelCap/OilPressure debounce for 1,000 ms while WARN_BATTERY_CHARGING requires
    //    a full 5,000 ms continuous assertion!
    let _ = eng.on_bus_events(&[HwBusEvent::IgnitionCtrlRaw(6)], 13_000);
    let _ = eng.on_bus_events(&[HwBusEvent::IgnitionCtrlRaw(5)], 14_000);
    let _ = eng.tick(17_000); // 3 s in Running -> still suppressed
    assert_eq!(eng.vehicle_warnings().active_warning_bits() & WARN_MIL, 0);
    // Brief dip to 4 resets the 5 s engine-running dwell timer.
    let _ = eng.on_bus_events(&[HwBusEvent::IgnitionCtrlRaw(4)], 17_100);
    let _ = eng.on_bus_events(&[HwBusEvent::IgnitionCtrlRaw(5)], 17_500);
    let _ = eng.tick(22_499); // 4,999 ms -> still suppressed
    assert_eq!(
        eng.vehicle_warnings().active_warning_bits()
            & (WARN_MIL | WARN_BATTERY_CHARGING | WARN_FUEL_CAP_OFF | WARN_OIL_PRESSURE),
        0
    );
    // Exact 5,000 ms (22_500 ms) unlocks allowable_engine_run_5s and arms per-warning Set debounce:
    let _ = eng.tick(22_500);
    assert_eq!(
        eng.vehicle_warnings().active_warning_bits()
            & (WARN_MIL | WARN_BATTERY_CHARGING | WARN_FUEL_CAP_OFF | WARN_OIL_PRESSURE),
        0
    );
    // At +1,000 ms (23_500 ms): MIL, FuelCap, OilPressure, Body.oil_pressure_warn fire,
    // while WARN_BATTERY_CHARGING (5,000 ms Set debounce) is STILL suppressed!
    let out_run_1s = eng.tick(23_500);
    assert!(eng
        .vehicle_warnings()
        .has_warning(WARN_MIL | WARN_FUEL_CAP_OFF | WARN_OIL_PRESSURE));
    assert_eq!(
        eng.vehicle_warnings().active_warning_bits() & WARN_BATTERY_CHARGING,
        0,
        "WARN_BATTERY_CHARGING requires full 5,000 ms Set debounce"
    );
    assert!(out_run_1s.hal_events.iter().any(|e| matches!(
        e,
        HalEvent::BodyLightingWipers(b) if b.oil_pressure_warn == 1
    )));
    let _ = eng.tick(27_499); // 4,999 ms -> charging STILL suppressed
    assert_eq!(
        eng.vehicle_warnings().active_warning_bits() & WARN_BATTERY_CHARGING,
        0
    );
    let _ = eng.tick(27_500); // exact 5,000 ms -> charging fires!
    assert!(eng.vehicle_warnings().has_warning(WARN_BATTERY_CHARGING));
}

fn assert_warning_trim_gasoline_and_chassis_gates(eng: &mut MzdCoreEngine) {
    // 4. Trim & equipment gates: live re-evaluation as vehicle config frames arrive.
    //    (a) Gasoline (`fuel_type = 1`) immediately (0 ms) suppresses all 4 diesel-only
    //        warnings + HEV-only `WARN_TPMS` (`0x0143`), while preserving `0x0120 tpms_display`!
    let _ = eng.on_bus_events(
        &[HwBusEvent::EcoUpdate(crate::bus::EcoBusDelta {
            fuel_type_primary: Some(1),
            ..crate::bus::EcoBusDelta::default()
        })],
        28_000,
    );
    assert_eq!(
        eng.vehicle_warnings().active_warning_bits()
            & (WARN_GLOWPLUG | WARN_FUEL_FILTER | WARN_DPF | WARN_SEDIMENT | WARN_TPMS),
        0
    );
    assert_eq!(eng.vehicle_warnings().tpms_state_raw, 0);
    assert_eq!(eng.safety_adas().tpms_display, 2);
    assert!(eng
        .vehicle_warnings()
        .has_warning(WARN_MIL | WARN_OIL_LEVEL));

    //    (b) FWD (`drive_type = 1`), non-i-ELOOP (`regen_type = 0`), non-MRCC (`pcs_mrcc = 0`).
    let _ = eng.on_bus_events(
        &[
            HwBusEvent::VehicleCapabilitiesUpdate(VehicleCapabilitiesEvent {
                observed_blocks_mask: VEH_CAP_BLK_BF01 | VEH_CAP_BLK_BF05 | VEH_CAP_BLK_BF10,
                drive_type: 1,
                pcs_mrcc_type: 0,
                regen_type: 0,
                ..VehicleCapabilitiesEvent::default()
            }),
            HwBusEvent::WasherLevelEquipped(false),
        ],
        28_100,
    );
    assert_eq!(
        eng.vehicle_warnings().active_warning_bits() & (WARN_AWD_4X4 | WARN_REGEN_BRK_FAIL),
        0
    );
    assert_eq!(
        eng.safety_adas().adas_fault_flags
            & (ADAS_FAULT_ACC_FAIL
                | ADAS_FAULT_PCS_FAIL
                | ADAS_FAULT_DRSS_FAIL
                | ADAS_FAULT_RADAR_BLOCKED),
        0
    );
    assert_ne!(
        eng.safety_adas().adas_fault_flags & (ADAS_FAULT_SCBS_UNAVAIL | ADAS_FAULT_CAM_OVERTEMP),
        0
    );
    assert_eq!(eng.body_lighting_wipers().washer_fluid_level, 0);
    assert_eq!(eng.body_lighting_wipers().brake_fluid_level, 1);

    //    (c) PCS-only trim (`pcs_mrcc_type = 4`): unlocks PCS + RADAR_BLOCKED after 1 s Set debounce,
    //        keeps ACC + DRSS suppressed.
    let _ = eng.on_bus_events(
        &[HwBusEvent::VehicleCapabilitiesUpdate(
            VehicleCapabilitiesEvent {
                observed_blocks_mask: VEH_CAP_BLK_BF05,
                pcs_mrcc_type: 4,
                ..VehicleCapabilitiesEvent::default()
            },
        )],
        28_150,
    );
    let _ = eng.tick(29_150);
    assert_eq!(
        eng.safety_adas().adas_fault_flags
            & (ADAS_FAULT_ACC_FAIL
                | ADAS_FAULT_PCS_FAIL
                | ADAS_FAULT_DRSS_FAIL
                | ADAS_FAULT_RADAR_BLOCKED),
        ADAS_FAULT_PCS_FAIL | ADAS_FAULT_RADAR_BLOCKED
    );
}

fn assert_warning_trim_restore_and_hev_gates(eng: &mut MzdCoreEngine) {
    //    (d) Matching trims restore suppressed warnings after 1 s Set debounce (AWD=4,
    //        i-ELOOP=2, Diesel=3, WasherLevelEquipped=true, MRCC=7).
    let _ = eng.on_bus_events(
        &[
            HwBusEvent::EcoUpdate(crate::bus::EcoBusDelta {
                fuel_type_primary: Some(3),
                ..crate::bus::EcoBusDelta::default()
            }),
            HwBusEvent::VehicleCapabilitiesUpdate(VehicleCapabilitiesEvent {
                observed_blocks_mask: VEH_CAP_BLK_BF01 | VEH_CAP_BLK_BF05 | VEH_CAP_BLK_BF10,
                drive_type: 4,
                pcs_mrcc_type: 7,
                regen_type: 2,
                ..VehicleCapabilitiesEvent::default()
            }),
            HwBusEvent::WasherLevelEquipped(true),
        ],
        29_200,
    );
    let _ = eng.tick(30_200);
    assert!(eng
        .vehicle_warnings()
        .has_warning(WARN_DPF | WARN_GLOWPLUG | WARN_AWD_4X4 | WARN_REGEN_BRK_FAIL));
    assert_eq!(
        eng.safety_adas().adas_fault_flags
            & (ADAS_FAULT_ACC_FAIL
                | ADAS_FAULT_PCS_FAIL
                | ADAS_FAULT_DRSS_FAIL
                | ADAS_FAULT_RADAR_BLOCKED),
        ADAS_FAULT_ACC_FAIL | ADAS_FAULT_PCS_FAIL | ADAS_FAULT_DRSS_FAIL | ADAS_FAULT_RADAR_BLOCKED
    );
    assert_eq!(eng.body_lighting_wipers().washer_fluid_level, 1);

    //    (e) HEV (`fuel_type = 5`) immediately suppresses non-HEV 0x0157 powertrain warnings,
    //        oil level, Body.oil_pressure_warn, and 0x0120 tpms_display, while unlocking
    //        HEV-only `WARN_TPMS` (`0x0143 p[8]`) after 1 s Set debounce!
    let _ = eng.on_bus_events(
        &[HwBusEvent::EcoUpdate(crate::bus::EcoBusDelta {
            fuel_type_primary: Some(5),
            ..crate::bus::EcoBusDelta::default()
        })],
        30_250,
    );
    assert_eq!(
        eng.vehicle_warnings().active_warning_bits()
            & (WARN_MIL
                | WARN_BATTERY_CHARGING
                | WARN_FUEL_CAP_OFF
                | WARN_OIL_PRESSURE
                | WARN_OIL_LEVEL),
        0
    );
    assert_eq!(eng.body_lighting_wipers().oil_pressure_warn, 0);
    assert_eq!(eng.safety_adas().tpms_display, 0);
    let _ = eng.tick(31_250);
    assert!(eng.vehicle_warnings().has_warning(WARN_TPMS));
    assert_eq!(eng.vehicle_warnings().tpms_state_raw, 4);
    let _ = eng.on_bus_events(
        &[HwBusEvent::EcoUpdate(crate::bus::EcoBusDelta {
            fuel_type_primary: Some(1),
            ..crate::bus::EcoBusDelta::default()
        })],
        31_260,
    );
    let _ = eng.tick(32_260); // settle MIL / oil pressure / 0x0120 tpms_display
}

fn assert_warning_stall_keyoff_and_acc_clear(eng: &mut MzdCoreEngine) {
    // 5. Immediate (0 ms) clearing on stall (`5 -> 4`) and key-off (`4 -> 2` / `0` / `AccChanged(false)`),
    //    plus stale `0x0167` rejection when Off/Acc.
    let _ = eng.on_bus_events(&[HwBusEvent::IgnitionCtrlRaw(4)], 33_000);
    assert_eq!(eng.vehicle_warnings().active_warning_bits() & WARN_MIL, 0);
    assert!(eng.vehicle_warnings().has_warning(WARN_LOW_FUEL));
    assert_eq!(eng.body_lighting_wipers().oil_pressure_warn, 0);

    let _ = eng.on_bus_events(&[HwBusEvent::IgnitionCtrlRaw(2)], 33_100);
    assert_eq!(eng.vehicle_warnings().active_warning_bits(), 0);
    assert_eq!(eng.safety_adas().adas_fault_flags, 0);
    assert_eq!(eng.safety_adas().tpms_display, 0);
    assert_eq!(eng.body_lighting_wipers().washer_fluid_level, 0);
    assert_eq!(eng.body_lighting_wipers().brake_fluid_level, 0);
    assert_eq!(
        eng.body_lighting_wipers().exterior_lamp_mask & EXT_LAMP_HEADLIGHT_FAULT,
        0
    );
    // Stale 0x0167=5 while Acc(2) must be ignored!
    let _ = eng.on_bus_events(&[HwBusEvent::IgnitionTimer5SecRaw(5)], 33_200);
    let _ = eng.tick(40_000);
    assert_eq!(eng.vehicle_warnings().active_warning_bits(), 0);

    // Immediate 0x0167=5 unlock after re-entering Running (5) + 1 s Set debounce, then
    // AccChanged(false) clears all immediately (0 ms)!
    let _ = eng.on_bus_events(&[HwBusEvent::IgnitionCtrlRaw(5)], 41_000);
    let _ = eng.on_bus_events(&[HwBusEvent::IgnitionTimer5SecRaw(5)], 41_100);
    let _ = eng.tick(42_100);
    assert!(eng.vehicle_warnings().has_warning(WARN_MIL | WARN_LOW_FUEL));
    let _ = eng.on_bus_events(&[HwBusEvent::AccChanged(false)], 42_200);
    assert_eq!(eng.vehicle_warnings().active_warning_bits(), 0);
}

fn assert_warning_debounce_edge_cases(eng: &mut MzdCoreEngine) {
    // 5b. Per-warning Set/Reset debounce edge cases:
    //     - Transient < 1 s MIL glitch and < 5 s charging dip are completely absorbed.
    //     - WARN_ACTIVE_BONNET sets in 300 ms, holds live-CAN clear through 5,999 ms, clears
    //       at 6,000 ms, and clears immediately (0 ms) on ignition drop.
    //     - Paired raw enum values (coolant_warn_raw=2 -> blue 3) stay consistent across
    //       the 1,000 ms Reset debounce hold.
    let _ = eng.on_bus_events(
        &[
            HwBusEvent::AccChanged(true),
            HwBusEvent::IgnitionCtrlRaw(5),
            HwBusEvent::IgnitionTimer5SecRaw(5),
            HwBusEvent::VehicleWarningsUpdate(VehicleWarningsEvent {
                valid_mask: WARN_SRC_0157,
                warning_bits_lo: 0,
                ..VehicleWarningsEvent::default()
            }),
            HwBusEvent::VehicleWarningsUpdate(VehicleWarningsEvent {
                valid_mask: WARN_SRC_0102,
                warning_bits_lo: WARN_ACTIVE_BONNET,
                ..VehicleWarningsEvent::default()
            }),
        ],
        50_000,
    );
    // Active bonnet: suppressed at 299 ms, active at 300 ms!
    let _ = eng.tick(50_299);
    assert_eq!(
        eng.vehicle_warnings().active_warning_bits() & WARN_ACTIVE_BONNET,
        0
    );
    let _ = eng.tick(50_300);
    assert!(eng.vehicle_warnings().has_warning(WARN_ACTIVE_BONNET));
    // Clear active bonnet on bus: holds through 5,999 ms, clears at 6,000 ms!
    let _ = eng.on_bus_events(
        &[HwBusEvent::VehicleWarningsUpdate(VehicleWarningsEvent {
            valid_mask: WARN_SRC_0102,
            warning_bits_lo: 0,
            ..VehicleWarningsEvent::default()
        })],
        50_400,
    );
    let _ = eng.tick(56_399);
    assert!(eng.vehicle_warnings().has_warning(WARN_ACTIVE_BONNET));
    let _ = eng.tick(56_400);
    assert_eq!(
        eng.vehicle_warnings().active_warning_bits() & WARN_ACTIVE_BONNET,
        0
    );
    // Transient glitches (< 1 s MIL, < 5 s Charging) are 100% absorbed!
    let _ = eng.on_bus_events(
        &[HwBusEvent::VehicleWarningsUpdate(VehicleWarningsEvent {
            valid_mask: WARN_SRC_0157,
            warning_bits_lo: WARN_MIL | WARN_BATTERY_CHARGING,
            ..VehicleWarningsEvent::default()
        })],
        57_000,
    );
    let _ = eng.tick(57_800); // 800 ms -> MIL clears before 1,000 ms
    let _ = eng.on_bus_events(
        &[HwBusEvent::VehicleWarningsUpdate(VehicleWarningsEvent {
            valid_mask: WARN_SRC_0157,
            warning_bits_lo: WARN_BATTERY_CHARGING,
            ..VehicleWarningsEvent::default()
        })],
        57_800,
    );
    let _ = eng.tick(61_500); // 4,500 ms -> Charging clears before 5,000 ms
    let _ = eng.on_bus_events(
        &[HwBusEvent::VehicleWarningsUpdate(VehicleWarningsEvent {
            valid_mask: WARN_SRC_0157,
            warning_bits_lo: 0,
            ..VehicleWarningsEvent::default()
        })],
        61_500,
    );
    let _ = eng.tick(65_000);
    assert_eq!(
        eng.vehicle_warnings().active_warning_bits() & (WARN_MIL | WARN_BATTERY_CHARGING),
        0
    );
    // Coolant red overheat (2) -> blue cold (3): holds red (2) during 1 s Reset debounce,
    // then cleanly exposes blue cold (3) with WARN_COOLANT_TEMP_HIGH == 0 at 1,000 ms!
    assert!(eng.vehicle_warnings().has_warning(WARN_COOLANT_TEMP_HIGH));
    assert_eq!(eng.vehicle_warnings().coolant_warn_raw, 2);
    let _ = eng.on_bus_events(
        &[HwBusEvent::VehicleWarningsUpdate(VehicleWarningsEvent {
            valid_mask: WARN_SRC_0143,
            warning_bits_lo: WARN_LOW_FUEL,
            coolant_warn_raw: 3,
            ..VehicleWarningsEvent::default()
        })],
        66_000,
    );
    let _ = eng.tick(66_999);
    assert!(eng.vehicle_warnings().has_warning(WARN_COOLANT_TEMP_HIGH));
    assert_eq!(eng.vehicle_warnings().coolant_warn_raw, 2);
    let _ = eng.tick(67_000);
    assert!(!eng.vehicle_warnings().has_warning(WARN_COOLANT_TEMP_HIGH));
    assert!(eng.vehicle_warnings().is_coolant_cold());
    // Drop ignition -> clears all remaining live-CAN warnings immediately (0 ms).
    let _ = eng.on_bus_events(&[HwBusEvent::IgnitionCtrlRaw(0)], 68_000);
    assert_eq!(eng.vehicle_warnings().active_warning_bits(), 0);
}

fn assert_warning_sim_inject_bypass_and_reclaim(eng: &mut MzdCoreEngine) {
    // 6. SimInject bypasses live-CAN allowable & debounce gates deterministically (0 ms) across
    //    all 3 channels and survives subsequent IgnitionCtrlRaw(0) / tick(), while fresh
    //    HwBusEvent reclaims its source cleanly!
    let (_, sim_w) = eng.handle_command(
        HalCommand::SimInject(SimInject::VehicleWarnings(VehicleWarningsEvent {
            valid_mask: WARN_SRC_0157,
            warning_bits_lo: WARN_BATTERY_CHARGING,
            ..VehicleWarningsEvent::default()
        })),
        69_000,
    );
    assert!(sim_w.hal_events.iter().any(
        |e| matches!(e, HalEvent::VehicleWarnings(w) if w.has_warning(WARN_BATTERY_CHARGING))
    ));
    let (_, sim_s) = eng.handle_command(
        HalCommand::SimInject(SimInject::SafetyAndAdas(SafetyAdasEvent {
            valid_mask: SAFETY_VALID_SMARTBRAKE | SAFETY_VALID_TPMS,
            tpms_display: 1,
            adas_fault_flags: ADAS_FAULT_ACC_FAIL,
            ..SafetyAdasEvent::default()
        })),
        69_010,
    );
    assert!(sim_s.hal_events.iter().any(|e| matches!(
        e,
        HalEvent::SafetyAndAdas(s)
            if s.tpms_display == 1 && (s.adas_fault_flags & ADAS_FAULT_ACC_FAIL) != 0
    )));
    let (_, sim_b) = eng.handle_command(
        HalCommand::SimInject(SimInject::BodyLightingWipers(BodyLightingWipersEvent {
            valid_mask: BODY_VALID_LIGHTS_WIPERS | BODY_VALID_FBCM,
            washer_fluid_level: 1,
            brake_fluid_level: 1,
            oil_pressure_warn: 1,
            exterior_lamp_mask: EXT_LAMP_HEADLIGHT_FAULT,
            ..BodyLightingWipersEvent::default()
        })),
        69_020,
    );
    assert!(sim_b.hal_events.iter().any(|e| matches!(
        e,
        HalEvent::BodyLightingWipers(b)
            if b.washer_fluid_level == 1
                && b.brake_fluid_level == 1
                && b.oil_pressure_warn == 1
                && (b.exterior_lamp_mask & EXT_LAMP_HEADLIGHT_FAULT) != 0
    )));
    // Ignition OFF + tick must NOT wipe SimInject overrides.
    let _ = eng.on_bus_events(&[HwBusEvent::IgnitionCtrlRaw(0)], 69_030);
    let _ = eng.tick(75_000);
    assert!(eng.vehicle_warnings().has_warning(WARN_BATTERY_CHARGING));
    assert_eq!(eng.safety_adas().tpms_display, 1);
    assert_ne!(eng.safety_adas().adas_fault_flags & ADAS_FAULT_ACC_FAIL, 0);
    assert_eq!(eng.body_lighting_wipers().washer_fluid_level, 1);
    assert_eq!(eng.body_lighting_wipers().oil_pressure_warn, 1);
    // Live HwBusEvent for WARN_SRC_0157 reclaims hardware gating cleanly.
    let _ = eng.on_bus_events(
        &[HwBusEvent::VehicleWarningsUpdate(VehicleWarningsEvent {
            valid_mask: WARN_SRC_0157,
            warning_bits_lo: WARN_BATTERY_CHARGING,
            ..VehicleWarningsEvent::default()
        })],
        75_100,
    );
    assert_eq!(eng.vehicle_warnings().active_warning_bits(), 0);
}

#[test]
fn warning_allowable_recovers_from_brief_gpio106_acc_sag_prewake_and_gates_all_0120_tpms_fields() {
    let mut eng = MzdCoreEngine::new(
        EngineConfig {
            allow_sim_inject: true,
            ..EngineConfig::default()
        },
        Arc::new(DualSourceReverse::new()),
    );
    assert_gpio106_acc_sag_recovery_paths(&mut eng);
    assert_0120_tpms_hev_glitch_and_sim_inject(&mut eng);
    assert_stealth_prewake_ig_expiry_and_race();
    assert_sustained_acc_off_hold_and_shutdown_expire_ig();
    assert_0101_fluid_raw_2_fail_closed();
}

fn assert_gpio106_acc_sag_recovery_paths(eng: &mut MzdCoreEngine) {
    // 1. Brief GPIO106 crank sag / ACC dip (< 1 s) with ZERO subsequent 0x0118 frame:
    //    - Falling edge clears active warnings immediately (0 ms) without wiping `ig_raw = 5`.
    //    - Recovery (`on_gpio106_acc(true)`) re-arms the 5 s fallback AND accepts `0x0167 [01 05]`.
    let _ = eng.on_bus_events(
        &[
            HwBusEvent::IgnitionCtrlRaw(5),
            HwBusEvent::IgnitionTimer5SecRaw(5),
            HwBusEvent::VehicleWarningsUpdate(VehicleWarningsEvent {
                valid_mask: WARN_SRC_0157,
                warning_bits_lo: WARN_MIL,
                ..VehicleWarningsEvent::default()
            }),
            HwBusEvent::SafetyAdasUpdate(SafetyAdasEvent {
                valid_mask: SAFETY_VALID_TPMS,
                tpms_lamp: 1,
                tpms_display: 2,
                tpms_buzzer: 1,
                ..SafetyAdasEvent::default()
            }),
        ],
        1_000,
    );
    // Pre-1 s Set debounce: all 3 0x0120 TPMS fields + MIL must be suppressed!
    let _ = eng.tick(1_999);
    assert_eq!(eng.vehicle_warnings().active_warning_bits(), 0);
    assert!(!eng.safety_adas().is_tpms_warning());
    assert_eq!(eng.safety_adas().tpms_lamp, 0);
    assert_eq!(eng.safety_adas().tpms_display, 0);
    assert_eq!(eng.safety_adas().tpms_buzzer, 0);

    let _ = eng.tick(2_000);
    assert!(eng.vehicle_warnings().has_warning(WARN_MIL));
    assert!(eng.safety_adas().is_tpms_warning());
    assert_eq!(eng.safety_adas().tpms_lamp, 1);
    assert_eq!(eng.safety_adas().tpms_display, 2);
    assert_eq!(eng.safety_adas().tpms_buzzer, 1);

    // Path A: GPIO106 sag (300 ms) -> recovery with ZERO 0x0118 -> 5 s sustained fallback unlocks!
    let _ = eng.on_gpio106_acc(false, 3_000);
    assert_eq!(eng.vehicle_warnings().active_warning_bits(), 0);
    assert!(!eng.safety_adas().is_tpms_warning());
    // Stale 0x0167 while ACC is off must be ignored.
    let _ = eng.on_bus_events(&[HwBusEvent::IgnitionTimer5SecRaw(5)], 3_150);
    assert_eq!(eng.vehicle_warnings().active_warning_bits(), 0);

    let _ = eng.on_gpio106_acc(true, 3_300);
    // Still settling through 3_300 + 4_999 = 8_299 ms.
    let _ = eng.tick(8_299);
    assert_eq!(eng.vehicle_warnings().active_warning_bits(), 0);
    assert!(!eng.safety_adas().is_tpms_warning());
    // Exact 5,000 ms (8_300 ms) unlocks allowable -> 1,000 ms Set debounce fires at 9_300 ms!
    let _ = eng.tick(8_300);
    assert_eq!(eng.vehicle_warnings().active_warning_bits(), 0);
    let _ = eng.tick(9_300);
    assert!(eng.vehicle_warnings().has_warning(WARN_MIL));
    assert!(eng.safety_adas().is_tpms_warning());
    assert_eq!(eng.safety_adas().tpms_lamp, 1);
    assert_eq!(eng.safety_adas().tpms_display, 2);
    assert_eq!(eng.safety_adas().tpms_buzzer, 1);

    // Path B: Second GPIO106 sag -> recovery with ZERO 0x0118 -> `0x0167 [01 05]` accepted immediately!
    let _ = eng.on_gpio106_acc(false, 10_000);
    assert_eq!(eng.vehicle_warnings().active_warning_bits(), 0);
    let _ = eng.on_gpio106_acc(true, 10_300);
    let _ = eng.on_bus_events(&[HwBusEvent::IgnitionTimer5SecRaw(5)], 10_400);
    let _ = eng.tick(11_400);
    assert!(eng.vehicle_warnings().has_warning(WARN_MIL));
    assert!(eng.safety_adas().is_tpms_warning());
}

fn assert_0120_tpms_hev_glitch_and_sim_inject(eng: &mut MzdCoreEngine) {
    // 2. 0x0120 TPMS (`tpms_lamp`, `tpms_display`, `tpms_buzzer`): HEV (`fuel_type = 5`)
    //    clears all 3 immediately (0 ms), transient < 1 s glitches are absorbed, and SimInject
    //    bypasses all 3 instantaneously (0 ms)!
    let _ = eng.on_bus_events(
        &[HwBusEvent::EcoUpdate(crate::bus::EcoBusDelta {
            fuel_type_primary: Some(5),
            ..crate::bus::EcoBusDelta::default()
        })],
        12_000,
    );
    assert!(!eng.safety_adas().is_tpms_warning());
    assert_eq!(eng.safety_adas().tpms_lamp, 0);
    assert_eq!(eng.safety_adas().tpms_display, 0);
    assert_eq!(eng.safety_adas().tpms_buzzer, 0);

    // Switch back to Gasoline (`fuel_type = 1`) and verify transient 500 ms glitch is absorbed.
    let _ = eng.on_bus_events(
        &[
            HwBusEvent::EcoUpdate(crate::bus::EcoBusDelta {
                fuel_type_primary: Some(1),
                ..crate::bus::EcoBusDelta::default()
            }),
            HwBusEvent::SafetyAdasUpdate(SafetyAdasEvent {
                valid_mask: SAFETY_VALID_TPMS,
                tpms_lamp: 1,
                tpms_display: 0,
                tpms_buzzer: 1,
                ..SafetyAdasEvent::default()
            }),
        ],
        13_000,
    );
    let _ = eng.tick(13_500);
    let _ = eng.on_bus_events(
        &[HwBusEvent::SafetyAdasUpdate(SafetyAdasEvent {
            valid_mask: SAFETY_VALID_TPMS,
            tpms_lamp: 0,
            tpms_display: 0,
            tpms_buzzer: 0,
            ..SafetyAdasEvent::default()
        })],
        13_500,
    );
    let _ = eng.tick(15_000);
    assert!(!eng.safety_adas().is_tpms_warning());

    // SimInject::SafetyAndAdas sets all 3 0x0120 TPMS fields instantaneously even with ACC off!
    let _ = eng.on_gpio106_acc(false, 16_000);
    let (_, sim_tpms) = eng.handle_command(
        HalCommand::SimInject(SimInject::SafetyAndAdas(SafetyAdasEvent {
            valid_mask: SAFETY_VALID_TPMS,
            tpms_lamp: 1,
            tpms_display: 2,
            tpms_buzzer: 1,
            ..SafetyAdasEvent::default()
        })),
        16_010,
    );
    assert!(sim_tpms.hal_events.iter().any(|e| matches!(
        e,
        HalEvent::SafetyAndAdas(s)
            if s.is_tpms_warning() && s.tpms_lamp == 1 && s.tpms_display == 2 && s.tpms_buzzer == 1
    )));
}

fn assert_stealth_prewake_ig_expiry_and_race() {
    // 3. Stealth Pre-Wake (`init_acc_on = false`):
    //    (a) Stale `0x0118=5` + `0x0167=5` arriving while ACC stays off for `>= ACC_OFF_DEBOUNCE_MS`
    //        MUST remain suppressed and expire so entering ACC-only 20 s later stays fail-closed.
    let mut prewake_cfg = EngineConfig::default();
    prewake_cfg.power.init_acc_on = false;
    prewake_cfg.power.prewake_enabled = true;
    let mut pw = MzdCoreEngine::new(prewake_cfg, Arc::new(DualSourceReverse::new()));
    let _ = pw.on_bus_events(
        &[
            HwBusEvent::IgnitionCtrlRaw(5),
            HwBusEvent::IgnitionTimer5SecRaw(5),
            HwBusEvent::VehicleWarningsUpdate(VehicleWarningsEvent {
                valid_mask: WARN_SRC_0157,
                warning_bits_lo: WARN_MIL,
                ..VehicleWarningsEvent::default()
            }),
            HwBusEvent::SafetyAdasUpdate(SafetyAdasEvent {
                valid_mask: SAFETY_VALID_TPMS,
                tpms_lamp: 1,
                tpms_display: 1,
                tpms_buzzer: 1,
                ..SafetyAdasEvent::default()
            }),
        ],
        100,
    );
    let _ = pw.tick(20_000);
    assert_eq!(pw.vehicle_warnings().active_warning_bits(), 0);
    assert!(!pw.safety_adas().is_tpms_warning());
    let _ = pw.on_gpio106_acc(true, 21_000);
    let _ = pw.tick(30_000);
    assert_eq!(pw.vehicle_warnings().active_warning_bits(), 0);
    assert!(!pw.safety_adas().is_tpms_warning());

    //    (b) Genuine pre-wake race where `0x0118=5` arrives `< ACC_OFF_DEBOUNCE_MS` (100 ms)
    //        before `GPIO106` rises stays suppressed while ACC is off, then unlocks cleanly!
    let _ = pw.on_gpio106_acc(false, 31_000);
    let _ = pw.tick(32_000);
    let _ = pw.on_bus_events(&[HwBusEvent::IgnitionCtrlRaw(5)], 33_000);
    assert_eq!(pw.vehicle_warnings().active_warning_bits(), 0);
    let _ = pw.on_gpio106_acc(true, 33_100);
    let _ = pw.tick(38_100); // 5 s sustained fallback unlocks allowable
    assert_eq!(pw.vehicle_warnings().active_warning_bits(), 0);
    let _ = pw.tick(39_100); // +1 s Set debounce emits both MIL & 0x0120 TPMS!
    assert!(pw.vehicle_warnings().has_warning(WARN_MIL));
    assert!(pw.safety_adas().is_tpms_warning());
}

fn assert_sustained_acc_off_hold_and_shutdown_expire_ig() {
    // 4. Sustained ACC-OFF (`>= ACC_OFF_DEBOUNCE_MS`) under post-drive `CmdPowerHold` (even
    //    with a stray `0x0118=5` echoed shortly after ACC-OFF) or cancelled `Quiescing`
    //    (`EmitShutdown`) MUST expire stale `ig_raw` from the previous drive so re-entering
    //    ACC-only without a fresh `0x0118` stays fail-closed!
    let mut hold_eng =
        MzdCoreEngine::new(EngineConfig::default(), Arc::new(DualSourceReverse::new()));
    let _ = hold_eng.on_bus_events(
        &[
            HwBusEvent::IgnitionCtrlRaw(5),
            HwBusEvent::IgnitionTimer5SecRaw(5),
            HwBusEvent::VehicleWarningsUpdate(VehicleWarningsEvent {
                valid_mask: WARN_SRC_0157,
                warning_bits_lo: WARN_MIL | WARN_BATTERY_CHARGING,
                ..VehicleWarningsEvent::default()
            }),
        ],
        1_000,
    );
    let _ = hold_eng.tick(2_000);
    assert!(hold_eng.vehicle_warnings().has_warning(WARN_MIL));
    // Hold ACC-OFF for 30 s (`>> ACC_OFF_DEBOUNCE_MS`) under CmdPowerHold with a stray 0x0118:
    let _ = hold_eng.handle_command(HalCommand::PowerHold { hold: true }, 2_500);
    let _ = hold_eng.on_gpio106_acc(false, 10_000);
    assert_eq!(hold_eng.vehicle_warnings().active_warning_bits(), 0);
    let _ = hold_eng.on_bus_events(&[HwBusEvent::IgnitionCtrlRaw(5)], 10_100);
    let _ = hold_eng.tick(10_100 + ACC_OFF_DEBOUNCE_MS);
    // Driver returns to ACC-only at 40 s (zero 0x0118, zero 0x0167): stale `ig_raw=5` MUST
    // NOT resurrect engine-running allowable!
    let _ = hold_eng.on_gpio106_acc(true, 40_000);
    let _ = hold_eng.tick(55_000);
    assert_eq!(
        hold_eng.vehicle_warnings().active_warning_bits(),
        0,
        "stale ig_raw=5 from prior drive must expire after >= ACC_OFF_DEBOUNCE_MS ACC-OFF"
    );
    // Fresh 0x0118[9]=5 + 5 s fallback + 1 s Set debounce re-enables warnings cleanly.
    let _ = hold_eng.on_bus_events(&[HwBusEvent::IgnitionCtrlRaw(5)], 56_000);
    let _ = hold_eng.tick(61_000);
    let _ = hold_eng.tick(62_000);
    assert!(hold_eng.vehicle_warnings().has_warning(WARN_MIL));
    // PowerAction::EmitShutdown (e.g. SafeShutdown under sustained critical voltage) also
    // clears `ig_raw` & warnings immediately when quiesce begins!
    let _ = hold_eng.on_bus_events(
        &[HwBusEvent::BatteryMv(11_400), HwBusEvent::SafeShutdown],
        63_000,
    );
    let _ = hold_eng.tick(63_000 + SAFE_SHUTDOWN_CRANK_DEBOUNCE_MS);
    assert_eq!(hold_eng.vehicle_warnings().active_warning_bits(), 0);
    let _ = hold_eng.on_gpio106_acc(true, 63_000 + SAFE_SHUTDOWN_CRANK_DEBOUNCE_MS + 100);
    let _ = hold_eng.tick(80_000);
    assert_eq!(
        hold_eng.vehicle_warnings().active_warning_bits(),
        0,
        "EmitShutdown must clear stale ig_raw so cancelled quiesce stays fail-closed"
    );
}

fn assert_0101_fluid_raw_2_fail_closed() {
    // 5. Defense-in-depth on `0x0101` fluid signals: raw `2` (unused/not-equipped) MUST NOT
    //    raise low-fluid warnings, and an active `1 -> 2` transition MUST arm the 1 s Reset
    //    debounce and clear cleanly.
    let mut fluid_eng =
        MzdCoreEngine::new(EngineConfig::default(), Arc::new(DualSourceReverse::new()));
    let _ = fluid_eng.on_bus_events(
        &[
            HwBusEvent::IgnitionCtrlRaw(4),
            HwBusEvent::IgnitionTimer5SecRaw(4),
            HwBusEvent::WasherLevelEquipped(true),
            HwBusEvent::BodyLightingWipersUpdate(BodyLightingWipersEvent {
                valid_mask: BODY_VALID_LIGHTS_WIPERS,
                washer_fluid_level: 2,
                brake_fluid_level: 2,
                ..BodyLightingWipersEvent::default()
            }),
        ],
        1_000,
    );
    let _ = fluid_eng.tick(3_000);
    assert_eq!(fluid_eng.body_lighting_wipers().washer_fluid_level, 0);
    assert_eq!(fluid_eng.body_lighting_wipers().brake_fluid_level, 0);
    let _ = fluid_eng.on_bus_events(
        &[HwBusEvent::BodyLightingWipersUpdate(
            BodyLightingWipersEvent {
                valid_mask: BODY_VALID_LIGHTS_WIPERS,
                washer_fluid_level: 1,
                brake_fluid_level: 1,
                ..BodyLightingWipersEvent::default()
            },
        )],
        3_100,
    );
    let _ = fluid_eng.tick(4_100);
    assert_eq!(fluid_eng.body_lighting_wipers().washer_fluid_level, 1);
    assert_eq!(fluid_eng.body_lighting_wipers().brake_fluid_level, 1);
    let _ = fluid_eng.on_bus_events(
        &[HwBusEvent::BodyLightingWipersUpdate(
            BodyLightingWipersEvent {
                valid_mask: BODY_VALID_LIGHTS_WIPERS,
                washer_fluid_level: 2,
                brake_fluid_level: 2,
                ..BodyLightingWipersEvent::default()
            },
        )],
        4_200,
    );
    let _ = fluid_eng.tick(5_100); // 900 ms < 1,000 ms Reset debounce: still latched
    assert_eq!(fluid_eng.body_lighting_wipers().washer_fluid_level, 1);
    assert_eq!(fluid_eng.body_lighting_wipers().brake_fluid_level, 1);
    let _ = fluid_eng.tick(5_200); // 1,000 ms Reset debounce expires -> both clear!
    assert_eq!(fluid_eng.body_lighting_wipers().washer_fluid_level, 0);
    assert_eq!(fluid_eng.body_lighting_wipers().brake_fluid_level, 0);
}

#[test]
fn pending_crank_safe_shutdown_preserves_run_ignition_and_camera_warmup_until_cancel_or_fire() {
    // 1. Transient crank 0x00E1 while acc_on == true + healthy 14.1 V recovery:
    //    - keeps 6 V rear camera warm-up ON during the 3 s debounce (zero CameraPower(false))
    //    - preserves change-driven IgnitionState::Run without cancelling 0x00E1 early
    //    - keeps lifecycle flash interlock fail-closed while pending, then unlocks at +3 s!
    let mut eng = MzdCoreEngine::new(EngineConfig::default(), Arc::new(DualSourceReverse::new()));
    let init_cam = eng.tick(100);
    assert!(init_cam.bus_tx.contains(&HwBusCommand::CameraPower(true)));

    let _ = eng.on_bus_events(&[HwBusEvent::IgnitionChanged(IgnitionState::Start)], 1_000);
    assert_eq!(eng.power.ignition, IgnitionState::Start);

    let arm = eng.on_bus_events(&[HwBusEvent::SafeShutdown], 2_000);
    assert!(eng.power.is_safe_shutdown_pending());
    assert!(eng.power.is_safe_shutdown_seen());
    assert!(!arm.bus_tx.contains(&HwBusCommand::CameraPower(false)));
    let mid_tick = eng.tick(2_200);
    assert!(
        !mid_tick.bus_tx.contains(&HwBusCommand::CameraPower(false)),
        "pending crank-debounced 0x00E1 must not cut 6 V rear camera warm-up"
    );

    let ign_run = eng.on_bus_events(&[HwBusEvent::IgnitionChanged(IgnitionState::Run)], 2_500);
    assert_eq!(eng.power.ignition, IgnitionState::Run);
    assert!(eng.power.is_safe_shutdown_seen());
    assert!(eng.power.is_safe_shutdown_pending());
    assert!(ign_run.hal_events.iter().any(|e| matches!(
        e,
        HalEvent::Power {
            ignition: IgnitionState::Run,
            ..
        }
    )));

    let _ = eng.on_bus_events(&[HwBusEvent::BatteryMv(14_100)], 3_000);
    let cancel = eng.tick(2_000 + SAFE_SHUTDOWN_CRANK_DEBOUNCE_MS);
    assert!(!eng.power.is_safe_shutdown_seen());
    assert!(!eng.power.is_safe_shutdown_pending());
    assert!(!eng.power.is_quiescing());
    assert_eq!(eng.power.ignition, IgnitionState::Run);
    assert!(!cancel.bus_tx.contains(&HwBusCommand::CameraPower(false)));
    assert!(cancel
        .power_logs
        .iter()
        .any(|l| l.contains("safe_shutdown_cancelled")));

    // 2. Genuine hardware 0x00E1 with battery_mv == None (no CAN / bench) fails closed at +3 s
    //    even after IgnitionChanged(Run), entering Quiescing(LowVoltage) and cutting camera power!
    let mut nobatt =
        MzdCoreEngine::new(EngineConfig::default(), Arc::new(DualSourceReverse::new()));
    let _ = nobatt.tick(100);
    let _ = nobatt.on_bus_events(&[HwBusEvent::SafeShutdown], 2_000);
    let _ = nobatt.on_bus_events(&[HwBusEvent::IgnitionChanged(IgnitionState::Run)], 2_500);
    assert!(nobatt.power.is_safe_shutdown_pending());
    let fire = nobatt.tick(2_000 + SAFE_SHUTDOWN_CRANK_DEBOUNCE_MS);
    assert!(nobatt.power.is_quiescing());
    assert!(fire.hal_events.iter().any(|e| matches!(
        e,
        HalEvent::ShutdownRequested {
            reason: ShutdownReason::LowVoltage,
            ..
        }
    )));
    assert!(fire.bus_tx.contains(&HwBusCommand::CameraPower(false)));
}

#[test]
fn display_power_mode_normalizes_crank_ride_through_stealth_and_quiesce_in_shm_and_evt_power() {
    // 1. Running -> Awake; < 3 s starter-crank AccOffDebounce -> STILL Awake (zero UI blink);
    //    >= 3 s real ACC-OFF -> Quiescing!
    let mut eng = MzdCoreEngine::new(EngineConfig::default(), Arc::new(DualSourceReverse::new()));
    let snap_run = eng.snapshot(100);
    assert_ne!(snap_run.flags & MzdFlags::HAS_DISPLAY_POWER_MODE, 0);
    assert_eq!(snap_run.display_power_mode(), DisplayPowerMode::Awake);

    let crank_drop = eng.on_gpio106_acc(false, 1_000);
    assert_eq!(
        eng.power.power_phase(),
        crate::power::PowerPhase::AccOffDebounce
    );
    let snap_crank = eng.snapshot(1_500);
    assert_eq!(snap_crank.display_power_mode(), DisplayPowerMode::Awake);
    assert!(crank_drop.hal_events.iter().any(|e| matches!(
        e,
        HalEvent::Power {
            acc_on: false,
            display_power_mode: DisplayPowerMode::Awake,
            ..
        }
    )));

    let quiesce_tick = eng.tick(1_000 + crate::power::ACC_OFF_DEBOUNCE_MS);
    assert_eq!(
        eng.snapshot(4_500).display_power_mode(),
        DisplayPowerMode::Quiescing
    );
    assert!(quiesce_tick.hal_events.iter().any(|e| matches!(
        e,
        HalEvent::Power {
            display_power_mode: DisplayPowerMode::Quiescing,
            ..
        }
    )));

    // 2. Door-open Pre-Wake stealth boot -> StealthDark in BOTH snapshot() and initial EvtPower.
    let prewake = MzdCoreEngine::new(
        EngineConfig {
            power: crate::power::PowerConfig {
                prewake_enabled: true,
                prewake_timeout_ms: crate::power::PREWAKE_DEFAULT_HOLD_MS,
                init_acc_on: false,
            },
            ..Default::default()
        },
        Arc::new(DualSourceReverse::new()),
    );
    assert_eq!(
        prewake.snapshot(0).display_power_mode(),
        DisplayPowerMode::StealthDark
    );
    assert!(prewake.initial_events(0).iter().any(|e| matches!(
        e,
        HalEvent::Power {
            stealth_dark: true,
            display_power_mode: DisplayPowerMode::StealthDark,
            ..
        }
    )));
}

#[test]
fn evt_power_emits_on_power_hold_and_reverse_quiescing_phase_transitions() {
    // 1. tick_power() AccOffDebounce -> PowerHold (when client_hold_requested was armed while
    //    Reverse held AccOffDebounce) returns p_acts=[] yet MUST emit EvtPower(PowerHold/Quiescing).
    let mut eng_hold =
        MzdCoreEngine::new(EngineConfig::default(), Arc::new(DualSourceReverse::new()));
    let _ = eng_hold.on_gpio43_edge(true, 500);
    let _ = eng_hold.on_gpio106_acc(false, 1_000);
    let (hold_ack, _) = eng_hold.handle_command(HalCommand::PowerHold { hold: true }, 1_100);
    assert_eq!(hold_ack.status, AckStatus::Ok);
    assert_eq!(
        eng_hold.power.power_phase(),
        crate::power::PowerPhase::AccOffDebounce
    );

    let mut tick_out = EngineStepOutput::default();
    eng_hold.tick_power(1_200, false, &mut tick_out);
    assert_eq!(
        eng_hold.power.power_phase(),
        crate::power::PowerPhase::PowerHold
    );
    assert!(
        tick_out.hal_events.iter().any(|e| matches!(
            e,
            HalEvent::Power {
                power_phase: crate::power::PowerPhase::PowerHold,
                display_power_mode: DisplayPowerMode::Quiescing,
                ..
            }
        )),
        "AccOffDebounce -> PowerHold tick_power must emit EvtPower: {:?}",
        tick_out.hal_events
    );

    // 2. Engaging Reverse during Quiescing pauses Quiescing -> AccOffDebounce (p_acts=[]) and MUST
    //    emit EvtPower with quiescing=false, display_power_mode=Awake.
    let mut eng_rev =
        MzdCoreEngine::new(EngineConfig::default(), Arc::new(DualSourceReverse::new()));
    let _ = eng_rev.on_gpio106_acc(false, 1_000);
    let _ = eng_rev.tick(1_000 + crate::power::ACC_OFF_DEBOUNCE_MS);
    assert_eq!(
        eng_rev.power.power_phase(),
        crate::power::PowerPhase::Quiescing
    );
    let rev_on = eng_rev.on_gpio43_edge(true, 5_000);
    assert_eq!(
        eng_rev.power.power_phase(),
        crate::power::PowerPhase::AccOffDebounce
    );
    assert!(
        rev_on.hal_events.iter().any(|e| matches!(
            e,
            HalEvent::Power {
                power_phase: crate::power::PowerPhase::AccOffDebounce,
                quiescing: false,
                display_power_mode: DisplayPowerMode::Awake,
                ..
            }
        )),
        "Reverse engage during Quiescing must emit EvtPower(Awake): {:?}",
        rev_on.hal_events
    );

    // 3. Disengaging Reverse while !acc_on && client_hold_requested (no deferred shutdown)
    //    transitions AccOffDebounce -> PowerHold (p_acts=[]) and MUST emit EvtPower(PowerHold/Quiescing).
    let mut eng_rev_hold =
        MzdCoreEngine::new(EngineConfig::default(), Arc::new(DualSourceReverse::new()));
    let _ = eng_rev_hold.on_gpio43_edge(true, 500);
    let _ = eng_rev_hold.on_gpio106_acc(false, 1_000);
    let (h2_ack, _) = eng_rev_hold.handle_command(HalCommand::PowerHold { hold: true }, 1_100);
    assert_eq!(h2_ack.status, AckStatus::Ok);
    assert_eq!(
        eng_rev_hold.power.power_phase(),
        crate::power::PowerPhase::AccOffDebounce
    );
    let rev_off = eng_rev_hold.on_gpio43_edge(false, 1_200);
    assert_eq!(
        eng_rev_hold.power.power_phase(),
        crate::power::PowerPhase::PowerHold
    );
    assert!(
        rev_off.hal_events.iter().any(|e| matches!(
            e,
            HalEvent::Power {
                power_phase: crate::power::PowerPhase::PowerHold,
                display_power_mode: DisplayPowerMode::Quiescing,
                ..
            }
        )),
        "Reverse disengage with client_hold_requested must emit EvtPower(PowerHold/Quiescing): {:?}",
        rev_off.hal_events
    );
}
