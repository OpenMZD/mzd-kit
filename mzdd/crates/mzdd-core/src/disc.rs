// SPDX-License-Identifier: GPL-3.0-or-later
//! The car's built-in CD drive (`docs/PROTOCOL_V1.md` §6.16): what a board HAL exchanges with it, and
//! [`DiscController`], which keeps its state for Guests.
//!
//! Nothing else needs the drive, so it must not get in the way of anything. It has its turn at the end
//! of [`tick`](crate::engine::MzdCoreEngine::tick) with one request at a time, gets none while the
//! ignition is off, and is left alone after a few tries if it does not answer.

use mzd_protocol::{
    AckStatus, DiscCommand, DiscDrive, DiscEntry, DiscEntryKind, DiscFault, DiscKind, DiscList,
    DiscNames, DiscPlayback, DiscRepeat, DiscShuffle, DiscState, HalEvent, SimDisc,
};
use std::collections::VecDeque;

/// Shortest time between two requests. The bus queue is shared with camera and power commands and
/// drops what does not fit, so not even a Guest that floods the drive may fill it.
const REQUEST_GAP_MS: u64 = 50;
/// Commands that wait for their turn.
const MAX_WAITING: usize = 8;
/// How often the drive is asked for its state after the ignition came on, once a second.
const STATUS_TRIES: u8 = 10;
const STATUS_RETRY_MS: u64 = 1_000;
const ANSWER_MS: u64 = 2_000;
/// How often a Guest's request for a listing is repeated.
const LIST_TRIES: u8 = 3;
/// How often the drive is asked for the number of tracks, per disc and folder.
const TOTALS_TRIES: u8 = 5;
/// The drive usually announces the names of a new track itself; otherwise they are asked for then.
const NAMES_DELAY_MS: u64 = 1_000;
/// The first answer can still belong to the track before.
const NAME_ROUNDS: u8 = 2;
/// The drive announces the names of a disc once, and it may have told the system that ran before.
/// Without an announcement it is asked for all of them this often per disc, so long apart, until one
/// arrives.
const UNANNOUNCED_TRIES: u8 = 3;
const UNANNOUNCED_RETRY_MS: u64 = 5_000;
/// Lines about names in the flight recorder, per disc. It also keeps what the camera did.
const MAX_NOTES: u8 = 8;
/// A change of folder this soon after `PlayTrack` leads to the listed folder.
const JUMP_MS: u64 = 10_000;

/// Decoded message from the drive ([`HwBusEvent::Disc`](crate::bus::HwBusEvent::Disc)).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DiscReport {
    Status(DiscStatus),
    /// Playing track (`0` = none) and how long it has played.
    Time {
        track: u16,
        elapsed_s: u32,
    },
    /// Which names the drive has for the playing track, in the order of [`DiscNameKind::ALL`].
    NamesAvailable([bool; 4]),
    /// Answer to [`DiscRequest::QueryName`]; `None` = empty or not readable.
    Name(DiscNameKind, Option<String>),
    /// Answer to [`DiscRequest::OpenFolder`].
    Folder(DiscFolder),
    /// One answer to [`DiscRequest::ListFolders`] or [`DiscRequest::ListTracks`].
    Entry(DiscEntry),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DiscStatus {
    /// `Ready` with [`DiscKind::Unknown`] and `Stopped` means that the drive is idle and has not said
    /// whether there is a disc in it.
    pub drive: DiscDrive,
    pub fault: DiscFault,
    pub kind: DiscKind,
    /// `None` = as before; the drive only said that it went on to another track or folder.
    pub playback: Option<DiscPlayback>,
    pub repeat: DiscRepeat,
    pub shuffle: DiscShuffle,
    /// The drive went on to another folder since its last status.
    pub folder_changed: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DiscFolder {
    pub number: u16,
    pub folders: u16,
    pub tracks: u16,
    pub is_root: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DiscNameKind {
    Track,
    Artist,
    Folder,
    Disc,
}

impl DiscNameKind {
    pub const ALL: [Self; 4] = [Self::Track, Self::Artist, Self::Folder, Self::Disc];
}

/// A folder as seen from the one opened last.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DiscPlace {
    Root,
    Parent,
    Playing,
    /// Folder with this index inside the one opened last.
    Inside(u16),
}

/// Request to the drive ([`HwBusCommand::Disc`](crate::bus::HwBusCommand::Disc)).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DiscRequest {
    QueryStatus,
    Play,
    Pause,
    Next,
    Previous,
    FastForward,
    Rewind,
    Eject,
    SetRepeat(DiscRepeat),
    SetShuffle(DiscShuffle),
    /// Play the track with this number in the folder opened last.
    PlayTrack(u16),
    OpenFolder(DiscPlace),
    /// Names of these folders inside the one opened last.
    ListFolders {
        from: u16,
        to: u16,
    },
    /// Names of these files inside the folder opened last.
    ListTracks {
        from: u16,
        to: u16,
    },
    QueryName(DiscNameKind),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FolderQuestion {
    /// How many tracks the playing folder has, for [`DiscState`].
    Totals,
    /// The folder that a Guest wants to see.
    Open(DiscPlace),
    /// Its folders and then its files, beginning with this index.
    Folders(u16),
    Tracks(u16),
}

#[derive(Debug, Clone, Copy)]
struct Asking {
    question: FolderQuestion,
    tries_left: u8,
    /// When to ask, to ask again, or to give up.
    due_ms: u64,
}

/// The drive as Guests see it, and what is still to be asked.
///
/// The drive has one "folder opened last", which asking for the playing folder changes as well. So
/// there is only one question about folders at a time, and a listing that a Guest uses is left alone.
#[derive(Debug, Default)]
pub struct DiscController {
    powered: bool,
    status_tries: u8,
    status_due_ms: u64,
    next_request_ms: u64,
    last_list_id: u8,
    /// What Guests have been told, and listings that they have not been told yet.
    sent: (DiscState, DiscNames),
    listed: Vec<HalEvent>,
    /// For the flight recorder, because only a car can show what its drive says about names.
    notes: Vec<String>,

    // Everything below belongs to the disc; see `forget_disc`.
    state: DiscState,
    names: DiscNames,
    waiting: VecDeque<DiscRequest>,
    list: Option<DiscList>,
    wanted: Option<DiscPlace>,
    asking: Option<Asking>,
    totals_tries: u8,
    totals_due_ms: u64,
    jump_until_ms: Option<u64>,
    /// `None` = the drive has not said anything about this disc.
    names_available: Option<[bool; 4]>,
    unannounced_tries: u8,
    names_due_ms: Option<u64>,
    name_rounds: u8,
    names_to_ask: [bool; 4],
    name_asked: Option<(DiscNameKind, u64)>,
    noted: u8,
}

mod listing;

impl DiscController {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn state(&self) -> DiscState {
        self.state
    }

    /// What a new Guest is told.
    pub fn events(&self) -> [HalEvent; 2] {
        let (state, names) = self.sent.clone();
        [HalEvent::Disc(state), HalEvent::DiscNames(names)]
    }

    /// There is nothing to play and nothing on its way. With the ignition off that is not known.
    pub fn is_gone(&self, now_ms: u64) -> bool {
        match self.state.drive {
            DiscDrive::Ready | DiscDrive::Loading => false,
            DiscDrive::Ejecting | DiscDrive::Fault => true,
            DiscDrive::NoAnswer | DiscDrive::Empty => {
                self.powered && self.status_tries == 0 && now_ms >= self.status_due_ms
            }
        }
    }

    pub fn command(
        &mut self,
        cmd: DiscCommand,
        now_ms: u64,
    ) -> Result<(), (AckStatus, &'static str)> {
        cmd.check(&self.state, self.list.as_ref())?;
        let request = match cmd {
            DiscCommand::ListPlaying => return self.request_listing(DiscPlace::Playing),
            DiscCommand::ListRoot => return self.request_listing(DiscPlace::Root),
            DiscCommand::ListParent { .. } => return self.request_listing(DiscPlace::Parent),
            DiscCommand::ListFolder { folder, .. } => {
                return self.request_listing(DiscPlace::Inside(folder))
            }
            DiscCommand::Play => DiscRequest::Play,
            DiscCommand::Pause => DiscRequest::Pause,
            DiscCommand::Next => DiscRequest::Next,
            DiscCommand::Previous => DiscRequest::Previous,
            DiscCommand::FastForward => DiscRequest::FastForward,
            DiscCommand::Rewind => DiscRequest::Rewind,
            DiscCommand::Eject => DiscRequest::Eject,
            DiscCommand::SetRepeat(mode) => DiscRequest::SetRepeat(mode),
            DiscCommand::SetShuffle(mode) => DiscRequest::SetShuffle(mode),
            DiscCommand::PlayTrack { track, .. } => DiscRequest::PlayTrack(track),
        };
        if self.waiting.len() >= MAX_WAITING {
            return Err((
                AckStatus::BlockedByInterlock,
                "too many requests to the CD drive",
            ));
        }
        if matches!(request, DiscRequest::PlayTrack(_)) {
            let elsewhere = |l: &DiscList| self.state.folder != Some(l.folder);
            let jumps = self.list.as_ref().is_some_and(elsewhere);
            self.jump_until_ms = jumps.then_some(now_ms + JUMP_MS);
        }
        self.waiting.push_back(request);
        Ok(())
    }

    pub fn on_report(&mut self, report: &DiscReport, now_ms: u64) {
        if !self.powered {
            return;
        }
        match report {
            DiscReport::Status(status) => self.on_status(status, now_ms),
            DiscReport::Time { track, elapsed_s } => self.on_time(*track, *elapsed_s, now_ms),
            DiscReport::NamesAvailable(available) => {
                if self.names_available != Some(*available) {
                    self.names_available = Some(*available);
                    self.name_rounds = NAME_ROUNDS;
                    self.note(format!("names announced: {available:?}"));
                }
                self.names_due_ms = Some(now_ms);
            }
            DiscReport::Name(kind, name) => {
                if self.name_asked.map(|(asked, _)| asked) == Some(*kind) {
                    self.name_asked = None;
                    self.on_name(*kind, name.clone());
                }
            }
            DiscReport::Folder(folder) => self.on_folder(folder, now_ms),
            DiscReport::Entry(entry) => self.on_entry(entry, now_ms),
        }
    }

    /// Make the drive appear to report this (`CmdSimInject`).
    pub fn inject(&mut self, sim: SimDisc, now_ms: u64) {
        let (drive, fault, kind) = match sim {
            SimDisc::Insert(kind) => (DiscDrive::Ready, DiscFault::None, kind),
            SimDisc::Eject => (DiscDrive::Empty, DiscFault::None, DiscKind::Unknown),
            SimDisc::Fault(fault) => (DiscDrive::Fault, fault, DiscKind::Unknown),
        };
        self.on_report(
            &DiscReport::Status(DiscStatus {
                drive,
                fault,
                kind,
                playback: Some(DiscPlayback::Stopped),
                repeat: DiscRepeat::Off,
                shuffle: DiscShuffle::Off,
                folder_changed: false,
            }),
            now_ms,
        );
    }

    /// What the flight recorder has to know since the last call.
    pub fn take_notes(&mut self) -> Vec<String> {
        std::mem::take(&mut self.notes)
    }

    /// The drive's turn: what Guests have to be told, and at most one request.
    pub fn tick(&mut self, now_ms: u64, powered: bool) -> (Vec<HalEvent>, Option<DiscRequest>) {
        if powered != self.powered {
            self.forget_disc();
            self.powered = powered;
            self.status_tries = if powered { STATUS_TRIES } else { 0 };
            self.status_due_ms = now_ms + STATUS_RETRY_MS;
        }
        let mut request = None;
        if powered && now_ms >= self.next_request_ms {
            request = self.next_request(now_ms);
            if request.is_some() {
                self.next_request_ms = now_ms + REQUEST_GAP_MS;
            }
        }
        let mut events = Vec::new();
        if self.state != self.sent.0 {
            self.sent.0 = self.state;
            events.push(HalEvent::Disc(self.state));
        }
        if self.names != self.sent.1 {
            self.sent.1 = self.names.clone();
            events.push(HalEvent::DiscNames(self.names.clone()));
        }
        events.append(&mut self.listed);
        (events, request)
    }

    fn next_request(&mut self, now_ms: u64) -> Option<DiscRequest> {
        if let Some(request) = self.waiting.pop_front() {
            return Some(request);
        }
        if self.status_tries > 0 && now_ms >= self.status_due_ms {
            self.status_tries -= 1;
            self.status_due_ms = now_ms + STATUS_RETRY_MS;
            return Some(DiscRequest::QueryStatus);
        }
        if self.state.drive != DiscDrive::Ready {
            return None;
        }
        self.next_folder_request(now_ms)
            .or_else(|| self.next_name_request(now_ms))
    }

    fn on_status(&mut self, status: &DiscStatus, now_ms: u64) {
        let undecided = status.drive == DiscDrive::Ready
            && status.kind == DiscKind::Unknown
            && status.playback == Some(DiscPlayback::Stopped);
        let drive = match self.state.drive {
            // A disc that goes away is reported as ejected.
            known @ (DiscDrive::Loading | DiscDrive::Ready) if undecided => known,
            _ if undecided => DiscDrive::Empty,
            _ => status.drive,
        };
        if !undecided {
            self.status_tries = 0;
            self.status_due_ms = 0;
        }
        if drive != self.state.drive {
            let announced = (self.names_available, self.names_due_ms);
            self.forget_disc();
            self.state.drive = drive;
            if drive == DiscDrive::Ready {
                self.totals_tries = TOTALS_TRIES;
                self.unannounced_tries = UNANNOUNCED_TRIES;
                self.name_rounds = NAME_ROUNDS;
                (self.names_available, self.names_due_ms) = announced;
            }
        }
        self.state.fault = match drive {
            DiscDrive::Fault => status.fault,
            _ => DiscFault::None,
        };
        if drive != DiscDrive::Ready {
            return;
        }
        if status.kind != DiscKind::Unknown {
            self.state.kind = status.kind;
        }
        self.state.playback = match (status.playback, self.state.playback) {
            (Some(playback), _) => playback,
            (None, DiscPlayback::Stopped) => DiscPlayback::Playing,
            (None, before) => before,
        };
        self.state.repeat = status.repeat;
        self.state.shuffle = status.shuffle;
        if status.folder_changed {
            self.on_folder_change(now_ms);
        }
    }

    fn on_time(&mut self, track: u16, elapsed_s: u32, now_ms: u64) {
        if self.state.drive != DiscDrive::Ready {
            return;
        }
        if track != self.state.track {
            self.state.track = track;
            self.on_new_track(now_ms);
        }
        if self.state.tracks != 0 && track > self.state.tracks {
            // It must have gone on to another folder.
            self.forget_folder();
        }
        self.state.elapsed_s = elapsed_s;
    }

    fn on_folder_change(&mut self, now_ms: u64) {
        let jumped = self.jump_until_ms.take().is_some_and(|t| now_ms < t);
        match &self.list {
            Some(list) if jumped => {
                self.state.folder = Some(list.folder);
                self.state.tracks = list.tracks;
                self.names.folder = None;
            }
            _ => {
                self.forget_folder();
                self.totals_tries = TOTALS_TRIES;
                self.totals_due_ms = now_ms;
            }
        }
        self.on_new_track(now_ms);
    }

    fn on_new_track(&mut self, now_ms: u64) {
        self.names.track = None;
        self.names.artist = None;
        self.name_asked = None;
        self.names_to_ask = [false; 4];
        self.name_rounds = NAME_ROUNDS;
        self.names_due_ms = Some(now_ms + NAMES_DELAY_MS);
    }

    /// The playing folder is not known any more, and neither is a listing: the drive has to be asked.
    fn forget_folder(&mut self) {
        self.state.tracks = 0;
        self.state.folder = None;
        self.names.folder = None;
        self.close_listing();
    }

    fn forget_disc(&mut self) {
        *self = Self {
            powered: self.powered,
            status_tries: self.status_tries,
            status_due_ms: self.status_due_ms,
            next_request_ms: self.next_request_ms,
            last_list_id: self.last_list_id,
            sent: std::mem::take(&mut self.sent),
            notes: std::mem::take(&mut self.notes),
            ..Self::default()
        };
    }

    fn next_name_request(&mut self, now_ms: u64) -> Option<DiscRequest> {
        if self.name_asked.is_some_and(|(_, until)| now_ms < until) {
            return None;
        }
        self.name_asked = None;
        if self.names_due_ms.is_some_and(|t| now_ms >= t) {
            self.names_due_ms = None;
            if self.name_rounds > 0 {
                self.name_rounds -= 1;
                self.names_to_ask = match self.names_available {
                    Some(available) => available,
                    None => self.unannounced_names(now_ms),
                };
            }
        }
        for (i, kind) in DiscNameKind::ALL.into_iter().enumerate() {
            let asked_for = std::mem::take(&mut self.names_to_ask[i]);
            // Those of the folder and the disc stay the same from track to track.
            let known = matches!(kind, DiscNameKind::Folder | DiscNameKind::Disc)
                && self.name_mut(kind).is_some();
            if asked_for && !known {
                self.name_asked = Some((kind, now_ms + ANSWER_MS));
                return Some(DiscRequest::QueryName(kind));
            }
        }
        None
    }

    fn unannounced_names(&mut self, now_ms: u64) -> [bool; 4] {
        if self.unannounced_tries == 0 {
            return [false; 4];
        }
        self.unannounced_tries -= 1;
        self.names_due_ms = Some(now_ms + UNANNOUNCED_RETRY_MS);
        self.note("no names announced, asking".to_string());
        // An audio CD has no folders.
        [true, true, self.state.kind == DiscKind::Data, true]
    }

    fn on_name(&mut self, kind: DiscNameKind, name: Option<String>) {
        let letters = name.as_ref().map_or(0, |n| n.chars().count());
        self.note(format!("{kind:?} name: {letters} letters"));
        if name.is_some() && self.names_available.is_none() {
            // It has names after all: go on with the next track, but not with this one.
            self.unannounced_tries = UNANNOUNCED_TRIES;
            self.names_due_ms = None;
        }
        *self.name_mut(kind) = name;
    }

    fn note(&mut self, line: String) {
        if self.noted < MAX_NOTES {
            self.noted += 1;
            self.notes.push(line);
        }
    }

    fn name_mut(&mut self, kind: DiscNameKind) -> &mut Option<String> {
        match kind {
            DiscNameKind::Track => &mut self.names.track,
            DiscNameKind::Artist => &mut self.names.artist,
            DiscNameKind::Folder => &mut self.names.folder,
            DiscNameKind::Disc => &mut self.names.disc,
        }
    }
}

#[cfg(test)]
mod tests;
