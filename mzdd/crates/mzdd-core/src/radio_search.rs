// SPDX-License-Identifier: GPL-3.0-or-later
//! What the tuner looks for: the next station, one station after the other, or the strongest ones
//! (`EvtRadioSearch`, `CmdRadioSearch`).
//!
//! The tuner does the work and keeps saying what it is doing ([`TunerMode`]). This follows it,
//! fetches the list of the strongest stations when it is ready, and gives up when no answer comes.
//! A scan is a seek, some seconds of the station that was found, and the next seek. The tuner has a
//! scan of its own, but in a 2016 CX-5 it went to the next station and no further.

use mzd_protocol::{
    AckStatus, HalEvent, RadioBand, RadioSearch, RadioSearchCommand, RadioSearchState,
    RadioStation, VehicleRegion, MAX_RADIO_STATIONS,
};

/// The tuner begins within this time, or it does not know the request.
const BEGIN_MS: u64 = 3_000;
const SEEK_MAX_MS: u64 = 15_000;
const LIST_MAX_MS: u64 = 90_000;
/// How long a scan plays each station.
const STAY_MS: u64 = 5_000;
/// Time to answer about one station of the list, and how often it is asked.
const STATION_MS: u64 = 700;
const STATION_TRIES: u8 = 2;

/// What the tuner says that it is doing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TunerMode {
    /// It plays a station and stays there.
    Settled,
    Seeking,
    Listing,
    Other,
}

/// Request to the tuner ([`HwBusCommand::RadioSearch`](crate::bus::HwBusCommand::RadioSearch)). A
/// seek has its own, [`RadioSeek`](crate::bus::HwBusCommand::RadioSeek).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RadioSearchRequest {
    StopSeek,
    /// Look for the strongest stations, or stop that.
    List(bool),
    /// Ask for one station of the finished list, from `1`.
    Station {
        band: RadioBand,
        number: u8,
    },
}

/// The tuner's answer to [`RadioSearchRequest::Station`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ListedStation {
    pub band: RadioBand,
    pub number: u8,
    /// From `1` on the region's grid; `0` = the list ends before this number.
    pub channel: u16,
    pub name: Option<String>,
}

/// Frequency of a channel, which counts from `1`, if the band has it.
pub fn channel_freq_khz(band: RadioBand, region: VehicleRegion, channel: u16) -> Option<u32> {
    let (min_khz, _, step_khz) = band.region_grid(region);
    let freq_khz = min_khz + u32::from(channel.checked_sub(1)?) * step_khz;
    band.is_valid_frequency(region, freq_khz)
        .then_some(freq_khz)
}

#[derive(Debug, Default)]
pub struct RadioSearchController {
    state: RadioSearchState,
    /// When this activity began, or when the last station of the list was asked for.
    since_ms: u64,
    /// The tuner has said that it is doing it.
    has_begun: bool,
    /// Where the tuner was when it last said something.
    channel: Option<u16>,
    /// Since when a scan plays this station, `None` = on the way to the next one.
    plays_since_ms: Option<u64>,
    needs_seek: bool,
    list_band: Option<RadioBand>,
    /// Number of the station that was asked for, and how often.
    asked: Option<(u8, u8)>,
    found: Vec<RadioStation>,
    is_new: bool,
    needs_tuning: bool,
    requests: Vec<RadioSearchRequest>,
    notes: Vec<String>,
}

impl RadioSearchController {
    pub fn state(&self) -> &RadioSearchState {
        &self.state
    }

    /// The tuner wanders over the band: where it is says nothing about the station that is chosen.
    pub fn is_listing(&self) -> bool {
        self.state.activity == RadioSearch::Listing
    }

    /// For the flight recorder.
    pub fn take_notes(&mut self) -> Vec<String> {
        std::mem::take(&mut self.notes)
    }

    /// What has to be sent to the tuner now.
    pub fn take_requests(&mut self) -> Vec<RadioSearchRequest> {
        std::mem::take(&mut self.requests)
    }

    /// Stop has picked the last station. Ignore late replies until the next tick tunes it again.
    pub fn needs_tuning(&self) -> bool {
        self.needs_tuning
    }

    pub fn take_needs_tuning(&mut self) -> bool {
        std::mem::take(&mut self.needs_tuning)
    }

    /// A scan wants to hear the next station.
    pub fn take_needs_seek(&mut self) -> bool {
        std::mem::take(&mut self.needs_seek)
    }

    /// `playing` is the band if one hears the radio.
    pub fn command(
        &mut self,
        cmd: RadioSearchCommand,
        playing: Option<RadioBand>,
        now_ms: u64,
    ) -> Result<(), (AckStatus, &'static str)> {
        let not_playing = (AckStatus::BlockedByInterlock, "the radio is not playing");
        match cmd {
            RadioSearchCommand::Stop => {
                if self.state.activity == RadioSearch::Seeking {
                    self.requests.push(RadioSearchRequest::StopSeek);
                }
                self.stop();
            }
            RadioSearchCommand::Scan => {
                playing.ok_or(not_playing)?;
                if self.state.activity != RadioSearch::Scanning {
                    self.stop();
                    self.needs_tuning = false;
                    self.begin(RadioSearch::Scanning, now_ms);
                    self.needs_seek = true;
                }
            }
            RadioSearchCommand::List => {
                let band = playing.ok_or(not_playing)?;
                if !self.is_listing() {
                    self.stop();
                    self.needs_tuning = false;
                    self.requests.push(RadioSearchRequest::List(true));
                    self.list_band = Some(band);
                    self.begin(RadioSearch::Listing, now_ms);
                }
            }
        }
        Ok(())
    }

    /// The tuner was told to go to the next station.
    pub fn on_seek(&mut self, now_ms: u64) {
        self.begin(RadioSearch::Seeking, now_ms);
    }

    /// End a scan or a list, because the tuner gets something else to do.
    pub fn stop(&mut self) {
        match self.state.activity {
            RadioSearch::Idle => return,
            RadioSearch::Seeking => {}
            RadioSearch::Scanning => {
                self.needs_seek = false;
                // Whoever stops it now means the station that was just playing.
                if self.plays_since_ms.is_none() {
                    self.requests.push(RadioSearchRequest::StopSeek);
                    self.needs_tuning = true;
                }
            }
            RadioSearch::Listing => {
                // Once it is ready, there is nothing left to stop.
                if self.asked.is_none() {
                    self.requests.push(RadioSearchRequest::List(false));
                }
                self.needs_tuning = true;
            }
        }
        self.set(RadioSearch::Idle);
    }

    pub fn on_tuner(&mut self, mode: TunerMode, channel: u16, now_ms: u64) {
        let has_moved = self.channel.replace(channel) != Some(channel);
        match (self.state.activity, mode) {
            // It can say once more where it was before it begins.
            (RadioSearch::Idle, TunerMode::Seeking) => self.begin(RadioSearch::Seeking, now_ms),
            (RadioSearch::Seeking, TunerMode::Settled) => self.set(RadioSearch::Idle),
            (RadioSearch::Scanning, TunerMode::Seeking) => {
                self.has_begun = true;
                self.plays_since_ms = None;
            }
            // The old station can repeat its name before the tuner starts moving.
            (RadioSearch::Scanning, _)
                if has_moved || (self.has_begun && self.plays_since_ms.is_none()) =>
            {
                self.plays_since_ms = Some(now_ms);
            }
            (RadioSearch::Listing, TunerMode::Listing) => self.has_begun = true,
            (RadioSearch::Listing, _) if self.has_begun && self.asked.is_none() => {
                self.ask(1, 1, now_ms);
            }
            _ => {}
        }
    }

    pub fn on_station(&mut self, station: &ListedStation, region: VehicleRegion, now_ms: u64) {
        let (Some((number, _)), Some(band)) = (self.asked, self.list_band) else {
            return;
        };
        if (station.number, station.band) != (number, band) {
            return;
        }
        if station.channel == 0 {
            self.finish_list();
            return;
        }
        if let Some(freq_khz) = channel_freq_khz(band, region, station.channel) {
            let name = station.name.clone();
            self.found.push(RadioStation { freq_khz, name });
        }
        if usize::from(number) < MAX_RADIO_STATIONS {
            self.ask(number + 1, 1, now_ms);
        } else {
            self.finish_list();
        }
    }

    /// Returns the event if there is something new.
    pub fn tick(&mut self, now_ms: u64, playing: Option<RadioBand>) -> Option<HalEvent> {
        let age_ms = now_ms.saturating_sub(self.since_ms);
        match self.state.activity {
            RadioSearch::Idle => {}
            // Something else is to be heard, or the other band.
            _ if playing.is_none() || (self.is_listing() && playing != self.list_band) => {
                self.stop();
            }
            RadioSearch::Seeking if age_ms >= SEEK_MAX_MS => self.give_up(),
            RadioSearch::Scanning => {
                let is_time = match self.plays_since_ms {
                    Some(since_ms) => now_ms.saturating_sub(since_ms) >= STAY_MS,
                    None => age_ms >= SEEK_MAX_MS,
                };
                if is_time {
                    self.since_ms = now_ms;
                    self.has_begun = false;
                    self.plays_since_ms = None;
                    self.needs_seek = true;
                }
            }
            RadioSearch::Listing => match self.asked {
                Some((number, tries)) if age_ms >= STATION_MS => {
                    if tries < STATION_TRIES {
                        self.ask(number, tries + 1, now_ms);
                    } else if number > 1 {
                        self.finish_list();
                    } else {
                        self.give_up();
                    }
                }
                None if age_ms >= LIST_MAX_MS || (!self.has_begun && age_ms >= BEGIN_MS) => {
                    self.give_up();
                }
                _ => {}
            },
            RadioSearch::Seeking => {}
        }
        std::mem::take(&mut self.is_new).then(|| HalEvent::RadioSearch(self.state.clone()))
    }

    fn begin(&mut self, activity: RadioSearch, now_ms: u64) {
        self.since_ms = now_ms;
        self.has_begun = false;
        self.plays_since_ms = None;
        self.asked = None;
        self.found.clear();
        self.set(activity);
    }

    fn set(&mut self, activity: RadioSearch) {
        if self.state.activity != activity {
            self.state.activity = activity;
            self.is_new = true;
            self.notes.push(format!("{activity:?}"));
        }
    }

    fn give_up(&mut self) {
        self.notes.push("no answer".to_owned());
        self.stop();
    }

    fn ask(&mut self, number: u8, tries: u8, now_ms: u64) {
        if let Some(band) = self.list_band {
            self.requests
                .push(RadioSearchRequest::Station { band, number });
            self.asked = Some((number, tries));
            self.since_ms = now_ms;
        }
    }

    fn finish_list(&mut self) {
        let mut stations = std::mem::take(&mut self.found);
        stations.sort_by_key(|s| s.freq_khz);
        stations.dedup_by_key(|s| s.freq_khz);
        self.notes.push(format!("{} stations", stations.len()));
        self.state.band = self.list_band.unwrap_or(self.state.band);
        self.state.stations = stations;
        self.stop();
    }
}

#[cfg(test)]
mod tests;
