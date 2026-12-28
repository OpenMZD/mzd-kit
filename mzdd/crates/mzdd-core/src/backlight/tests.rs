// SPDX-License-Identifier: GPL-3.0-or-later
//! Unit tests for `BacklightController` ramps, transient scale, and illumination transitions.

use super::*;

#[test]
fn smooth_800ms_dim_25ms_wake_and_0ms_reverse_override() {
    let mut bl = BacklightController::new(false);
    assert_eq!(bl.hardware_pwm(), 5_000);
    assert_eq!(bl.scrim_alpha(), 0);

    // Start 800 ms dim-to-black
    bl.set_screen_off(true, 1_000);
    assert!(bl.is_ramping());
    assert!(bl.tick(1_400));
    assert!(bl.hardware_pwm() > 0 && bl.hardware_pwm() < 5_000);
    assert!(bl.tick(1_800));
    assert_eq!(bl.hardware_pwm(), 0);
    assert_eq!(bl.scrim_alpha(), 255);
    assert!(!bl.is_ramping());

    // First touch consumes wake and completes 25 ms ramp
    assert!(bl.on_user_input("touch", 2_000));
    assert!(bl.tick(2_025));
    assert_eq!(bl.hardware_pwm(), 5_000);
    assert_eq!(bl.scrim_alpha(), 0);

    // Stealth pre-wake dark -> 0 ms FMVSS 111 Reverse snaps >= 2500 PWM immediately!
    bl.set_stealth_dark(true);
    assert_eq!(bl.hardware_pwm(), 0);
    assert!(bl.set_reverse(true, 3_000));
    assert!(bl.hardware_pwm() >= PREWAKE_REVERSE_MIN_PWM);
    assert_eq!(bl.scrim_alpha(), 0);
    assert!(!bl.on_user_input("touch", 3_010));
}

#[test]
fn transient_scale_day_ease_out_cubic_and_monotonic_ramp_up() {
    // 1. Day 28% @ 380 ms (`5000 -> 1400`) with exact easeOutCubic midpoint (`t=0.5 -> 0.875`).
    let mut bl = BacklightController::new(false);
    assert_eq!(bl.hardware_pwm(), 5_000);
    assert!(!bl.has_active_ramp());
    bl.set_transient_scale(28, 380, 1_000, true);
    assert!(bl.has_active_ramp());
    assert_eq!(bl.hardware_pwm(), 5_000); // starts from current 100% at t=0
    let mid = bl.tick_detailed(1_190); // elapsed=190ms (t=0.5): 100% - (72% * 0.875) = 37.0% -> 1850
    assert!(mid.pwm_changed);
    assert!(
        !mid.display_event_changed,
        "100 Hz scale ramp must emit zero HalEvent::Display IPC chatter"
    );
    assert_eq!(bl.hardware_pwm(), 1_850);
    assert!(bl.has_active_ramp());

    // Ramp completes cleanly at 1380 ms -> exact 1400 PWM, user day_percent stays 50%.
    let done = bl.tick_detailed(1_380);
    assert!(done.pwm_changed);
    assert!(!done.display_event_changed);
    assert_eq!(bl.hardware_pwm(), 1_400);
    assert_eq!(bl.day_percent(), 50);
    assert!(!bl.has_active_ramp());

    // 2. Ramp back up 28% -> 100% over 320 ms (monotonically non-decreasing easeOutCubic).
    bl.set_transient_scale(100, 320, 2_000, true);
    assert!(bl.has_active_ramp());
    let mut prev_pwm = bl.hardware_pwm();
    for step_ms in (10..=320).step_by(10) {
        let _ = bl.tick_detailed(2_000 + step_ms);
        let cur = bl.hardware_pwm();
        assert!(cur >= prev_pwm, "ramp-up must be monotonic at +{step_ms}ms");
        prev_pwm = cur;
    }
    assert_eq!(bl.hardware_pwm(), 5_000);
    assert!(!bl.has_active_ramp());
}

#[test]
fn transient_scale_night_floor_led_off_reverse_and_screen_off_invariants() {
    let mut bl = BacklightController::new(false);

    // Night 65% @ 380 ms (`150 -> 98`) and dimmest Night step -5 (`10`) floored at MIN_HW_DUTY.
    bl.set_night_policy(NightModePolicy::Night, 3_000);
    assert_eq!(bl.hardware_pwm(), 150);
    bl.set_transient_scale(65, 380, 3_000, true);
    let _ = bl.tick_detailed(3_380);
    assert_eq!(bl.hardware_pwm(), 98);
    assert_eq!(bl.night_percent(), 50);
    assert_eq!(bl.night_trim_step(), Some(0));

    bl.set_night_trim_step(-5, 3_400); // base=10, scaled 65% -> 7 -> clamped to MIN_HW_DUTY=10
    assert_eq!(bl.hardware_pwm(), MIN_HW_DUTY);

    // scale=0 -> true LED-off 0 (even when base_pwm > 0!).
    bl.set_night_policy(NightModePolicy::Day, 3_500);
    bl.set_transient_scale(0, 0, 3_500, true);
    assert_eq!(bl.hardware_pwm(), 0);
    assert!(!bl.has_active_ramp());

    // FMVSS 111 Reverse 0 ms unconditional bypass while scaled to 0%!
    assert!(bl.set_reverse(true, 3_600));
    assert_eq!(bl.hardware_pwm(), 5_000);
    assert!(bl.set_reverse(false, 3_700));
    assert_eq!(bl.hardware_pwm(), 0);

    // Screen-off and stealth-dark always win (scale=100% NEVER lights a blanked screen).
    bl.set_screen_off(true, 3_800);
    let _ = bl.tick_detailed(4_600);
    assert_eq!(bl.hardware_pwm(), 0);
    bl.set_transient_scale(100, 0, 4_700, true);
    assert_eq!(bl.hardware_pwm(), 0);
    assert!(bl.is_screen_off());
}

#[test]
fn pre_guest_ready_zero_flash_ramp_and_mid_ramp_interruption() {
    let mut bl = BacklightController::new(false);
    // Pre-CmdGuestReady: CmdSetBacklightScale(28%, 380ms) holds PWM=0 without flashing 5000!
    bl.set_transient_scale(28, 380, 500, false);
    assert_eq!(bl.hardware_pwm(), 0);
    assert_eq!(bl.transient_scale_x1000(), 0);
    assert!(!bl.has_active_ramp());

    // CmdGuestReady unlocks modeset at t=1000ms: starts strictly at PWM=0, arms 0->28% ramp.
    bl.on_display_modeset_ready(1_000);
    assert_eq!(bl.hardware_pwm(), 0);
    assert!(bl.has_active_ramp());

    // First 10 ms tick climbs gently off 0 (never flashing full 5000 PWM!).
    let t1 = bl.tick_detailed(1_010);
    assert!(t1.pwm_changed);
    assert!(!t1.display_event_changed);
    let pwm_10ms = bl.hardware_pwm();
    assert!((MIN_HW_DUTY..200).contains(&pwm_10ms));

    // Mid-ramp interruption at t=1150ms -> ramp up to 100% over 320ms with zero backward snap!
    let _ = bl.tick_detailed(1_150);
    let pwm_before_interrupt = bl.hardware_pwm();
    bl.set_transient_scale(100, 320, 1_150, true);
    assert_eq!(bl.hardware_pwm(), pwm_before_interrupt);
    let _ = bl.tick_detailed(1_160);
    assert!(bl.hardware_pwm() >= pwm_before_interrupt);
    let _ = bl.tick_detailed(1_470);
    assert_eq!(bl.hardware_pwm(), 5_000);
    assert!(!bl.has_active_ramp());

    // reset_transient_scale immediately recovers 100% from 0%.
    bl.set_transient_scale(0, 0, 2_000, true);
    assert_eq!(bl.hardware_pwm(), 0);
    assert!(bl.reset_transient_scale());
    assert_eq!(bl.hardware_pwm(), 5_000);
    assert!(!bl.has_active_ramp());
}

#[test]
fn boot_veil_night_to_day_illumination_flip_ramps_smoothly_without_pwm_spike() {
    // Boot in Night (trim -2 => base=50), BootVeil at scale=65% => 33 PWM.
    // At t=2128ms CAN flips night=true -> false (Day base=5000):
    //   - MUST NOT snap instantaneously to 3250 PWM!
    //   - Stays at 33 PWM at t=2128ms and ramps smoothly over 250ms.
    // At t=2145ms (+17ms) Guest sends scale=28% ramp=250ms (target 1400 PWM):
    //   - Continues smoothly from mid-ramp to 1400 PWM with ZERO overshoot!
    let mut bl = BacklightController::new(false);
    assert!(bl.on_can_illumination(true, 0, 814));
    bl.set_night_trim_step(-2, 1_368);
    bl.set_transient_scale(65, 250, 1_374, true);
    let _ = bl.tick_detailed(1_641);
    assert_eq!(bl.hardware_pwm(), 33);
    assert!(!bl.has_active_ramp());

    // CAN flips Night -> Day at 2128 ms while BootVeil scale=65% is active.
    assert!(bl.on_can_illumination(false, 100, 2_128));
    assert!(!bl.effective_night_mode());
    assert_eq!(
        bl.hardware_pwm(),
        33,
        "Night->Day flip during BootVeil must keep 33 PWM at t=0 (no 3250 PWM flash!)"
    );
    assert!(bl.has_active_ramp());

    // +10 ms tick rises gently without ever approaching 3250 PWM.
    let t10 = bl.tick_detailed(2_138);
    assert!(t10.pwm_changed);
    assert!(!t10.display_event_changed);
    let pwm_2138 = bl.hardware_pwm();
    assert!(
        pwm_2138 > 33 && pwm_2138 < 1_000,
        "expected gentle rise at +10ms, got {pwm_2138}"
    );

    // +17 ms (2145 ms): Guest reacts to Day mode and requests scale=28% @ 250ms (target=1400).
    bl.set_transient_scale(28, 250, 2_145, true);
    let pwm_2145 = bl.hardware_pwm();
    assert!(
        pwm_2145 >= pwm_2138 && pwm_2145 < 1_400,
        "re-targeting to Day 28% must not spike to 3250 (got {pwm_2145})"
    );
    let mut prev = pwm_2145;
    for dt in (10..=250).step_by(10) {
        let _ = bl.tick_detailed(2_145 + dt);
        let cur = bl.hardware_pwm();
        assert!(
            cur >= prev && cur <= 1_400,
            "Day 28% veil transition must climb monotonically without overshoot at +{dt}ms (prev={prev}, cur={cur})"
        );
        prev = cur;
    }
    assert_eq!(bl.hardware_pwm(), 1_400);
    assert!(!bl.has_active_ramp());
}

#[test]
fn boot_veil_illumination_flip_completion_reverse_and_full_scale_snap() {
    // If Guest never updates scale after Night->Day, ramp still finishes cleanly at 65% (3250) in 250ms.
    let mut bl2 = BacklightController::new(false);
    assert!(bl2.on_can_illumination(true, 0, 100));
    bl2.set_night_trim_step(-2, 100);
    bl2.set_transient_scale(65, 0, 200, true);
    assert_eq!(bl2.hardware_pwm(), 33);
    assert!(bl2.on_can_illumination(false, 100, 1_000));
    assert_eq!(bl2.hardware_pwm(), 33);
    assert!(bl2.has_active_ramp());
    let _ = bl2.tick_detailed(1_000 + ILLUMINATION_VEIL_RAMP_MS);
    assert_eq!(bl2.hardware_pwm(), 3_250);
    assert!(!bl2.has_active_ramp());

    // FMVSS 111: Reverse ALWAYS snaps instantaneously (0 ms) even during active BootVeil scale!
    let mut bl_rev = BacklightController::new(false);
    assert!(bl_rev.on_can_illumination(true, 0, 100));
    bl_rev.set_transient_scale(65, 0, 200, true);
    assert!(bl_rev.set_reverse(true, 300));
    assert!(bl_rev.on_can_illumination(false, 100, 400));
    assert_eq!(bl_rev.hardware_pwm(), 5_000);
    assert!(!bl_rev.has_active_ramp());

    // Normal driving (scale == 100%): Night->Day snaps immediately with zero extra ramp.
    let mut bl_full = BacklightController::new(false);
    assert!(bl_full.on_can_illumination(true, 0, 100));
    assert_eq!(bl_full.hardware_pwm(), 150);
    assert!(bl_full.on_can_illumination(false, 100, 200));
    assert_eq!(bl_full.hardware_pwm(), 5_000);
    assert!(!bl_full.has_active_ramp());
}
