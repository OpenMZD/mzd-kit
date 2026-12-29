// SPDX-License-Identifier: GPL-3.0-or-later
use super::*;
use crate::audio::{MediaInput, AUDIO_SRC_CMUMEDIA, AUDIO_SRC_FM, MUTE_TYPE_EVENT};
use crate::bus::{
    AmpStatus1Snapshot, FmChannelSnapshot, FmChannelStatus, HwBusCommand, HwBusEvent,
    SoundSelectStatusSnapshot, TauStatusSnapshot, TAU_CONNECT_CONNECTED,
};
use crate::reverse::DualSourceReverse;
use mzd_protocol::{
    AckStatus, HalCommand, HalEvent, RadioBand, TunerState, VehicleRegion, GUEST_CAP_TUNER_STATE,
};
use std::sync::Arc;

fn sound_select(active_src: u8) -> HwBusEvent {
    HwBusEvent::SoundSelectStatus(SoundSelectStatusSnapshot {
        active_src,
        interrupt_idx: 0,
        ducking_state: None,
        raw_payload: [0; 4],
        raw_len: 0,
    })
}

fn fm_channel(freq_khz: u32) -> HwBusEvent {
    let step = ((freq_khz - crate::tuner::FM_MIN_KHZ) / crate::tuner::FM_STEP_KHZ + 1) as u16;
    HwBusEvent::FmChannel(FmChannelSnapshot {
        status: FmChannelStatus::StableStep(step),
        header: [0x07, 0x01, 0x00, step as u8, 0x00],
        raw_len: 13,
    })
}

fn live_fm_engine() -> MzdCoreEngine {
    let mut eng = MzdCoreEngine::new(
        EngineConfig {
            allow_sim_inject: false,
            bose_amp: true,
            region: VehicleRegion::NorthAmerica,
            boot: BootLifecycleConfig {
                live_usb: true,
                ..Default::default()
            },
            ..EngineConfig::default()
        },
        Arc::new(DualSourceReverse::new()),
    );
    eng.set_hal_ready(true);
    assert!(eng.enable_live_fm());
    let _ = eng.on_bus_events(&[HwBusEvent::BusHello], 700);
    let _ = eng.on_bus_events(&[HwBusEvent::VbsReady], 830);
    let _ = eng.on_bus_events(
        &[HwBusEvent::LastMode {
            ent_muted: true,
            active_src: AUDIO_SRC_FM,
            prev_src: AUDIO_SRC_FM,
            broadcast_src: AUDIO_SRC_FM,
            current_src: AUDIO_SRC_FM,
        }],
        832,
    );
    for t in [833u64, 893, 953, 1_013] {
        let _ = eng.tick(t);
    }
    assert!(eng.audio.tau_gate.is_routed());
    let _ = eng.on_bus_events(
        &[
            sound_select(AUDIO_SRC_CMUMEDIA),
            HwBusEvent::TauStatus(TauStatusSnapshot {
                connect_standby: Some(TAU_CONNECT_CONNECTED),
                ..Default::default()
            }),
            HwBusEvent::AmpStatus1(AmpStatus1Snapshot {
                bose_amp: Some(true),
                ..Default::default()
            }),
        ],
        1_050,
    );
    assert!(eng.audio.tau_gate.is_route_confirmed());
    let _ = eng.on_guest_count_changed(1, 1_060);
    let (ack, _) = eng.handle_command_from_peer(
        HalCommand::GuestReady {
            caps: GUEST_CAP_TUNER_STATE,
        },
        Some(42),
        1,
        1_070,
    );
    assert_eq!(ack.status, AckStatus::Ok);
    eng
}

fn drive_fm_tune_to_tuned(eng: &mut MzdCoreEngine, freq_khz: u32, t0: u64) -> u64 {
    let (ack, start) = eng.handle_command(
        HalCommand::TuneRadio {
            band: RadioBand::Fm,
            freq_khz,
        },
        t0,
    );
    assert_eq!(ack.status, AckStatus::Ok);
    assert!(start.hal_events.contains(&HalEvent::TunerState {
        state: TunerState::Tuning,
        freq_khz: 0,
    }));
    assert!(eng.tick(t0).bus_tx.contains(&HwBusCommand::TauMute {
        muted: true,
        mute_type: MUTE_TYPE_EVENT,
    }));
    assert!(eng
        .tick(t0 + 60)
        .bus_tx
        .contains(&HwBusCommand::TauSourceSelect {
            new_src: AUDIO_SRC_FM,
            old_src: AUDIO_SRC_CMUMEDIA,
        }));
    let _ = eng.on_bus_events(&[sound_select(AUDIO_SRC_FM)], t0 + 60);
    assert!(eng.tick(t0 + 120).bus_tx.contains(&HwBusCommand::TauMute {
        muted: false,
        mute_type: MUTE_TYPE_EVENT,
    }));
    let dispatch = eng.tick(t0 + 121);
    assert!(dispatch.bus_tx.contains(&HwBusCommand::RadioDirectTune {
        band: RadioBand::Fm,
        freq_khz,
    }));
    let confirm = eng.on_bus_events(&[fm_channel(freq_khz)], t0 + 121);
    assert!(confirm.hal_events.contains(&HalEvent::TunerState {
        state: TunerState::Tuned,
        freq_khz,
    }));
    assert!(confirm.hal_events.iter().any(|e| matches!(
        e,
        HalEvent::Tuner {
            band: RadioBand::Fm,
            freq_khz: k,
            ..
        } if *k == freq_khz
    )));
    t0 + 121
}

#[test]
fn reverse_inhibits_tune_cancels_tuning_and_defers_release() {
    let mut eng = live_fm_engine();

    // 1. Active Reverse inhibits new TuneRadio commands outright.
    let _ = eng.on_gpio43_edge(true, 2_000);
    let (ack, _) = eng.handle_command(
        HalCommand::TuneRadio {
            band: RadioBand::Fm,
            freq_khz: 91_500,
        },
        2_010,
    );
    assert_eq!(ack.status, AckStatus::InhibitedByReverse);
    let _ = eng.on_gpio43_edge(false, 2_050);

    // 2. Entering Reverse during Tuning cancels acquisition -> TunerState::Lost without stale station.
    let (ack, _) = eng.handle_command(
        HalCommand::TuneRadio {
            band: RadioBand::Fm,
            freq_khz: 91_500,
        },
        2_100,
    );
    assert_eq!(ack.status, AckStatus::Ok);
    let _ = eng.tick(2_100);
    let _ = eng.tick(2_160);
    let _ = eng.on_bus_events(&[sound_select(AUDIO_SRC_FM)], 2_160);
    let _ = eng.tick(2_220);
    let _ = eng.on_gpio43_edge(true, 2_225);
    let cancel_out = eng.tick(2_230);
    assert!(cancel_out.hal_events.contains(&HalEvent::TunerState {
        state: TunerState::Lost,
        freq_khz: 0,
    }));
    assert_eq!(eng.tuner.freq_khz, 0);
    assert!(!cancel_out
        .bus_tx
        .iter()
        .any(|c| matches!(c, HwBusCommand::TauSourceSelect { .. })));

    // Exiting Reverse lets TAU return cleanly to CMU before the next tune.
    let _ = eng.on_gpio43_edge(false, 2_300);
    let _ = eng.tick(2_300);
    assert!(eng
        .tick(2_360)
        .bus_tx
        .contains(&HwBusCommand::TauSourceSelect {
            new_src: AUDIO_SRC_CMUMEDIA,
            old_src: AUDIO_SRC_FM,
        }));
    let _ = eng.on_bus_events(&[sound_select(AUDIO_SRC_CMUMEDIA)], 2_360);
    let _ = eng.tick(2_420);

    // 3. While Tuned, Reverse preserves FM; ReleaseTuner during Reverse enters ReleaseDeferred
    //    (no SourceSelect while reversing) and completes to Released once Reverse clears.
    let tuned_at = drive_fm_tune_to_tuned(&mut eng, 91_700, 3_000);
    let _ = eng.on_gpio43_edge(true, tuned_at + 20);
    assert!(eng
        .tick(tuned_at + 30)
        .hal_events
        .iter()
        .all(|e| !matches!(e, HalEvent::TunerState { .. })));
    assert_eq!(eng.tuner.freq_khz, 91_700);

    let (rel_ack, rel_out) = eng.handle_command(HalCommand::ReleaseTuner, tuned_at + 40);
    assert_eq!(rel_ack.status, AckStatus::Ok);
    assert!(rel_out.hal_events.contains(&HalEvent::TunerState {
        state: TunerState::Releasing,
        freq_khz: 0,
    }));
    let deferred_tick = eng.tick(tuned_at + 100);
    assert!(!deferred_tick
        .bus_tx
        .iter()
        .any(|c| matches!(c, HwBusCommand::TauSourceSelect { .. })));
    assert!(deferred_tick
        .hal_events
        .iter()
        .all(|e| !matches!(e, HalEvent::TunerState { .. })));

    let rev_off = tuned_at + 200;
    let _ = eng.on_gpio43_edge(false, rev_off);
    assert!(eng.tick(rev_off).bus_tx.contains(&HwBusCommand::TauMute {
        muted: true,
        mute_type: MUTE_TYPE_EVENT,
    }));
    assert!(eng
        .tick(rev_off + 60)
        .bus_tx
        .contains(&HwBusCommand::TauSourceSelect {
            new_src: AUDIO_SRC_CMUMEDIA,
            old_src: AUDIO_SRC_FM,
        }));
    let _ = eng.on_bus_events(&[sound_select(AUDIO_SRC_CMUMEDIA)], rev_off + 60);
    let _ = eng.tick(rev_off + 120);
    let done = eng.tick(rev_off + 121);
    assert!(done.hal_events.contains(&HalEvent::TunerState {
        state: TunerState::Released,
        freq_khz: 0,
    }));
}

#[test]
fn fm_acquisition_timeout_emits_lost_without_stale_station() {
    let mut eng = live_fm_engine();
    let t0 = 2_000u64;
    let (ack, _) = eng.handle_command(
        HalCommand::TuneRadio {
            band: RadioBand::Fm,
            freq_khz: 91_500,
        },
        t0,
    );
    assert_eq!(ack.status, AckStatus::Ok);
    let _ = eng.tick(t0);
    let _ = eng.tick(t0 + 60);
    let _ = eng.on_bus_events(&[sound_select(AUDIO_SRC_FM)], t0 + 60);
    let _ = eng.tick(t0 + 120);
    assert!(eng
        .tick(t0 + 121)
        .bus_tx
        .contains(&HwBusCommand::RadioDirectTune {
            band: RadioBand::Fm,
            freq_khz: 91_500,
        }));

    // Keep VIP alive across the 5.8 s acquisition window; no matching 0x0198 arrives.
    for step in [3_500u64, 5_500, 7_500] {
        let _ = eng.on_bus_alive(step);
    }
    let before = eng.tick(t0 + 5_799);
    assert!(before
        .hal_events
        .iter()
        .all(|e| !matches!(e, HalEvent::TunerState { .. })));

    let expired = eng.tick(t0 + 5_800);
    assert!(expired.hal_events.contains(&HalEvent::TunerState {
        state: TunerState::Lost,
        freq_khz: 0,
    }));
    assert!(!expired
        .hal_events
        .iter()
        .any(|e| matches!(e, HalEvent::Tuner { freq_khz, .. } if *freq_khz != 0)));
    assert_eq!(eng.tuner.freq_khz, 0);
    let log = dump_flight_log(&mut eng, t0 + 5_810);
    assert!(log.contains("FM fallback to CMU reason=timeout"), "{log}");
}

#[test]
fn fm_confirmation_lost_abandons_station_and_emits_lost() {
    let mut eng = live_fm_engine();
    let tuned_at = drive_fm_tune_to_tuned(&mut eng, 91_500, 2_000);

    // TAU unexpectedly reports CMU instead of FM, clearing FM confirmation with no retries left.
    let _ = eng.on_bus_events(&[sound_select(AUDIO_SRC_CMUMEDIA)], tuned_at + 100);
    assert!(!eng.audio.tau_gate.is_route_confirmed());

    let lost_at = tuned_at + 1_100;
    let _ = eng.on_bus_alive(lost_at);
    let lost_out = eng.tick(lost_at);
    assert!(lost_out.hal_events.contains(&HalEvent::TunerState {
        state: TunerState::Lost,
        freq_khz: 0,
    }));
    assert!(lost_out
        .hal_events
        .iter()
        .any(|e| matches!(e, HalEvent::Tuner { freq_khz: 0, .. })));
    assert_eq!(eng.tuner.freq_khz, 0);
    let log = dump_flight_log(&mut eng, lost_at + 10);
    assert!(
        log.contains("FM fallback to CMU reason=source_lost"),
        "{log}"
    );
}

#[test]
fn standard_amp_demotion_clears_station_flips_has_tuner_and_rejects_tune() {
    let mut eng = live_fm_engine();
    assert!(eng.build_hello().has_tuner);
    let tuned_at = drive_fm_tune_to_tuned(&mut eng, 91_500, 2_000);
    assert_eq!(eng.tuner.freq_khz, 91_500);

    // Bus-observed Standard amp (`0x019C bose_amp=false`) demotes live FM fail-closed.
    let demote_out = eng.on_bus_events(
        &[HwBusEvent::AmpStatus1(AmpStatus1Snapshot {
            bose_amp: Some(false),
            ..Default::default()
        })],
        tuned_at + 50,
    );
    assert!(!eng.build_hello().has_tuner);
    assert_eq!(eng.tuner.freq_khz, 0);
    assert!(demote_out
        .hal_events
        .iter()
        .any(|e| matches!(e, HalEvent::Tuner { freq_khz: 0, .. })));
    assert!(demote_out.hal_events.contains(&HalEvent::TunerState {
        state: TunerState::Unavailable,
        freq_khz: 0,
    }));

    let (tune_ack, _) = eng.handle_command(
        HalCommand::TuneRadio {
            band: RadioBand::Fm,
            freq_khz: 91_700,
        },
        tuned_at + 60,
    );
    assert_eq!(tune_ack.status, AckStatus::DisabledByPolicy);
    let (rel_ack, _) = eng.handle_command(HalCommand::ReleaseTuner, tuned_at + 70);
    assert_eq!(rel_ack.status, AckStatus::DisabledByPolicy);
}

#[test]
fn primary_guest_disconnect_abandons_active_fm() {
    let mut eng = live_fm_engine();
    let tuned_at = drive_fm_tune_to_tuned(&mut eng, 91_500, 2_000);
    assert_eq!(eng.tuner.freq_khz, 91_500);

    let disc_out = eng.on_peer_disconnected(42, true, false, 0, tuned_at + 50);
    assert_eq!(eng.tuner.freq_khz, 0);
    assert!(disc_out
        .hal_events
        .iter()
        .any(|e| matches!(e, HalEvent::Tuner { freq_khz: 0, .. })));
    assert!(disc_out.hal_events.contains(&HalEvent::TunerState {
        state: TunerState::Lost,
        freq_khz: 0,
    }));
}

#[test]
fn cancelled_media_route_switching_restores_previous_route_cleanly() {
    let mut eng = live_fm_engine();

    // Case 1: Start CMU -> FM switch (EventMute ON at t=2000, SourceSelect(FM) queued at t=2060),
    // then cancel with ReleaseTuner before SourceSelect transmits.
    let (ack, _) = eng.handle_command(
        HalCommand::TuneRadio {
            band: RadioBand::Fm,
            freq_khz: 91_500,
        },
        2_000,
    );
    assert_eq!(ack.status, AckStatus::Ok);
    assert!(eng.tick(2_000).bus_tx.contains(&HwBusCommand::TauMute {
        muted: true,
        mute_type: MUTE_TYPE_EVENT,
    }));

    let (rel_ack, rel_out) = eng.handle_command(HalCommand::ReleaseTuner, 2_020);
    assert_eq!(rel_ack.status, AckStatus::Ok);
    assert!(rel_out.hal_events.contains(&HalEvent::TunerState {
        state: TunerState::Released,
        freq_khz: 0,
    }));
    // Tick at t=2060 must drop SourceSelect(FM) (no bus TX), and t=2120 emits only EventMute OFF,
    // restoring confirmed CMU with zero spurious retries.
    assert!(eng.tick(2_060).bus_tx.is_empty());
    let close = eng.tick(2_120);
    assert_eq!(
        close.bus_tx,
        vec![HwBusCommand::TauMute {
            muted: false,
            mute_type: MUTE_TYPE_EVENT,
        }]
    );
    assert_eq!(eng.audio.tau_gate.media_input(), MediaInput::Cmu);
    assert!(eng.audio.tau_gate.is_route_confirmed());
    assert!(eng.tick(2_500).bus_tx.is_empty());

    // Case 2: From confirmed FM, start FM -> CMU release (EventMute ON at t0), then cancel with a
    // new TuneRadio before SourceSelect(CMU) transmits — restores confirmed FM with no CMU select.
    let tuned_at = drive_fm_tune_to_tuned(&mut eng, 91_500, 3_000);
    let rel_t = tuned_at + 100;
    let (ack2, _) = eng.handle_command(HalCommand::ReleaseTuner, rel_t);
    assert_eq!(ack2.status, AckStatus::Ok);
    assert!(eng.tick(rel_t).bus_tx.contains(&HwBusCommand::TauMute {
        muted: true,
        mute_type: MUTE_TYPE_EVENT,
    }));

    let (retune_ack, _) = eng.handle_command(
        HalCommand::TuneRadio {
            band: RadioBand::Fm,
            freq_khz: 91_700,
        },
        rel_t + 20,
    );
    assert_eq!(retune_ack.status, AckStatus::Ok);
    assert!(eng.tick(rel_t + 60).bus_tx.is_empty());
    let close_fm = eng.tick(rel_t + 120);
    assert_eq!(
        close_fm.bus_tx,
        vec![HwBusCommand::TauMute {
            muted: false,
            mute_type: MUTE_TYPE_EVENT,
        }]
    );
    assert_eq!(eng.audio.tau_gate.media_input(), MediaInput::Fm);
    assert!(eng.audio.tau_gate.is_route_confirmed());
}
