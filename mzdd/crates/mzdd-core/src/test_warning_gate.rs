// SPDX-License-Identifier: GPL-3.0-or-later
//! Unit tests for typed [`AccPowerGate`], [`SettleGate`], and [`WarningAllowableState`].

use super::*;
use crate::power::ACC_OFF_DEBOUNCE_MS;
use mzd_protocol::{
    IgnitionState, ADAS_FAULT_ACC_FAIL, ADAS_FAULT_DRSS_FAIL, ADAS_FAULT_PCS_FAIL,
    ADAS_FAULT_RADAR_BLOCKED, WARN_AWD_4X4, WARN_BATTERY_CHARGING, WARN_DPF, WARN_MIL,
    WARN_OIL_LEVEL, WARN_REGEN_BRK_FAIL, WARN_TPMS,
};

#[test]
fn warning_gate_starts_fail_closed_and_settles_koeo_vs_engine_run() {
    let mut gate = WarningAllowableState::new(true);
    assert_eq!(gate.acc_gate(), AccPowerGate::On);
    assert_eq!(gate.ig_on_gate(), SettleGate::Blocked);
    assert_eq!(gate.engine_run_gate(), SettleGate::Blocked);
    assert_eq!(gate.allowed_vehicle_warning_bits(), 0);

    // KOEO (4): arms ig_on settle only, keeps engine_run blocked even past 5 s.
    gate.on_ignition_ctrl_raw(4, 1_000);
    assert_eq!(gate.ig_on_gate(), SettleGate::Settling { since_ms: 1_000 });
    assert_eq!(gate.engine_run_gate(), SettleGate::Blocked);
    assert!(!gate.poll_timers(1_000 + WARNING_IGNITION_SETTLE_MS - 1));
    assert!(gate.poll_timers(1_000 + WARNING_IGNITION_SETTLE_MS));
    assert_eq!(gate.ig_on_gate(), SettleGate::Allowed);
    assert_eq!(gate.engine_run_gate(), SettleGate::Blocked);
    assert_eq!(gate.allowed_vehicle_warning_bits() & WARN_MIL, 0);
    assert_eq!(
        gate.allowed_vehicle_warning_bits() & WARN_BATTERY_CHARGING,
        0
    );

    // Engine running (5): keeps ig_on Allowed and arms engine_run Settling.
    gate.on_ignition_ctrl_raw(5, 7_000);
    assert_eq!(gate.ig_on_gate(), SettleGate::Allowed);
    assert_eq!(
        gate.engine_run_gate(),
        SettleGate::Settling { since_ms: 7_000 }
    );
    assert!(gate.poll_timers(7_000 + WARNING_IGNITION_SETTLE_MS));
    assert_eq!(gate.engine_run_gate(), SettleGate::Allowed);
    assert_ne!(gate.allowed_vehicle_warning_bits() & WARN_MIL, 0);
    assert_ne!(
        gate.allowed_vehicle_warning_bits() & WARN_BATTERY_CHARGING,
        0
    );
}

#[test]
fn warning_gate_crank_grace_preserves_ig_raw_under_3s_and_expires_at_3s() {
    // Brief < 3 s starter-crank ACC drop preserves ig_raw and re-arms settle on ACC recovery.
    let mut crank = WarningAllowableState::new(true);
    crank.on_ignition_ctrl_raw(5, 1_000);
    crank.on_ignition_timer_5sec(5, 1_100);
    assert_eq!(crank.ig_on_gate(), SettleGate::Allowed);
    assert_eq!(crank.engine_run_gate(), SettleGate::Allowed);

    assert!(crank.on_acc_changed(false, 2_000));
    assert_eq!(
        crank.acc_gate(),
        AccPowerGate::OffCrankGrace { since_ms: 2_000 }
    );
    assert_eq!(crank.ig_on_gate(), SettleGate::Blocked);
    assert_eq!(crank.engine_run_gate(), SettleGate::Blocked);
    assert_eq!(crank.ig_raw(), Some(5));

    assert!(crank.on_acc_changed(true, 2_000 + ACC_OFF_DEBOUNCE_MS - 1));
    assert_eq!(crank.acc_gate(), AccPowerGate::On);
    assert_eq!(crank.ig_raw(), Some(5));
    assert_eq!(
        crank.ig_on_gate(),
        SettleGate::Settling {
            since_ms: 2_000 + ACC_OFF_DEBOUNCE_MS - 1,
        }
    );
    assert_eq!(
        crank.engine_run_gate(),
        SettleGate::Settling {
            since_ms: 2_000 + ACC_OFF_DEBOUNCE_MS - 1,
        }
    );

    // Sustained >= 3 s ACC-OFF expires ig_raw cleanly.
    let mut parked = WarningAllowableState::new(true);
    parked.on_ignition_ctrl_raw(5, 1_000);
    assert!(parked.on_acc_changed(false, 2_000));
    assert!(!parked.poll_timers(2_000 + ACC_OFF_DEBOUNCE_MS - 1));
    assert_eq!(parked.ig_raw(), Some(5));
    assert!(!parked.poll_timers(2_000 + ACC_OFF_DEBOUNCE_MS));
    assert_eq!(parked.acc_gate(), AccPowerGate::OffExpired);
    assert_eq!(parked.ig_raw(), None);
}

#[test]
fn warning_gate_shutdown_reset_and_acc_off_stray_ctrl_frame_expiry() {
    let mut g = WarningAllowableState::new(true);
    g.on_ignition_ctrl_raw(5, 1_000);
    g.on_ignition_timer_5sec(5, 1_050);
    assert!(g.is_engine_run_allowed());

    // EmitShutdown while ACC still ON clears ig_raw & settle gates while preserving AccPowerGate::On.
    g.on_shutdown_requested();
    assert_eq!(g.acc_gate(), AccPowerGate::On);
    assert_eq!(g.ig_raw(), None);
    assert_eq!(g.ig_on_gate(), SettleGate::Blocked);
    assert_eq!(g.engine_run_gate(), SettleGate::Blocked);

    // Stray 0x0118[9]=5 while ACC is off enters OffCrankGrace and expires at ACC_OFF_DEBOUNCE_MS.
    let mut off = WarningAllowableState::new(false);
    assert_eq!(off.acc_gate(), AccPowerGate::OffExpired);
    off.on_ignition_ctrl_raw(5, 5_000);
    assert_eq!(
        off.acc_gate(),
        AccPowerGate::OffCrankGrace { since_ms: 5_000 }
    );
    assert_eq!(off.ig_raw(), Some(5));
    // Shutdown immediately clears OffCrankGrace -> OffExpired.
    off.on_shutdown_requested();
    assert_eq!(off.acc_gate(), AccPowerGate::OffExpired);
    assert_eq!(off.ig_raw(), None);
}

#[test]
fn warning_gate_0167_start_crank_preserves_settling() {
    let mut g = WarningAllowableState::new(true);
    g.on_ignition_ctrl_raw(4, 1_000);
    g.on_ignition_timer_5sec(4, 1_200);
    assert_eq!(g.ig_on_gate(), SettleGate::Allowed);

    // IgnitionState::Start cancels settling but preserves already-Allowed ig_on_gate.
    g.on_ignition_state(IgnitionState::Start);
    assert_eq!(g.ig_on_gate(), SettleGate::Allowed);
    assert_eq!(g.engine_run_gate(), SettleGate::Blocked);

    // Advance to engine running (5), then receive late 0x0167(4): preserves engine_run Settling.
    g.on_ignition_ctrl_raw(5, 2_000);
    assert_eq!(
        g.engine_run_gate(),
        SettleGate::Settling { since_ms: 2_000 }
    );
    g.on_ignition_timer_5sec(4, 2_100);
    assert_eq!(
        g.engine_run_gate(),
        SettleGate::Settling { since_ms: 2_000 }
    );
    assert!(g.poll_timers(2_000 + WARNING_IGNITION_SETTLE_MS));
    assert_eq!(g.engine_run_gate(), SettleGate::Allowed);
}

#[test]
fn warning_gate_trim_setters_validate_and_gate_correctly() {
    let mut g = WarningAllowableState::new(true);
    g.on_ignition_ctrl_raw(5, 1_000);
    assert!(g.poll_timers(1_000 + WARNING_IGNITION_SETTLE_MS));

    // Gasoline non-HEV FWD without i-ELOOP & without MRCC/washer sensor: exact trim gating.
    assert!(g.set_fuel_type_primary(1));
    assert!(!g.set_fuel_type_primary(0xff)); // SNA rejected fail-closed
    assert!(!g.set_fuel_type_primary(0)); // unset rejected fail-closed
    assert!(g.set_regen_type(1));
    assert!(!g.set_regen_type(0xff));
    assert!(g.set_drive_type(2));
    assert!(!g.set_drive_type(0xff));
    assert!(g.set_pcs_mrcc_type(0));
    assert!(!g.set_pcs_mrcc_type(0xff));
    assert!(g.set_washer_lvl_equipped(false));
    let bits = g.allowed_vehicle_warning_bits();
    assert_eq!(
        bits & (WARN_TPMS | WARN_DPF | WARN_REGEN_BRK_FAIL | WARN_AWD_4X4),
        0
    );
    assert_ne!(bits & WARN_OIL_LEVEL, 0);
    assert!(g.allows_engine_run_non_hev());
    assert!(g.allows_tpms_0120());
    assert!(!g.allows_washer_fluid_warn());
    assert_eq!(g.allowed_smartbrake_fault_bits(), 0);
    assert_eq!(g.allowed_ccm_fault_bits(), 0);
}

#[test]
fn warning_gate_hev_and_mrcc_trim_enables_cluster_tpms_and_adas() {
    let mut g = WarningAllowableState::new(true);
    g.on_ignition_ctrl_raw(5, 1_000);
    assert!(g.poll_timers(1_000 + WARNING_IGNITION_SETTLE_MS));

    // HEV + MRCC/DRSS trim enables cluster WARN_TPMS and ADAS bits while disabling non-HEV bits.
    assert!(g.set_fuel_type_primary(5));
    assert!(g.set_pcs_mrcc_type(8));
    assert!(g.set_washer_lvl_equipped(true));
    let hev_bits = g.allowed_vehicle_warning_bits();
    assert_ne!(hev_bits & WARN_TPMS, 0);
    assert_eq!(hev_bits & (WARN_MIL | WARN_OIL_LEVEL), 0);
    assert!(!g.allows_engine_run_non_hev());
    assert!(!g.allows_tpms_0120());
    assert!(g.allows_washer_fluid_warn());
    assert_eq!(
        g.allowed_smartbrake_fault_bits(),
        ADAS_FAULT_ACC_FAIL | ADAS_FAULT_PCS_FAIL
    );
    assert_eq!(
        g.allowed_ccm_fault_bits(),
        ADAS_FAULT_DRSS_FAIL | ADAS_FAULT_RADAR_BLOCKED
    );
}
