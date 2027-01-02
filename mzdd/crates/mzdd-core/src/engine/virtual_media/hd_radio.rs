// SPDX-License-Identifier: GPL-3.0-or-later
//! HD Radio in the simulator: stations with invented programs behind `EvtHdRadio` and `CmdHdRadio`
//! (`docs/PROTOCOL_V1.md` §6.17).
//!
//! Like in a car, the tuner says nothing about HD Radio before it plays, digital sound needs some
//! seconds after tuning, and the texts come after it.

use mzd_protocol::{HalEvent, HdRadioState, HdRadioStatus, HD_CHANNELS};

/// After tuning: when the station turns out to be in HD, when its digital sound begins, when the
/// texts are there, and when the tuner calls the reception too weak.
const FOUND_MS: u64 = 500;
const DIGITAL_MS: u64 = 3_000;
const TEXTS_MS: u64 = 4_000;
const WEAK_MS: u64 = 10_000;

struct Song {
    title: &'static str,
    artist: Option<&'static str>,
    album: Option<&'static str>,
    seconds: u64,
}

const fn song(
    title: &'static str,
    artist: &'static str,
    album: &'static str,
    seconds: u64,
) -> Song {
    Song {
        title,
        artist: Some(artist),
        album: Some(album),
        seconds,
    }
}

const fn talk(title: &'static str, seconds: u64) -> Song {
    Song {
        title,
        artist: None,
        album: None,
        seconds,
    }
}

struct Station {
    freq_khz: u32,
    name: &'static str,
    /// The program of each channel, from HD1; empty = the station does not have it.
    channels: &'static [&'static [Song]],
    is_weak: bool,
}

const STATIONS: &[Station] = &[
    Station {
        freq_khz: 89_900,
        name: "MZD-FM",
        channels: &[
            &[
                song("Test Tone Tango", "The Placeholders", "Sample Disc One", 35),
                song("Long Shadow", "Lorem & Ipsum", "Evening Drive", 40),
                talk("MZD-FM News", 15),
            ],
            &[
                song("Cold Start", "Example Quartet", "Morning Drive", 45),
                song("On-Ramp", "Example Quartet", "Morning Drive", 30),
                song(
                    "A Song With a Title That Does Not Fit Into Any Line of a Small Car Screen (Extended Version)",
                    "The Orchestra of the Society for Unreasonably Long Names",
                    "Live at the Concert Hall Behind the Second Roundabout",
                    30,
                ),
            ],
            &[talk("Traffic and Weather Together", 60)],
        ],
        is_weak: false,
    },
    // HD2 is missing.
    Station {
        freq_khz: 94_700,
        name: "LOREM 94.7",
        channels: &[
            &[song("Dimmed Dials", "Lorem & Ipsum", "Evening Drive", 40)],
            &[],
            &[song("First Gear", "Example Quartet", "Morning Drive", 40)],
        ],
        is_weak: false,
    },
    Station {
        freq_khz: 101_100,
        name: "FAR FM",
        channels: &[&[talk("Never heard", 60)], &[talk("Never heard", 60)]],
        is_weak: true,
    },
];

pub(crate) struct SimHdRadio {
    on: bool,
    channel: u8,
    station: Option<&'static Station>,
    /// Since when the tuner plays this station and channel; `None` = something else plays.
    since_ms: Option<u64>,
    /// The tuner has played since the ignition came on.
    has_played: bool,
    /// What `CmdSimInject` says, until the next station or channel.
    injected: Option<HdRadioState>,
    sent: HdRadioState,
}

impl SimHdRadio {
    pub(crate) fn new(freq_khz: u32) -> Self {
        Self {
            on: true,
            channel: 1,
            station: hd_station(freq_khz),
            since_ms: None,
            has_played: false,
            injected: None,
            sent: HdRadioState {
                on: true,
                channel: 1,
                ..HdRadioState::default()
            },
        }
    }

    /// The state that clients know.
    pub(crate) fn state(&self) -> &HdRadioState {
        &self.sent
    }

    /// The channel whose digital sound is playing.
    pub(crate) fn digital_channel(&self) -> Option<u8> {
        (self.sent.status == HdRadioStatus::Digital).then_some(self.sent.channel)
    }

    pub(crate) fn tune(&mut self, freq_khz: u32, channel: u8, now_ms: u64) {
        self.station = hd_station(freq_khz);
        self.channel = channel;
        self.since_ms = self.since_ms.map(|_| now_ms);
        self.injected = None;
    }

    pub(crate) fn set_on(&mut self, on: bool, now_ms: u64) {
        if !on {
            self.channel = 1;
        }
        self.on = on;
        self.since_ms = self.since_ms.map(|_| now_ms);
        self.injected = None;
    }

    pub(crate) fn inject(&mut self, state: HdRadioState) {
        if HD_CHANNELS.contains(&state.channel) {
            self.channel = state.channel;
        }
        self.injected = Some(HdRadioState {
            on: self.on,
            channel: self.channel,
            ..state
        });
    }

    pub(crate) fn tick(&mut self, now_ms: u64, ignition: bool, playing: bool) -> Option<HalEvent> {
        if !ignition {
            self.has_played = false;
            self.injected = None;
        }
        if !(ignition && playing) {
            self.since_ms = None;
        } else if self.since_ms.is_none() {
            self.since_ms = Some(now_ms);
            self.has_played = true;
        }
        let state = match &self.injected {
            Some(state) => state.clone(),
            None => self.state_at(now_ms),
        };
        if state == self.sent {
            return None;
        }
        self.sent = state.clone();
        Some(HalEvent::HdRadio(state))
    }

    fn state_at(&self, now_ms: u64) -> HdRadioState {
        let mut state = HdRadioState {
            on: self.on,
            channel: self.channel,
            ..HdRadioState::default()
        };
        if !self.has_played {
            return state;
        }
        if !self.on {
            state.status = HdRadioStatus::Off;
            return state;
        }
        let Some(since_ms) = self.since_ms else {
            // Nobody listens, so only what was known stays.
            return HdRadioState {
                title: None,
                artist: None,
                album: None,
                ..self.sent.clone()
            };
        };
        let elapsed_ms = now_ms.saturating_sub(since_ms);
        let station = self.station.filter(|_| elapsed_ms >= FOUND_MS);
        let songs = station
            .and_then(|s| s.channels.get(usize::from(self.channel - 1)))
            .filter(|songs| !songs.is_empty());
        state.status = match (station, songs) {
            (Some(s), Some(_)) if !s.is_weak && elapsed_ms >= DIGITAL_MS => HdRadioStatus::Digital,
            (None, _) if self.channel == 1 => HdRadioStatus::Analog,
            _ if elapsed_ms >= WEAK_MS => HdRadioStatus::Weak,
            _ => HdRadioStatus::Acquiring,
        };
        if let Some(s) = station {
            let exists = |(i, songs): (usize, &&[Song])| u8::from(!songs.is_empty()) << i;
            state.channels = s.channels.iter().enumerate().map(exists).sum();
        }
        if state.status == HdRadioStatus::Digital && elapsed_ms >= TEXTS_MS {
            state.station = station.map(|s| s.name.to_owned());
            if let Some(song) = songs.and_then(|songs| on_air(songs, now_ms)) {
                state.title = Some(song.title.to_owned());
                state.artist = song.artist.map(str::to_owned);
                state.album = song.album.map(str::to_owned);
            }
        }
        state
    }
}

fn hd_station(freq_khz: u32) -> Option<&'static Station> {
    STATIONS.iter().find(|s| s.freq_khz == freq_khz)
}

/// The program goes on whether somebody listens or not.
fn on_air(songs: &'static [Song], now_ms: u64) -> Option<&'static Song> {
    let length: u64 = songs.iter().map(|s| s.seconds).sum();
    let mut at = now_ms / 1_000 % length.max(1);
    songs.iter().find(|s| {
        let is_on = at < s.seconds;
        at = at.saturating_sub(s.seconds);
        is_on
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use HdRadioStatus::{Acquiring, Analog, Digital, Off, Unknown, Weak};

    /// A tuner that has played this for a while.
    fn playing(freq_khz: u32, channel: u8) -> SimHdRadio {
        let mut hd = SimHdRadio::new(89_900);
        let _ = hd.tick(0, true, true);
        hd.tune(freq_khz, channel, 1_000);
        let _ = hd.tick(6_000, true, true);
        hd
    }

    fn status(hd: &mut SimHdRadio, now_ms: u64) -> HdRadioStatus {
        let _ = hd.tick(now_ms, true, true);
        hd.state().status
    }

    #[test]
    fn the_sample_programs_fit_into_the_tuners_messages() {
        for s in STATIONS {
            assert!(s.name.chars().count() <= 12, "{}", s.name);
            for song in s.channels.iter().copied().flatten() {
                for text in [Some(song.title), song.artist, song.album] {
                    assert!(text.unwrap_or_default().len() <= 128);
                }
                assert!(song.seconds > 0);
            }
        }
    }

    #[test]
    fn digital_sound_takes_a_moment_and_its_texts_take_longer() {
        let mut hd = SimHdRadio::new(89_900);
        assert!(hd.tick(0, true, false).is_none());
        assert_eq!(hd.state().status, Unknown);
        assert_eq!(status(&mut hd, 1_000), Analog);
        assert_eq!(status(&mut hd, 1_500), Acquiring);
        assert_eq!(hd.state().channel_list().collect::<Vec<_>>(), [1, 2, 3]);
        assert_eq!(hd.digital_channel(), None);
        assert_eq!(status(&mut hd, 4_000), Digital);
        assert_eq!(hd.digital_channel(), Some(1));
        assert_eq!(hd.state().title, None);
        let _ = hd.tick(5_000, true, true);
        assert_eq!(hd.state().title.as_deref(), Some("Test Tone Tango"));
        assert_eq!(hd.state().station.as_deref(), Some("MZD-FM"));
        assert!(hd.tick(5_100, true, true).is_none());
        let _ = hd.tick(35_000, true, true);
        assert_eq!(hd.state().title.as_deref(), Some("Long Shadow"));
        let _ = hd.tick(75_000, true, true);
        assert_eq!(hd.state().title.as_deref(), Some("MZD-FM News"));
        assert_eq!(hd.state().artist, None);
    }

    #[test]
    fn stations_differ() {
        assert_eq!(playing(98_700, 1).state().status, Analog);
        // HD2 was asked for where there is none.
        for freq_khz in [98_700, 94_700] {
            let mut hd = playing(freq_khz, 2);
            assert_eq!(hd.state().status, Acquiring);
            assert_eq!(status(&mut hd, 11_000), Weak);
        }
        let mut hd = playing(94_700, 3);
        assert_eq!(status(&mut hd, 11_000), Digital);
        assert_eq!(hd.state().channels, 0b101);
        let mut hd = playing(101_100, 1);
        assert_eq!(status(&mut hd, 11_000), Weak);
        assert_eq!(hd.state().channels, 0b11);
        assert_eq!(hd.state().title, None);
    }

    #[test]
    fn it_only_receives_while_the_tuner_plays() {
        let mut hd = playing(89_900, 2);
        assert_eq!(hd.state().title.as_deref(), Some("Cold Start"));
        let _ = hd.tick(7_000, true, false);
        assert_eq!((hd.state().status, hd.state().channel), (Digital, 2));
        assert_eq!(hd.state().title, None);
        assert_eq!(status(&mut hd, 8_000), Acquiring);
        let _ = hd.tick(9_000, false, true);
        assert_eq!(hd.state().status, Unknown);
        assert_eq!(status(&mut hd, 10_000), Acquiring);
        assert_eq!(status(&mut hd, 14_000), Digital);
    }

    #[test]
    fn switched_off_there_is_only_the_analog_sound() {
        let mut hd = playing(89_900, 2);
        hd.set_on(false, 7_000);
        assert_eq!(status(&mut hd, 7_000), Off);
        assert_eq!((hd.state().on, hd.state().channel), (false, 1));
        assert_eq!(hd.state().channels, 0);
        hd.set_on(true, 8_000);
        assert_eq!(status(&mut hd, 11_000), Digital);
        assert_eq!(hd.state().channel, 1);
    }

    #[test]
    fn an_injected_state_stays_until_another_station_is_tuned() {
        let mut hd = playing(98_700, 1);
        let state = HdRadioState {
            status: Digital,
            on: true,
            channel: 4,
            channels: 0b1111,
            title: Some("Injected".into()),
            ..HdRadioState::default()
        };
        hd.inject(state.clone());
        let _ = hd.tick(60_000, true, true);
        assert_eq!(hd.state(), &state);
        assert_eq!(hd.digital_channel(), Some(4));
        hd.tune(98_700, 1, 61_000);
        assert_eq!(status(&mut hd, 61_000), Analog);
    }
}
