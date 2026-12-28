// SPDX-License-Identifier: GPL-3.0-or-later
//! Unit tests for `LvdsSyncState`.

use super::*;

#[test]
fn lvds_sync_state_waits_for_post_drm_wake_gen_and_forces_cold_wake() {
    let mut sync = LvdsSyncState::default();

    // Pre-modeset (wake_gen == 0): stay silent even if target_pwm is non-zero.
    assert_eq!(sync.next_action(0, 0, false), LvdsSyncAction::None);
    assert_eq!(sync.next_action(5_000, 0, false), LvdsSyncAction::None);

    // Post-DRM modeset (CmdGuestReady or DRM_FAILOVER SETCRTC bumps wake_gen 0 -> 1):
    // must trigger ColdWakeAndSetBrightness(5000)!
    assert_eq!(
        sync.next_action(5_000, 1, false),
        LvdsSyncAction::ColdWakeAndSetBrightness(5_000)
    );
    sync.record_brightness_applied(5_000);

    // Steady state sends nothing; subsequent brightness change sends SetBrightness only.
    assert_eq!(sync.next_action(5_000, 1, false), LvdsSyncAction::None);
    assert_eq!(
        sync.next_action(7_500, 1, false),
        LvdsSyncAction::SetBrightness(7_500)
    );
    sync.record_brightness_applied(7_500);

    // Manual Screen Off (stealth_dark=false) MUST use SetBrightness(0) (NOT SleepDark) so
    // touch-to-wake stays active, then back on forces ColdWakeAndSetBrightness again.
    assert_eq!(
        sync.next_action(0, 1, false),
        LvdsSyncAction::SetBrightness(0)
    );
    sync.record_brightness_applied(0);
    assert_eq!(
        sync.next_action(5_000, 1, false),
        LvdsSyncAction::ColdWakeAndSetBrightness(5_000)
    );
    sync.record_brightness_applied(5_000);

    // Guest restart / DRM failover bumping wake_gen 1 -> 2 forces ColdWakeAndSetBrightness
    // even when target_pwm is unchanged (5000 == last_pwm)!
    assert_eq!(
        sync.next_action(5_000, 2, false),
        LvdsSyncAction::ColdWakeAndSetBrightness(5_000)
    );
    sync.record_brightness_applied(5_000);
    assert_eq!(sync.next_action(5_000, 2, false), LvdsSyncAction::None);

    // Door-Open Stealth Pre-Wake lifecycle:
    // 1. Pre-modeset (wake_gen == 0): stays silent (no UART1 traffic before pixel-clock lock).
    let mut stealth = LvdsSyncState::default();
    assert_eq!(stealth.next_action(0, 0, true), LvdsSyncAction::None);
    // 2. Post-modeset with stealth_dark=true, target_pwm=0 -> SleepDark (mode 6) once!
    assert_eq!(stealth.next_action(0, 1, true), LvdsSyncAction::SleepDark);
    stealth.record_sleep_applied();
    assert_eq!(stealth.next_action(0, 1, true), LvdsSyncAction::None);
    // 3. FMVSS 111 Reverse mid-Pre-Wake (stealth_dark=true, target_pwm>=2500) snaps bright!
    assert_eq!(
        stealth.next_action(5_000, 1, true),
        LvdsSyncAction::ColdWakeAndSetBrightness(5_000)
    );
    stealth.record_brightness_applied(5_000);
    // 4. Reverse exit while still stealth-dark returns cleanly to SleepDark (mode 6).
    assert_eq!(stealth.next_action(0, 1, true), LvdsSyncAction::SleepDark);
    stealth.record_sleep_applied();
    assert_eq!(stealth.next_action(0, 1, true), LvdsSyncAction::None);
    // 5. ACC OFF -> ON wakes with ColdWakeAndSetBrightness (mode 18) immediately!
    assert_eq!(
        stealth.next_action(5_000, 2, false),
        LvdsSyncAction::ColdWakeAndSetBrightness(5_000)
    );
    stealth.record_brightness_applied(5_000);
    assert_eq!(stealth.next_action(5_000, 2, false), LvdsSyncAction::None);
}

#[test]
fn lvds_sync_state_cold_boot_zero_flash_crest_veil_ramp() {
    // Cold-Boot Zero-Flash Crest Veil Ramp:
    // CmdGuestReady bumps wake_gen 0 -> 1 while target_pwm == 0 (deferred cold scale armed).
    // Panel stays LED-off (None) at t=0, then runs ColdWakeAndSetBrightness(108) on the first
    // non-zero 10 ms ramp step, followed by smooth SetBrightness steps up to 1400!
    let mut veil = LvdsSyncState::default();
    assert_eq!(veil.next_action(0, 1, false), LvdsSyncAction::None);
    assert_eq!(
        veil.next_action(108, 1, false),
        LvdsSyncAction::ColdWakeAndSetBrightness(108)
    );
    veil.record_brightness_applied(108);
    assert_eq!(
        veil.next_action(215, 1, false),
        LvdsSyncAction::SetBrightness(215)
    );
    veil.record_brightness_applied(215);
    assert_eq!(
        veil.next_action(1_400, 1, false),
        LvdsSyncAction::SetBrightness(1_400)
    );
    veil.record_brightness_applied(1_400);
}
