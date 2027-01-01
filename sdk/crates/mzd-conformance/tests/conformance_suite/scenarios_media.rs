// SPDX-License-Identifier: GPL-3.0-or-later
//! Media source transitions and opt-in hardware events on both backends.
use super::client_helpers::{
    connect_hal, recv_event_matching, send_cmd_expect, wait_shm_predicate,
};
use super::{CarStimulus, ConformanceBackend};
use mzd_protocol::{
    endpoint_path, AckStatus, HalClient, HalCommand, HalEvent, MzdFlags, RadioBand, StateShmReader,
    STATE_SHM_FILE,
};
use mzd_protocol::{
    DiscCommand, DiscDrive, DiscKind, DiscPlayback, DiscState, MediaSource, GUEST_CAP_DISC,
};
use mzd_protocol::{HdRadioCommand, HdRadioState, HdRadioStatus, GUEST_CAP_HD_RADIO};
use mzd_protocol::{
    RadioSearch, RadioSearchCommand, RadioSearchState, RadioStation, GUEST_CAP_RADIO_SEARCH,
    MAX_RADIO_STATIONS,
};
use std::time::Duration;
pub fn scenario_media_source_tuner_and_guest(b: &mut dyn ConformanceBackend) {
    let ctx = b.name();
    let shm = StateShmReader::open(&endpoint_path(b.run_dir(), STATE_SHM_FILE)).unwrap();
    let choose = |cli: &mut HalClient, id, source, status| {
        send_cmd_expect(cli, id, HalCommand::SetMediaSource { source }, status, ctx);
    };
    let wait_tuner = |chosen| {
        wait_shm_predicate(&shm, Duration::from_secs(1), |s| {
            s.has_flag(MzdFlags::MEDIA_SOURCE_TUNER) == chosen
        })
    };

    // 1. Guest media is the default, and state.shm shows the chosen source.
    let (mut guest, _, _) = connect_hal(b.run_dir());
    let ready = HalCommand::GuestReady { caps: 0 };
    send_cmd_expect(&mut guest, 1, ready, AckStatus::Ok, ctx);
    assert!(
        !shm.read().has_flag(MzdFlags::MEDIA_SOURCE_TUNER),
        "[{ctx}]"
    );
    choose(&mut guest, 2, MediaSource::Tuner, AckStatus::Ok);
    wait_tuner(true);
    choose(&mut guest, 3, MediaSource::Guest, AckStatus::Ok);
    wait_tuner(false);

    // 2. Losing the Guest that chose the tuner falls back to Guest media.
    choose(&mut guest, 4, MediaSource::Tuner, AckStatus::Ok);
    wait_tuner(true);
    drop(guest);
    wait_tuner(false);

    // 3. Rejected while the ignition is off.
    b.stimulate(CarStimulus::AccOffGenuine);
    wait_shm_predicate(&shm, Duration::from_secs(1), |s| !s.is_acc_on());
    let (mut late, _, _) = connect_hal(b.run_dir());
    choose(
        &mut late,
        1,
        MediaSource::Tuner,
        AckStatus::BlockedByInterlock,
    );
    assert!(
        !shm.read().has_flag(MzdFlags::MEDIA_SOURCE_TUNER),
        "[{ctx}]"
    );
}

pub fn scenario_hd_radio_opt_in_tune_and_switch(b: &mut dyn ConformanceBackend) {
    let ctx = b.name();
    let is_hd = |ev: &HalEvent| ev.required_guest_cap() == GUEST_CAP_HD_RADIO;
    let recv_state = |cli: &mut HalClient, wanted: fn(&HdRadioState) -> bool| {
        recv_event_matching(cli, Duration::from_secs(2), |ev| match ev {
            HalEvent::HdRadio(state) if wanted(state) => Some(state.clone()),
            _ => None,
        })
    };
    let tune = |freq_khz, channel| HalCommand::HdRadio(HdRadioCommand::Tune { freq_khz, channel });
    let switch = |on| HalCommand::HdRadio(HdRadioCommand::SetOn(on));

    // 1. A Guest that asks for HD Radio is told its state before the `Ack`. It is on in a new car,
    // and the tuner has not said anything yet.
    let (mut old, _, _) = connect_hal(b.run_dir());
    let (mut guest, _, initial) = connect_hal(b.run_dir());
    assert!(!initial.iter().any(is_hd), "[{ctx}]");
    let ready = HalCommand::GuestReady {
        caps: GUEST_CAP_HD_RADIO,
    };
    let (_, told) = send_cmd_expect(&mut guest, 1, ready, AckStatus::Ok, ctx);
    let state = HdRadioState {
        on: true,
        channel: 1,
        ..HdRadioState::default()
    };
    assert!(told.contains(&HalEvent::HdRadio(state)), "[{ctx}] {told:?}");

    // 2. The channel is chosen together with the station.
    let source = MediaSource::Tuner;
    let radio = HalCommand::SetMediaSource { source };
    send_cmd_expect(&mut guest, 2, radio, AckStatus::Ok, ctx);
    // Let the virtual clock traverse the spaced SourceSelect and tune sequence.
    for _ in 0..12 {
        b.advance_ms(500);
    }
    for (id, (freq_khz, channel)) in [(89_950, 2), (89_900, 0), (89_900, 9)].iter().enumerate() {
        let bad = tune(*freq_khz, *channel);
        send_cmd_expect(
            &mut guest,
            10 + id as u32,
            bad,
            AckStatus::InvalidValue,
            ctx,
        );
    }
    send_cmd_expect(&mut guest, 3, tune(89_900, 2), AckStatus::Ok, ctx);
    b.stimulate(CarStimulus::Hd2Plays);
    let state = recv_state(&mut guest, |s| s.status == HdRadioStatus::Digital);
    assert_eq!(state.channel, 2, "[{ctx}]");
    let channels: Vec<u8> = state.channel_list().collect();
    assert_eq!(channels, [1, 2, 3], "[{ctx}]");

    // 3. Switched off, only the analog sound is left, which belongs to HD1.
    send_cmd_expect(&mut guest, 4, switch(false), AckStatus::Ok, ctx);
    let state = recv_state(&mut guest, |s| s.status == HdRadioStatus::Off);
    assert_eq!((state.on, state.channel), (false, 1), "[{ctx}]");
    let blocked = AckStatus::BlockedByInterlock;
    send_cmd_expect(&mut guest, 5, tune(89_900, 2), blocked, ctx);
    send_cmd_expect(&mut guest, 6, tune(89_900, 1), AckStatus::Ok, ctx);
    send_cmd_expect(&mut guest, 7, switch(true), AckStatus::Ok, ctx);
    recv_state(&mut guest, |s| s.on);

    // 4. A client that did not ask only sees which channel plays, in the tuner's state.
    let (_, seen) = send_cmd_expect(
        &mut old,
        1,
        HalCommand::SetVolumeHudHold { active: false },
        AckStatus::Ok,
        ctx,
    );
    assert!(!seen.iter().any(is_hd), "[{ctx}]");
    let plays: Vec<_> = seen
        .iter()
        .filter_map(|ev| match ev {
            HalEvent::Tuner { hd_subchannel, .. } => Some(*hd_subchannel),
            _ => None,
        })
        .collect();
    assert!(plays.contains(&Some(2)), "[{ctx}] {plays:?}");
    assert_eq!(plays.last(), Some(&None), "[{ctx}] {plays:?}");
}

pub fn scenario_radio_scan_and_station_list(b: &mut dyn ConformanceBackend) {
    let ctx = b.name();
    let is_search = |ev: &HalEvent| ev.required_guest_cap() == GUEST_CAP_RADIO_SEARCH;
    let recv_state = |cli: &mut HalClient, activity: RadioSearch| {
        recv_event_matching(cli, Duration::from_secs(2), |ev| match ev {
            HalEvent::RadioSearch(state) if state.activity == activity => Some(state.clone()),
            _ => None,
        })
    };
    let ask = HalCommand::RadioSearch;
    b.stimulate(CarStimulus::AmplifierReady);

    // 1. A Guest that asks for it is told before the `Ack` that nothing is going on.
    let (mut old, _, _) = connect_hal(b.run_dir());
    let (mut guest, _, initial) = connect_hal(b.run_dir());
    assert!(!initial.iter().any(is_search), "[{ctx}]");
    let ready = HalCommand::GuestReady {
        caps: GUEST_CAP_RADIO_SEARCH,
    };
    let (_, told) = send_cmd_expect(&mut guest, 1, ready, AckStatus::Ok, ctx);
    let nothing = HalEvent::RadioSearch(RadioSearchState::default());
    assert!(told.contains(&nothing), "[{ctx}] {told:?}");

    // 2. The tuner only searches while one hears the radio.
    let blocked = AckStatus::BlockedByInterlock;
    send_cmd_expect(&mut guest, 2, ask(RadioSearchCommand::Scan), blocked, ctx);
    send_cmd_expect(&mut guest, 3, ask(RadioSearchCommand::List), blocked, ctx);
    let stop = ask(RadioSearchCommand::Stop);
    send_cmd_expect(&mut guest, 4, stop.clone(), AckStatus::Ok, ctx);
    let source = MediaSource::Tuner;
    let radio = HalCommand::SetMediaSource { source };
    send_cmd_expect(&mut guest, 5, radio, AckStatus::Ok, ctx);
    // The amplifier changes over in several steps.
    for _ in 0..10 {
        b.advance_ms(500);
    }

    // 3. The strongest stations, by frequency.
    let list = ask(RadioSearchCommand::List);
    send_cmd_expect(&mut guest, 6, list, AckStatus::Ok, ctx);
    assert!(recv_state(&mut guest, RadioSearch::Listing)
        .stations
        .is_empty());
    b.stimulate(CarStimulus::StationsListed);
    let found = recv_state(&mut guest, RadioSearch::Idle);
    assert_eq!(found.band, RadioBand::Fm, "[{ctx}]");
    let stations = &found.stations;
    assert!(stations.len() <= MAX_RADIO_STATIONS, "[{ctx}]");
    assert!(stations.windows(2).all(|s| s[0].freq_khz < s[1].freq_khz));
    for (freq_khz, name) in [(89_900, "MZD-FM"), (101_100, "FAR FM")] {
        let has = |s: &RadioStation| s.freq_khz == freq_khz && s.name.as_deref() == Some(name);
        assert!(stations.iter().any(has), "[{ctx}] {stations:?}");
    }

    // 4. The list stays during a scan, which goes on until it is stopped.
    let scan = ask(RadioSearchCommand::Scan);
    send_cmd_expect(&mut guest, 7, scan, AckStatus::Ok, ctx);
    let state = recv_state(&mut guest, RadioSearch::Scanning);
    assert_eq!(&state.stations, stations, "[{ctx}]");
    send_cmd_expect(&mut guest, 8, stop, AckStatus::Ok, ctx);
    recv_state(&mut guest, RadioSearch::Idle);

    // 5. A client that did not ask only sees where the radio is.
    let hold = HalCommand::SetVolumeHudHold { active: false };
    let (_, seen) = send_cmd_expect(&mut old, 1, hold, AckStatus::Ok, ctx);
    assert!(!seen.iter().any(is_search), "[{ctx}] {seen:?}");
}

pub fn scenario_disc_opt_in_play_and_eject(b: &mut dyn ConformanceBackend) {
    let ctx = b.name();
    let shm = StateShmReader::open(&endpoint_path(b.run_dir(), STATE_SHM_FILE)).unwrap();
    let is_disc = |ev: &HalEvent| ev.required_guest_cap() == GUEST_CAP_DISC;
    let recv_state = |cli: &mut HalClient, wanted: fn(&DiscState) -> bool| {
        recv_event_matching(cli, Duration::from_secs(2), |ev| match ev {
            HalEvent::Disc(state) if wanted(state) => Some(*state),
            _ => None,
        })
    };
    let choose = |source| HalCommand::SetMediaSource { source };
    let play = HalCommand::Disc(DiscCommand::Play);

    // 1. Without a disc there is nothing to play or to choose.
    let (mut old, _, _) = connect_hal(b.run_dir());
    let (mut guest, _, initial) = connect_hal(b.run_dir());
    assert!(!initial.iter().any(is_disc), "[{ctx}]");
    let blocked = AckStatus::BlockedByInterlock;
    send_cmd_expect(&mut guest, 1, play.clone(), blocked, ctx);
    send_cmd_expect(&mut guest, 2, choose(MediaSource::Disc), blocked, ctx);

    // 2. A Guest that asks for the drive is told its state before the `Ack`.
    b.stimulate(CarStimulus::DiscReady);
    let ready = HalCommand::GuestReady {
        caps: GUEST_CAP_DISC,
    };
    let (_, told) = send_cmd_expect(&mut guest, 3, ready, AckStatus::Ok, ctx);
    let state = told.iter().find_map(|ev| match ev {
        HalEvent::Disc(state) => Some(*state),
        _ => None,
    });
    let state = state.unwrap_or_else(|| panic!("[{ctx}] no disc state before the Ack"));
    assert_eq!(state.drive, DiscDrive::Ready, "[{ctx}]");
    assert_eq!(state.kind, DiscKind::Audio, "[{ctx}]");
    assert_eq!(state.playback, DiscPlayback::Stopped, "[{ctx}]");

    // 3. It plays through the car's amplifier.
    send_cmd_expect(&mut guest, 4, choose(MediaSource::Disc), AckStatus::Ok, ctx);
    wait_shm_predicate(&shm, Duration::from_secs(1), |s| s.is_media_source_disc());
    send_cmd_expect(&mut guest, 5, play, AckStatus::Ok, ctx);
    b.stimulate(CarStimulus::DiscPlays);
    let state = recv_state(&mut guest, |s| s.track == 1 && s.elapsed_s > 0);
    assert_eq!(state.playback, DiscPlayback::Playing, "[{ctx}]");
    let missing = HalCommand::Disc(DiscCommand::PlayTrack { list: 0, track: 0 });
    send_cmd_expect(&mut guest, 6, missing, AckStatus::InvalidValue, ctx);

    // 4. An ejected disc hands the amplifier back.
    b.stimulate(CarStimulus::DiscEjected);
    recv_state(&mut guest, |s| {
        matches!(s.drive, DiscDrive::Ejecting | DiscDrive::Empty)
    });
    wait_shm_predicate(&shm, Duration::from_secs(1), |s| !s.is_media_source_disc());

    // 5. A client that did not ask never saw any of it.
    let (_, seen) = send_cmd_expect(
        &mut old,
        1,
        HalCommand::SetVolumeHudHold { active: false },
        AckStatus::Ok,
        ctx,
    );
    assert!(!seen.iter().any(is_disc), "[{ctx}]");
}

pub fn scenario_aux_choose_and_unplug(b: &mut dyn ConformanceBackend) {
    let ctx = b.name();
    let shm = StateShmReader::open(&endpoint_path(b.run_dir(), STATE_SHM_FILE)).unwrap();
    let source = MediaSource::Aux;
    let aux = HalCommand::SetMediaSource { source };

    // 1. The jack can be chosen although nothing is plugged in: a car might not notice every plug.
    let (mut guest, hello, _) = connect_hal(b.run_dir());
    assert!(hello.has_aux, "[{ctx}]");
    let ready = HalCommand::GuestReady { caps: 0 };
    send_cmd_expect(&mut guest, 1, ready, AckStatus::Ok, ctx);
    send_cmd_expect(&mut guest, 2, aux.clone(), AckStatus::Ok, ctx);
    wait_shm_predicate(&shm, Duration::from_secs(1), |s| s.is_media_source_aux());
    assert!(!shm.read().is_aux_connected(), "[{ctx}]");

    // 2. A plug that loses contact for a moment does not end the music.
    b.stimulate(CarStimulus::AuxPlug(true));
    wait_shm_predicate(&shm, Duration::from_secs(1), |s| s.is_aux_connected());
    b.stimulate(CarStimulus::AuxPlug(false));
    wait_shm_predicate(&shm, Duration::from_secs(1), |s| !s.is_aux_connected());
    b.advance_ms(2_000);
    b.stimulate(CarStimulus::AuxPlug(true));
    b.advance_ms(10_000);
    wait_shm_predicate(&shm, Duration::from_secs(1), |s| s.is_aux_connected());
    assert!(shm.read().is_media_source_aux(), "[{ctx}]");

    // 3. A plug that stays out hands the amplifier back.
    b.stimulate(CarStimulus::AuxPlug(false));
    b.advance_ms(6_000);
    wait_shm_predicate(&shm, Duration::from_secs(1), |s| !s.is_media_source_aux());

    // 4. Like every source it needs the ignition.
    b.stimulate(CarStimulus::AccOffGenuine);
    wait_shm_predicate(&shm, Duration::from_secs(1), |s| !s.is_acc_on());
    let blocked = AckStatus::BlockedByInterlock;
    send_cmd_expect(&mut guest, 3, aux, blocked, ctx);
}
