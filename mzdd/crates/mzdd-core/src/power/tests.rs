// SPDX-License-Identifier: GPL-3.0-or-later
//! Unit tests for typed [`PowerLifecycle`], [`SafeShutdownLatch`], and lifecycle safety interlocks.

use super::*;
use mzd_protocol::{
    AckStatus, CarKey, IgnitionState, InterlockBlock, ShutdownReason, GUEST_QUIESCE_BUDGET_MS,
    MAX_POWER_HOLD_MS,
};

#[test]
fn stealth_prewake_honors_45s_ceiling_and_quiesce_deadline() {
    assert_eq!(PREWAKE_DEFAULT_HOLD_MS, 45_000);
    assert!(
        PREWAKE_DEFAULT_HOLD_MS + u64::from(GUEST_QUIESCE_BUDGET_MS)
            <= u64::from(MAX_POWER_HOLD_MS)
    );
    let mut p = PowerSupervisor::new(PowerConfig {
        prewake_enabled: true,
        prewake_timeout_ms: PREWAKE_DEFAULT_HOLD_MS,
        init_acc_on: false,
    });
    assert!(p.is_prewake_active());
    assert!(p.is_stealth_dark());
    assert_eq!(p.lifecycle(), PowerLifecycle::PreWake { started_ms: 0 });
    assert!(p.tick(44_900, false).is_empty());
    assert_eq!(
        p.tick(45_000, false),
        vec![PowerAction::EmitShutdown {
            reason: ShutdownReason::AccOff,
            deadline_ms: GUEST_QUIESCE_BUDGET_MS,
        }]
    );
    assert_eq!(
        p.lifecycle(),
        PowerLifecycle::Quiescing {
            reason: ShutdownReason::AccOff,
            started_ms: 45_000,
            guest_acked: false,
            stealth_dark: true,
        }
    );
    assert!(p.is_stealth_dark());
    assert_eq!(
        p.tick(45_250, false),
        vec![
            PowerAction::SignalPowerdownReady,
            PowerAction::SetPowerHold(false),
        ]
    );
    assert_eq!(
        p.lifecycle(),
        PowerLifecycle::PoweringDown { stealth_dark: true }
    );
    assert!(p.is_stealth_dark());
    assert!(p.is_quiescing());
}

#[test]
fn gpio106_debouncer_rejects_glitches_and_sysfs_errors() {
    let mut deb = AccGpioDebouncer::new(false);
    assert!(!deb.confirmed_acc_on());
    for _ in 0..10 {
        assert_eq!(deb.sample_raw_high(Ok(true)), None);
    }
    assert_eq!(deb.sample_raw_high(Ok(false)), None);
    assert_eq!(deb.sample_raw_high(Ok(false)), None);
    assert_eq!(deb.sample_raw_high(Ok(true)), None);
    assert!(!deb.confirmed_acc_on());

    assert_eq!(deb.sample_raw_high(Ok(false)), None);
    assert_eq!(deb.sample_raw_high(Ok(false)), None);
    assert_eq!(deb.sample_raw_high(Err(())), None);
    assert!(!deb.confirmed_acc_on());
}

#[test]
fn gpio106_debouncer_active_low_polarity_glitch_filter_and_edge_only() {
    let mut deb = AccGpioDebouncer::new(false);
    assert_eq!(deb.sample_raw_high(Ok(false)), None);
    assert_eq!(deb.sample_raw_high(Ok(false)), None);
    assert_eq!(deb.sample_raw_high(Ok(false)), Some(true));
    assert!(deb.confirmed_acc_on());

    for _ in 0..20 {
        assert_eq!(deb.sample_raw_high(Ok(false)), None);
    }
    for _ in 0..10 {
        assert_eq!(deb.sample_raw_high(Err(())), None);
    }
    assert!(deb.confirmed_acc_on());

    assert_eq!(deb.sample_raw_high(Ok(true)), None);
    assert_eq!(deb.sample_raw_high(Ok(true)), None);
    assert_eq!(deb.sample_raw_high(Ok(true)), Some(false));
    assert!(!deb.confirmed_acc_on());
    assert_eq!(deb.sample_raw_high(Ok(true)), None);
}

#[test]
fn interlocks_and_early_boot_back_and_camera_power_policy() {
    let inp = InterlockInputs {
        reverse_active: false,
        acc_on: true,
        safe_shutdown: SafeShutdownLatch::None,
        vip_alive: true,
        speed_kph_x10: 0,
        battery_gate: BatteryFlashGate::Insufficient,
        stock_backup: StockBackupStatus::Verified,
    };
    assert_eq!(
        evaluate_lifecycle_interlock(inp, false),
        InterlockBlock::None
    );
    assert_eq!(
        evaluate_lifecycle_interlock(inp, true),
        InterlockBlock::LowBattery
    );
    let no_backup = InterlockInputs {
        stock_backup: StockBackupStatus::Unverified,
        ..inp
    };
    assert_eq!(
        evaluate_lifecycle_interlock(no_backup, false),
        InterlockBlock::UnverifiedBackup
    );
    assert_eq!(
        evaluate_usb_try_interlock(no_backup),
        InterlockBlock::None,
        "Try Live must not require internal stock backup or 11.0V flash gate"
    );

    let mut cam = CameraPowerPolicy::default();
    assert_eq!(cam.evaluate(0, false, false, true, 0), Some(true));
    assert_eq!(cam.evaluate(35_000, false, false, true, 250), None);
    assert_eq!(cam.evaluate(45_000, false, false, true, 250), Some(false));
    assert_eq!(cam.evaluate(46_000, false, false, true, 100), Some(true));
    assert_eq!(cam.evaluate(47_000, false, true, true, 0), Some(false));
    assert_eq!(cam.evaluate(47_100, true, true, false, 0), Some(true));
}

#[test]
fn early_boot_back_trigger_honors_hold_window_and_safety_blocks() {
    let mut trig = EarlyBootBackTrigger::new(false);
    assert!(!trig.on_key(CarKey::Nav, true, 100, false, 0));
    assert!(!trig.on_key(CarKey::Back, true, 100, true, 0));
    assert!(!trig.on_key(CarKey::Back, true, 100, false, 10));
    assert!(!trig.on_key(CarKey::Back, true, 200, false, 0));
    assert!(!trig.tick(600, false, 0));
    assert!(!trig.on_key(CarKey::Back, false, 600, false, 0));

    assert!(!trig.on_key(CarKey::Back, true, 2_000, false, 0));
    assert_eq!(
        trig.hold_deadline_ms(),
        Some(2_000 + EARLY_BOOT_BACK_HOLD_MS)
    );
    assert!(!trig.tick(2_000 + EARLY_BOOT_BACK_HOLD_MS - 1, false, 0));
    assert!(trig.tick(2_000 + EARLY_BOOT_BACK_HOLD_MS, false, 0));
    assert!(!trig.is_armed());
    assert!(!trig.tick(4_000, false, 0));

    let mut mid_rev = EarlyBootBackTrigger::new(false);
    assert!(!mid_rev.on_key(CarKey::Back, true, 500, false, 0));
    assert!(!mid_rev.tick(1_000, true, 0));
    assert_eq!(mid_rev.hold_deadline_ms(), None);

    let mut already = EarlyBootBackTrigger::new(true);
    assert!(!already.on_key(CarKey::Back, true, 100, false, 0));
    assert!(!already.tick(1_500, false, 0));

    let mut late = EarlyBootBackTrigger::new(false);
    assert!(!late.on_key(CarKey::Back, true, EARLY_BOOT_BACK_WINDOW_MS + 1, false, 0));
    assert!(!late.is_armed());
}

#[test]
fn acc_only_mode_stays_awake_on_ignition_off_and_genuine_acc_off_still_shuts_down() {
    let mut p = PowerSupervisor::new(PowerConfig {
        prewake_enabled: false,
        prewake_timeout_ms: PREWAKE_DEFAULT_HOLD_MS,
        init_acc_on: true,
    });
    assert!(p.acc_on());

    assert!(p.on_ignition(IgnitionState::Off, 1_000).is_empty());
    assert!(p.acc_on());
    assert_eq!(p.ignition, IgnitionState::Off);
    assert!(!p.is_quiescing());
    assert!(p.tick(15_000, false).is_empty());

    assert!(p.on_acc_changed(false, 20_000).is_empty());
    assert!(!p.acc_on());
    assert!(p.tick(20_000 + ACC_OFF_DEBOUNCE_MS - 1, false).is_empty());
    assert_eq!(
        p.tick(20_000 + ACC_OFF_DEBOUNCE_MS, false),
        vec![PowerAction::EmitShutdown {
            reason: ShutdownReason::AccOff,
            deadline_ms: GUEST_QUIESCE_BUDGET_MS,
        }]
    );
    assert!(p.is_quiescing());

    let wake = p.on_ignition(IgnitionState::Run, 20_000 + ACC_OFF_DEBOUNCE_MS + 100);
    assert!(p.acc_on());
    assert_eq!(p.ignition, IgnitionState::Run);
    assert!(!p.is_quiescing());
    assert!(wake.contains(&PowerAction::SetPowerHold(true)));
}

#[test]
fn flash_battery_guard_is_11v_while_acc_off_cutoffs_stay_unchanged() {
    assert_eq!(MIN_SAFE_BATTERY_MV, 11_000);
    assert_eq!(LOW_BATTERY_CUTOFF_MV, 11_900);
    assert_eq!(CRITICAL_BATTERY_MV, 11_500);

    let mut p = PowerSupervisor::new(PowerConfig::default());
    assert!(!p.is_battery_fresh_and_safe(1_000));

    assert_eq!(p.on_battery_mv(10_999, 1_000), Some(10_999));
    assert!(!p.is_battery_fresh_and_safe(1_000));

    assert_eq!(p.on_battery_mv(11_000, 2_000), Some(11_000));
    assert!(p.is_battery_fresh_and_safe(2_000));
    assert!(!p.is_battery_fresh_and_safe(2_000 + BATTERY_MAX_AGE_MS + 1));
}

#[test]
fn gpio106_acc_off_ignores_lagging_can_ignition_frames() {
    let mut p = PowerSupervisor::new(PowerConfig::default());
    let _ = p.on_ignition(IgnitionState::Run, 1_000);
    assert!(p.acc_on());
    assert_eq!(p.ignition, IgnitionState::Run);

    assert!(p.on_gpio106_acc(false, 10_000, false).is_empty());
    assert!(!p.acc_on());
    assert_eq!(p.ignition, IgnitionState::Off);
    assert_eq!(p.power_phase(), PowerPhase::AccOffDebounce);

    for (ts, ign) in [
        (10_100u64, IgnitionState::Run),
        (10_200, IgnitionState::Acc),
        (10_350, IgnitionState::Start),
        (10_450, IgnitionState::Run),
    ] {
        assert!(p.on_ignition(ign, ts).is_empty());
        assert!(!p.acc_on());
        assert_eq!(p.ignition, IgnitionState::Off);
        assert_eq!(p.power_phase(), PowerPhase::AccOffDebounce);
    }

    assert!(p.tick(10_000 + ACC_OFF_DEBOUNCE_MS - 1, false).is_empty());
    assert_eq!(
        p.tick(10_000 + ACC_OFF_DEBOUNCE_MS, false),
        vec![PowerAction::EmitShutdown {
            reason: ShutdownReason::AccOff,
            deadline_ms: GUEST_QUIESCE_BUDGET_MS,
        }]
    );
    assert!(p.is_quiescing());
    assert!(p
        .on_ignition(IgnitionState::Run, 10_000 + ACC_OFF_DEBOUNCE_MS + 50)
        .is_empty());
    assert!(p.is_quiescing());

    let wake = p.on_gpio106_acc(true, 10_000 + ACC_OFF_DEBOUNCE_MS + 100, false);
    assert!(p.acc_on());
    assert!(!p.is_quiescing());
    assert!(wake.contains(&PowerAction::SetPowerHold(true)));
    let _ = p.on_ignition(IgnitionState::Run, 10_000 + ACC_OFF_DEBOUNCE_MS + 200);
    assert_eq!(p.ignition, IgnitionState::Run);
}

#[test]
fn stealth_prewake_ignores_lagging_can_ignition_frames() {
    let mut pw = PowerSupervisor::new(PowerConfig {
        prewake_enabled: true,
        prewake_timeout_ms: PREWAKE_DEFAULT_HOLD_MS,
        init_acc_on: false,
    });
    assert!(pw.is_prewake_active());
    assert!(pw.is_stealth_dark());
    for ign in [IgnitionState::Acc, IgnitionState::Run, IgnitionState::Start] {
        assert!(pw.on_ignition(ign, 500).is_empty());
        assert!(pw.is_prewake_active());
        assert!(pw.is_stealth_dark());
        assert_eq!(pw.ignition, IgnitionState::Off);
    }
    let pw_wake = pw.on_gpio106_acc(true, 2_000, false);
    assert!(!pw.is_prewake_active());
    assert!(!pw.is_stealth_dark());
    assert!(pw.acc_on());
    assert!(pw_wake.contains(&PowerAction::SyncStealth {
        stealth_dark: false,
        stealth_muted: false,
    }));
}

#[test]
fn safe_shutdown_ignores_lagging_can_ignition_frames() {
    let mut ss = PowerSupervisor::new(PowerConfig::default());
    let _ = ss.on_gpio106_acc(true, 100, false);
    let _ = ss.on_battery_sample(11_400, 900, false);
    assert!(ss.on_safe_shutdown(1_000).is_empty());
    assert_eq!(
        ss.safe_shutdown(),
        SafeShutdownLatch::PendingCrankDebounce { armed_at_ms: 1_000 }
    );
    assert!(ss.on_ignition(IgnitionState::Run, 1_100).is_empty());
    assert!(ss.is_safe_shutdown_pending());
    let ss_fire = ss.tick(1_000 + SAFE_SHUTDOWN_CRANK_DEBOUNCE_MS, false);
    assert_eq!(ss.safe_shutdown(), SafeShutdownLatch::Confirmed);
    assert!(ss.is_quiescing());
    assert!(ss_fire.contains(&PowerAction::EmitShutdown {
        reason: ShutdownReason::LowVoltage,
        deadline_ms: GUEST_QUIESCE_BUDGET_MS,
    }));
    assert!(ss.on_ignition(IgnitionState::Run, 4_100).is_empty());
    assert!(ss.is_quiescing());

    let mut ss_pw = PowerSupervisor::new(PowerConfig {
        prewake_enabled: true,
        prewake_timeout_ms: PREWAKE_DEFAULT_HOLD_MS,
        init_acc_on: false,
    });
    let ss_pw_acts = ss_pw.on_safe_shutdown(1_000);
    assert_eq!(ss_pw.safe_shutdown(), SafeShutdownLatch::Confirmed);
    assert!(ss_pw.is_quiescing());
    assert!(ss_pw_acts.contains(&PowerAction::EmitShutdown {
        reason: ShutdownReason::LowVoltage,
        deadline_ms: GUEST_QUIESCE_BUDGET_MS,
    }));
    assert!(ss_pw.on_ignition(IgnitionState::Run, 1_100).is_empty());
    assert!(ss_pw.is_quiescing());
}

#[test]
fn starter_crank_rides_through_koeo_low_voltage_and_transient_safe_shutdown() {
    assert_eq!(ACC_OFF_DEBOUNCE_MS, 3_000);
    assert_eq!(SAFE_SHUTDOWN_CRANK_DEBOUNCE_MS, 3_000);

    // (a) KOEO 11,463 mV + GPIO106 ACC drop for 1,200 ms (9.8 V sag) + recovery: zero shutdown.
    let mut p = PowerSupervisor::new(PowerConfig::default());
    let (acc_v, acts_v) = p.on_battery_sample(11_463, 1_000, false);
    assert_eq!(acc_v, Some(11_463));
    assert!(acts_v.is_empty());
    assert!(p.on_gpio106_acc(false, 2_000, false).is_empty());
    assert_eq!(p.power_phase(), PowerPhase::AccOffDebounce);
    let (_, sag_acts) = p.on_battery_sample(9_800, 2_400, false);
    assert!(sag_acts.is_empty());
    assert!(p.tick(3_100, false).is_empty());
    let rec = p.on_gpio106_acc(true, 3_200, false);
    assert_eq!(p.lifecycle(), PowerLifecycle::Running);
    assert!(rec.iter().all(|a| !matches!(
        a,
        PowerAction::EmitShutdown { .. } | PowerAction::SignalPowerdownReady
    )));
    assert!(p.tick(10_000, false).is_empty());

    // (b) VIP 0x00E1 during 1,200 ms starter crank + ACC recovery cancels cleanly.
    let mut p2 = PowerSupervisor::new(PowerConfig::default());
    let _ = p2.on_battery_sample(11_463, 1_000, false);
    assert!(p2.on_gpio106_acc(false, 2_000, false).is_empty());
    assert!(p2.on_safe_shutdown(2_100).is_empty());
    assert!(p2.is_safe_shutdown_pending());
    assert!(p2.tick(3_000, false).is_empty());
    let rec2 = p2.on_gpio106_acc(true, 3_200, false);
    assert_eq!(p2.lifecycle(), PowerLifecycle::Running);
    assert_eq!(p2.safe_shutdown(), SafeShutdownLatch::None);
    assert!(rec2.iter().all(|a| !matches!(
        a,
        PowerAction::EmitShutdown { .. } | PowerAction::SignalPowerdownReady
    )));

    // (b2) Transient 0x00E1 while ACC stays ON & voltage recovers (> 11.5 V) cancels at +3 s.
    let mut p2b = PowerSupervisor::new(PowerConfig::default());
    let _ = p2b.on_battery_sample(11_400, 1_000, false);
    assert!(p2b.on_safe_shutdown(2_000).is_empty());
    let _ = p2b.on_battery_sample(14_100, 3_500, false);
    assert!(p2b
        .tick(2_000 + SAFE_SHUTDOWN_CRANK_DEBOUNCE_MS - 1, false)
        .is_empty());
    assert!(p2b
        .tick(2_000 + SAFE_SHUTDOWN_CRANK_DEBOUNCE_MS, false)
        .is_empty());
    assert_eq!(p2b.safe_shutdown(), SafeShutdownLatch::None);
    assert_eq!(p2b.lifecycle(), PowerLifecycle::Running);
}

#[test]
fn genuine_safe_shutdown_and_park_fire_in_all_phases() {
    // 0x00E1 during genuine ACC-OFF -> LowVoltage at 3 s.
    let mut p3 = PowerSupervisor::new(PowerConfig::default());
    let _ = p3.on_battery_sample(12_600, 1_000, false);
    assert!(p3.on_gpio106_acc(false, 2_000, false).is_empty());
    assert!(p3.on_safe_shutdown(2_100).is_empty());
    assert!(p3.tick(4_999, false).is_empty());
    assert_eq!(
        p3.tick(5_000, false),
        vec![PowerAction::EmitShutdown {
            reason: ShutdownReason::LowVoltage,
            deadline_ms: GUEST_QUIESCE_BUDGET_MS,
        }]
    );

    // 0x00E1 during PreWake -> immediate LowVoltage.
    let mut p4 = PowerSupervisor::new(PowerConfig {
        prewake_enabled: true,
        prewake_timeout_ms: PREWAKE_DEFAULT_HOLD_MS,
        init_acc_on: false,
    });
    assert_eq!(
        p4.on_safe_shutdown(1_000),
        vec![PowerAction::EmitShutdown {
            reason: ShutdownReason::LowVoltage,
            deadline_ms: GUEST_QUIESCE_BUDGET_MS,
        }]
    );

    // 0x00E1 during Running with sustained <= 11.5 V -> LowVoltage at +3 s.
    let mut p5 = PowerSupervisor::new(PowerConfig::default());
    let _ = p5.on_battery_sample(11_200, 1_000, false);
    assert!(p5.on_safe_shutdown(2_000).is_empty());
    assert!(p5.tick(4_999, false).is_empty());
    assert_eq!(
        p5.tick(5_000, false),
        vec![PowerAction::EmitShutdown {
            reason: ShutdownReason::LowVoltage,
            deadline_ms: GUEST_QUIESCE_BUDGET_MS,
        }]
    );

    // 0x00E1 during post-drive PowerHold -> immediate LowVoltage.
    let mut p6 = PowerSupervisor::new(PowerConfig::default());
    let _ = p6.set_client_power_hold(true, 100);
    let _ = p6.on_battery_sample(12_600, 200, false);
    assert!(p6.on_gpio106_acc(false, 1_000, false).is_empty());
    assert_eq!(p6.power_phase(), PowerPhase::PowerHold);
    assert_eq!(
        p6.on_safe_shutdown(1_500),
        vec![PowerAction::EmitShutdown {
            reason: ShutdownReason::LowVoltage,
            deadline_ms: GUEST_QUIESCE_BUDGET_MS,
        }]
    );

    // Genuine park (ACC OFF >= 3 s, healthy battery) -> clean AccOff.
    let mut p7 = PowerSupervisor::new(PowerConfig::default());
    let _ = p7.on_battery_sample(12_600, 1_000, false);
    assert!(p7.on_gpio106_acc(false, 2_000, false).is_empty());
    assert!(p7.tick(4_999, false).is_empty());
    assert_eq!(
        p7.tick(5_000, false),
        vec![PowerAction::EmitShutdown {
            reason: ShutdownReason::AccOff,
            deadline_ms: GUEST_QUIESCE_BUDGET_MS,
        }]
    );
}

#[test]
fn safe_shutdown_fails_closed_without_fresh_healthy_battery_and_tracks_ignition() {
    // Absent battery fails closed to LowVoltage at +3 s.
    let mut p_nobatt = PowerSupervisor::new(PowerConfig::default());
    assert!(p_nobatt.on_safe_shutdown(2_000).is_empty());
    assert!(p_nobatt.tick(4_999, false).is_empty());
    assert_eq!(
        p_nobatt.tick(5_000, false),
        vec![PowerAction::EmitShutdown {
            reason: ShutdownReason::LowVoltage,
            deadline_ms: GUEST_QUIESCE_BUDGET_MS,
        }]
    );
    assert_eq!(p_nobatt.safe_shutdown(), SafeShutdownLatch::Confirmed);

    // Stale battery (> BATTERY_MAX_AGE_MS) fails closed to LowVoltage at +3 s.
    let mut p_stale = PowerSupervisor::new(PowerConfig::default());
    let _ = p_stale.on_battery_sample(12_600, 1_000, false);
    assert!(p_stale.on_safe_shutdown(20_000).is_empty());
    assert!(p_stale.tick(22_999, false).is_empty());
    assert_eq!(
        p_stale.tick(23_000, false),
        vec![PowerAction::EmitShutdown {
            reason: ShutdownReason::LowVoltage,
            deadline_ms: GUEST_QUIESCE_BUDGET_MS,
        }]
    );

    // Reverse-deferred expiry with absent battery also fails closed.
    let mut p_rev_nobatt = PowerSupervisor::new(PowerConfig::default());
    assert!(p_rev_nobatt
        .on_safe_shutdown_with_reverse(2_000, true)
        .is_empty());
    assert!(p_rev_nobatt.tick(5_000, true).is_empty());
    assert!(p_rev_nobatt.has_deferred_shutdown());
    assert_eq!(
        p_rev_nobatt.on_reverse_changed(false, 5_100),
        vec![PowerAction::EmitShutdown {
            reason: ShutdownReason::LowVoltage,
            deadline_ms: GUEST_QUIESCE_BUDGET_MS,
        }]
    );

    // Pending 0x00E1 preserves change-driven Start -> Run updates without cancelling 0x00E1.
    let mut p_ign = PowerSupervisor::new(PowerConfig::default());
    let _ = p_ign.on_ignition(IgnitionState::Start, 1_000);
    assert!(p_ign.on_safe_shutdown(2_000).is_empty());
    assert!(p_ign.on_ignition(IgnitionState::Run, 2_500).is_empty());
    assert_eq!(p_ign.ignition, IgnitionState::Run);
    assert!(p_ign.is_safe_shutdown_pending());
    let _ = p_ign.on_battery_sample(14_100, 3_000, false);
    assert!(p_ign.tick(5_000, false).is_empty());
    assert_eq!(p_ign.safe_shutdown(), SafeShutdownLatch::None);
    assert_eq!(p_ign.ignition, IgnitionState::Run);
}

#[test]
fn power_lifecycle_preserves_stealth_dark_across_reverse_pause_and_guest_ack() {
    // Stealth PreWake -> Quiescing -> Reverse pause preserves stealth_dark -> Reverse release -> PoweringDown.
    let mut p = PowerSupervisor::new(PowerConfig {
        prewake_enabled: true,
        prewake_timeout_ms: PREWAKE_DEFAULT_HOLD_MS,
        init_acc_on: false,
    });
    assert_eq!(p.tick(45_000, false).len(), 1);
    assert!(p.is_stealth_dark());
    assert!(p.on_reverse_changed(true, 45_050).is_empty());
    assert!(!p.is_quiescing());
    assert!(p.is_stealth_dark());
    assert!(p.has_deferred_shutdown());

    // Guest powerdown-ready in Reverse fails closed with InhibitedByReverse.
    assert_eq!(
        p.on_guest_powerdown_ready_checked(true),
        Err(AckStatus::InhibitedByReverse)
    );
    assert_eq!(
        p.set_client_power_hold_checked(false, 45_080, true),
        Err(AckStatus::InhibitedByReverse)
    );

    // Reverse release re-enters Quiescing with stealth_dark still true; guest ack completes PoweringDown.
    let resume = p.on_reverse_changed(false, 45_100);
    assert_eq!(
        resume,
        vec![PowerAction::EmitShutdown {
            reason: ShutdownReason::AccOff,
            deadline_ms: GUEST_QUIESCE_BUDGET_MS,
        }]
    );
    assert!(p.is_stealth_dark());
    let done = p.on_guest_powerdown_ready_checked(false).unwrap();
    assert_eq!(
        done,
        vec![
            PowerAction::SignalPowerdownReady,
            PowerAction::SetPowerHold(false),
        ]
    );
    assert_eq!(
        p.lifecycle(),
        PowerLifecycle::PoweringDown { stealth_dark: true }
    );

    // Reverse exit after expired pending 0x00E1 with healthy ACC-ON cancels cleanly via SSOT helper.
    let mut rev_ok = PowerSupervisor::new(PowerConfig::default());
    let _ = rev_ok.on_battery_sample(14_100, 1_000, true);
    assert!(rev_ok.on_safe_shutdown_with_reverse(2_000, true).is_empty());
    assert!(rev_ok.on_reverse_changed(false, 5_000).is_empty());
    assert_eq!(rev_ok.safe_shutdown(), SafeShutdownLatch::None);
    assert_eq!(rev_ok.lifecycle(), PowerLifecycle::Running);

    // Dying-alternator Quiescing while acc_on == true never regresses to AccOffDebounce on ACC OFF.
    let mut alt = PowerSupervisor::new(PowerConfig::default());
    let _ = alt.on_battery_sample(11_200, 1_000, false);
    assert!(alt.on_safe_shutdown(2_000).is_empty());
    assert_eq!(alt.tick(5_000, false).len(), 1);
    assert!(alt.acc_on());
    assert!(alt.is_quiescing());
    assert!(alt.on_gpio106_acc(false, 5_050, false).is_empty());
    assert!(!alt.acc_on());
    assert!(alt.is_quiescing());
    assert_eq!(alt.power_phase(), PowerPhase::Quiescing);
}
