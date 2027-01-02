// SPDX-License-Identifier: GPL-3.0-or-later

use super::*;
use HdRadioRequest::{QueryText, SetOn};
use HdRadioStatus::{Acquiring, Analog, Digital, Off, Unknown, Weak};

const FM: Option<RadioBand> = Some(RadioBand::Fm);
const ANALOG: HdReception = HdReception {
    in_hd: false,
    digital: false,
    lost: false,
    channel: 1,
    channels: 0,
};
/// A station with HD1 to HD3, whose digital sound is not there yet.
const FOUND: HdReception = HdReception {
    in_hd: true,
    channels: 0b111,
    ..ANALOG
};
const DIGITAL: HdReception = HdReception {
    digital: true,
    ..FOUND
};
const ALL: [HdRadioRequest; 4] = [
    QueryText(HdText::Station),
    QueryText(HdText::Title),
    QueryText(HdText::Artist),
    QueryText(HdText::Album),
];

/// The controller in a car that has its turn every 100 ms.
struct Car {
    hd: HdRadioController,
    now: u64,
    ignition: bool,
    playing: Option<RadioBand>,
    /// How the tuner answers, in the order of [`HdText::ALL`]; `None` = it does not.
    texts: Option<[&'static str; 4]>,
    requests: Vec<(u64, HdRadioRequest)>,
    events: Vec<HdRadioState>,
}

impl Car {
    /// The radio has just started to play.
    fn new() -> Self {
        let mut car = Self {
            hd: HdRadioController::new(true),
            now: 0,
            ignition: true,
            playing: FM,
            texts: Some(["KROQ", "Aerials", "System of a Down", "Toxicity"]),
            requests: Vec::new(),
            events: Vec::new(),
        };
        car.turn();
        car
    }

    /// HD1 is playing, and nothing is left to be asked.
    fn digital() -> Self {
        let mut car = Self::new();
        car.receive(DIGITAL);
        car.wait(10_000);
        assert_eq!(car.status(), Digital);
        assert_eq!(car.title(), Some("Aerials"));
        car.events.clear();
        car
    }

    fn turn(&mut self) {
        let (event, request) = self.hd.tick(self.now, self.ignition, self.playing);
        if let Some(HalEvent::HdRadio(state)) = event {
            assert_eq!(&state, self.hd.state());
            self.events.push(state);
        }
        let Some(request) = request else { return };
        self.requests.push((self.now, request));
        if let (QueryText(kind), Some(texts)) = (request, self.texts) {
            let at = HdText::ALL.iter().position(|k| *k == kind).unwrap();
            let text = (!texts[at].is_empty()).then(|| texts[at].to_string());
            self.report(HdRadioReport::Text(kind, text));
        }
    }

    /// Let time pass; returns what the tuner was told and asked meanwhile.
    fn wait(&mut self, ms: u64) -> Vec<HdRadioRequest> {
        self.requests.clear();
        for _ in 0..ms / 100 {
            self.now += 100;
            self.turn();
        }
        self.requests.iter().map(|(_, r)| *r).collect()
    }

    fn report(&mut self, report: HdRadioReport) {
        self.hd.on_report(&report, self.now);
    }

    fn receive(&mut self, reception: HdReception) {
        self.report(HdRadioReport::Status {
            on: Some(true),
            reception: Some(reception),
        });
    }

    fn tune(&mut self, same_station: bool, channel: u8) {
        self.hd.on_tuned(same_station, channel, self.now);
    }

    /// What Guests see after the next turn.
    fn status(&mut self) -> HdRadioStatus {
        self.wait(100);
        self.hd.state().status
    }

    fn title(&self) -> Option<&str> {
        self.hd.state().title.as_deref()
    }
}

#[test]
fn a_tuner_without_hd_radio_is_told_the_setting_and_nothing_else() {
    let mut car = Car::new();
    assert_eq!(car.requests, [(0, SetOn(true))]);
    assert_eq!(car.wait(8 * 3_600_000), []);
    assert_eq!(car.events, []);
    assert_eq!(car.status(), Unknown);
}

#[test]
fn the_setting_is_told_when_it_changes_and_whenever_the_radio_starts_to_play() {
    let mut car = Car::new();
    car.wait(100);
    car.hd.set_on(true);
    assert_eq!(car.wait(1_000), []);
    car.hd.set_on(false);
    assert_eq!(car.wait(1_000), [SetOn(false)]);

    car.playing = None;
    car.hd.set_on(true);
    car.hd.set_on(false);
    assert_eq!(car.wait(60_000), []);
    car.playing = FM;
    assert_eq!(car.wait(1_000), [SetOn(false)]);
    car.playing = Some(RadioBand::Am);
    assert_eq!(car.wait(1_000), [SetOn(false)]);

    car.ignition = false;
    assert_eq!(car.wait(60_000), []);
    car.ignition = true;
    assert_eq!(car.wait(1_000), [SetOn(false)]);
}

#[test]
fn digital_sound_brings_the_channels_the_station_and_the_song() {
    let mut car = Car::new();
    car.receive(ANALOG);
    assert_eq!(car.status(), Analog);
    car.receive(FOUND);
    assert_eq!(car.status(), Acquiring);
    assert_eq!(car.hd.digital_channel(), None);
    assert_eq!(car.wait(5_000), []);
    car.receive(DIGITAL);
    assert_eq!(car.wait(10_000), ALL);
    assert_eq!(car.hd.digital_channel(), Some(1));
    let state = car.hd.state().clone();
    assert_eq!(
        state,
        HdRadioState {
            status: Digital,
            on: true,
            channel: 1,
            channels: 0b111,
            station: Some("KROQ".into()),
            title: Some("Aerials".into()),
            artist: Some("System of a Down".into()),
            album: Some("Toxicity".into()),
        }
    );
    assert_eq!(state.channel_list().collect::<Vec<_>>(), [1, 2, 3]);
    // The same report again is not worth a word.
    car.events.clear();
    for _ in 0..50 {
        car.receive(DIGITAL);
        assert_eq!(car.wait(100), []);
    }
    assert_eq!(car.events, []);
}

#[test]
fn a_new_song_replaces_the_old_one_at_once() {
    let mut car = Car::digital();
    car.texts = Some(["KROQ", "Chop Suey!", "System of a Down", ""]);
    car.report(HdRadioReport::News([false, true, false, false]));
    assert_eq!(car.wait(5_000), ALL);
    let [state] = &car.events[..] else {
        panic!("{:?}", car.events)
    };
    assert_eq!(state.title.as_deref(), Some("Chop Suey!"));
    assert_eq!(state.artist.as_deref(), Some("System of a Down"));
    assert_eq!(state.album, None);
}

#[test]
fn the_tuner_gets_one_question_at_a_time_and_some_rest() {
    let mut car = Car::digital();
    car.requests.clear();
    for _ in 0..600 {
        car.report(HdRadioReport::News([true; 4]));
        car.now += 100;
        car.turn();
    }
    let asked = std::mem::take(&mut car.requests);
    assert_eq!(asked.len(), 80, "every 3 s");
    let gaps = asked.windows(2).map(|w| w[1].0 - w[0].0);
    assert!(gaps.min() >= Some(REST_MS));
}

#[test]
fn a_text_that_does_not_come_does_not_hold_up_the_others() {
    let mut car = Car::digital();
    car.texts = None;
    car.report(HdRadioReport::News([false, true, true, true]));
    car.wait(ANNOUNCE_MS);
    for answer in [None, Some("Chop Suey!"), None, None] {
        let asked = car.requests.last().unwrap().1;
        let QueryText(kind) = asked else {
            panic!("{asked:?}")
        };
        if answer.is_some() {
            car.report(HdRadioReport::Text(kind, answer.map(Into::into)));
            car.wait(200);
        } else {
            // Once more after 6 s, then the next one.
            assert_eq!(car.wait(ANSWER_MS - 100), []);
            assert_eq!(car.wait(100), [asked]);
            assert_eq!(car.title(), Some("Aerials"));
            assert_eq!(car.wait(ANSWER_MS - 100), []);
            car.wait(100);
        }
    }
    assert_eq!(car.title(), Some("Chop Suey!"));
    assert_eq!(car.hd.state().artist, None);
    assert_eq!(car.wait(600_000), []);
    // Late answers do not count.
    car.report(HdRadioReport::Text(HdText::Title, Some("Aerials".into())));
    car.wait(100);
    assert_eq!(car.title(), Some("Chop Suey!"));
}

#[test]
fn a_station_counts_as_weak_after_a_while_and_comes_back() {
    let mut car = Car::digital();
    car.receive(FOUND);
    assert_eq!(car.status(), Acquiring);
    assert_eq!(car.title(), Some("Aerials"));
    car.wait(WEAK_MS - 100);
    assert_eq!(car.status(), Weak);
    // Without a signal nobody would say when the song is over.
    assert_eq!(car.title(), None);
    assert_eq!(car.hd.state().channels, 0b111);
    car.receive(DIGITAL);
    assert_eq!(car.wait(5_000), ALL);
    assert_eq!(car.status(), Digital);
    assert_eq!(car.title(), Some("Aerials"));

    // The tuner may say so itself.
    car.receive(HdReception {
        lost: true,
        ..FOUND
    });
    assert_eq!(car.status(), Weak);
    car.receive(ANALOG);
    assert_eq!(car.status(), Analog);
    assert_eq!(car.hd.state().channels, 0);
    assert_eq!(car.hd.state().station, None);
}

#[test]
fn another_channel_starts_without_the_song_of_the_last_one() {
    let mut car = Car::digital();
    car.texts = Some([
        "KROQ-2",
        "Roulette",
        "System of a Down",
        "Steal This Album!",
    ]);
    car.tune(true, 2);
    assert_eq!(car.status(), Acquiring);
    let state = car.hd.state();
    assert_eq!((state.channel, state.channels), (2, 0b111));
    assert_eq!(
        (&state.title, &state.artist, &state.album),
        (&None, &None, &None)
    );
    // The tuner is still on its way.
    car.receive(DIGITAL);
    assert_eq!(car.status(), Acquiring);
    assert_eq!(car.hd.digital_channel(), None);
    car.receive(HdReception {
        channel: 2,
        ..DIGITAL
    });
    assert_eq!(car.wait(10_000), ALL);
    assert_eq!(car.hd.digital_channel(), Some(2));
    assert_eq!(car.title(), Some("Roulette"));
    // To choose the same again changes nothing.
    car.events.clear();
    car.tune(true, 2);
    assert_eq!(car.wait(20_000), []);
    assert_eq!(car.events, []);
}

#[test]
fn a_channel_that_the_tuner_leaves_is_left_but_chosen_again_later() {
    let mut car = Car::digital();
    car.tune(true, 3);
    car.wait(5_000);
    assert_eq!(car.status(), Acquiring);
    assert_eq!(car.hd.state().channel, 3);
    car.wait(5_000);
    assert_eq!(car.status(), Digital);
    assert_eq!(car.hd.state().channel, 1);

    car.playing = None;
    car.wait(60_000);
    assert_eq!(car.hd.state().channel, 1);
    car.playing = FM;
    car.wait(100);
    assert_eq!(car.hd.state().channel, 3);
}

#[test]
fn a_chosen_channel_waits_for_a_station_that_is_not_in_hd() {
    let mut car = Car::new();
    car.receive(ANALOG);
    car.tune(false, 2);
    assert_eq!(car.status(), Acquiring);
    car.receive(ANALOG);
    car.wait(WEAK_MS);
    assert_eq!(car.status(), Weak);
    assert_eq!(car.hd.state().channel, 2);
    car.tune(false, 1);
    assert_eq!(car.status(), Analog);
}

#[test]
fn what_the_tuner_said_about_the_last_station_does_not_count() {
    let mut car = Car::digital();
    car.tune(false, 1);
    assert_eq!(car.status(), Analog);
    assert_eq!(
        car.hd.state(),
        &HdRadioState {
            status: Analog,
            on: true,
            channel: 1,
            ..HdRadioState::default()
        }
    );
    // If it stays silent, it has found the same there.
    car.texts = Some(["KIIS", "Toxicity", "", ""]);
    car.wait(TUNE_MS);
    assert_eq!(car.status(), Digital);
    car.wait(5_000);
    assert_eq!(car.title(), Some("Toxicity"));
    assert_eq!(car.hd.state().station.as_deref(), Some("KIIS"));
}

#[test]
fn nothing_is_asked_while_something_else_plays() {
    let mut car = Car::digital();
    car.playing = None;
    car.wait(100);
    assert_eq!(car.title(), None);
    for _ in 0..100 {
        car.receive(DIGITAL);
        car.report(HdRadioReport::News([true; 4]));
        assert_eq!(car.wait(1_000), []);
    }
    car.playing = FM;
    assert_eq!(car.wait(100), [SetOn(true)]);
    assert_eq!(car.wait(10_000), ALL);
    assert_eq!(car.title(), Some("Aerials"));
}

#[test]
fn a_tuner_that_loses_its_power_is_forgotten() {
    let mut car = Car::digital();
    car.ignition = false;
    car.wait(100);
    let nothing = HdRadioState {
        on: true,
        channel: 1,
        ..HdRadioState::default()
    };
    assert_eq!(car.hd.state(), &nothing);
    // What it says on its way out is not worth much.
    car.receive(DIGITAL);
    car.report(HdRadioReport::News([true; 4]));
    assert_eq!(car.wait(60_000), []);
    assert_eq!(car.hd.state(), &nothing);
    car.ignition = true;
    assert_eq!(car.wait(10_000), [SetOn(true)]);
    assert_eq!(car.status(), Unknown);
}

#[test]
fn switched_off_there_is_no_channel_and_no_question() {
    let mut car = Car::digital();
    car.hd.set_on(false);
    assert_eq!(car.status(), Off);
    let state = car.hd.state();
    assert!(!state.on && state.channels == 0);
    assert_eq!((&state.station, &state.title), (&None, &None));
    car.report(HdRadioReport::News([true; 4]));
    car.receive(DIGITAL);
    assert_eq!(car.wait(10_000), []);
    assert_eq!(car.status(), Off);

    car.hd.set_on(true);
    assert_eq!(car.wait(1_000)[0], SetOn(true));
    assert_eq!(car.status(), Digital);
    // The tuner has the last word.
    car.report(HdRadioReport::Status {
        on: Some(false),
        reception: None,
    });
    assert_eq!(car.status(), Off);
    assert!(car.hd.state().on);
}

#[test]
fn a_command_counts_the_setting_that_guests_do_not_know_yet() {
    let mut car = Car::digital();
    let hd2 = HdRadioCommand::Tune {
        freq_khz: 89_900,
        channel: 2,
    };
    let region = VehicleRegion::NorthAmerica;
    assert_eq!(car.hd.check(hd2, region), Ok(()));
    car.hd.set_on(false);
    let refused = car.hd.check(hd2, region).unwrap_err();
    assert_eq!(refused.0, AckStatus::BlockedByInterlock);
    car.hd.set_on(true);
    assert_eq!(car.hd.check(hd2, region), Ok(()));
    let refused = car.hd.check(hd2, VehicleRegion::Europe).unwrap_err();
    assert_eq!(refused.0, AckStatus::Unsupported);
}

#[test]
fn the_flight_recorder_gets_no_texts_and_not_too_many_lines() {
    let mut car = Car::new();
    car.receive(DIGITAL);
    car.wait(10_000);
    let notes = car.hd.take_notes();
    assert!(notes.contains(&"Title: 7 letters".to_string()), "{notes:?}");
    assert!(notes.contains(&"Digital on=true channel=1 channels=0x07".to_string()));
    assert!(!notes.concat().contains("Aerials"));
    for _ in 0..1_000 {
        car.report(HdRadioReport::News([true; 4]));
        car.wait(1_000);
    }
    let more = car.hd.take_notes();
    assert_eq!(notes.len() + more.len(), usize::from(MAX_NOTES));
}

#[test]
fn a_simulated_station_keeps_its_texts() {
    let mut car = Car::digital();
    let state = HdRadioState {
        status: Digital,
        on: true,
        channel: 2,
        channels: 0b11,
        station: Some("MZD-FM".into()),
        title: Some("Test".into()),
        ..HdRadioState::default()
    };
    car.hd.inject(state.clone(), car.now);
    assert_eq!(car.wait(30_000), []);
    assert_eq!(car.hd.state(), &state);
    for status in [Weak, Acquiring, Analog, Off, Unknown] {
        let state = HdRadioState {
            status,
            channel: 1,
            ..state.clone()
        };
        car.hd.inject(state, car.now);
        assert_eq!(car.status(), status);
    }
}
