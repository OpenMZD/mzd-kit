// SPDX-License-Identifier: GPL-3.0-or-later

use super::*;
use DiscRequest as R;

const PLAYING: DiscStatus = DiscStatus {
    drive: DiscDrive::Ready,
    fault: DiscFault::None,
    kind: DiscKind::Data,
    playback: Some(DiscPlayback::Playing),
    repeat: DiscRepeat::Off,
    shuffle: DiscShuffle::Off,
    folder_changed: false,
};
/// Idle, and it does not say whether there is a disc.
const UNDECIDED: DiscStatus = DiscStatus {
    kind: DiscKind::Unknown,
    playback: Some(DiscPlayback::Stopped),
    ..PLAYING
};
const EMPTY: DiscStatus = DiscStatus {
    drive: DiscDrive::Empty,
    ..UNDECIDED
};

/// The controller in a car: the reactor gives it a turn every 100 ms.
struct Car {
    disc: DiscController,
    now: u64,
    ignition: bool,
    requests: Vec<(u64, DiscRequest)>,
    events: Vec<HalEvent>,
}

impl Car {
    fn new() -> Self {
        let mut car = Self {
            disc: DiscController::new(),
            now: 0,
            ignition: true,
            requests: Vec::new(),
            events: Vec::new(),
        };
        car.turn();
        car
    }

    /// A car whose disc plays track 1 of 9 in folder 3. Nothing is left to be asked.
    fn playing() -> Self {
        let mut car = Self::new();
        car.report(DiscReport::Status(PLAYING));
        car.report(DiscReport::NamesAvailable([false; 4]));
        car.play(1);
        assert_eq!(car.wait(100), [R::OpenFolder(DiscPlace::Playing)]);
        car.report(folder(3, 0, 9));
        assert_eq!(car.wait(5_000), []);
        car.events.clear();
        car
    }

    fn turn(&mut self) {
        let (events, request) = self.disc.tick(self.now, self.ignition);
        self.events.extend(events);
        self.requests.extend(request.map(|r| (self.now, r)));
    }

    /// Let time pass; returns what the drive was asked meanwhile.
    fn wait(&mut self, ms: u64) -> Vec<DiscRequest> {
        self.requests.clear();
        for _ in 0..ms / 100 {
            self.now += 100;
            self.turn();
        }
        self.requests.iter().map(|(_, r)| *r).collect()
    }

    fn report(&mut self, report: DiscReport) {
        self.disc.on_report(&report, self.now);
    }

    fn play(&mut self, track: u16) {
        self.report(DiscReport::Time {
            track,
            elapsed_s: 0,
        });
    }

    fn cmd(&mut self, cmd: DiscCommand) -> AckStatus {
        match self.disc.command(cmd, self.now) {
            Ok(()) => AckStatus::Ok,
            Err((status, _)) => status,
        }
    }

    /// The listings that Guests got: id and entry.
    fn listed(&mut self) -> Vec<(u8, Option<(DiscEntryKind, u16)>)> {
        let events = std::mem::take(&mut self.events);
        events
            .iter()
            .filter_map(|e| match e {
                HalEvent::DiscList(l) => Some((l.id, l.entry.as_ref().map(|e| (e.kind, e.index)))),
                _ => None,
            })
            .collect()
    }
}

fn folder(number: u16, folders: u16, tracks: u16) -> DiscReport {
    DiscReport::Folder(DiscFolder {
        number,
        folders,
        tracks,
        is_root: number == 0,
    })
}

fn entry(kind: DiscEntryKind, index: u16) -> DiscReport {
    DiscReport::Entry(DiscEntry {
        kind,
        index,
        name: format!("{kind:?} {index}"),
    })
}

#[test]
fn a_drive_that_never_answers_is_left_alone() {
    let mut car = Car::new();
    assert!(!car.disc.is_gone(car.now));
    assert_eq!(car.wait(900), []);
    assert_eq!(car.wait(10_000), [R::QueryStatus; 10]);
    let gaps = car.requests.windows(2).map(|w| w[1].0 - w[0].0);
    assert!(gaps.min() >= Some(STATUS_RETRY_MS));
    assert!(!car.disc.is_gone(car.now));
    // Not one more question for the rest of a long trip.
    assert_eq!(car.wait(8 * 3_600_000), []);
    assert!(car.disc.is_gone(car.now));
    assert_eq!(car.events, []);
    assert_eq!(car.cmd(DiscCommand::Eject), AckStatus::BlockedByInterlock);

    // It may still speak up by itself.
    car.report(DiscReport::Status(PLAYING));
    car.turn();
    assert_eq!(car.disc.state().drive, DiscDrive::Ready);
}

#[test]
fn nothing_is_asked_while_the_ignition_is_off() {
    let mut car = Car::playing();
    for cmd in [DiscCommand::Pause, DiscCommand::ListRoot] {
        assert_eq!(car.cmd(cmd), AckStatus::Ok);
    }
    car.ignition = false;
    car.report(DiscReport::NamesAvailable([true; 4]));
    assert_eq!(car.wait(60_000), []);
    assert_eq!(car.disc.state(), DiscState::default());
    // What it says while it loses power is not worth much either.
    car.report(DiscReport::Status(PLAYING));
    assert_eq!(car.wait(1_000), []);
    assert_eq!(car.disc.state(), DiscState::default());
    assert!(!car.disc.is_gone(car.now), "not known");

    // The same as after a start, and nothing from before.
    car.ignition = true;
    assert_eq!(car.wait(3_100), [R::QueryStatus; 3]);
}

#[test]
fn an_idle_drive_is_asked_again_what_is_in_it() {
    let mut car = Car::new();
    car.report(DiscReport::Status(UNDECIDED));
    assert_eq!(car.wait(2_000), [R::QueryStatus; 2]);
    assert_eq!(car.disc.state().drive, DiscDrive::Empty);
    assert!(!car.disc.is_gone(car.now), "a disc may still turn up");
    let stopped = DiscStatus {
        playback: UNDECIDED.playback,
        ..PLAYING
    };
    car.report(DiscReport::Status(stopped));
    assert_eq!(car.wait(60_000), []);
    assert_eq!(car.disc.state().drive, DiscDrive::Ready);
    assert_eq!(car.disc.state().playback, DiscPlayback::Stopped);
    // Later it is still the same disc.
    car.report(DiscReport::Status(UNDECIDED));
    assert_eq!(car.disc.state().drive, DiscDrive::Ready);

    let mut car = Car::new();
    car.report(DiscReport::Status(UNDECIDED));
    assert_eq!(car.wait(60_000), [R::QueryStatus; 10]);
    assert!(car.disc.is_gone(car.now));

    // A disc that is being read stays that way until its kind is known.
    car.report(DiscReport::Status(DiscStatus {
        drive: DiscDrive::Loading,
        ..UNDECIDED
    }));
    car.report(DiscReport::Status(UNDECIDED));
    assert_eq!(car.disc.state().drive, DiscDrive::Loading);
}

#[test]
fn guests_hear_every_change_once() {
    let mut car = Car::new();
    car.report(DiscReport::Status(PLAYING));
    car.report(DiscReport::Time {
        track: 2,
        elapsed_s: 61,
    });
    car.turn();
    let state = DiscState {
        drive: DiscDrive::Ready,
        kind: DiscKind::Data,
        playback: DiscPlayback::Playing,
        track: 2,
        elapsed_s: 61,
        ..DiscState::default()
    };
    assert_eq!(car.events, [HalEvent::Disc(state)]);
    car.turn();
    assert_eq!(car.events.len(), 1);
    assert_eq!(
        car.disc.events(),
        [
            HalEvent::Disc(state),
            HalEvent::DiscNames(DiscNames::default())
        ]
    );
    // A change of track does not say whether it plays; a disc that stood still does now.
    car.report(DiscReport::Status(DiscStatus {
        playback: Some(DiscPlayback::FastForward),
        ..PLAYING
    }));
    let changed = DiscStatus {
        playback: None,
        ..PLAYING
    };
    car.report(DiscReport::Status(changed));
    assert_eq!(car.disc.state().playback, DiscPlayback::FastForward);
}

#[test]
fn the_number_of_tracks_is_asked_until_it_makes_sense() {
    let mut car = Car::new();
    car.report(DiscReport::Status(DiscStatus {
        kind: DiscKind::Audio,
        ..PLAYING
    }));
    car.report(DiscReport::NamesAvailable([false; 4]));
    assert_eq!(car.wait(5_000), [], "nothing plays yet");
    car.play(4);
    assert_eq!(car.wait(100), [R::OpenFolder(DiscPlace::Playing)]);
    // It has only read a part of the disc.
    car.report(folder(1, 0, 2));
    assert_eq!(car.disc.state().tracks, 0);
    assert_eq!(car.wait(1_900), []);
    assert_eq!(car.wait(200), [R::OpenFolder(DiscPlace::Playing)]);
    car.report(folder(1, 0, 12));
    assert_eq!(car.disc.state().tracks, 12);
    assert_eq!(car.disc.state().folder, None, "an audio disc has none");
    assert_eq!(car.wait(60_000), []);

    // Without an answer it is given up.
    let mut car = Car::new();
    car.report(DiscReport::Status(PLAYING));
    car.report(DiscReport::NamesAvailable([false; 4]));
    car.play(1);
    let asked = car.wait(600_000);
    assert_eq!(asked, [R::OpenFolder(DiscPlace::Playing); 5]);
    assert_eq!(car.disc.state().tracks, 0);
}

#[test]
fn the_next_folder_is_counted_anew() {
    let mut car = Car::playing();
    assert_eq!(car.disc.state().folder, Some(3));
    assert_eq!(car.disc.state().tracks, 9);
    car.report(DiscReport::Status(DiscStatus {
        playback: None,
        folder_changed: true,
        ..PLAYING
    }));
    assert_eq!(car.disc.state().folder, None);
    assert_eq!(car.wait(100), [R::OpenFolder(DiscPlace::Playing)]);
    car.report(folder(4, 0, 2));
    assert_eq!(car.disc.state().folder, Some(4));
    // A number that this folder does not have: the change was not reported.
    car.play(3);
    assert_eq!(car.disc.state().folder, None);
    assert_eq!(car.wait(100), [R::OpenFolder(DiscPlace::Playing)]);
    // Even a drive that keeps contradicting itself is not asked for ever.
    for _ in 0..600 {
        car.report(folder(4, 0, 2));
        car.play(3);
        car.wait(1_000);
    }
    assert_eq!(car.wait(60_000), []);
}

#[test]
fn names_are_asked_one_by_one() {
    let mut car = Car::playing();
    car.report(DiscReport::NamesAvailable([true, true, false, true]));
    assert_eq!(car.wait(1_000), [R::QueryName(DiscNameKind::Track)]);
    let name = |kind, text: &str| DiscReport::Name(kind, Some(text.to_string()));
    // Nobody asked for this one.
    car.report(name(DiscNameKind::Folder, "stray"));
    car.report(name(DiscNameKind::Track, "First"));
    assert_eq!(car.wait(100), [R::QueryName(DiscNameKind::Artist)]);
    // No answer to that one.
    assert_eq!(car.wait(2_000), [R::QueryName(DiscNameKind::Disc)]);
    car.report(name(DiscNameKind::Disc, "Disc"));
    assert_eq!(car.wait(60_000), []);
    let known = DiscNames {
        track: Some("First".to_string()),
        disc: Some("Disc".to_string()),
        ..DiscNames::default()
    };
    assert_eq!(car.events.last(), Some(&HalEvent::DiscNames(known)));

    // The drive announces them again for the same track: once more, and then no more.
    let mut asked = Vec::new();
    for _ in 0..100 {
        car.report(DiscReport::NamesAvailable([true, true, false, true]));
        asked.extend(car.wait(5_000));
    }
    let track_and_artist = [
        R::QueryName(DiscNameKind::Track),
        R::QueryName(DiscNameKind::Artist),
    ];
    assert_eq!(asked, track_and_artist);
}

/// An audio CD that was in the drive before we started: nobody announces its names again.
fn unannounced() -> Car {
    let mut car = Car::new();
    car.report(DiscReport::Status(DiscStatus {
        kind: DiscKind::Audio,
        ..PLAYING
    }));
    car.play(1);
    assert_eq!(car.wait(100), [R::OpenFolder(DiscPlace::Playing)]);
    car.report(folder(0, 0, 9));
    assert_eq!(car.wait(800), []);
    car
}

/// Let time pass while the drive answers questions about names like this.
fn answer_names(car: &mut Car, ms: u64, names: [Option<&str>; 4]) -> Vec<DiscNameKind> {
    let mut asked = Vec::new();
    for _ in 0..ms / 100 {
        for request in car.wait(100) {
            let R::QueryName(kind) = request else {
                panic!("{request:?}")
            };
            asked.push(kind);
            let name = names[kind as usize].map(str::to_string);
            car.report(DiscReport::Name(kind, name));
        }
    }
    asked
}

#[test]
fn names_that_were_announced_to_the_system_before_are_asked_for() {
    use DiscNameKind::{Artist, Disc, Track};
    let mut car = unannounced();
    let names = [Some("One"), Some("Band"), None, Some("Album")];
    assert_eq!(
        answer_names(&mut car, 60_000, names),
        [Track, Artist, Disc],
        "each of them once"
    );
    assert_eq!(car.disc.names.track.as_deref(), Some("One"));
    assert_eq!(car.disc.names.artist.as_deref(), Some("Band"));
    assert_eq!(car.disc.names.disc.as_deref(), Some("Album"));
    assert!(car
        .events
        .contains(&HalEvent::DiscNames(car.disc.names.clone())));
    // Every other track as well, however many there are. The name of the disc is known.
    for track in 2..=9 {
        car.play(track);
        let names = [Some("Next"), Some("Band"), None, None];
        assert_eq!(answer_names(&mut car, 60_000, names), [Track, Artist]);
        assert_eq!(car.disc.names.track.as_deref(), Some("Next"));
        assert_eq!(car.disc.names.disc.as_deref(), Some("Album"));
    }
}

#[test]
fn a_disc_without_names_is_left_alone_after_a_few_tries() {
    // Whether the drive says so or does not answer at all.
    for answers in [true, false] {
        let mut car = unannounced();
        let mut asked = 0;
        for track in 1..=9 {
            car.play(track);
            asked += match answers {
                true => answer_names(&mut car, 60_000, [None; 4]).len(),
                false => car.wait(60_000).len(),
            };
        }
        assert_eq!(asked, 3 * usize::from(UNANNOUNCED_TRIES), "{answers}");
        assert_eq!(car.disc.names, DiscNames::default());
        // It can still announce some.
        car.report(DiscReport::NamesAvailable([true, false, false, false]));
        assert_eq!(car.wait(1_000), [R::QueryName(DiscNameKind::Track)]);
    }
}

#[test]
fn names_that_the_drive_says_are_missing_are_not_asked_for() {
    let mut car = unannounced();
    car.report(DiscReport::NamesAvailable([false; 4]));
    car.play(2);
    assert_eq!(car.wait(60_000), []);
}

#[test]
fn only_a_disc_with_files_is_asked_for_its_folder() {
    let mut car = Car::new();
    car.report(DiscReport::Status(PLAYING));
    car.play(1);
    car.wait(100);
    car.report(folder(3, 0, 9));
    let names = [None, None, Some("Folder"), None];
    assert_eq!(answer_names(&mut car, 4_000, names), DiscNameKind::ALL);
    assert_eq!(car.disc.names.folder.as_deref(), Some("Folder"));
}

#[test]
fn the_flight_recorder_gets_a_few_lines_per_disc() {
    let mut car = unannounced();
    assert_eq!(car.disc.take_notes(), Vec::<String>::new());
    let names = [Some("One"), Some("Band"), None, None];
    for track in 1..=9 {
        car.play(track);
        answer_names(&mut car, 10_000, names);
    }
    let notes = car.disc.take_notes();
    let first = [
        "no names announced, asking",
        "Track name: 3 letters",
        "Artist name: 4 letters",
        "Disc name: 0 letters",
    ];
    assert_eq!(notes[..4], first);
    assert_eq!(notes.len(), usize::from(MAX_NOTES));
    // The next disc has its own.
    car.report(DiscReport::Status(EMPTY));
    car.report(DiscReport::NamesAvailable([false; 4]));
    let next = ["names announced: [false, false, false, false]"];
    assert_eq!(car.disc.take_notes(), next);
}

#[test]
fn names_belong_to_their_track() {
    let mut car = Car::playing();
    car.report(DiscReport::NamesAvailable([true, false, false, false]));
    assert_eq!(car.wait(100), [R::QueryName(DiscNameKind::Track)]);
    car.play(2);
    // The answer is about track 1.
    let old = DiscReport::Name(DiscNameKind::Track, Some("Old".to_string()));
    car.report(old);
    assert_eq!(car.disc.names, DiscNames::default());
    // The drive does not announce the new one, so it is asked for after a moment.
    assert_eq!(car.wait(900), []);
    assert_eq!(car.wait(100), [R::QueryName(DiscNameKind::Track)]);
    let new = DiscReport::Name(DiscNameKind::Track, Some("New".to_string()));
    car.report(new);
    assert_eq!(car.disc.names.track.as_deref(), Some("New"));
    // Another disc.
    car.report(DiscReport::Status(EMPTY));
    assert_eq!(car.disc.names, DiscNames::default());
}

#[test]
fn a_listing_has_folders_and_then_files() {
    use DiscEntryKind::{Folder, Track};
    let mut car = Car::playing();
    assert_eq!(car.cmd(DiscCommand::ListRoot), AckStatus::Ok);
    assert_eq!(car.wait(100), [R::OpenFolder(DiscPlace::Root)]);
    car.report(folder(0, 2, 2));
    assert_eq!(car.wait(100), [R::ListFolders { from: 1, to: 2 }]);
    // Left over from something else.
    car.report(entry(Folder, 7));
    car.report(entry(Track, 1));
    for index in [1, 2] {
        car.report(entry(Folder, index));
    }
    assert_eq!(car.wait(100), [R::ListTracks { from: 1, to: 2 }]);
    car.report(entry(Track, 1));
    // The rest of it does not come.
    assert_eq!(car.wait(2_000), [R::ListTracks { from: 2, to: 2 }]);
    car.report(entry(Track, 2));
    assert_eq!(car.wait(60_000), []);
    assert_eq!(
        car.listed(),
        [
            (1, None),
            (1, Some((Folder, 1))),
            (1, Some((Folder, 2))),
            (1, Some((Track, 1))),
            (1, Some((Track, 2))),
        ]
    );

    // Into the second folder, and only there.
    let into = |list, folder| DiscCommand::ListFolder { list, folder };
    assert_eq!(car.cmd(into(1, 3)), AckStatus::InvalidValue);
    assert_eq!(car.cmd(into(2, 1)), AckStatus::InvalidValue);
    assert_eq!(car.cmd(into(1, 2)), AckStatus::Ok);
    assert_eq!(car.cmd(into(1, 2)), AckStatus::InvalidValue, "a double tap");
    assert_eq!(car.wait(100), [R::OpenFolder(DiscPlace::Inside(2))]);
    car.report(folder(5, 0, 0));
    assert_eq!(car.wait(60_000), [], "an empty folder");
    assert_eq!(car.listed(), [(2, None)]);
    let up = DiscCommand::ListParent { list: 2 };
    assert_eq!(car.cmd(up), AckStatus::Ok);
    assert_eq!(car.wait(100), [R::OpenFolder(DiscPlace::Parent)]);
}

#[test]
fn a_listing_without_an_answer_says_so() {
    let mut car = Car::playing();
    assert_eq!(car.cmd(DiscCommand::ListRoot), AckStatus::Ok);
    let asked = car.wait(60_000);
    assert_eq!(asked, [R::OpenFolder(DiscPlace::Root); 3]);
    assert_eq!(car.listed(), [(0, None)]);

    // A step from one folder to the next is not repeated: the drive may have made it.
    assert_eq!(car.cmd(DiscCommand::ListRoot), AckStatus::Ok);
    car.wait(100);
    car.report(folder(0, 1, 0));
    car.wait(100);
    let into = DiscCommand::ListFolder { list: 1, folder: 1 };
    assert_eq!(car.cmd(into), AckStatus::Ok);
    let asked = car.wait(60_000);
    assert_eq!(asked, [R::OpenFolder(DiscPlace::Inside(1))]);
    assert_eq!(car.listed(), [(1, None), (0, None)]);
}

#[test]
fn only_the_latest_listing_is_answered() {
    let mut car = Car::playing();
    assert_eq!(car.cmd(DiscCommand::ListRoot), AckStatus::Ok);
    car.wait(100);
    assert_eq!(car.cmd(DiscCommand::ListPlaying), AckStatus::Ok);
    assert_eq!(car.wait(500), [], "the first answer is still to come");
    car.report(folder(0, 5, 5));
    assert_eq!(car.wait(100), [R::OpenFolder(DiscPlace::Playing)]);
    car.report(folder(3, 0, 9));
    assert_eq!(car.wait(100), [R::ListTracks { from: 1, to: 9 }]);
    assert_eq!(car.listed(), [(1, None)]);
    // Without the first answer it takes a little longer.
    assert_eq!(car.cmd(DiscCommand::ListRoot), AckStatus::Ok);
    car.wait(100);
    assert_eq!(car.cmd(DiscCommand::ListPlaying), AckStatus::Ok);
    let asked = car.wait(2_200);
    assert_eq!(asked, [R::OpenFolder(DiscPlace::Playing)]);
}

#[test]
fn a_listing_survives_the_track_that_was_chosen_from_it() {
    let mut car = Car::playing();
    assert_eq!(car.cmd(DiscCommand::ListRoot), AckStatus::Ok);
    car.wait(100);
    car.report(folder(0, 0, 2));
    car.wait(100);
    for index in [1, 2] {
        car.report(entry(DiscEntryKind::Track, index));
    }
    let choose = |track| DiscCommand::PlayTrack { list: 1, track };
    assert_eq!(car.cmd(choose(2)), AckStatus::Ok);
    assert_eq!(car.wait(100), [R::PlayTrack(2)]);
    let moved = DiscReport::Status(DiscStatus {
        playback: None,
        folder_changed: true,
        ..PLAYING
    });
    car.play(2);
    car.report(moved.clone());
    assert_eq!(car.disc.state().folder, Some(0));
    assert_eq!(car.disc.state().tracks, 2);
    assert_eq!(car.wait(60_000), []);
    assert_eq!(car.cmd(choose(1)), AckStatus::Ok);
    assert_eq!(car.wait(100), [R::PlayTrack(1)]);
    // This time the drive goes on by itself.
    car.report(moved);
    assert_eq!(car.wait(100), [R::OpenFolder(DiscPlace::Playing)]);
    assert_eq!(car.cmd(choose(1)), AckStatus::InvalidValue);
}

#[test]
fn a_flood_of_commands_does_not_reach_the_bus() {
    let mut car = Car::playing();
    car.requests.clear();
    let mut rejected = 0;
    for ms in 1..=1_000 {
        car.now += 1;
        for cmd in [DiscCommand::Next, DiscCommand::ListRoot, DiscCommand::Pause] {
            rejected += u32::from(car.cmd(cmd) != AckStatus::Ok);
        }
        car.turn();
        let limit = ms / REQUEST_GAP_MS + 1;
        assert!(car.requests.len() as u64 <= limit, "{ms} ms");
        assert!(car.disc.waiting.len() <= MAX_WAITING);
    }
    assert!(rejected > 1_000);
    // It is over soon after it stops, and at once when the ignition goes off.
    assert!(car.wait(1_000).len() <= MAX_WAITING + 3);
    for _ in 0..MAX_WAITING {
        assert_eq!(car.cmd(DiscCommand::Next), AckStatus::Ok);
    }
    car.ignition = false;
    assert_eq!(car.wait(1_000), []);
    car.ignition = true;
    assert_eq!(car.wait(900), []);
}

#[test]
fn a_fault_is_named_and_can_be_ejected() {
    let mut car = Car::playing();
    car.report(DiscReport::Status(DiscStatus {
        drive: DiscDrive::Fault,
        fault: DiscFault::TooHot,
        ..PLAYING
    }));
    let state = DiscState {
        drive: DiscDrive::Fault,
        fault: DiscFault::TooHot,
        ..DiscState::default()
    };
    assert_eq!(car.disc.state(), state);
    assert!(car.disc.is_gone(car.now));
    assert_eq!(car.cmd(DiscCommand::Play), AckStatus::BlockedByInterlock);
    assert_eq!(car.cmd(DiscCommand::Eject), AckStatus::Ok);
    assert_eq!(car.wait(100), [R::Eject]);
    car.report(DiscReport::Status(EMPTY));
    assert_eq!(car.disc.state().fault, DiscFault::None);
    assert!(car.disc.is_gone(car.now));
}

#[test]
fn injected_discs_look_like_reported_ones() {
    let mut car = Car::new();
    car.disc.inject(SimDisc::Insert(DiscKind::Audio), car.now);
    assert_eq!(car.disc.state().drive, DiscDrive::Ready);
    assert_eq!(car.disc.state().kind, DiscKind::Audio);
    car.disc
        .inject(SimDisc::Fault(DiscFault::Unreadable), car.now);
    assert_eq!(car.disc.state().fault, DiscFault::Unreadable);
    car.disc.inject(SimDisc::Eject, car.now);
    assert_eq!(car.disc.state().drive, DiscDrive::Empty);
}
