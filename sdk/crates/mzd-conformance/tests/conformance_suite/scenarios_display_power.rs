// SPDX-License-Identifier: GPL-3.0-or-later
//! Display brightness, Reverse DRM handover/opt-out, and ACC-OFF power conformance scenarios.

use super::client_helpers::{
    connect_hal, is_healthy_present, recv_event_matching, send_cmd_expect, wait_shm_predicate,
};
use super::{CarStimulus, ConformanceBackend};
use mzd_protocol::{
    endpoint_path, AckStatus, DrmYieldReason, HalClient, HalCommand, HalEvent, HalFrame, MzdFlags,
    NightModePolicy, PowerPhase, ShutdownReason, StateShmReader, DRM_YIELD_TIMEOUT_MS,
    GUEST_CAP_REVERSE_RENDER, GUEST_QUIESCE_BUDGET_MS, STATE_SHM_FILE,
};
use std::time::Duration;

fn verify_brightness_steps_and_night_trim(hal: &mut HalClient, shm: &StateShmReader, ctx: &str) {
    // Direct percent + out-of-range check
    send_cmd_expect(
        hal,
        1,
        HalCommand::SetBrightness { percent: 80 },
        AckStatus::Ok,
        ctx,
    );
    assert_eq!(shm.read().backlight_pct, 80, "[{ctx}]");
    send_cmd_expect(
        hal,
        2,
        HalCommand::SetBrightness { percent: 101 },
        AckStatus::InvalidValue,
        ctx,
    );

    // Canonical Stock 11-step absolute mapping (-5 -> 0%, 0 -> 50%, +5 -> 100%)
    send_cmd_expect(
        hal,
        3,
        HalCommand::SetBrightnessStep { step: -5 },
        AckStatus::Ok,
        ctx,
    );
    assert_eq!(shm.read().backlight_pct, 0, "[{ctx}]");
    send_cmd_expect(
        hal,
        4,
        HalCommand::SetBrightnessStep { step: 5 },
        AckStatus::Ok,
        ctx,
    );
    assert_eq!(shm.read().backlight_pct, 100, "[{ctx}]");
    send_cmd_expect(
        hal,
        5,
        HalCommand::SetBrightnessStep { step: 6 },
        AckStatus::InvalidValue,
        ctx,
    );

    // Night trim step modifies Night regime independently of Day brightness (100%).
    send_cmd_expect(
        hal,
        6,
        HalCommand::SetNightMode {
            mode: NightModePolicy::Night,
        },
        AckStatus::Ok,
        ctx,
    );
    assert!(shm.read().is_night_mode(), "[{ctx}]");
    send_cmd_expect(
        hal,
        7,
        HalCommand::SetNightTrimStep { step: -3 },
        AckStatus::Ok,
        ctx,
    );
    assert_eq!(shm.read().backlight_pct, 20, "[{ctx}]");
    send_cmd_expect(
        hal,
        8,
        HalCommand::SetNightTrimStep { step: -6 },
        AckStatus::InvalidValue,
        ctx,
    );

    // Returning to Day restores preserved Day brightness (100%).
    send_cmd_expect(
        hal,
        9,
        HalCommand::SetNightMode {
            mode: NightModePolicy::Day,
        },
        AckStatus::Ok,
        ctx,
    );
    assert!(!shm.read().is_night_mode(), "[{ctx}]");
    assert_eq!(shm.read().backlight_pct, 100, "[{ctx}]");
}

fn verify_transient_backlight_scale(hal: &mut HalClient, shm: &StateShmReader, ctx: &str) {
    // Transient backlight scale (`0x0119`): returns Ok with `persisted = false`, leaves user
    // `backlight_pct` (100%) untouched, emits zero `HalEvent::Display` chatter, clamps
    // out-of-range inputs, and logs compact flight-recorder telemetry.
    let (ack_scale, scale_events) = send_cmd_expect(
        hal,
        13,
        HalCommand::SetBacklightScale {
            scale_pct: 28,
            ramp_ms: 380,
        },
        AckStatus::Ok,
        ctx,
    );
    assert!(
        !ack_scale.persisted,
        "[{ctx}] transient backlight scale must never persist"
    );
    assert!(
        !scale_events
            .iter()
            .any(|ev| matches!(ev, HalEvent::Display { .. })),
        "[{ctx}] transient backlight scale must not emit Display event chatter"
    );
    assert_eq!(shm.read().backlight_pct, 100, "[{ctx}]");

    let (ack_clamp, clamp_events) = send_cmd_expect(
        hal,
        14,
        HalCommand::SetBacklightScale {
            scale_pct: 180,
            ramp_ms: 9_000,
        },
        AckStatus::Ok,
        ctx,
    );
    assert!(!ack_clamp.persisted, "[{ctx}]");
    assert!(
        !clamp_events
            .iter()
            .any(|ev| matches!(ev, HalEvent::Display { .. })),
        "[{ctx}] clamped backlight scale must not emit Display event chatter"
    );
    assert_eq!(shm.read().backlight_pct, 100, "[{ctx}]");

    let (_ack_rec, pre_ack_events) =
        send_cmd_expect(hal, 15, HalCommand::DumpFlightRecorder, AckStatus::Ok, ctx);
    let rec: String = pre_ack_events
        .into_iter()
        .filter_map(|ev| match ev {
            HalEvent::FlightRecorder { text, .. } => Some(text),
            _ => None,
        })
        .collect();
    assert!(
        rec.contains("scale=28% ramp=380ms"),
        "[{ctx}] missing 28% scale flight-recorder entry:\n{rec}"
    );
    assert!(
        rec.contains("scale=100% ramp=3000ms"),
        "[{ctx}] missing clamped 100%/3000ms flight-recorder entry:\n{rec}"
    );
}

pub fn scenario_display_brightness_steps_night_trim_auto_mode_and_unbounded_timeout(
    b: &mut dyn ConformanceBackend,
) {
    let ctx = b.name();
    let shm = StateShmReader::open(&endpoint_path(b.run_dir(), STATE_SHM_FILE)).unwrap();
    let (mut hal, _, _) = connect_hal(b.run_dir());

    verify_brightness_steps_and_night_trim(&mut hal, &shm, ctx);

    // Auto night mode tracks vehicle illumination observation.
    send_cmd_expect(
        &mut hal,
        10,
        HalCommand::SetNightMode {
            mode: NightModePolicy::Auto,
        },
        AckStatus::Ok,
        ctx,
    );
    b.stimulate(CarStimulus::Illumination {
        night_mode: true,
        dimmer_level: 3,
    });
    wait_shm_predicate(&shm, Duration::from_secs(1), |s| s.is_night_mode());
    b.stimulate(CarStimulus::Illumination {
        night_mode: false,
        dimmer_level: 8,
    });
    wait_shm_predicate(&shm, Duration::from_secs(1), |s| !s.is_night_mode());

    // #21 no-taste-bounds: arbitrary representable u16 screen-off timeout accepted.
    send_cmd_expect(
        &mut hal,
        11,
        HalCommand::SetScreenOffTimeout {
            seconds: 45,
            wake_for_nav: Some(true),
        },
        AckStatus::Ok,
        ctx,
    );
    send_cmd_expect(
        &mut hal,
        12,
        HalCommand::SetScreenOffTimeout {
            seconds: 0,
            wake_for_nav: None,
        },
        AckStatus::Ok,
        ctx,
    );

    verify_transient_backlight_scale(&mut hal, &shm, ctx);
}

pub fn scenario_reverse_drm_handover_default_guest_cooperative_yield_and_150ms_timeout(
    b: &mut dyn ConformanceBackend,
) {
    let ctx = b.name();
    let shm = StateShmReader::open(&endpoint_path(b.run_dir(), STATE_SHM_FILE)).unwrap();

    // Part A: Cooperative CAP_REVERSE_RENDER = 0 Guest yields DRM cleanly without eviction.
    let (mut guest, _, _) = connect_hal(b.run_dir());
    send_cmd_expect(
        &mut guest,
        1,
        HalCommand::GuestReady { caps: 0 },
        AckStatus::Ok,
        ctx,
    );
    let snap = shm.read();
    assert!(snap.is_guest_ready(), "[{ctx}]");
    assert_eq!(snap.boot_phase, 2, "[{ctx}]");
    assert!(is_healthy_present(b.run_dir()), "[{ctx}]");

    b.stimulate(CarStimulus::Reverse(true));
    let yield_dl = recv_event_matching(&mut guest, Duration::from_secs(1), |ev| match ev {
        HalEvent::YieldDrmMaster {
            reason: DrmYieldReason::Reverse,
            deadline_ms,
        } => Some(*deadline_ms),
        _ => None,
    });
    assert_eq!(yield_dl, DRM_YIELD_TIMEOUT_MS as u16, "[{ctx}]");
    assert!(
        !shm.read().is_drm_failover(),
        "[{ctx}] DRM_FAILOVER must wait for CmdDrmYielded or 150 ms deadline"
    );

    send_cmd_expect(&mut guest, 2, HalCommand::DrmYielded, AckStatus::Ok, ctx);
    wait_shm_predicate(&shm, Duration::from_secs(1), |s| s.is_drm_failover());
    assert!(
        shm.read().is_guest_ready(),
        "[{ctx}] cooperative Guest stays ready"
    );

    // Reverse exits -> DRM_FAILOVER clears and Guest regains display.
    b.stimulate(CarStimulus::Reverse(false));
    wait_shm_predicate(&shm, Duration::from_secs(1), |s| {
        !s.is_reverse() && !s.is_drm_failover()
    });

    // Part B: Unresponsive CAP_REVERSE_RENDER = 0 Guest times out at 150 ms -> failover + healthy cleared.
    b.stimulate(CarStimulus::Reverse(true));
    recv_event_matching(&mut guest, Duration::from_secs(1), |ev| match ev {
        HalEvent::YieldDrmMaster {
            reason: DrmYieldReason::Reverse,
            ..
        } => Some(()),
        _ => None,
    });
    b.advance_ms(u64::from(DRM_YIELD_TIMEOUT_MS) + 10);
    let evicted = wait_shm_predicate(&shm, Duration::from_secs(1), |s| {
        s.is_drm_failover() && !s.is_guest_ready()
    });
    assert!(evicted.is_drm_failover(), "[{ctx}]");
    assert!(!is_healthy_present(b.run_dir()), "[{ctx}]");

    // Part C: Respawned Guest connects during Reverse -> CmdClaimDrmMaster clears DRM_FAILOVER
    //         synchronously BEFORE Ack::Ok!
    drop(guest);
    let (mut respawned, _, _) = connect_hal(b.run_dir());
    send_cmd_expect(
        &mut respawned,
        10,
        HalCommand::ClaimDrmMaster,
        AckStatus::Ok,
        ctx,
    );
    assert!(
        !shm.read().is_drm_failover(),
        "[{ctx}] DRM_FAILOVER must be cleared before ClaimDrmMaster Ack::Ok"
    );

    b.stimulate(CarStimulus::Reverse(false));
    wait_shm_predicate(&shm, Duration::from_secs(1), |s| !s.is_reverse());
}

pub fn scenario_reverse_drm_opt_out_zero_interference_across_crash_and_re_enable(
    b: &mut dyn ConformanceBackend,
) {
    let ctx = b.name();
    let shm = StateShmReader::open(&endpoint_path(b.run_dir(), STATE_SHM_FILE)).unwrap();

    // 1. Opt-out Guest (`GUEST_CAP_REVERSE_RENDER`) gets full zero-interference control while live
    //    (no EvtYieldDrmMaster, no eviction, no DRM_FAILOVER even after seconds in Reverse).
    let (mut guest, _, _) = connect_hal(b.run_dir());
    send_cmd_expect(
        &mut guest,
        1,
        HalCommand::GuestReady {
            caps: GUEST_CAP_REVERSE_RENDER,
        },
        AckStatus::Ok,
        ctx,
    );

    b.stimulate(CarStimulus::Reverse(true));
    wait_shm_predicate(&shm, Duration::from_secs(1), |s| s.is_reverse());
    b.advance_ms(5_000);
    let live = shm.read();
    assert!(live.is_reverse(), "[{ctx}]");
    assert!(live.is_guest_ready(), "[{ctx}] opt-out Guest stays ready");
    assert!(
        !live.is_drm_failover(),
        "[{ctx}] no DRM failover while opt-out Guest is alive"
    );

    // Ensure no EvtYieldDrmMaster was emitted to the opt-out Guest.
    while let Ok(Some(frame)) = guest.try_recv() {
        assert!(
            !matches!(frame, HalFrame::Event(HalEvent::YieldDrmMaster { .. })),
            "[{ctx}] CAP_REVERSE_RENDER=1 Guest must NOT receive EvtYieldDrmMaster"
        );
    }

    // 2. Guest crashes (closes socket) during Reverse -> healthy & GUEST_READY clear,
    //    but DRM_FAILOVER MUST STAY 0 (true zero interference even across crashes!).
    drop(guest);
    let after_crash = wait_shm_predicate(&shm, Duration::from_secs(1), |s| !s.is_guest_ready());
    assert!(
        !after_crash.is_drm_failover(),
        "[{ctx}] CAP_REVERSE_RENDER=1 must NOT arm DRM_FAILOVER on Guest crash"
    );
    assert!(!is_healthy_present(b.run_dir()), "[{ctx}]");
    b.advance_ms(5_000);
    assert!(
        !shm.read().is_drm_failover(),
        "[{ctx}] CAP_REVERSE_RENDER=1 must stay DRM_FAILOVER=0 after crash timeout"
    );

    // Toggling Reverse off and back on with 0 Guests connected still preserves opt-out!
    b.stimulate(CarStimulus::Reverse(false));
    wait_shm_predicate(&shm, Duration::from_secs(1), |s| !s.is_reverse());
    b.stimulate(CarStimulus::Reverse(true));
    wait_shm_predicate(&shm, Duration::from_secs(1), |s| s.is_reverse());
    assert!(
        !shm.read().is_drm_failover(),
        "[{ctx}] CAP_REVERSE_RENDER=1 must stay DRM_FAILOVER=0 across Reverse re-entry"
    );

    // 3. Respawned Guest connects during Reverse -> CmdGuestReady(GUEST_CAP_REVERSE_RENDER)
    //    restores GUEST_READY & healthy with zero DRM interference.
    let (mut respawned, _, _) = connect_hal(b.run_dir());
    send_cmd_expect(
        &mut respawned,
        10,
        HalCommand::GuestReady {
            caps: GUEST_CAP_REVERSE_RENDER,
        },
        AckStatus::Ok,
        ctx,
    );
    assert!(shm.read().is_guest_ready(), "[{ctx}]");
    assert!(is_healthy_present(b.run_dir()), "[{ctx}]");
    assert!(!shm.read().is_drm_failover(), "[{ctx}]");

    // 4. Only explicit CmdGuestReady(caps = 0) re-enables safe-by-default automatic Reverse takeover!
    send_cmd_expect(
        &mut respawned,
        11,
        HalCommand::GuestReady { caps: 0 },
        AckStatus::Ok,
        ctx,
    );
    let dl = recv_event_matching(&mut respawned, Duration::from_secs(1), |ev| match ev {
        HalEvent::YieldDrmMaster {
            reason: DrmYieldReason::Reverse,
            deadline_ms,
        } => Some(*deadline_ms),
        _ => None,
    });
    assert_eq!(dl, DRM_YIELD_TIMEOUT_MS as u16, "[{ctx}]");
    send_cmd_expect(
        &mut respawned,
        12,
        HalCommand::DrmYielded,
        AckStatus::Ok,
        ctx,
    );
    wait_shm_predicate(&shm, Duration::from_secs(1), |s| s.is_drm_failover());

    b.stimulate(CarStimulus::Reverse(false));
    wait_shm_predicate(&shm, Duration::from_secs(1), |s| {
        !s.is_reverse() && !s.is_drm_failover()
    });
}

pub fn scenario_acc_off_shutdown_request_powerdown_ready_and_reverse_power_inhibit(
    b: &mut dyn ConformanceBackend,
) {
    let ctx = b.name();
    let shm = StateShmReader::open(&endpoint_path(b.run_dir(), STATE_SHM_FILE)).unwrap();
    let (mut guest, _, _) = connect_hal(b.run_dir());
    send_cmd_expect(
        &mut guest,
        1,
        HalCommand::GuestReady {
            caps: GUEST_CAP_REVERSE_RENDER,
        },
        AckStatus::Ok,
        ctx,
    );

    // 1. Reverse power safety (#11 contract): PowerHold(false) and PowerdownReady inhibited in Reverse!
    b.stimulate(CarStimulus::Reverse(true));
    wait_shm_predicate(&shm, Duration::from_secs(1), |s| s.is_reverse());
    send_cmd_expect(
        &mut guest,
        2,
        HalCommand::PowerHold { hold: false },
        AckStatus::InhibitedByReverse,
        ctx,
    );
    send_cmd_expect(
        &mut guest,
        3,
        HalCommand::PowerdownReady,
        AckStatus::InhibitedByReverse,
        ctx,
    );
    b.stimulate(CarStimulus::Reverse(false));
    wait_shm_predicate(&shm, Duration::from_secs(1), |s| !s.is_reverse());

    // 2. Genuine ACC-OFF triggers QUIESCING + EvtShutdownRequested(AccOff, 250 ms).
    b.stimulate(CarStimulus::AccOffGenuine);
    let dl = recv_event_matching(&mut guest, Duration::from_secs(1), |ev| match ev {
        HalEvent::ShutdownRequested {
            reason: ShutdownReason::AccOff,
            deadline_ms,
        } => Some(*deadline_ms),
        _ => None,
    });
    assert_eq!(dl, GUEST_QUIESCE_BUDGET_MS, "[{ctx}]");
    let qsnap = wait_shm_predicate(&shm, Duration::from_secs(1), |s| {
        !s.is_acc_on() && s.has_flag(MzdFlags::QUIESCING)
    });
    assert_eq!(qsnap.power_phase, PowerPhase::Quiescing as u8, "[{ctx}]");

    // 3. Guest flushes and sends CmdPowerdownReady -> Ack::Ok + PoweringDown phase.
    send_cmd_expect(
        &mut guest,
        4,
        HalCommand::PowerdownReady,
        AckStatus::Ok,
        ctx,
    );
    let psnap = wait_shm_predicate(&shm, Duration::from_secs(1), |s| {
        s.power_phase == PowerPhase::PoweringDown as u8
    });
    assert!(!psnap.is_power_hold_active(), "[{ctx}]");

    // 4. ACC returning ON wakes cleanly back to Running.
    b.stimulate(CarStimulus::AccOn);
    let rsnap = wait_shm_predicate(&shm, Duration::from_secs(1), |s| {
        s.is_acc_on() && s.power_phase == PowerPhase::Running as u8
    });
    assert!(!rsnap.has_flag(MzdFlags::QUIESCING), "[{ctx}]");
}
