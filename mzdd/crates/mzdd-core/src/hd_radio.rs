// SPDX-License-Identifier: GPL-3.0-or-later
//! HD Radio (`docs/PROTOCOL_V1.md` §6.17): what a board HAL exchanges with the tuner about it, and
//! [`HdRadioController`], which keeps its state for Guests.
//!
//! The tuner receives and decodes by itself. It has to be told whether to use HD Radio at all, and it
//! announces the texts of a station but only sends them when asked. Like the CD drive, this has its
//! turn at the end of [`tick`](crate::engine::MzdCoreEngine::tick) with one request at a time, and
//! nothing waits for it.

use mzd_protocol::{
    AckStatus, HalEvent, HdRadioCommand, HdRadioState, HdRadioStatus, RadioBand, VehicleRegion,
    HD_CHANNELS,
};
use std::collections::VecDeque;

/// Without digital sound for this long the reception counts as too weak. The stock system waits as
/// long, and gives the tuner the same time for an answer and for a rest after it.
const WEAK_MS: u64 = 10_000;
const ANSWER_MS: u64 = 6_000;
const REST_MS: u64 = 200;
/// After tuning, what the tuner said before is about another station. It counts again after this
/// long, because a tuner that found the same there has nothing new to say.
const TUNE_MS: u64 = 2_000;
/// The texts of a new song may be announced one after the other.
const ANNOUNCE_MS: u64 = 500;
/// Shortest time from one round of questions to the next, however often texts are announced.
const ROUND_MS: u64 = 3_000;
/// How often the tuner is asked for a text before the round goes on without it.
const TRIES: u8 = 2;
/// Lines in the flight recorder while the ignition is on. It also keeps what the camera did.
const MAX_NOTES: u8 = 60;

/// Decoded message from the tuner ([`HwBusEvent::HdRadio`](crate::bus::HwBusEvent::HdRadio)).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HdRadioReport {
    /// Whether HD Radio is switched on, and how the station is received; `None` = not in this message.
    Status {
        on: Option<bool>,
        reception: Option<HdReception>,
    },
    /// Which texts are new, in the order of [`HdText::ALL`].
    News([bool; 4]),
    /// Answer to [`HdRadioRequest::QueryText`]; `None` = empty or not readable.
    Text(HdText, Option<String>),
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct HdReception {
    /// The station is in HD.
    pub in_hd: bool,
    /// Its digital sound is playing.
    pub digital: bool,
    /// The tuner has given up on the chosen channel for now.
    pub lost: bool,
    /// The chosen channel, from `1` = HD1.
    pub channel: u8,
    /// Channels that the station has, from bit `0` = HD1.
    pub channels: u8,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HdText {
    Station,
    Title,
    Artist,
    Album,
}

impl HdText {
    pub const ALL: [Self; 4] = [Self::Station, Self::Title, Self::Artist, Self::Album];
}

/// Request to the tuner ([`HwBusCommand::HdRadio`](crate::bus::HwBusCommand::HdRadio)). The channel
/// goes with the station, in [`RadioDirectTune`](crate::bus::HwBusCommand::RadioDirectTune).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HdRadioRequest {
    SetOn(bool),
    QueryText(HdText),
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct Song {
    title: Option<String>,
    artist: Option<String>,
    album: Option<String>,
}

/// Asking for all texts, one after the other. Guests see the new song when all of it is there.
#[derive(Debug)]
struct Round {
    /// The first one is asked for now.
    texts: VecDeque<HdText>,
    tries: u8,
    /// When to ask, to ask again, or to go on without an answer.
    due_ms: u64,
    song: Song,
}

/// HD Radio as Guests see it, and what is still to be asked.
#[derive(Debug)]
pub struct HdRadioController {
    /// The setting.
    on: bool,
    /// The channel that was tuned, and where the tuner is: it may go to another one by itself.
    chosen: u8,
    channel: u8,
    powered: bool,
    /// Band that the tuner plays; `None` = something else is playing.
    playing: Option<RadioBand>,
    sent: HdRadioState,
    /// For the flight recorder, because only a car can show what its tuner says.
    notes: Vec<String>,
    noted: u8,

    // Everything below is over when the ignition goes off; see `forget_tuner`.
    /// The tuner has said something about HD Radio.
    reported_on: Option<bool>,
    reception: HdReception,
    /// Until then, or until the next report, `reception` is about something else.
    outdated_until_ms: Option<u64>,
    /// Until then the tuner has time to go to the chosen channel.
    chosen_until_ms: Option<u64>,
    was_digital: bool,
    waiting_since_ms: Option<u64>,
    station: Option<String>,
    song: Song,
    tell_setting: bool,
    round_due_ms: Option<u64>,
    next_round_ms: u64,
    round: Option<Round>,
}

impl HdRadioController {
    pub fn new(on: bool) -> Self {
        Self {
            on,
            chosen: 1,
            channel: 1,
            powered: false,
            playing: None,
            sent: HdRadioState {
                on,
                channel: 1,
                ..HdRadioState::default()
            },
            notes: Vec::new(),
            noted: 0,
            reported_on: None,
            reception: HdReception::default(),
            outdated_until_ms: None,
            chosen_until_ms: None,
            was_digital: false,
            waiting_since_ms: None,
            station: None,
            song: Song::default(),
            tell_setting: false,
            round_due_ms: None,
            next_round_ms: 0,
            round: None,
        }
    }

    pub fn is_on(&self) -> bool {
        self.on
    }

    /// The tuner is told as soon as it plays.
    pub fn set_on(&mut self, on: bool) {
        self.tell_setting |= on != self.on;
        self.on = on;
    }

    /// What Guests have been told.
    pub fn state(&self) -> &HdRadioState {
        &self.sent
    }

    /// Whether this can be done now. A setting counts at once, before Guests are told.
    pub fn check(
        &self,
        cmd: HdRadioCommand,
        region: VehicleRegion,
    ) -> Result<(), (AckStatus, &'static str)> {
        let state = HdRadioState {
            on: self.on,
            ..self.sent.clone()
        };
        cmd.check(&state, region)
    }

    /// The channel whose digital sound is playing.
    pub fn digital_channel(&self) -> Option<u8> {
        (self.sent.status == HdRadioStatus::Digital).then_some(self.sent.channel)
    }

    /// Another station was chosen, or another channel of the `same_station`.
    pub fn on_tuned(&mut self, same_station: bool, channel: u8, now_ms: u64) {
        self.chosen = channel;
        if same_station && channel == self.channel {
            return;
        }
        self.channel = channel;
        self.chosen_until_ms = Some(now_ms + WEAK_MS);
        self.waiting_since_ms = None;
        self.forget_song();
        if same_station {
            self.round_due_ms = Some(now_ms + TUNE_MS);
        } else {
            self.outdated_until_ms = Some(now_ms + TUNE_MS);
            self.station = None;
        }
    }

    pub fn on_report(&mut self, report: &HdRadioReport, now_ms: u64) {
        if !self.powered {
            return;
        }
        match report {
            HdRadioReport::Status { on, reception } => {
                self.reported_on = Some(on.or(self.reported_on).unwrap_or(true));
                if let Some(reception) = reception {
                    self.reception = *reception;
                    self.outdated_until_ms = None;
                }
            }
            HdRadioReport::News(texts) => {
                self.note(format!(
                    "announced station, title, artist, album: {texts:?}"
                ));
                self.round_due_ms.get_or_insert(now_ms + ANNOUNCE_MS);
            }
            HdRadioReport::Text(kind, text) => self.on_text(*kind, text.clone(), now_ms),
        }
    }

    /// Make the tuner appear to report this (`CmdSimInject`).
    pub fn inject(&mut self, state: HdRadioState, now_ms: u64) {
        use HdRadioStatus::{Acquiring, Digital, Off, Unknown, Weak};
        if !self.powered {
            return;
        }
        self.on_report(
            &HdRadioReport::Status {
                on: Some(state.status != Off),
                reception: Some(HdReception {
                    in_hd: matches!(state.status, Acquiring | Digital | Weak),
                    digital: state.status == Digital,
                    lost: state.status == Weak,
                    channel: state.channel,
                    channels: state.channels,
                }),
            },
            now_ms,
        );
        self.reported_on = (state.status != Unknown).then_some(state.status != Off);
        if HD_CHANNELS.contains(&state.channel) {
            self.channel = state.channel;
        }
        self.forget_song();
        // There is nobody to ask for the texts.
        self.was_digital = true;
        self.station = state.station;
        self.song = Song {
            title: state.title,
            artist: state.artist,
            album: state.album,
        };
    }

    /// What the flight recorder has to know since the last call.
    pub fn take_notes(&mut self) -> Vec<String> {
        std::mem::take(&mut self.notes)
    }

    /// The tuner's turn: what Guests have to be told, and at most one request. `playing` is the band
    /// that the amplifier plays from the tuner.
    pub fn tick(
        &mut self,
        now_ms: u64,
        powered: bool,
        playing: Option<RadioBand>,
    ) -> (Option<HalEvent>, Option<HdRadioRequest>) {
        if powered != self.powered {
            self.powered = powered;
            self.forget_tuner();
        }
        if playing != self.playing {
            self.playing = playing;
            self.forget_song();
            if playing.is_some() {
                // Nobody knows what the tuner did in the meantime, and it does not keep the setting.
                self.tell_setting = true;
                self.channel = self.chosen;
                self.outdated_until_ms = Some(now_ms + TUNE_MS);
                self.chosen_until_ms = Some(now_ms + WEAK_MS);
            }
        }
        for timer in [&mut self.outdated_until_ms, &mut self.chosen_until_ms] {
            if timer.is_some_and(|t| now_ms >= t) {
                *timer = None;
            }
        }
        self.follow_channel(now_ms);
        let request = self.next_request(now_ms);
        let state = self.next_state(now_ms);
        if state == self.sent {
            return (None, request);
        }
        let shown = |s: &HdRadioState| (s.status, s.on, s.channel, s.channels);
        if shown(&state) != shown(&self.sent) {
            self.note(format!(
                "{:?} on={} channel={} channels={:#04x}",
                state.status, state.on, state.channel, state.channels
            ));
        }
        self.sent = state.clone();
        (Some(HalEvent::HdRadio(state)), request)
    }

    /// The tuner may go to another channel by itself, for example if the station drops one.
    fn follow_channel(&mut self, now_ms: u64) {
        let channel = self.reception.channel;
        if self.chosen_until_ms.is_some()
            || !self.reception.in_hd
            || channel == self.channel
            || !HD_CHANNELS.contains(&channel)
        {
            return;
        }
        self.channel = channel;
        self.waiting_since_ms = None;
        self.forget_song();
        self.round_due_ms = Some(now_ms + ANNOUNCE_MS);
    }

    fn next_request(&mut self, now_ms: u64) -> Option<HdRadioRequest> {
        if !self.powered || self.playing.is_none() {
            return None;
        }
        if self.tell_setting {
            self.tell_setting = false;
            // It counts again when the tuner repeats it.
            self.reported_on = self.reported_on.map(|_| true);
            self.note(format!("sending on={}", self.on));
            return Some(HdRadioRequest::SetOn(self.on));
        }
        if !self.on || self.outdated_until_ms.is_some() || !self.reception.in_hd {
            return None;
        }
        if self.round.is_none()
            && now_ms >= self.next_round_ms
            && self.round_due_ms.is_some_and(|t| now_ms >= t)
        {
            self.round_due_ms = None;
            self.next_round_ms = now_ms + ROUND_MS;
            self.round = Some(Round {
                texts: HdText::ALL.into(),
                tries: 0,
                due_ms: now_ms,
                song: Song::default(),
            });
        }
        let round = self.round.as_mut()?;
        if now_ms < round.due_ms {
            return None;
        }
        let mut missed = None;
        if round.tries >= TRIES {
            missed = round.texts.pop_front();
            round.tries = 0;
        }
        let next = round.texts.front().copied();
        if next.is_some() {
            round.tries += 1;
            round.due_ms = now_ms + ANSWER_MS;
        }
        if let Some(text) = missed {
            self.note(format!("{text:?}: no answer"));
        }
        if next.is_none() {
            self.finish_round();
        }
        next.map(HdRadioRequest::QueryText)
    }

    fn on_text(&mut self, kind: HdText, text: Option<String>, now_ms: u64) {
        let Some(round) = self.round.as_mut() else {
            return;
        };
        let letters = text.as_deref().map_or(0, |t| t.chars().count());
        match kind {
            HdText::Station => self.station = text,
            HdText::Title => round.song.title = text,
            HdText::Artist => round.song.artist = text,
            HdText::Album => round.song.album = text,
        }
        if round.texts.front() == Some(&kind) {
            round.tries = 0;
            round.due_ms = now_ms + REST_MS;
        }
        round.texts.retain(|t| *t != kind);
        let is_last = round.texts.is_empty();
        self.note(format!("{kind:?}: {letters} letters"));
        if is_last {
            self.finish_round();
        }
    }

    fn finish_round(&mut self) {
        if let Some(round) = self.round.take() {
            self.song = round.song;
        }
    }

    fn next_state(&mut self, now_ms: u64) -> HdRadioState {
        let reception = match self.outdated_until_ms {
            Some(_) => HdReception::default(),
            None => self.reception,
        };
        let is_on = self.on && self.reported_on != Some(false);
        let digital = is_on && reception.digital && reception.channel == self.channel;
        // Who chose HD2 waits for it, whether the tuner has found the station's digital part or not.
        let waits = is_on && !digital && (reception.in_hd || self.channel > 1);
        if digital && !self.was_digital {
            self.round_due_ms.get_or_insert(now_ms + ANNOUNCE_MS);
        }
        self.was_digital = digital;
        if !waits || self.playing.is_none() {
            self.waiting_since_ms = None;
        }
        let too_long = waits
            && self.playing.is_some()
            && now_ms.saturating_sub(*self.waiting_since_ms.get_or_insert(now_ms)) >= WEAK_MS;
        let status = if self.reported_on.is_none() {
            HdRadioStatus::Unknown
        } else if !is_on {
            HdRadioStatus::Off
        } else if digital {
            HdRadioStatus::Digital
        } else if !waits {
            HdRadioStatus::Analog
        } else if too_long || reception.lost {
            HdRadioStatus::Weak
        } else {
            HdRadioStatus::Acquiring
        };
        // Without a digital signal nobody says when the song is over.
        if !matches!(status, HdRadioStatus::Acquiring | HdRadioStatus::Digital) {
            self.song = Song::default();
        }
        let song = self.song.clone();
        HdRadioState {
            status,
            on: self.on,
            channel: self.channel,
            channels: if digital || waits {
                reception.channels
            } else {
                0
            },
            station: (digital || waits).then(|| self.station.clone()).flatten(),
            title: song.title,
            artist: song.artist,
            album: song.album,
        }
    }

    fn forget_song(&mut self) {
        self.song = Song::default();
        self.round = None;
        self.round_due_ms = None;
        self.was_digital = false;
    }

    fn forget_tuner(&mut self) {
        self.forget_song();
        self.station = None;
        self.reported_on = None;
        self.reception = HdReception::default();
        self.outdated_until_ms = None;
        self.chosen_until_ms = None;
        self.waiting_since_ms = None;
        self.next_round_ms = 0;
        self.playing = None;
        self.noted = 0;
    }

    fn note(&mut self, line: String) {
        if self.noted < MAX_NOTES {
            self.noted += 1;
            self.notes.push(line);
        }
    }
}

#[cfg(test)]
mod tests;
