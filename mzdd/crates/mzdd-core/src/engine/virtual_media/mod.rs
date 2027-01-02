// SPDX-License-Identifier: GPL-3.0-or-later
//! Virtual drive and tuner. The real radio search controller decides when to seek, stop
//! and return to the last station. This module supplies only the hardware responses.
mod disc;
mod hd_radio;

use self::disc::SimDiscDrive;
use self::hd_radio::SimHdRadio;
use crate::radio_search::{ListedStation, RadioSearchController, RadioSearchRequest, TunerMode};
use crate::tuner::TunerController;
use mzd_protocol::{HalEvent, RadioBand, VehicleRegion};

/// Everything on the air, by frequency. The three in HD are those of `hd_radio`.
const FM: [(u32, Option<&str>); 10] = [
    (88_500, Some("CAMPUS")),
    (89_900, Some("MZD-FM")),
    (91_500, None),
    (94_700, Some("LOREM FM")),
    (96_300, Some("THE LANE")),
    (98_700, Some("98.7 ROK")),
    (101_100, Some("FAR FM")),
    (103_500, Some("ON RAMP")),
    (105_100, None),
    (107_500, Some("EXIT 107")),
];
const AM: [(u32, Option<&str>); 4] = [(640, None), (870, None), (1_070, None), (1_540, None)];

fn on_air(band: RadioBand) -> &'static [(u32, Option<&'static str>)] {
    match band {
        RadioBand::Fm => &FM,
        RadioBand::Am => &AM,
    }
}

fn channel(band: RadioBand, region: VehicleRegion, khz: u32) -> u16 {
    let (base, _, step) = band.region_grid(region);
    (khz.saturating_sub(base) / step + 1) as u16
}

pub(super) struct VirtualMedia {
    pub disc: SimDiscDrive,
    pub hd: SimHdRadio,
    seek: Option<(u64, bool, u32)>,
    list_due: Option<u64>,
    name_due: Option<u64>,
}
impl VirtualMedia {
    pub fn new(freq: u32) -> Self {
        Self {
            disc: SimDiscDrive::new(),
            hd: SimHdRadio::new(freq),
            seek: None,
            list_due: None,
            name_due: None,
        }
    }
    pub fn tune(&mut self, freq: u32, hd: u8, now: u64) {
        self.seek = None;
        self.hd.tune(freq, hd, now);
        self.name_due = Some(now + 800);
    }
    pub fn seek(&mut self, up: bool, first_khz: u32, now: u64) {
        self.seek = Some((now + 60, up, first_khz));
        self.name_due = None;
    }
    pub fn request(
        &mut self,
        request: RadioSearchRequest,
        radio: &mut RadioSearchController,
        region: VehicleRegion,
        now: u64,
    ) {
        match request {
            RadioSearchRequest::StopSeek => self.seek = None,
            RadioSearchRequest::List(false) => self.list_due = None,
            RadioSearchRequest::List(true) => {
                radio.on_tuner(TunerMode::Listing, 0, now);
                self.list_due = Some(now + 5000);
            }
            RadioSearchRequest::Station { band, number } => {
                let station = on_air(band)
                    .iter()
                    .filter(|s| band.is_valid_frequency(region, s.0))
                    .nth(usize::from(number) - 1);
                radio.on_station(
                    &ListedStation {
                        band,
                        number,
                        channel: station.map_or(0, |s| channel(band, region, s.0)),
                        name: station.and_then(|s| s.1).map(str::to_owned),
                    },
                    region,
                    now,
                );
            }
        }
    }
    pub fn tick(
        &mut self,
        tuner: &mut TunerController,
        radio: &mut RadioSearchController,
        now: u64,
    ) -> Option<HalEvent> {
        let band = tuner.band;
        let region = tuner.region;
        if self.list_due.is_some_and(|t| now >= t) {
            self.list_due = None;
            radio.on_tuner(
                TunerMode::Settled,
                channel(band, region, tuner.freq_khz),
                now,
            );
        }
        if let Some((_, up, khz)) = self.seek.filter(|(t, _, _)| now >= *t) {
            let id = channel(band, region, khz);
            let station = on_air(band).iter().find(|s| s.0 == khz);
            let arrived = station.is_some();
            let mode = if arrived {
                TunerMode::Settled
            } else {
                TunerMode::Seeking
            };
            tuner.on_channel(band, id, arrived);
            radio.on_tuner(mode, id, now);
            self.hd.tune(khz, 1, now);
            self.seek = (!arrived).then(|| (now + 60, up, band.step_frequency(region, khz, up)));
            self.name_due = arrived.then_some(now + 800);
            return Some(tuner.to_hal_event());
        }
        if self.name_due.is_some_and(|t| now >= t) {
            self.name_due = None;
            let name = on_air(band)
                .iter()
                .find(|s| s.0 == tuner.freq_khz)
                .and_then(|s| s.1)
                .map(str::to_owned);
            if tuner.on_name(band, channel(band, region, tuner.freq_khz), &name) {
                return Some(tuner.to_hal_event());
            }
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::super::MzdCoreEngine;
    use mzd_protocol::{AckStatus, HalCommand, MediaSource, RadioBand, RadioSearchCommand};
    use std::path::Path;

    fn playing() -> MzdCoreEngine {
        let mut engine = MzdCoreEngine::new_virtual_cmu(Path::new("guest"), true);
        let (ack, _) = engine.handle_command(
            HalCommand::SetMediaSource {
                source: MediaSource::Tuner,
            },
            0,
        );
        assert_eq!(ack.status, AckStatus::Ok);
        for t in (0..=1000).step_by(10) {
            let _ = engine.tick(t);
        }
        engine
    }

    #[test]
    fn virtual_scan_dwells_and_stops_on_the_last_station_heard() {
        let mut engine = playing();
        let (ack, _) =
            engine.handle_command(HalCommand::RadioSearch(RadioSearchCommand::Scan), 1000);
        assert_eq!(ack.status, AckStatus::Ok);
        for t in (1000..=1480).step_by(10) {
            let _ = engine.tick(t);
        }
        assert_eq!(engine.tuner.freq_khz, 91_500);
        assert!(engine.tuner.freq_known);
        let _ = engine.tick(6479);
        assert_eq!(engine.tuner.freq_khz, 91_500);
        let _ = engine.tick(6480);
        assert!(!engine.tuner.freq_known);
        let (ack, _) =
            engine.handle_command(HalCommand::RadioSearch(RadioSearchCommand::Stop), 6500);
        assert_eq!(ack.status, AckStatus::Ok);
        for t in (6500..=7200).step_by(10) {
            let _ = engine.tick(t);
        }
        assert_eq!(engine.tuner.freq_khz, 91_500);
        assert!(engine.tuner.freq_known);
    }

    #[test]
    fn virtual_tuner_can_stop_on_the_adjacent_channel() {
        let mut engine = playing();
        let _ = engine.handle_command(
            HalCommand::TuneRadio {
                band: RadioBand::Fm,
                freq_khz: 89_700,
            },
            1001,
        );
        let _ = engine.handle_command(HalCommand::SeekRadio { up: true }, 1002);
        let _ = engine.tick(1062);
        assert!(engine.tuner.freq_known);
        assert_eq!(engine.tuner.freq_khz, 89_900);
    }
}
