// SPDX-License-Identifier: GPL-3.0-or-later
//! Unit tests for typed [`TauRoutePhase`], [`TauRouteGate`], [`TauAudioStreamRouter`],
//! and [`AudioController`].

use super::*;
use crate::bus::{
    AmpStatus1Snapshot, AmpStatus2Snapshot, HwBusCommand, SoundSelectStatusSnapshot,
    TauStatusSnapshot, TAU_CONNECT_CONNECTED, TAU_CONNECT_STANDBY,
};
use mzd_protocol::{
    AckStatus, AudioEqParam, AudioStream, CapabilitySupport, VolumeEventOrigin,
    AMP_MAX_VOLUME_BOSE, AMP_MAX_VOLUME_STANDARD,
};

fn default_last_mode(ent_muted: bool) -> CachedLastMode {
    CachedLastMode {
        ent_muted,
        active_src: 0x23,
        prev_src: 0x03,
        broadcast_src: 0x03,
        current_src: 0x00,
    }
}

fn amp2_frame(stream: AudioStream, sw_mute: bool, vol: u8) -> AmpStatus2Snapshot {
    AmpStatus2Snapshot {
        event_mute: Some(false),
        sw_mute: Some(sw_mute),
        system_mute: Some(false),
        bthf_vol_active: Some(stream == AudioStream::Call),
        ringtone_vol_active: Some(stream == AudioStream::Voice),
        navi_vol_active: Some(stream == AudioStream::Nav),
        volume: Some(vol),
        ..AmpStatus2Snapshot::default()
    }
}

fn drain_spaced_route(gate: &mut TauRouteGate, t0: u64) -> Vec<(u64, HwBusCommand)> {
    let mut out = Vec::new();
    let mut t = t0;
    for _ in 0..8 {
        let cmds = gate.poll_route(t, true);
        for c in cmds {
            out.push((t, c));
        }
        if !gate.has_pending_tx() {
            break;
        }
        t = gate
            .next_deadline_ms(true)
            .unwrap_or(t + TAU_ROUTE_CMD_SPACING_MS);
    }
    out
}

#[test]
fn tau_route_gate_stays_observe_only_during_stealth_and_routes_on_acc_on() {
    let mut gate = TauRouteGate::default();
    assert_eq!(*gate.phase(), TauRoutePhase::AwaitingReady);
    gate.on_vbs_ready(1_000);
    gate.on_last_mode(CachedLastMode {
        ent_muted: false,
        active_src: 0x03,
        prev_src: 0x03,
        broadcast_src: 0x03,
        current_src: 0x03,
    });
    assert!(gate.poll_route(1_500, false).is_empty());
    assert!(!gate.is_routed());

    let step0 = gate.poll_route(1_505, true);
    assert_eq!(
        step0,
        vec![HwBusCommand::TauMute {
            muted: true,
            mute_type: MUTE_TYPE_EVENT,
        }]
    );
    assert!(matches!(
        gate.phase(),
        TauRoutePhase::TransmittingSequence(_)
    ));
    assert!(!gate.is_routed());
    assert!(gate.poll_route(1_564, true).is_empty());

    let step1 = gate.poll_route(1_565, true);
    assert_eq!(
        step1,
        vec![HwBusCommand::TauSourceSelect {
            new_src: AUDIO_SRC_CMUMEDIA,
            old_src: 0x03,
        }]
    );
    assert!(gate.poll_route(1_624, true).is_empty());

    let step2 = gate.poll_route(1_625, true);
    assert!(gate.is_routed());
    assert!(matches!(
        gate.phase(),
        TauRoutePhase::RoutedAwaitingAck {
            routed_at_ms: 1_625,
            ..
        }
    ));
    assert_eq!(
        step2,
        vec![
            HwBusCommand::TauMute {
                muted: false,
                mute_type: MUTE_TYPE_EVENT,
            },
            HwBusCommand::TauSetLastMode {
                active: LAST_MODE_SRC_CARPLAY,
                prev: 0x03,
                broadcast: 0x03,
            },
        ]
    );
}

#[test]
fn audio_controller_enforces_bose_eq_music_mute_and_mic_bias() {
    let mut std_audio = AudioController::new(false, false);
    assert_eq!(
        std_audio.set_eq(AudioEqParam::Centerpoint, 1, false, 100),
        Err(AckStatus::Unsupported)
    );
    assert_eq!(
        std_audio.set_eq(AudioEqParam::Bass, 2, true, 100),
        Err(AckStatus::InhibitedByReverse)
    );
    assert!(std_audio.set_eq(AudioEqParam::Bass, 2, false, 100).is_ok());

    let _ = std_audio.set_mute(true);
    assert!(std_audio.is_muted_for_state());
    let tx = std_audio.set_focus(AudioStream::Voice, true, 100);
    assert!(!std_audio.is_muted_for_state());
    assert_eq!(tx, vec![HwBusCommand::MicPower(true)]);
    let tx_off = std_audio.set_focus(AudioStream::Voice, false, 500);
    assert_eq!(tx_off, vec![HwBusCommand::MicPower(false)]);

    assert!(std_audio.hw_target().muted);
    let mut bose_audio = AudioController::new(true, false);
    let _ = bose_audio.set_mute(true);
    assert!(bose_audio.is_muted_for_state());
    assert!(!bose_audio.hw_target().muted);
    bose_audio.set_stealth_muted(true);
    assert!(bose_audio.hw_target().muted);
    bose_audio.set_stealth_muted(false);
    assert!(!bose_audio.hw_target().muted);
}

#[test]
fn tau_route_gate_soft_unmutes_when_last_mode_ent_muted() {
    let mut gate = TauRouteGate::default();
    gate.on_vbs_ready(800);
    gate.on_last_mode(CachedLastMode {
        ent_muted: true,
        active_src: 0x03,
        prev_src: 0x03,
        broadcast_src: 0x03,
        current_src: 0x03,
    });
    let trace = drain_spaced_route(&mut gate, 810);
    assert!(gate.is_routed());
    assert_eq!(
        trace,
        vec![
            (
                810,
                HwBusCommand::TauMute {
                    muted: true,
                    mute_type: MUTE_TYPE_EVENT,
                },
            ),
            (
                870,
                HwBusCommand::TauSourceSelect {
                    new_src: AUDIO_SRC_CMUMEDIA,
                    old_src: 0x03,
                },
            ),
            (
                930,
                HwBusCommand::TauMute {
                    muted: false,
                    mute_type: MUTE_TYPE_EVENT,
                },
            ),
            (
                990,
                HwBusCommand::TauMute {
                    muted: false,
                    mute_type: MUTE_TYPE_SOFT,
                },
            ),
            (
                990,
                HwBusCommand::TauSetLastMode {
                    active: LAST_MODE_SRC_CARPLAY,
                    prev: 0x03,
                    broadcast: 0x03,
                },
            ),
        ]
    );
}

#[test]
fn siri_focus_switch_amp_status_suppresses_volume_hud() {
    let mut audio = AudioController::new(true, false);
    let boot_ui = audio
        .on_amp_status2(amp2_frame(AudioStream::Media, false, 18), 1_000)
        .expect("boot outcome")
        .ui_event;
    assert!(!boot_ui.user_initiated);

    let _ = audio.set_focus(AudioStream::Voice, true, 5_000);
    let ui1 = audio
        .on_amp_status2(amp2_frame(AudioStream::Voice, false, 15), 5_150)
        .expect("siri sync 1")
        .ui_event;
    assert!(!ui1.user_initiated);
    assert_eq!(ui1.event_origin, VolumeEventOrigin::HardwareSync);
    assert_eq!(audio.media_volume(), 18);

    let ui2 = audio
        .on_amp_status2(amp2_frame(AudioStream::Voice, false, 16), 5_300)
        .expect("siri sync 2")
        .ui_event;
    assert!(!ui2.user_initiated);

    let ui3 = audio
        .on_amp_status2(amp2_frame(AudioStream::Voice, false, 17), 5_700)
        .expect("siri knob")
        .ui_event;
    assert!(ui3.user_initiated);
    assert_eq!(ui3.display_stream, AudioStream::Voice);
    assert_eq!(ui3.level, 17);
    assert_eq!(audio.media_volume(), 18);

    let _ = audio.set_focus(AudioStream::Voice, false, 8_000);
    let ui4 = audio
        .on_amp_status2(amp2_frame(AudioStream::Media, false, 19), 8_200)
        .expect("return to media")
        .ui_event;
    assert!(!ui4.user_initiated);
    assert_eq!(audio.media_volume(), 19);
}

#[test]
fn entertainment_mute_emits_user_mute_without_double_pop() {
    let mut audio = AudioController::new(true, false);
    let _ = audio.on_amp_status2(amp2_frame(AudioStream::Media, false, 19), 1_000);

    let (ch_on, mute_on) = audio.on_entertainment_mute(true, 10_000);
    assert!(ch_on);
    assert!(mute_on.user_initiated);
    assert_eq!(mute_on.event_origin, VolumeEventOrigin::UserMute);
    assert!(mute_on.music_muted);

    let trailing_mute = audio
        .on_amp_status2(amp2_frame(AudioStream::Media, true, 19), 10_020)
        .expect("trailing 0x019b mute")
        .ui_event;
    assert!(!trailing_mute.user_initiated);

    let (ch_dup, mute_dup) = audio.on_entertainment_mute(true, 10_100);
    assert!(!ch_dup);
    assert!(!mute_dup.user_initiated);
    assert_eq!(mute_dup.event_origin, VolumeEventOrigin::HardwareSync);

    let (ch_off, mute_off) = audio.on_entertainment_mute(false, 10_500);
    assert!(ch_off);
    assert!(mute_off.user_initiated);
    assert_eq!(mute_off.event_origin, VolumeEventOrigin::UserMute);
    assert!(!mute_off.music_muted);
}

#[test]
fn bose_nav_prompt_sequence_never_corrupts_media_volume() {
    let mut audio = AudioController::new(true, false);
    audio.tau_gate.on_vbs_ready(877);
    audio.tau_gate.on_last_mode(default_last_mode(false));
    let _ = drain_spaced_route(&mut audio.tau_gate, 879);
    assert!(audio.tau_gate.is_routed());

    let b0 = audio
        .on_amp_status2(amp2_frame(AudioStream::Media, false, 8), 980)
        .unwrap();
    assert!(!b0.ui_event.user_initiated);

    let m1 = audio
        .on_amp_status2(amp2_frame(AudioStream::Media, false, 6), 31_073)
        .unwrap();
    assert!(m1.ui_event.user_initiated);
    assert_eq!(audio.media_volume(), 6);

    let nav_tx = audio.set_focus(AudioStream::Nav, true, 47_546);
    assert_eq!(nav_tx, vec![HwBusCommand::TauNaviInterrupt(true)]);
    let n_sync = audio
        .on_amp_status2(amp2_frame(AudioStream::Nav, false, 30), 47_715)
        .unwrap();
    assert_eq!(n_sync.resolved_stream, AudioStream::Nav);
    assert!(!n_sync.ui_event.user_initiated);
    assert_eq!(audio.nav_volume(), 30);
    assert_eq!(audio.media_volume(), 6);

    for (ts, vol) in [
        (53_573u64, 27u8),
        (53_709, 25),
        (54_870, 23),
        (55_448, 21),
        (55_613, 19),
        (55_829, 18),
        (55_930, 17),
    ] {
        let out = audio
            .on_amp_status2(amp2_frame(AudioStream::Nav, false, vol), ts)
            .unwrap();
        assert_eq!(out.resolved_stream, AudioStream::Nav);
        assert!(out.ui_event.user_initiated);
        assert_eq!(out.ui_event.level, vol);
        assert_eq!(audio.media_volume(), 6);
    }
    assert_eq!(audio.nav_volume(), 17);

    let nav_end = audio.set_focus(AudioStream::Nav, false, 58_400);
    assert_eq!(nav_end, vec![HwBusCommand::TauNaviInterrupt(false)]);
    let m_ret = audio
        .on_amp_status2(amp2_frame(AudioStream::Media, false, 6), 58_508)
        .unwrap();
    assert!(!m_ret.ui_event.user_initiated);
    assert_eq!(audio.media_volume(), 6);
}

#[test]
fn bose_siri_prompt_sequence_preserves_media_and_call_volumes() {
    let mut audio = AudioController::new(true, false);
    audio.tau_gate.on_vbs_ready(877);
    audio.tau_gate.on_last_mode(default_last_mode(false));
    let _ = drain_spaced_route(&mut audio.tau_gate, 879);
    let _ = audio.on_amp_status2(amp2_frame(AudioStream::Media, false, 7), 980);

    let siri_on = audio.set_focus(AudioStream::Voice, true, 63_777);
    assert!(siri_on.contains(&HwBusCommand::MicPower(true)));
    assert!(siri_on.contains(&HwBusCommand::TauSourceSelect {
        new_src: AUDIO_SRC_RINGTONE_PROMPT,
        old_src: AUDIO_SRC_CMUMEDIA,
    }));
    let s_sync = audio
        .on_amp_status2(amp2_frame(AudioStream::Voice, false, 16), 63_889)
        .unwrap();
    assert_eq!(s_sync.resolved_stream, AudioStream::Voice);
    assert!(!s_sync.ui_event.user_initiated);
    assert_eq!(audio.ringtone_volume(), 16);
    assert_eq!(audio.call_volume(), 30);
    assert_eq!(audio.media_volume(), 7);

    let s_turn = audio
        .on_amp_status2(amp2_frame(AudioStream::Voice, false, 14), 69_819)
        .unwrap();
    assert!(s_turn.ui_event.user_initiated);
    assert_eq!(s_turn.ui_event.display_stream, AudioStream::Voice);
    assert_eq!(audio.ringtone_volume(), 14);
    assert_eq!(audio.call_volume(), 30);
    assert_eq!(audio.media_volume(), 7);

    let _ = audio.set_focus(AudioStream::Voice, false, 72_241);
    let m_ret2 = audio
        .on_amp_status2(amp2_frame(AudioStream::Media, false, 7), 72_352)
        .unwrap();
    assert_eq!(m_ret2.resolved_stream, AudioStream::Media);
    assert!(!m_ret2.ui_event.user_initiated);
}

#[test]
fn partial_mask_sticky_flags_and_sw_mute_during_nav_preserve_latch_and_flush_pending_mute() {
    let mut audio = AudioController::new(true, false);
    audio.tau_gate.on_vbs_ready(100);
    audio.tau_gate.on_last_mode(default_last_mode(false));
    let _ = drain_spaced_route(&mut audio.tau_gate, 110);
    assert!(audio.tau_gate.is_routed());

    let _ = audio.on_amp_status2(amp2_frame(AudioStream::Media, false, 12), 200);
    let _ = audio.set_focus(AudioStream::Nav, true, 2_000);
    let sync_nav = audio
        .on_amp_status2(amp2_frame(AudioStream::Nav, false, 24), 2_150)
        .unwrap();
    assert_eq!(sync_nav.resolved_stream, AudioStream::Nav);
    assert!(!sync_nav.ui_event.user_initiated);

    let partial = audio
        .on_amp_status2(
            AmpStatus2Snapshot {
                volume: Some(22),
                ..AmpStatus2Snapshot::default()
            },
            3_000,
        )
        .unwrap();
    assert_eq!(partial.resolved_stream, AudioStream::Nav);
    assert!(partial.ui_event.user_initiated);
    assert_eq!(audio.nav_volume(), 22);
    assert_eq!(audio.media_volume(), 12);

    let mute_ev = audio
        .on_amp_status2(
            AmpStatus2Snapshot {
                sw_mute: Some(true),
                volume: Some(22),
                ..AmpStatus2Snapshot::default()
            },
            3_200,
        )
        .unwrap();
    assert!(mute_ev.mute_changed && !mute_ev.vol_changed);
    assert!(mute_ev.ui_event.user_initiated);
    assert_eq!(mute_ev.ui_event.event_origin, VolumeEventOrigin::UserMute);
    assert_eq!(mute_ev.ui_event.display_stream, AudioStream::Media);
    assert_eq!(mute_ev.ui_event.latched_stream, AudioStream::Nav);

    assert!(audio.set_volume_hud_hold(true, 3_250).is_empty());
    assert!(audio.set_mute(false).is_empty());
    assert!(audio.set_focus(AudioStream::Nav, false, 3_300).is_empty());
    assert_eq!(
        audio.set_volume_hud_hold(false, 4_000),
        vec![
            HwBusCommand::TauNaviInterrupt(false),
            HwBusCommand::TauMute {
                muted: false,
                mute_type: MUTE_TYPE_SOFT,
            },
        ]
    );
}

#[test]
fn first_nav_knob_click_after_sync_pops_nav_hud_cleanly_without_touching_media() {
    let mut audio = AudioController::new(true, false);
    audio.tau_gate.on_vbs_ready(100);
    audio.tau_gate.on_last_mode(default_last_mode(false));
    let _ = drain_spaced_route(&mut audio.tau_gate, 110);
    assert!(audio.tau_gate.is_routed());

    let _ = audio
        .on_amp_status2(amp2_frame(AudioStream::Media, false, 7), 200)
        .unwrap();
    let nav_tx = audio.set_focus(AudioStream::Nav, true, 121_655);
    assert_eq!(nav_tx, vec![HwBusCommand::TauNaviInterrupt(true)]);
    let sync = audio
        .on_amp_status2(amp2_frame(AudioStream::Nav, false, 17), 121_817)
        .unwrap();
    assert!(!sync.ui_event.user_initiated);
    assert_eq!(audio.nav_volume(), 17);
    assert_eq!(audio.media_volume(), 7);

    let dup = audio
        .on_amp_status2(amp2_frame(AudioStream::Nav, false, 17), 122_400)
        .unwrap();
    assert!(!dup.ui_event.user_initiated);

    let click1 = audio
        .on_amp_status2(amp2_frame(AudioStream::Nav, false, 16), 122_450)
        .unwrap();
    assert!(click1.ui_event.user_initiated);
    assert_eq!(click1.ui_event.display_stream, AudioStream::Nav);
    assert_eq!(click1.ui_event.latched_stream, AudioStream::Nav);
    assert_eq!(click1.ui_event.level, 16);
    assert_eq!(audio.media_volume(), 7);
}

#[test]
fn expired_sticky_nav_latch_never_resurrects_on_later_music_mute_hud_hold() {
    let mut audio = AudioController::new(true, false);
    audio.tau_gate.on_vbs_ready(100);
    audio.tau_gate.on_last_mode(default_last_mode(false));
    let _ = drain_spaced_route(&mut audio.tau_gate, 110);
    let _ = audio.on_amp_status2(amp2_frame(AudioStream::Media, false, 9), 200);

    let _ = audio.set_focus(AudioStream::Nav, true, 121_655);
    let _ = audio.set_focus(AudioStream::Nav, false, 130_000);
    assert_eq!(audio.latched_stream(131_000), AudioStream::Nav);
    assert_eq!(audio.latched_stream(132_500), AudioStream::Media);

    let (changed, mute_ui) = audio.on_entertainment_mute(true, 138_933);
    assert!(changed);
    assert_eq!(mute_ui.display_stream, AudioStream::Media);
    assert_eq!(mute_ui.latched_stream, AudioStream::Media);

    assert!(audio.set_volume_hud_hold(true, 139_000).is_empty());
    assert_eq!(audio.latched_stream(139_500), AudioStream::Media);
    audio.touch_sticky_latch(139_500);
    assert_eq!(audio.latched_stream(139_600), AudioStream::Media);

    let _ = audio.set_volume_hud_hold(false, 140_000);
    let _ = audio.set_focus(AudioStream::Nav, true, 150_000);
    let _ = audio.set_focus(AudioStream::Nav, false, 155_000);
    let _ = audio.set_volume_hud_hold(true, 156_000);
    assert_eq!(audio.latched_stream(160_000), AudioStream::Nav);
    let _ = audio.set_volume_hud_hold(false, 160_000);
    assert_eq!(audio.latched_stream(160_001), AudioStream::Media);
}

#[test]
fn tau_route_gate_ignores_stale_early_bose_true_and_preserves_monotonic_settle() {
    let mut gate = TauRouteGate::default();
    gate.on_vbs_ready(737);
    gate.on_last_mode(default_last_mode(false));
    gate.on_acc_wake(10_000, true);

    assert_eq!(
        gate.on_amp_trim(true, true, true, 10_050),
        AmpTrimDecision::Apply
    );
    assert_eq!(
        gate.next_deadline_ms(true),
        Some(10_000 + TAU_PREWAKE_BOSE_FALLBACK_MS)
    );
    assert!(gate.poll_route_detailed(10_200, true).is_none());

    assert_eq!(
        gate.on_amp_trim(true, true, true, 10_400),
        AmpTrimDecision::Apply
    );
    assert_eq!(gate.next_deadline_ms(true), Some(10_500));
    assert_eq!(
        gate.on_amp_trim(true, true, true, 10_450),
        AmpTrimDecision::Apply
    );
    assert_eq!(gate.next_deadline_ms(true), Some(10_500));
    assert!(gate.poll_route_detailed(10_499, true).is_none());
    let em = gate.poll_route_detailed(10_500, true).unwrap();
    assert_eq!(
        em.reason,
        TauRouteReason::PrewakeAccWake {
            bose_confirmed: true
        }
    );
    assert!(em.seq_started && !em.seq_completed);
    let _ = gate.poll_route_detailed(10_560, true).unwrap();
    let end = gate.poll_route_detailed(10_620, true).unwrap();
    assert!(end.seq_completed);
    assert!(gate.is_routed());
    assert_eq!(
        gate.on_sound_select_status(SoundSelectStatusSnapshot {
            active_src: AUDIO_SRC_CMUMEDIA,
            ..SoundSelectStatusSnapshot::default()
        }),
        (true, true)
    );
    assert_eq!(
        *gate.phase(),
        TauRoutePhase::Confirmed {
            routed_at_ms: 10_620,
            late_bose_reroute_at_ms: None,
        }
    );
    assert_eq!(gate.next_deadline_ms(true), None);

    gate.on_acc_wake(20_000, true);
    assert_eq!(
        gate.on_amp_trim(false, true, true, 20_225),
        AmpTrimDecision::DeferredPrewakeBoot {
            first_deferred: true
        }
    );
    assert_eq!(
        gate.on_amp_trim(false, true, true, 20_260),
        AmpTrimDecision::DeferredPrewakeBoot {
            first_deferred: false
        }
    );
    assert_eq!(
        gate.on_amp_trim(true, true, true, 20_350),
        AmpTrimDecision::Apply
    );
    assert_eq!(gate.next_deadline_ms(true), Some(20_450));
    assert!(gate.poll_route_detailed(20_449, true).is_none());
    let em2 = gate.poll_route_detailed(20_450, true).unwrap();
    assert_eq!(
        em2.reason,
        TauRouteReason::PrewakeAccWake {
            bose_confirmed: true
        }
    );
}

#[test]
fn tau_route_gate_normal_boot_false_to_true_bose_flip_self_heals_once() {
    let mut gate = TauRouteGate::default();
    gate.on_vbs_ready(800);
    gate.on_last_mode(default_last_mode(false));
    let initial = gate.poll_route_detailed(810, true).unwrap();
    assert_eq!(initial.reason, TauRouteReason::ColdBoot);
    let _ = gate.poll_route_detailed(870, true).unwrap();
    let _ = gate.poll_route_detailed(930, true).unwrap();
    assert!(gate.is_routed());
    assert_eq!(
        gate.on_sound_select_status(SoundSelectStatusSnapshot {
            active_src: AUDIO_SRC_CMUMEDIA,
            ..SoundSelectStatusSnapshot::default()
        }),
        (true, true)
    );

    assert_eq!(
        gate.on_amp_trim(true, false, true, 1_500),
        AmpTrimDecision::Apply
    );
    assert_eq!(gate.next_deadline_ms(true), Some(1_600));
    let reroute = gate.poll_route_detailed(1_600, true).unwrap();
    assert_eq!(reroute.reason, TauRouteReason::LateBoseReroute);
    let _ = gate.poll_route_detailed(1_660, true).unwrap();
    let _ = gate.poll_route_detailed(1_720, true).unwrap();
    assert_eq!(
        gate.on_sound_select_status(SoundSelectStatusSnapshot {
            active_src: AUDIO_SRC_CMUMEDIA,
            ..SoundSelectStatusSnapshot::default()
        }),
        (false, true)
    );
    assert_eq!(gate.next_deadline_ms(true), None);

    assert_eq!(
        gate.on_amp_trim(true, false, true, 2_000),
        AmpTrimDecision::Apply
    );
    assert_eq!(gate.next_deadline_ms(true), None);
    assert!(gate.poll_route_detailed(2_500, true).is_none());
}

#[test]
fn spaced_60ms_sequence_mid_sequence_019d_confirm_completes_event_unmute() {
    let mut gate = TauRouteGate::default();
    gate.on_vbs_ready(500);
    gate.on_last_mode(default_last_mode(false));
    let s0 = gate.poll_route_detailed(500, true).unwrap();
    assert_eq!(
        s0.cmds,
        vec![HwBusCommand::TauMute {
            muted: true,
            mute_type: MUTE_TYPE_EVENT,
        }]
    );
    assert_eq!(
        gate.on_sound_select_status(SoundSelectStatusSnapshot {
            active_src: AUDIO_SRC_CMUMEDIA,
            ..SoundSelectStatusSnapshot::default()
        }),
        (true, false)
    );
    assert!(!gate.is_route_confirmed());

    let s1 = gate.poll_route_detailed(560, true).unwrap();
    assert_eq!(
        s1.cmds,
        vec![HwBusCommand::TauSourceSelect {
            new_src: AUDIO_SRC_CMUMEDIA,
            old_src: AUDIO_SRC_NONE,
        }]
    );
    assert_eq!(
        gate.on_sound_select_status(SoundSelectStatusSnapshot {
            active_src: AUDIO_SRC_CMUMEDIA,
            ..SoundSelectStatusSnapshot::default()
        }),
        (false, true)
    );
    assert!(gate.is_route_confirmed());
    assert_eq!(gate.next_deadline_ms(true), Some(620));
    let s2 = gate.poll_route_detailed(620, true).unwrap();
    assert!(s2.seq_completed);
    assert_eq!(
        s2.cmds,
        vec![HwBusCommand::TauMute {
            muted: false,
            mute_type: MUTE_TYPE_EVENT,
        }]
    );
    assert_eq!(
        *gate.phase(),
        TauRoutePhase::Confirmed {
            routed_at_ms: 620,
            late_bose_reroute_at_ms: None,
        }
    );
    assert_eq!(gate.next_deadline_ms(true), None);
}

#[test]
fn bounded_closed_loop_retries_fire_four_times_then_stop_and_acc_off_aborts() {
    let mut retry_gate = TauRouteGate::default();
    retry_gate.on_vbs_ready(1_000);
    retry_gate.on_last_mode(default_last_mode(false));
    let a1 = drain_spaced_route(&mut retry_gate, 1_000);
    assert_eq!(a1.len(), 3);
    assert_eq!(a1[1].0 - a1[0].0, TAU_ROUTE_CMD_SPACING_MS);
    assert_eq!(a1[2].0 - a1[1].0, TAU_ROUTE_CMD_SPACING_MS);

    let mut retry_starts = Vec::new();
    for &offset in &TAU_ROUTE_RETRY_OFFSETS_MS {
        let expected_start = 1_000 + offset;
        assert_eq!(retry_gate.next_deadline_ms(true), Some(expected_start));
        assert!(retry_gate
            .poll_route_detailed(expected_start - 1, true)
            .is_none());
        let r_start = retry_gate
            .poll_route_detailed(expected_start, true)
            .unwrap();
        assert!(matches!(
            r_start.reason,
            TauRouteReason::ClosedLoopRetry { .. }
        ));
        assert_eq!(
            r_start.cmds,
            vec![
                HwBusCommand::TauQueryStatus,
                HwBusCommand::TauMute {
                    muted: true,
                    mute_type: MUTE_TYPE_EVENT,
                },
            ]
        );
        retry_starts.push(expected_start);
        let r_src = retry_gate
            .poll_route_detailed(expected_start + 60, true)
            .unwrap();
        assert_eq!(
            r_src.cmds,
            vec![HwBusCommand::TauSourceSelect {
                new_src: AUDIO_SRC_CMUMEDIA,
                old_src: AUDIO_SRC_NONE,
            }]
        );
        let r_unm = retry_gate
            .poll_route_detailed(expected_start + 120, true)
            .unwrap();
        assert!(r_unm.seq_completed);
    }
    assert_eq!(retry_starts, vec![1_600, 2_400, 3_600, 5_200]);
    assert_eq!(retry_gate.next_deadline_ms(true), None);
    assert!(retry_gate.poll_route_detailed(10_000, true).is_none());

    let mut abort_gate = TauRouteGate::default();
    abort_gate.on_vbs_ready(2_000);
    abort_gate.on_last_mode(default_last_mode(false));
    assert!(abort_gate.poll_route_detailed(2_000, true).is_some());
    assert!(abort_gate.has_pending_tx());
    abort_gate.on_acc_off();
    assert_eq!(*abort_gate.phase(), TauRoutePhase::AwaitingReady);
    assert!(!abort_gate.has_pending_tx());
    assert_eq!(abort_gate.next_deadline_ms(true), None);
}

#[test]
fn tau_route_phase_acc_off_preserves_prior_routed_state_and_019b_ack_confirms() {
    let mut gate = TauRouteGate::default();
    gate.on_vbs_ready(1_000);
    gate.on_last_mode(default_last_mode(false));
    let _ = gate.on_tau_status(
        TauStatusSnapshot {
            connect_standby: Some(TAU_CONNECT_STANDBY),
            ..TauStatusSnapshot::default()
        },
        1_010,
    );
    assert!(gate.poll_route_detailed(1_100, true).is_none());
    let _ = gate.on_tau_status(
        TauStatusSnapshot {
            connect_standby: Some(TAU_CONNECT_CONNECTED),
            ..TauStatusSnapshot::default()
        },
        1_120,
    );
    let _ = drain_spaced_route(&mut gate, 1_120);
    assert!(matches!(
        gate.phase(),
        TauRoutePhase::RoutedAwaitingAck { .. }
    ));

    // Start Retry #1 at 1_720, then abort via ACC OFF mid-sequence: prior routed state stays intact
    // while pending TX & retry deadlines clear cleanly!
    assert!(gate.poll_route_detailed(1_720, true).is_some());
    assert!(gate.has_pending_tx());
    assert!(gate.is_routed());
    gate.on_acc_off();
    assert!(!gate.has_pending_tx());
    assert!(gate.is_routed());
    assert!(matches!(
        gate.phase(),
        TauRoutePhase::RoutedAwaitingAck {
            next_retry_at_ms: None,
            late_bose_reroute_at_ms: None,
            ..
        }
    ));

    // Non-zero 0x019B ACK transitions RoutedAwaitingAck -> Confirmed.
    assert!(gate.on_amp_status2_ack(amp2_frame(AudioStream::Media, false, 14)));
    assert!(matches!(gate.phase(), TauRoutePhase::Confirmed { .. }));
    assert!(gate.is_route_confirmed());
}

#[test]
fn bose_vs_standard_speed_volume_alc_and_max_volume_63() {
    assert_eq!(AMP_MAX_VOLUME_BOSE, 63);
    assert_eq!(AMP_MAX_VOLUME_STANDARD, 63);

    let mut bose = AudioController::new(true, false);
    assert_eq!(bose.max_volume(), 63);
    assert_eq!(bose.verified_eq_mask(), 0x6F);
    assert!(!bose.eq_values().contains_key(&AudioEqParam::SpeedVolume));
    assert!(bose.eq_values().contains_key(&AudioEqParam::Centerpoint));
    assert!(bose.eq_values().contains_key(&AudioEqParam::Audiopilot));
    assert_eq!(
        bose.set_eq(AudioEqParam::SpeedVolume, 3, false, 100),
        Err(AckStatus::Unsupported)
    );
    assert!(bose
        .set_eq(AudioEqParam::Centerpoint, 1, false, 100)
        .is_ok());
    assert!(bose.set_eq(AudioEqParam::Audiopilot, 1, false, 100).is_ok());
    assert_eq!(
        bose.eq_descriptors()
            .iter()
            .find(|d| d.param == AudioEqParam::SpeedVolume)
            .unwrap()
            .support,
        CapabilitySupport::Unsupported
    );

    let mut std_audio = AudioController::new(false, false);
    assert_eq!(std_audio.verified_eq_mask(), 0x1F);
    assert_eq!(
        std_audio.set_eq(AudioEqParam::SpeedVolume, 5, false, 100),
        Ok(Some(HwBusCommand::TauEq {
            param: AudioEqParam::SpeedVolume,
            value: 5,
        }))
    );
    std_audio.set_stealth_muted(true);
    assert_eq!(
        std_audio.set_eq(AudioEqParam::SpeedVolume, 4, false, 200),
        Ok(None)
    );
    std_audio.set_stealth_muted(false);
    assert_eq!(
        std_audio.set_eq(AudioEqParam::Centerpoint, 1, false, 200),
        Err(AckStatus::Unsupported)
    );

    bose.set_bose_amp(false);
    assert!(bose.eq_values().contains_key(&AudioEqParam::SpeedVolume));
    assert!(!bose.eq_values().contains_key(&AudioEqParam::Centerpoint));
    bose.set_bose_amp(true);
    assert!(!bose.eq_values().contains_key(&AudioEqParam::SpeedVolume));
    assert!(bose.eq_values().contains_key(&AudioEqParam::Centerpoint));
}

#[test]
fn eq_pending_tx_settle_guard_ignores_stale_echo_and_accepts_confirm_or_expiry() {
    let mut audio = AudioController::new(true, false);
    assert_eq!(
        audio.set_eq(AudioEqParam::Bass, 3, false, 1_000),
        Ok(Some(HwBusCommand::TauEq {
            param: AudioEqParam::Bass,
            value: 3,
        }))
    );

    let stale = AmpStatus1Snapshot {
        bass: Some(0),
        treble: Some(-2),
        ..AmpStatus1Snapshot::default()
    };
    assert!(audio.apply_amp_status1_eq(&stale, 1_100));
    assert_eq!(audio.eq_values().get(&AudioEqParam::Bass), Some(&3));
    assert_eq!(audio.eq_values().get(&AudioEqParam::Treble), Some(&-2));

    let stale_bass_only = AmpStatus1Snapshot {
        bass: Some(0),
        ..AmpStatus1Snapshot::default()
    };
    assert!(!audio.apply_amp_status1_eq(&stale_bass_only, 1_449));
    assert_eq!(audio.eq_values().get(&AudioEqParam::Bass), Some(&3));

    let confirm = AmpStatus1Snapshot {
        bass: Some(3),
        ..AmpStatus1Snapshot::default()
    };
    assert!(!audio.apply_amp_status1_eq(&confirm, 1_200));
    let hw_override = AmpStatus1Snapshot {
        bass: Some(2),
        ..AmpStatus1Snapshot::default()
    };
    assert!(audio.apply_amp_status1_eq(&hw_override, 1_210));
    assert_eq!(audio.eq_values().get(&AudioEqParam::Bass), Some(&2));

    assert!(audio.set_eq(AudioEqParam::Bass, 4, false, 2_000).is_ok());
    assert!(audio.set_eq(AudioEqParam::Bass, 5, false, 2_050).is_ok());
    let delayed_prev = AmpStatus1Snapshot {
        bass: Some(4),
        ..AmpStatus1Snapshot::default()
    };
    assert!(!audio.apply_amp_status1_eq(&delayed_prev, 2_080));
    assert_eq!(audio.eq_values().get(&AudioEqParam::Bass), Some(&5));

    let authoritative = AmpStatus1Snapshot {
        bass: Some(1),
        ..AmpStatus1Snapshot::default()
    };
    assert!(audio.apply_amp_status1_eq(&authoritative, 2_500));
    assert_eq!(audio.eq_values().get(&AudioEqParam::Bass), Some(&1));
}
