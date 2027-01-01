// SPDX-License-Identifier: GPL-3.0-or-later

use super::*;
use mzd_protocol::DiscFault;

/// Drives the simulated drive and remembers the last state and names a client was sent.
struct Client {
    drive: SimDiscDrive,
    now_ms: u64,
    state: DiscState,
    names: DiscNames,
    lists: Vec<DiscList>,
}

impl Client {
    fn new() -> Self {
        let drive = SimDiscDrive::new();
        Self {
            state: drive.state(),
            drive,
            now_ms: 10_000,
            names: DiscNames::default(),
            lists: Vec::new(),
        }
    }

    fn with(kind: DiscKind) -> Self {
        let mut c = Self::new();
        c.drive.inject(SimDisc::Insert(kind), c.now_ms);
        c.wait(LOAD_MS);
        c
    }

    fn wait(&mut self, ms: u64) {
        self.wait_powered(ms, true);
    }

    fn wait_powered(&mut self, ms: u64, powered: bool) {
        for _ in 0..=ms / 50 {
            for ev in self.drive.tick(self.now_ms, powered) {
                match ev {
                    HalEvent::Disc(state) => self.state = state,
                    HalEvent::DiscNames(names) => self.names = names,
                    HalEvent::DiscList(list) => self.lists.push(list),
                    other => panic!("unexpected {other:?}"),
                }
            }
            self.now_ms += 50;
        }
    }

    fn ok(&mut self, cmd: DiscCommand) {
        assert_eq!(self.drive.command(cmd, self.now_ms), Ok(()), "{cmd:?}");
        self.wait(ANSWER_MS);
    }

    fn refused(&mut self, cmd: DiscCommand) -> AckStatus {
        self.drive.command(cmd, self.now_ms).unwrap_err().0
    }

    fn track(&self) -> (Option<u16>, u16) {
        (self.state.folder, self.state.track)
    }
}

#[test]
fn an_audio_disc_loads_and_plays_on_by_itself() {
    let mut c = Client::new();
    assert_eq!(c.state.drive, DiscDrive::Empty);
    c.drive.inject(SimDisc::Insert(DiscKind::Audio), c.now_ms);
    c.wait(500);
    assert_eq!(c.state.drive, DiscDrive::Loading);
    assert_eq!(c.refused(DiscCommand::Play), AckStatus::BlockedByInterlock);
    c.wait(LOAD_MS);
    let ready = DiscState {
        drive: DiscDrive::Ready,
        kind: DiscKind::Audio,
        ..DiscState::default()
    };
    assert_eq!(c.state, ready, "waits for Play");

    c.ok(DiscCommand::Play);
    assert_eq!((c.state.track, c.state.tracks), (1, 6));
    assert_eq!(c.names.disc.as_deref(), Some(AUDIO_TITLE));
    assert_eq!(c.names.track.as_deref(), Some("Test Tone Tango"));
    c.wait(5_000);
    assert!((4..=6).contains(&c.state.elapsed_s));

    c.ok(DiscCommand::Next);
    c.wait(21_000);
    assert_eq!(c.state.track, 3, "the short second track is over");
    assert_eq!(c.names.track.as_deref(), Some("Left Channel Blues"));

    c.ok(DiscCommand::Pause);
    let paused = c.state;
    c.wait(3_000);
    assert_eq!(c.state, paused);
    c.ok(DiscCommand::Play);
    c.wait(4_000);
    c.ok(DiscCommand::Previous);
    assert_eq!((c.state.track, c.state.elapsed_s), (3, 0), "starts again");
    c.ok(DiscCommand::Previous);
    assert_eq!(c.state.track, 2);
    c.ok(DiscCommand::PlayTrack { list: 0, track: 6 });
    c.wait(36_000);
    assert_eq!(c.state.track, 1, "the disc starts over");
}

#[test]
fn a_data_disc_is_browsed_and_a_listing_does_not_outlive_its_folder() {
    let mut c = Client::with(DiscKind::Data);
    c.ok(DiscCommand::ListRoot);
    let head = c.lists[0].clone();
    assert!(head.is_root && head.entry.is_none());
    assert_eq!((head.folders, head.tracks), (2, 1));
    let names: Vec<_> = c.lists[1..]
        .iter()
        .map(|l| l.entry.clone().unwrap())
        .map(|e| (e.kind, e.index, e.name))
        .collect();
    assert_eq!(
        names,
        [
            (DiscEntryKind::Folder, 1, "Morning Drive".to_string()),
            (DiscEntryKind::Folder, 2, "Evening Drive".to_string()),
            (DiscEntryKind::Track, 1, "untitled memo.wma".to_string()),
        ]
    );

    c.lists.clear();
    c.ok(DiscCommand::ListFolder {
        list: head.id,
        folder: 2,
    });
    let evening = c.lists[0].clone();
    assert_eq!((evening.folders, evening.tracks), (1, 2));
    let choose = DiscCommand::PlayTrack {
        list: evening.id,
        track: 2,
    };
    c.ok(choose);
    assert_eq!(c.state.playback, DiscPlayback::Playing);
    assert_eq!(c.track(), (Some(evening.folder), 2));
    assert_eq!(c.names.folder.as_deref(), Some("Evening Drive"));
    assert_eq!(
        c.refused(DiscCommand::ListFolder {
            list: head.id,
            folder: 1
        }),
        AckStatus::InvalidValue,
        "only the latest listing counts"
    );
    c.ok(choose);

    c.ok(DiscCommand::Next);
    assert_eq!(c.track(), (Some(3), 1));
    assert_eq!(c.refused(choose), AckStatus::InvalidValue);
}

#[test]
fn repeat_and_shuffle_decide_what_comes_next() {
    let mut c = Client::with(DiscKind::Data);
    c.ok(DiscCommand::Play);
    assert_eq!(c.track(), (Some(0), 1));
    assert_eq!(c.names, DiscNames::default(), "a file without tags");
    c.ok(DiscCommand::SetRepeat(DiscRepeat::Track));
    c.wait(26_000);
    assert_eq!(c.track(), (Some(0), 1));
    c.ok(DiscCommand::Next);
    assert_eq!(c.track(), (Some(1), 1), "the driver's choice wins");
    c.ok(DiscCommand::SetRepeat(DiscRepeat::Folder));
    for _ in 0..3 {
        c.ok(DiscCommand::Next);
    }
    assert_eq!(c.track(), (Some(1), 1));

    c.ok(DiscCommand::SetShuffle(DiscShuffle::Folder));
    for _ in 0..10 {
        let before = c.track();
        c.ok(DiscCommand::Next);
        assert_ne!(c.track(), before);
        assert_eq!(c.state.folder, Some(1));
    }
    c.ok(DiscCommand::SetShuffle(DiscShuffle::Disc));
    let mut folders = std::collections::BTreeSet::new();
    for _ in 0..30 {
        c.ok(DiscCommand::Next);
        folders.insert(c.state.folder);
    }
    assert_eq!(folders.len(), DATA.len());
}

#[test]
fn search_runs_until_play() {
    let mut c = Client::with(DiscKind::Audio);
    c.ok(DiscCommand::Play);
    c.ok(DiscCommand::FastForward);
    c.wait(5_000);
    assert_eq!(c.state.playback, DiscPlayback::FastForward);
    assert!(c.state.elapsed_s >= 50);
    assert_eq!(c.refused(DiscCommand::Next), AckStatus::BlockedByInterlock);
    c.ok(DiscCommand::Rewind);
    c.wait(10_000);
    assert_eq!(c.state.playback, DiscPlayback::Playing, "at the start");
    assert!(c.state.elapsed_s < 10);
}

#[test]
fn eject_fault_and_ignition() {
    let mut c = Client::with(DiscKind::Audio);
    c.ok(DiscCommand::Play);
    c.wait_powered(100, false);
    assert_eq!(c.state, DiscState::default(), "no answer without ignition");
    assert_eq!(c.names, DiscNames::default());
    c.wait(500);
    assert_eq!(c.state.drive, DiscDrive::NoAnswer);
    c.wait(WAKE_MS);
    assert_eq!(c.state.drive, DiscDrive::Ready);
    assert_eq!(c.state.playback, DiscPlayback::Stopped);

    c.ok(DiscCommand::Eject);
    assert_eq!(c.state.drive, DiscDrive::Ejecting);
    assert_eq!(c.names, DiscNames::default());
    c.wait(EJECT_MS);
    assert_eq!(c.state.drive, DiscDrive::Empty);

    c.drive.inject(SimDisc::Fault(DiscFault::TooHot), c.now_ms);
    c.wait(100);
    assert_eq!(c.state.drive, DiscDrive::Fault);
    assert_eq!(c.state.fault, DiscFault::TooHot);
    c.ok(DiscCommand::Eject);
    assert_eq!(c.state.fault, DiscFault::None);
}
