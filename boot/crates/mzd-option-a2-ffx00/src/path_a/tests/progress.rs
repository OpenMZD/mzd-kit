// SPDX-License-Identifier: GPL-3.0-or-later
//! Unit tests for `ProgressEmitThrottle` and `EtaSmoother`.

use crate::path_a::{EtaSmoother, PathAProgressPhase, ProgressEmitKind, ProgressEmitThrottle};
use std::time::{Duration, Instant};

#[test]
fn progress_emit_throttle_coalesces_duplicate_chunks_and_emits_transitions() {
    let mut th = ProgressEmitThrottle::new();
    let t0 = Instant::now();
    assert_eq!(
        th.classify(
            PathAProgressPhase::ResizingMazda,
            12,
            Some("Less than 1 min remaining"),
            t0
        ),
        ProgressEmitKind::FullUiAndSerial
    );
    // 15,000 identical callbacks within < 5 s MUST all skip!
    for i in 1..=15_000u64 {
        let t = t0 + Duration::from_micros(i * 100);
        assert_eq!(
            th.classify(
                PathAProgressPhase::ResizingMazda,
                12,
                Some("Less than 1 min remaining"),
                t
            ),
            ProgressEmitKind::Skip
        );
    }
    // After >= 5 s with unchanged visuals -> serial heartbeat only (no redundant fb0 blit!)
    let t5 = t0 + Duration::from_secs(6);
    assert_eq!(
        th.classify(
            PathAProgressPhase::ResizingMazda,
            12,
            Some("Less than 1 min remaining"),
            t5
        ),
        ProgressEmitKind::SerialHeartbeatOnly
    );
    // Immediately after heartbeat -> Skip again
    assert_eq!(
        th.classify(
            PathAProgressPhase::ResizingMazda,
            12,
            Some("Less than 1 min remaining"),
            t5 + Duration::from_millis(50)
        ),
        ProgressEmitKind::Skip
    );
    // Changing pct or phase or Done immediately triggers FullUiAndSerial
    assert_eq!(
        th.classify(
            PathAProgressPhase::ResizingMazda,
            13,
            Some("Less than 1 min remaining"),
            t5 + Duration::from_millis(60)
        ),
        ProgressEmitKind::FullUiAndSerial
    );
    assert_eq!(
        th.classify(
            PathAProgressPhase::Verifying,
            13,
            Some("Less than 1 min remaining"),
            t5 + Duration::from_millis(70)
        ),
        ProgressEmitKind::FullUiAndSerial
    );
    assert_eq!(
        th.classify(
            PathAProgressPhase::Done,
            100,
            None,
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
            Some("Less than 1 min remaining"),
            t0
        ),
        ProgressEmitKind::FullUiAndSerial
    );

    // Simulated 30 Hz ETA/pct churn within < 500 ms in the same phase MUST coalesce to Skip!
    for i in 1..=14u64 {
        let t = t0 + Duration::from_millis(i * 33);
        let eta = if i % 2 == 0 {
            Some("Less than 1 min remaining")
        } else {
            Some("About 1 min remaining")
        };
        assert_eq!(
            th.classify(
                PathAProgressPhase::RestoringMazda,
                50 + (i as u8 % 3),
                eta,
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
            Some("Less than 1 min remaining"),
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
    assert_eq!(sm.format_remaining_secs(256), "About 5 min remaining");
    assert_eq!(sm.format_remaining_secs(44), "Less than 1 min remaining");
    assert_eq!(sm.format_remaining_secs(59), "Less than 1 min remaining");
    assert_eq!(sm.format_remaining_secs(60), "About 1 min remaining");

    // Monotonic pct latch MUST prevent `22% -> 9%` backward percentage jumps!
    let mut mono = ProgressEmitThrottle::new();
    let (k1, p1) = mono.classify_monotonic(
        PathAProgressPhase::ResizingMazda,
        22,
        Some("Less than 1 min remaining"),
        t0,
    );
    assert_eq!(p1, 22);
    assert_eq!(k1, ProgressEmitKind::FullUiAndSerial);
    let (k2, p2) = mono.classify_monotonic(
        PathAProgressPhase::ResizingMazda,
        9,
        Some("Less than 1 min remaining"),
        t0 + Duration::from_secs(1),
    );
    assert_eq!(p2, 22, "monotonic pct must never move backward");
    assert_eq!(k2, ProgressEmitKind::Skip);

    // Phase labels MUST use "Mazda resources" (never "Mazda system") and zero "OS"
    assert_eq!(
        PathAProgressPhase::ResizingMazda.label(),
        "Resizing Mazda resources"
    );
    assert_eq!(
        PathAProgressPhase::RestoringMazda.label(),
        "Restoring Mazda resources"
    );
    assert_eq!(PathAProgressPhase::InstallingOs.label(), "Installing");
}
