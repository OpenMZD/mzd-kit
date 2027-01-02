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
        hd_channel: 1,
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
            hd_channel: 1,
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
    assert!(demote_out.broadcast_hello);
    assert!(!eng.build_hello().has_tuner);
    assert_eq!(eng.audio.tau_gate.native_fm_input(), MediaInput::Cmu);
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
    assert_eq!(eng.audio.tau_gate.native_fm_input(), MediaInput::Cmu);
    assert!(eng.audio.tau_gate.is_route_confirmed());
    assert!(eng.tick(2_500).bus_tx.is_empty());

    // Case 2: From confirmed FM, start FM -> CMU release (EventMute ON at t0), then cancel with a
    // new TuneRadio before SourceSelect(CMU) transmits: restores confirmed FM with no CMU select.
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
    assert_eq!(eng.audio.tau_gate.native_fm_input(), MediaInput::Fm);
    assert!(eng.audio.tau_gate.is_route_confirmed());
}

#[test]
fn same_frequency_resume_and_active_retune_skip_redundant_direct_tune() {
    let mut eng = live_fm_engine();
    let t0 = 2_000u64;

    // 1. Resume FM from CMU onto TAU's already-parked station (91.5 MHz): 0x0198 arrives right
    // after SourceSelect(FM) and before EventMute OFF / 0x01A1 dispatch.
    let (ack, _) = eng.handle_command(
        HalCommand::TuneRadio {
            band: RadioBand::Fm,
            freq_khz: 91_500,
        },
        t0,
    );
    assert_eq!(ack.status, AckStatus::Ok);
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
    let early = eng.on_bus_events(&[sound_select(AUDIO_SRC_FM), fm_channel(91_500)], t0 + 60);
    // Still inside the EventMute bracket, so confirmation waits for EventMute OFF.
    assert!(early
        .hal_events
        .iter()
        .all(|e| !matches!(e, HalEvent::TunerState { .. })));

    let unmute = eng.tick(t0 + 120);
    assert_eq!(
        unmute.bus_tx,
        vec![HwBusCommand::TauMute {
            muted: false,
            mute_type: MUTE_TYPE_EVENT,
        }]
    );
    assert!(unmute.hal_events.contains(&HalEvent::TunerState {
        state: TunerState::Tuned,
        freq_khz: 91_500,
    }));
    assert_eq!(eng.tuner.freq_khz, 91_500);
    // Subsequent tick must not emit a redundant 0x01A1 direct-tune command.
    assert!(eng.tick(t0 + 121).bus_tx.is_empty());

    // 2. Re-tuning to the already-active FM frequency while Tuned confirms immediately with no 0x01A1.
    let (retune_ack, retune_out) = eng.handle_command(
        HalCommand::TuneRadio {
            band: RadioBand::Fm,
            freq_khz: 91_500,
        },
        t0 + 200,
    );
    assert_eq!(retune_ack.status, AckStatus::Ok);
    assert!(retune_out.hal_events.contains(&HalEvent::TunerState {
        state: TunerState::Tuned,
        freq_khz: 91_500,
    }));
    assert!(eng.tick(t0 + 200).bus_tx.is_empty());
    assert!(eng.tick(t0 + 300).bus_tx.is_empty());

    // 3. An idle/non-FM 0x0198 clears the observed station so a subsequent re-tune dispatches 0x01A1.
    let _ = eng.on_bus_events(
        &[HwBusEvent::FmChannel(FmChannelSnapshot {
            status: FmChannelStatus::OtherMode,
            header: [0x07, 0x00, 0x00, 0x00, 0x00],
            raw_len: 13,
        })],
        t0 + 350,
    );
    let (ack3, _) = eng.handle_command(
        HalCommand::TuneRadio {
            band: RadioBand::Fm,
            freq_khz: 91_500,
        },
        t0 + 400,
    );
    assert_eq!(ack3.status, AckStatus::Ok);
    assert!(eng
        .tick(t0 + 460)
        .bus_tx
        .contains(&HwBusCommand::RadioDirectTune {
            band: RadioBand::Fm,
            hd_channel: 1,
            freq_khz: 91_500,
        }));
}

#[test]
fn standard_amp_demotion_cancels_queued_fm_select_and_stops_fm_retries() {
    // Subcase A: Demotion mid-switch (after EventMute ON, before SourceSelect(FM)).
    let mut eng = live_fm_engine();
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

    let demote = eng.on_bus_events(
        &[HwBusEvent::AmpStatus1(AmpStatus1Snapshot {
            bose_amp: Some(false),
            ..Default::default()
        })],
        2_020,
    );
    assert!(demote.broadcast_hello);
    assert_eq!(eng.audio.tau_gate.native_fm_input(), MediaInput::Cmu);
    assert!(demote.hal_events.contains(&HalEvent::TunerState {
        state: TunerState::Unavailable,
        freq_khz: 0,
    }));
    // Queued SourceSelect(FM) at t=2060 must be cancelled, while closing EventMute OFF at t=2120 is retained.
    assert!(eng.tick(2_060).bus_tx.is_empty());
    assert_eq!(
        eng.tick(2_120).bus_tx,
        vec![HwBusCommand::TauMute {
            muted: false,
            mute_type: MUTE_TYPE_EVENT,
        }]
    );
    for t in [2_200u64, 3_000, 5_000, 7_000] {
        let tx = eng.tick(t).bus_tx;
        assert!(
            !tx.iter().any(|c| matches!(
                c,
                HwBusCommand::TauSourceSelect {
                    new_src: AUDIO_SRC_FM,
                    ..
                }
            )),
            "no FM SourceSelect permitted after Standard-amp demotion at t={t}: {tx:?}"
        );
    }

    // Subcase B: Demotion after SourceSelect(FM) while awaiting ack (closed-loop retries armed).
    let mut eng2 = live_fm_engine();
    let (ack2, _) = eng2.handle_command(
        HalCommand::TuneRadio {
            band: RadioBand::Fm,
            freq_khz: 91_500,
        },
        2_000,
    );
    assert_eq!(ack2.status, AckStatus::Ok);
    let _ = eng2.tick(2_000);
    let _ = eng2.tick(2_060);
    let _ = eng2.tick(2_120);
    let demote2 = eng2.on_bus_events(
        &[HwBusEvent::AmpStatus1(AmpStatus1Snapshot {
            bose_amp: Some(false),
            ..Default::default()
        })],
        2_150,
    );
    assert!(demote2.broadcast_hello);
    assert_eq!(eng2.audio.tau_gate.native_fm_input(), MediaInput::Cmu);
    for t in [2_600u64, 2_700, 3_400, 4_600, 6_200] {
        let tx = eng2.tick(t).bus_tx;
        assert!(
            !tx.iter().any(|c| matches!(
                c,
                HwBusCommand::TauSourceSelect {
                    new_src: AUDIO_SRC_FM,
                    ..
                }
            )),
            "no FM retry permitted after Standard-amp demotion at t={t}: {tx:?}"
        );
    }
}

#[test]
fn release_tuner_is_idempotent_while_releasing_and_preserves_deadline() {
    let mut eng = live_fm_engine();
    let tuned_at = drive_fm_tune_to_tuned(&mut eng, 91_500, 2_000);

    // First release enters ReleaseDeferred and emits TunerState::Releasing once.
    let t_rel = tuned_at + 100;
    let (ack1, out1) = eng.handle_command(HalCommand::ReleaseTuner, t_rel);
    assert_eq!(ack1.status, AckStatus::Ok);
    assert!(out1.hal_events.contains(&HalEvent::TunerState {
        state: TunerState::Releasing,
        freq_khz: 0,
    }));

    // Second release while still ReleaseDeferred is a no-op Ok with no duplicate Releasing event.
    let (ack2, out2) = eng.handle_command(HalCommand::ReleaseTuner, t_rel + 10);
    assert_eq!(ack2.status, AckStatus::Ok);
    assert!(out2
        .hal_events
        .iter()
        .all(|e| !matches!(e, HalEvent::TunerState { .. })));

    // Tick transitions to Releasing { deadline_ms: t_start + 5_800 } and starts CMU switch.
    let t_start = t_rel + 20;
    let _ = eng.tick(t_start);
    let _ = eng.tick(t_start + 60);
    let _ = eng.tick(t_start + 120);

    // Third release mid-Releasing must NOT reset to ReleaseDeferred, re-emit Releasing, or extend deadline.
    let (ack3, out3) = eng.handle_command(HalCommand::ReleaseTuner, t_start + 2_000);
    assert_eq!(ack3.status, AckStatus::Ok);
    assert!(out3
        .hal_events
        .iter()
        .all(|e| !matches!(e, HalEvent::TunerState { .. })));

    for step in [t_start + 3_000, t_start + 5_000] {
        let _ = eng.on_bus_alive(step);
    }
    assert!(eng
        .tick(t_start + 5_799)
        .hal_events
        .iter()
        .all(|e| !matches!(e, HalEvent::TunerState { .. })));
    // Original 5.8 s deadline fires on schedule without extension.
    let expired = eng.tick(t_start + 5_800);
    assert!(expired.hal_events.contains(&HalEvent::TunerState {
        state: TunerState::Lost,
        freq_khz: 0,
    }));
}

#[test]
fn fm_next_poll_timeout_targets_immediate_dispatch_after_event_mute_off() {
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
    // Right after EventMute OFF (send_after_ms == t0 + 60 <= t0 + 120, fm_confirmed == true),
    // next_poll_timeout_ms must explicitly schedule 1 ms dispatch instead of 20 ms clamp.
    assert_eq!(eng.next_poll_timeout_ms(t0 + 120), 1);
}
