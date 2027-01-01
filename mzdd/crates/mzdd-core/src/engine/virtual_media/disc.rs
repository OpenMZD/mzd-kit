// SPDX-License-Identifier: GPL-3.0-or-later
//! The simulator's CD drive: two discs with invented names behind `EvtDisc*` and `CmdDisc`
//! (`docs/PROTOCOL_V1.md` §6.16).
//!
//! Like the real one it needs a moment for everything: a disc is not ready at once, and the number
//! of tracks, the names and the folder listings arrive after the event that they belong to.

use mzd_protocol::{
    AckStatus, DiscCommand, DiscDrive, DiscEntry, DiscEntryKind, DiscKind, DiscList, DiscNames,
    DiscPlayback, DiscRepeat, DiscShuffle, DiscState, HalEvent, SimDisc,
};

const LOAD_MS: u64 = 2_000;
const EJECT_MS: u64 = 1_500;
const WAKE_MS: u64 = 1_000;
const ANSWER_MS: u64 = 300;
/// Seconds of the track that pass in one second of fast forward or rewind.
const SEARCH_SPEED: u32 = 10;
/// `Previous` goes back to the start of a track that has played this long.
const RESTART_AFTER_S: u32 = 3;

struct Track {
    file: &'static str,
    title: Option<&'static str>,
    artist: Option<&'static str>,
    seconds: u32,
}

const fn track(
    file: &'static str,
    title: &'static str,
    artist: &'static str,
    seconds: u32,
) -> Track {
    Track {
        file,
        title: Some(title),
        artist: Some(artist),
        seconds,
    }
}

/// A folder; its number is its place in the disc's list, and the first one is the top folder.
struct Folder {
    name: Option<&'static str>,
    parent: u16,
    tracks: &'static [Track],
}

const AUDIO_TITLE: &str = "Sample Disc One";
const AUDIO: &[Folder] = &[Folder {
    name: None,
    parent: 0,
    tracks: &[
        track("", "Test Tone Tango", "The Placeholders", 187),
        track("", "Interlude in Mono", "The Placeholders", 20),
        track("", "Left Channel Blues", "The Placeholders", 214),
        track("", "Right Channel Rag", "The Placeholders", 201),
        track("", "Seventy-Five Frames", "The Placeholders", 243),
        track("", "Hidden Silence", "The Placeholders", 35),
    ],
}];

const DATA: &[Folder] = &[
    Folder {
        name: None,
        parent: 0,
        // A file without tags.
        tracks: &[Track {
            file: "untitled memo.wma",
            title: None,
            artist: None,
            seconds: 25,
        }],
    },
    Folder {
        name: Some("Morning Drive"),
        parent: 0,
        tracks: &[
            track("01 cold start.mp3", "Cold Start", "Example Quartet", 172),
            track("02 first gear.mp3", "First Gear", "Example Quartet", 208),
            track("03 on-ramp.mp3", "On-Ramp", "Example Quartet", 30),
        ],
    },
    Folder {
        name: Some("Evening Drive"),
        parent: 0,
        tracks: &[
            track("a dimmed dials.m4a", "Dimmed Dials", "Lorem & Ipsum", 226),
            track("b long shadow.m4a", "Long Shadow", "Lorem & Ipsum", 195),
        ],
    },
    Folder {
        name: Some("Live Takes"),
        parent: 2,
        tracks: &[
            track("take 1.mp3", "Parking Lot (Take 1)", "Lorem & Ipsum", 40),
            track("take 2.mp3", "Parking Lot (Take 2)", "Lorem & Ipsum", 41),
        ],
    },
];

const NO_NAMES: &DiscNames = &DiscNames {
    disc: None,
    folder: None,
    track: None,
    artist: None,
};

pub(crate) struct SimDiscDrive {
    /// When the drive answers after the ignition came on; `None` = ignition off.
    awake_at_ms: Option<u64>,
    /// End of loading or ejecting.
    busy_until_ms: Option<u64>,
    folders: &'static [Folder],
    /// Number of the playing folder; `state.folder` once the drive has reported it.
    folder: u16,
    state: DiscState,
    names: DiscNames,
    next_second_ms: u64,
    details_at_ms: Option<u64>,
    listing_at_ms: Option<(u64, u16)>,
    list: Option<DiscList>,
    last_list_id: u8,
    random: u32,
    sent: (DiscState, DiscNames),
}

impl SimDiscDrive {
    pub(crate) fn new() -> Self {
        let state = DiscState {
            drive: DiscDrive::Empty,
            ..DiscState::default()
        };
        Self {
            awake_at_ms: Some(0),
            busy_until_ms: None,
            folders: &[],
            folder: 0,
            state,
            names: DiscNames::default(),
            next_second_ms: 0,
            details_at_ms: None,
            listing_at_ms: None,
            list: None,
            last_list_id: 0,
            random: 1,
            sent: (state, DiscNames::default()),
        }
    }

    /// The state that clients know.
    pub(crate) fn state(&self) -> DiscState {
        self.sent.0
    }

    /// What a new client is told.
    pub(crate) fn events(&self) -> [HalEvent; 2] {
        let (state, names) = self.sent.clone();
        [HalEvent::Disc(state), HalEvent::DiscNames(names)]
    }

    pub(crate) fn inject(&mut self, sim: SimDisc, now_ms: u64) {
        match sim {
            SimDisc::Insert(kind) => {
                self.folders = if kind == DiscKind::Data { DATA } else { AUDIO };
                self.change_drive(DiscDrive::Loading);
                self.busy_until_ms = Some(now_ms + LOAD_MS);
            }
            SimDisc::Eject => {
                if self.state.drive != DiscDrive::Empty {
                    self.eject(now_ms);
                }
            }
            SimDisc::Fault(fault) => {
                self.folders = &[];
                self.change_drive(DiscDrive::Fault);
                self.state.fault = fault;
            }
        }
    }

    pub(crate) fn command(
        &mut self,
        cmd: DiscCommand,
        now_ms: u64,
    ) -> Result<(), (AckStatus, &'static str)> {
        cmd.check(&self.state(), self.list.as_ref())?;
        let listed = self.list.as_ref().map_or(0, |l| l.folder);
        match cmd {
            DiscCommand::Play => self.run(DiscPlayback::Playing, now_ms),
            DiscCommand::FastForward => self.run(DiscPlayback::FastForward, now_ms),
            DiscCommand::Rewind => self.run(DiscPlayback::Rewind, now_ms),
            DiscCommand::Pause => {
                if self.state.track != 0 {
                    self.state.playback = DiscPlayback::Paused;
                }
            }
            DiscCommand::Next => self.advance(false, now_ms),
            DiscCommand::Previous => {
                if self.state.elapsed_s >= RESTART_AFTER_S || self.state.track == 0 {
                    self.state.elapsed_s = 0;
                } else {
                    let to = self.before();
                    self.move_on(to, now_ms);
                }
            }
            DiscCommand::Eject => self.eject(now_ms),
            DiscCommand::SetRepeat(mode) => self.state.repeat = mode,
            DiscCommand::SetShuffle(mode) => self.state.shuffle = mode,
            DiscCommand::PlayTrack { track, .. } => {
                if track <= self.tracks_in(listed) {
                    self.go_to((listed, track), now_ms);
                    self.run(DiscPlayback::Playing, now_ms);
                }
            }
            DiscCommand::ListPlaying => self.request_listing(self.folder, now_ms),
            DiscCommand::ListRoot => self.request_listing(0, now_ms),
            DiscCommand::ListParent { .. } => {
                self.request_listing(self.folders[usize::from(listed)].parent, now_ms);
            }
            DiscCommand::ListFolder { folder, .. } => {
                let number = self.folders_in(listed)[usize::from(folder) - 1];
                self.request_listing(number, now_ms);
            }
        }
        Ok(())
    }

    /// Let the time pass until `now_ms` and return what clients have to be told.
    pub(crate) fn tick(&mut self, now_ms: u64, powered: bool) -> Vec<HalEvent> {
        match self.awake_at_ms {
            None if powered => self.awake_at_ms = Some(now_ms + WAKE_MS),
            Some(_) if !powered => {
                self.awake_at_ms = None;
                self.state.playback = DiscPlayback::Stopped;
                self.forget_listing();
            }
            _ => {}
        }
        if self.busy_until_ms.is_some_and(|t| now_ms >= t) {
            self.busy_until_ms = None;
            if self.state.drive == DiscDrive::Loading {
                self.change_drive(DiscDrive::Ready);
                self.state.kind = if self.folders.len() > 1 {
                    DiscKind::Data
                } else {
                    DiscKind::Audio
                };
            } else {
                self.folders = &[];
                self.change_drive(DiscDrive::Empty);
            }
        }
        while self.is_running() && now_ms >= self.next_second_ms {
            self.next_second_ms += 1_000;
            self.play_a_second(now_ms);
        }
        if self.details_at_ms.is_some_and(|t| now_ms >= t) {
            self.details_at_ms = None;
            self.report_details();
        }

        let mut out = Vec::new();
        let answers = self.awake_at_ms.is_some_and(|t| now_ms >= t);
        let (state, names) = if answers {
            (self.state, &self.names)
        } else {
            (DiscState::default(), NO_NAMES)
        };
        if state != self.sent.0 {
            self.sent.0 = state;
            out.push(HalEvent::Disc(state));
        }
        if names != &self.sent.1 {
            self.sent.1 = names.clone();
            out.push(HalEvent::DiscNames(self.sent.1.clone()));
        }
        if let Some((_, folder)) = self.listing_at_ms.filter(|(t, _)| now_ms >= *t) {
            self.listing_at_ms = None;
            self.answer_listing(folder, &mut out);
        }
        out
    }

    /// Enter a drive state in which nothing is known about the disc.
    fn change_drive(&mut self, drive: DiscDrive) {
        self.state = DiscState {
            drive,
            ..DiscState::default()
        };
        self.names = DiscNames::default();
        self.folder = 0;
        self.busy_until_ms = None;
        self.details_at_ms = None;
        self.forget_listing();
    }

    fn eject(&mut self, now_ms: u64) {
        self.change_drive(DiscDrive::Ejecting);
        self.busy_until_ms = Some(now_ms + EJECT_MS);
    }

    fn is_running(&self) -> bool {
        !matches!(
            self.state.playback,
            DiscPlayback::Stopped | DiscPlayback::Paused
        )
    }

    fn run(&mut self, playback: DiscPlayback, now_ms: u64) {
        if self.state.track == 0 {
            self.go_to((0, 1), now_ms);
        }
        if !self.is_running() {
            self.next_second_ms = now_ms + 1_000;
        }
        self.state.playback = playback;
    }

    fn play_a_second(&mut self, now_ms: u64) {
        let elapsed = self.state.elapsed_s;
        self.state.elapsed_s = match self.state.playback {
            DiscPlayback::FastForward => elapsed + SEARCH_SPEED,
            DiscPlayback::Rewind if elapsed <= SEARCH_SPEED => {
                self.state.playback = DiscPlayback::Playing;
                0
            }
            DiscPlayback::Rewind => elapsed - SEARCH_SPEED,
            _ => elapsed + 1,
        };
        let tracks = self.folders[usize::from(self.folder)].tracks;
        if self.state.elapsed_s >= tracks[usize::from(self.state.track) - 1].seconds {
            self.advance(true, now_ms);
        }
    }

    fn advance(&mut self, by_itself: bool, now_ms: u64) {
        let to = if by_itself && self.state.repeat == DiscRepeat::Track {
            (self.folder, self.state.track)
        } else if self.state.shuffle != DiscShuffle::Off {
            self.any_other()
        } else {
            self.after()
        };
        self.move_on(to, now_ms);
    }

    /// Go to a track that the Guest did not choose: a listing of another folder is lost.
    fn move_on(&mut self, to: (u16, u16), now_ms: u64) {
        if to.0 != self.folder {
            self.list = None;
        }
        self.go_to(to, now_ms);
    }

    fn go_to(&mut self, (folder, track): (u16, u16), now_ms: u64) {
        self.state.elapsed_s = 0;
        if folder != self.folder {
            self.folder = folder;
            self.state.tracks = 0;
            self.state.folder = None;
            self.names.folder = None;
        } else if track == self.state.track {
            return;
        }
        self.state.track = track;
        self.names.track = None;
        self.names.artist = None;
        self.details_at_ms = Some(now_ms + ANSWER_MS);
    }

    fn report_details(&mut self) {
        let folder = &self.folders[usize::from(self.folder)];
        let track = &folder.tracks[usize::from(self.state.track) - 1];
        let owned = |name: Option<&str>| name.map(str::to_string);
        self.state.tracks = self.tracks_in(self.folder);
        if self.state.kind == DiscKind::Data {
            self.state.folder = Some(self.folder);
        } else {
            self.names.disc = owned(Some(AUDIO_TITLE));
        }
        self.names.folder = owned(folder.name);
        self.names.track = owned(track.title);
        self.names.artist = owned(track.artist);
    }

    fn tracks_in(&self, folder: u16) -> u16 {
        self.folders[usize::from(folder)].tracks.len() as u16
    }

    fn folders_in(&self, folder: u16) -> Vec<u16> {
        (1..self.folders.len() as u16)
            .filter(|&f| self.folders[usize::from(f)].parent == folder)
            .collect()
    }

    fn after(&self) -> (u16, u16) {
        if self.state.track < self.tracks_in(self.folder) {
            (self.folder, self.state.track + 1)
        } else if self.state.repeat == DiscRepeat::Folder {
            (self.folder, 1)
        } else {
            ((self.folder + 1) % self.folders.len() as u16, 1)
        }
    }

    fn before(&self) -> (u16, u16) {
        if self.state.track > 1 {
            return (self.folder, self.state.track - 1);
        }
        let folders = self.folders.len() as u16;
        let folder = (self.folder + folders - 1) % folders;
        (folder, self.tracks_in(folder))
    }

    fn any_other(&mut self) -> (u16, u16) {
        let here = (self.folder, self.state.track);
        let folders = if self.state.shuffle == DiscShuffle::Folder {
            self.folder..self.folder + 1
        } else {
            0..self.folders.len() as u16
        };
        let others: Vec<(u16, u16)> = folders
            .flat_map(|f| (1..=self.tracks_in(f)).map(move |t| (f, t)))
            .filter(|to| *to != here)
            .collect();
        self.random = self.random.wrapping_mul(1_103_515_245).wrapping_add(12_345);
        let pick = (self.random >> 16) as usize % others.len().max(1);
        others.get(pick).copied().unwrap_or(here)
    }

    fn forget_listing(&mut self) {
        self.list = None;
        self.listing_at_ms = None;
    }

    fn request_listing(&mut self, folder: u16, now_ms: u64) {
        self.forget_listing();
        self.listing_at_ms = Some((now_ms + ANSWER_MS, folder));
    }

    fn answer_listing(&mut self, number: u16, out: &mut Vec<HalEvent>) {
        let folder = &self.folders[usize::from(number)];
        let inside = self.folders_in(number);
        self.last_list_id = self.last_list_id.checked_add(1).unwrap_or(1);
        let head = DiscList {
            id: self.last_list_id,
            is_root: number == 0,
            folder: number,
            folders: inside.len() as u16,
            tracks: self.tracks_in(number),
            entry: None,
        };
        let names = |kind, names: Vec<&'static str>| {
            let entry = move |(i, name): (usize, &str)| DiscEntry {
                kind,
                index: i as u16 + 1,
                name: name.to_string(),
            };
            names.into_iter().enumerate().map(entry)
        };
        let inside = inside.iter().map(|&f| &self.folders[usize::from(f)]);
        let folders = names(
            DiscEntryKind::Folder,
            inside.filter_map(|f| f.name).collect(),
        );
        let tracks = names(
            DiscEntryKind::Track,
            folder.tracks.iter().map(|t| t.file).collect(),
        );
        out.push(HalEvent::DiscList(head.clone()));
        out.extend(folders.chain(tracks).map(|entry| {
            HalEvent::DiscList(DiscList {
                entry: Some(entry),
                ..head.clone()
            })
        }));
        self.list = Some(head);
    }
}

#[cfg(test)]
mod tests;
