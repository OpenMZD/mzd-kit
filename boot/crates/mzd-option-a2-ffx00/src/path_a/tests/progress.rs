// SPDX-License-Identifier: GPL-3.0-or-later
//! Unit tests for `ProgressEmitThrottle`, `EtaSmoother`, and `OverallEtaTracker`.

use crate::path_a::{
    EtaSmoother, OverallEtaTracker, PathAProgressPhase, ProgressEmitKind, ProgressEmitThrottle,
};
use std::time::{Duration, Instant};

#[test]
fn progress_emit_throttle_coalesces_duplicate_chunks_and_emits_transitions() {
    let mut th = ProgressEmitThrottle::new();
    let t0 = Instant::now();
    assert_eq!(
        th.classify(
            PathAProgressPhase::BackingUpMazda,
            12,
            Some("About 2 min remaining"),
            true,
            t0
        ),
        ProgressEmitKind::FullUiAndSerial
    );
    // 15,000 identical 64 KiB callbacks within < 5 s MUST all skip!
    for i in 1..=15_000u64 {
        let t = t0 + Duration::from_micros(i * 100);
        assert_eq!(
            th.classify(
                PathAProgressPhase::BackingUpMazda,
                12,
                Some("About 2 min remaining"),
                true,
                t
            ),
            ProgressEmitKind::Skip
        );
    }
    // After >= 5 s with unchanged visuals -> serial heartbeat only (no redundant fb0 blit!)
    let t5 = t0 + Duration::from_secs(6);
    assert_eq!(
        th.classify(
            PathAProgressPhase::BackingUpMazda,
            12,
            Some("About 2 min remaining"),
            true,
            t5
        ),
        ProgressEmitKind::SerialHeartbeatOnly
    );
    // Immediately after heartbeat -> Skip again
    assert_eq!(
        th.classify(
            PathAProgressPhase::BackingUpMazda,
            12,
            Some("About 2 min remaining"),
            true,
            t5 + Duration::from_millis(50)
        ),
        ProgressEmitKind::Skip
    );
    // Changing pct or phase or Done immediately triggers FullUiAndSerial
    assert_eq!(
        th.classify(
            PathAProgressPhase::BackingUpMazda,
            13,
            Some("About 2 min remaining"),
            true,
            t5 + Duration::from_millis(60)
        ),
        ProgressEmitKind::FullUiAndSerial
    );
    assert_eq!(
        th.classify(
            PathAProgressPhase::Verifying,
            13,
            Some("About 2 min remaining"),
            true,
            t5 + Duration::from_millis(70)
        ),
        ProgressEmitKind::FullUiAndSerial
    );
    assert_eq!(
        th.classify(
            PathAProgressPhase::Done,
            100,
            None,
            false,
            t5 + Duration::from_millis(80)
        ),
        ProgressEmitKind::FullUiAndSerial
    );
}

#[test]
fn progress_emit_throttle_enforces_500ms_visual_cadence_and_eta_hysteresis() {
    let mut th = ProgressEmitThrottle::new();
    let t0 = Instant::now();
    assert_eq!(
        th.classify(
            PathAProgressPhase::RestoringMazda,
            50,
            Some("About 4 min remaining"),
            true,
            t0
        ),
        ProgressEmitKind::FullUiAndSerial
    );

    // Simulated 30 Hz ETA/pct churn within < 500 ms in the same phase MUST coalesce to Skip!
    for i in 1..=14u64 {
        let t = t0 + Duration::from_millis(i * 33); // 33 ms .. 462 ms
        let eta = if i % 2 == 0 {
            Some("About 4 min remaining")
        } else {
            Some("About 5 min remaining")
        };
        assert_eq!(
            th.classify(
                PathAProgressPhase::RestoringMazda,
                50 + (i as u8 % 3),
                eta,
                true,
                t
            ),
            ProgressEmitKind::Skip
        );
    }

    // At >= 500 ms, the pending change emits cleanly!
    let t500 = t0 + Duration::from_millis(500);
    assert_eq!(
        th.classify(
            PathAProgressPhase::RestoringMazda,
            52,
            Some("About 4 min remaining"),
            true,
            t500
        ),
        ProgressEmitKind::FullUiAndSerial
    );

    // Phase change or 100% boundary still emits IMMEDIATELY even 10 ms later!
    assert_eq!(
        th.classify(
            PathAProgressPhase::Verifying,
            71,
            None,
            true,
            t500 + Duration::from_millis(10)
        ),
        ProgressEmitKind::FullUiAndSerial
    );

    // EtaSmoother hysteresis: 100 rapid 240 s <-> 245 s oscillations hold "About 4 min remaining"!
    let mut sm = EtaSmoother::new();
    assert_eq!(sm.format_remaining_secs(240), "About 4 min remaining");
    for i in 0..100u64 {
        let rem = if i % 2 == 0 { 242 } else { 239 };
        assert_eq!(sm.format_remaining_secs(rem), "About 4 min remaining");
    }
    // Legitimate stall > +15 s past 240 s boundary (256 s) steps up honestly to 5 min.
    assert_eq!(sm.format_remaining_secs(256), "About 5 min remaining");
    // Smooth countdown crosses 45 s into "< 1 min" and holds against 45..59 s bounce!
    assert_eq!(sm.format_remaining_secs(44), "Less than 1 min remaining");
    assert_eq!(sm.format_remaining_secs(59), "Less than 1 min remaining");
    assert_eq!(sm.format_remaining_secs(60), "About 1 min remaining");

    // Monotonic pct latch MUST prevent `22% -> 9%` backward percentage jumps!
    let mut mono = ProgressEmitThrottle::new();
    let (k1, p1) = mono.classify_monotonic(
        PathAProgressPhase::BackingUpMazda,
        22,
        Some("About 3 min remaining"),
        true,
        t0,
    );
    assert_eq!(p1, 22);
    assert_eq!(k1, ProgressEmitKind::FullUiAndSerial);
    let (k2, p2) = mono.classify_monotonic(
        PathAProgressPhase::BackingUpMazda,
        9,
        Some("About 3 min remaining"),
        true,
        t0 + Duration::from_secs(1),
    );
    assert_eq!(p2, 22, "monotonic pct must never move backward");
    assert_eq!(k2, ProgressEmitKind::Skip);

    // OverallEtaTracker produces a single continuous remaining-time estimate across Backup -> Restore
    let p1_bytes = 878 * 1024 * 1024u64;
    let mut tracker = OverallEtaTracker::new(true, p1_bytes);
    let eta_bak = tracker
        .on_backup_progress(p1_bytes / 2, p1_bytes, 40.0)
        .expect("calibrated overall ETA during backup");
    assert!(eta_bak.contains("remaining"));
    let eta_rest_start = tracker
        .on_restore_progress(p1_bytes / 10, p1_bytes, 20.0)
        .expect("calibrated overall ETA during restore");
    assert!(eta_rest_start.contains("remaining"));
    let eta_rest_end = tracker
        .on_restore_progress(p1_bytes - 1024 * 1024, p1_bytes, 180.0)
        .expect("overall ETA near end of restore");
    assert!(eta_rest_end.contains("remaining"));

    // Phase labels MUST use "Mazda resources" (never "Mazda system") and zero "OS"
    assert_eq!(
        PathAProgressPhase::BackingUpMazda.label(),
        "Backing up Mazda resources"
    );
    assert_eq!(
        PathAProgressPhase::RestoringMazda.label(),
        "Restoring Mazda resources"
    );
    assert_eq!(PathAProgressPhase::InstallingOs.label(), "Installing");
}
