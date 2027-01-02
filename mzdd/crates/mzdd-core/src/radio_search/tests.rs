// SPDX-License-Identifier: GPL-3.0-or-later

use super::*;
use RadioSearch::{Idle, Listing, Scanning, Seeking};
use RadioSearchCommand::{List, Scan, Stop};

const FM: Option<RadioBand> = Some(RadioBand::Fm);

fn shown(c: &mut RadioSearchController, now_ms: u64) -> Option<RadioSearch> {
    match c.tick(now_ms, FM) {
        Some(HalEvent::RadioSearch(s)) => Some(s.activity),
        None => None,
        other => panic!("{other:?}"),
    }
}

fn listed(number: u8, channel: u16, name: Option<&str>) -> ListedStation {
    ListedStation {
        band: RadioBand::Fm,
        number,
        channel,
        name: name.map(str::to_owned),
    }
}

const fn ask(number: u8) -> RadioSearchRequest {
    RadioSearchRequest::Station {
        band: RadioBand::Fm,
        number,
    }
}

/// The tuner is done with the search and waits for questions about its list.
fn list_is_ready() -> RadioSearchController {
    let mut c = RadioSearchController::default();
    c.command(List, FM, 0).unwrap();
    assert_eq!(c.take_requests(), [RadioSearchRequest::List(true)]);
    c.on_tuner(TunerMode::Settled, 68, 10);
    assert_eq!(c.take_requests(), [], "it has not begun yet");
    c.on_tuner(TunerMode::Listing, 68, 50);
    assert_eq!(shown(&mut c, 20_000), Some(Listing));
    c.on_tuner(TunerMode::Settled, 68, 20_000);
    assert_eq!(c.take_requests(), [ask(1)]);
    c
}

/// A scan that is playing its first station, on channel 20 since `1_000`.
fn scans() -> RadioSearchController {
    let mut c = RadioSearchController::default();
    c.on_tuner(TunerMode::Settled, 12, 0);
    c.command(Scan, FM, 100).unwrap();
    assert!(c.take_needs_seek(), "on to the next station at once");
    assert_eq!(shown(&mut c, 100), Some(Scanning));
    c.on_tuner(TunerMode::Seeking, 13, 200);
    c.on_tuner(TunerMode::Seeking, 20, 900);
    c.on_tuner(TunerMode::Settled, 20, 1_000);
    c
}

/// Whether the scan moves on now.
fn moves_on(c: &mut RadioSearchController, now_ms: u64) -> bool {
    assert_eq!(shown(c, now_ms), None, "it goes on scanning");
    c.take_needs_seek()
}

#[test]
fn a_scan_plays_each_station_for_five_seconds_until_somebody_stops_it() {
    let mut c = RadioSearchController::default();
    assert_eq!(
        c.command(Scan, None, 0).unwrap_err().0,
        AckStatus::BlockedByInterlock
    );
    assert!(!c.take_needs_seek());

    let mut c = scans();
    let (mut from, mut since_ms) = (20, 1_000);
    for station in [31, 36, 99, 3, 4] {
        // The tuner repeats itself whenever a station changes its name.
        c.on_tuner(TunerMode::Settled, from, since_ms + 2_000);
        c.command(Scan, FM, since_ms + 3_000).unwrap();
        let end_ms = since_ms + STAY_MS;
        assert!(!moves_on(&mut c, end_ms - 1));
        assert!(moves_on(&mut c, end_ms));
        // The old station once more, then it begins.
        c.on_tuner(TunerMode::Settled, from, end_ms + 20);
        c.on_tuner(TunerMode::Seeking, from + 1, end_ms + 60);
        c.on_tuner(TunerMode::Seeking, station, end_ms + 900);
        (from, since_ms) = (station, end_ms + 4_000);
        c.on_tuner(TunerMode::Settled, station, since_ms);
    }
    assert_eq!(c.take_requests(), []);
    c.command(Stop, FM, since_ms + 100).unwrap();
    assert_eq!(shown(&mut c, since_ms + 100), Some(Idle));
    assert!(!c.take_needs_tuning(), "this station stays");
    assert_eq!(shown(&mut c, since_ms + 60_000), None);
    assert_eq!((c.take_requests(), c.take_needs_seek()), (vec![], false));
}

#[test]
fn a_scan_that_is_stopped_between_two_stations_goes_back_to_the_last_one() {
    let mut c = scans();
    assert!(moves_on(&mut c, 1_000 + STAY_MS));
    c.on_tuner(TunerMode::Settled, 20, 6_020);
    c.command(Stop, FM, 6_030).unwrap();
    assert_eq!(c.take_requests(), [RadioSearchRequest::StopSeek]);
    assert!(c.take_needs_tuning());

    let mut c = scans();
    assert!(moves_on(&mut c, 1_000 + STAY_MS));
    c.on_tuner(TunerMode::Seeking, 21, 6_100);
    c.command(Stop, FM, 6_200).unwrap();
    // The tuner has not heard of it yet.
    c.on_tuner(TunerMode::Seeking, 22, 6_210);
    assert_eq!(c.take_requests(), [RadioSearchRequest::StopSeek]);
    assert!(c.take_needs_tuning());

    // Before it has begun at all.
    let mut c = RadioSearchController::default();
    c.command(Scan, FM, 0).unwrap();
    c.command(Stop, FM, 1).unwrap();
    assert_eq!((c.take_needs_seek(), c.take_needs_tuning()), (false, true));
}

#[test]
fn a_scan_does_not_depend_on_every_word_of_the_tuner() {
    // Only the new station.
    let mut c = scans();
    assert!(moves_on(&mut c, 6_000));
    c.on_tuner(TunerMode::Other, 31, 7_000);
    assert!(!moves_on(&mut c, 7_000 + STAY_MS - 1));
    assert!(moves_on(&mut c, 7_000 + STAY_MS));
    // Nothing at all.
    assert!(!moves_on(&mut c, 12_000 + SEEK_MAX_MS - 1));
    assert!(moves_on(&mut c, 12_000 + SEEK_MAX_MS));
}

#[test]
fn the_list_is_fetched_station_by_station() {
    let mut c = list_is_ready();
    c.on_station(&listed(2, 9, None), VehicleRegion::NorthAmerica, 20_010);
    c.on_station(
        &listed(1, 68, Some("FAR FM")),
        VehicleRegion::NorthAmerica,
        20_010,
    );
    assert_eq!(c.take_requests(), [ask(2)], "only the answer counts");
    c.on_station(&listed(2, 12, None), VehicleRegion::NorthAmerica, 20_020);
    // Above the band, which cannot be right.
    c.on_station(&listed(3, 103, None), VehicleRegion::NorthAmerica, 20_030);
    assert_eq!(shown(&mut c, 20_035), None);
    c.on_station(&listed(4, 0, None), VehicleRegion::NorthAmerica, 20_040);
    assert_eq!(c.take_requests(), [ask(3), ask(4)]);
    assert_eq!(shown(&mut c, 20_050), Some(Idle));
    assert!(c.take_needs_tuning());
    let stations: Vec<_> = c.state().stations.iter().map(|s| s.freq_khz).collect();
    assert_eq!(stations, [89_900, 101_100]);
    assert_eq!(c.state().stations[1].name.as_deref(), Some("FAR FM"));
}

#[test]
fn a_full_list_ends_after_ten_stations() {
    let mut c = list_is_ready();
    for number in 1..=10 {
        c.on_station(
            &listed(number, 100 - u16::from(number), None),
            VehicleRegion::NorthAmerica,
            20_000,
        );
    }
    assert_eq!(c.take_requests().last(), Some(&ask(10)));
    assert_eq!(c.state().stations.len(), MAX_RADIO_STATIONS);
    assert_eq!(c.state().activity, Idle);
}

#[test]
fn a_missing_answer_is_asked_for_again_and_then_given_up() {
    let mut c = list_is_ready();
    assert_eq!(shown(&mut c, 20_000 + STATION_MS), None);
    assert_eq!(c.take_requests(), [ask(1)]);
    // Without any answer the old list stays.
    c.state.stations = vec![RadioStation {
        freq_khz: 89_900,
        name: None,
    }];
    assert_eq!(shown(&mut c, 20_000 + 2 * STATION_MS), Some(Idle));
    assert_eq!(c.state().stations.len(), 1);
    assert_eq!(c.take_requests(), []);
    assert!(c.take_needs_tuning());

    // With some answers, they are the list.
    let mut c = list_is_ready();
    c.on_station(&listed(1, 68, None), VehicleRegion::NorthAmerica, 20_000);
    for step in 1..=2 {
        let _ = c.tick(20_000 + step * STATION_MS, FM);
    }
    assert_eq!(c.state().activity, Idle);
    assert_eq!(c.state().stations[0].freq_khz, 101_100);

    // A search that never ends.
    let mut c = RadioSearchController::default();
    c.command(List, FM, 0).unwrap();
    c.on_tuner(TunerMode::Listing, 68, 10);
    c.take_requests();
    let _ = c.tick(LIST_MAX_MS, FM);
    assert_eq!(c.take_requests(), [RadioSearchRequest::List(false)]);
    assert!(c.take_needs_tuning());
}

#[test]
fn another_source_or_band_ends_everything() {
    for (cmd, stop) in [
        (Scan, RadioSearchRequest::StopSeek),
        (List, RadioSearchRequest::List(false)),
    ] {
        let mut c = RadioSearchController::default();
        c.command(cmd, FM, 0).unwrap();
        c.take_requests();
        assert!(c.tick(10, None).is_some());
        assert_eq!(c.take_requests(), [stop]);
        assert_eq!(c.state().activity, Idle);
    }
    let mut c = RadioSearchController::default();
    c.command(List, FM, 0).unwrap();
    c.take_requests();
    let _ = c.tick(10, Some(RadioBand::Am));
    assert_eq!(c.take_requests(), [RadioSearchRequest::List(false)]);
}

#[test]
fn a_scan_and_a_list_take_over_from_each_other() {
    let mut c = RadioSearchController::default();
    c.command(List, FM, 0).unwrap();
    c.command(Scan, FM, 10).unwrap();
    c.command(List, FM, 20).unwrap();
    assert_eq!(
        c.take_requests(),
        [
            RadioSearchRequest::List(true),
            RadioSearchRequest::List(false),
            RadioSearchRequest::StopSeek,
            RadioSearchRequest::List(true),
        ]
    );
    assert!(!c.take_needs_tuning(), "not before the list is done");
    assert!(!c.take_needs_seek());
}

#[test]
fn a_seek_shows_until_the_tuner_has_found_something() {
    let mut c = RadioSearchController::default();
    c.on_seek(0);
    assert_eq!(shown(&mut c, 0), Some(Seeking));
    // The old station once more, then it begins.
    c.on_tuner(TunerMode::Settled, 68, 20);
    c.on_tuner(TunerMode::Seeking, 68, 40);
    assert_eq!(c.state().activity, Seeking);
    c.on_tuner(TunerMode::Settled, 68, 900);
    assert_eq!(shown(&mut c, 900), Some(Idle));
    assert_eq!(c.take_requests(), []);

    c.on_seek(1_000);
    c.command(Stop, FM, 1_100).unwrap();
    assert_eq!(c.take_requests(), [RadioSearchRequest::StopSeek]);
    c.on_seek(2_000);
    let _ = c.tick(2_000, FM);
    assert_eq!(shown(&mut c, 2_000 + SEEK_MAX_MS), Some(Idle));
}

#[test]
fn channels_count_from_one_on_the_grid_of_the_region() {
    let na = VehicleRegion::NorthAmerica;
    assert_eq!(channel_freq_khz(RadioBand::Fm, na, 1), Some(87_700));
    assert_eq!(channel_freq_khz(RadioBand::Fm, na, 102), Some(107_900));
    assert_eq!(channel_freq_khz(RadioBand::Am, na, 49), Some(1_010));
    for (band, channel) in [
        (RadioBand::Fm, 0),
        (RadioBand::Fm, 103),
        (RadioBand::Am, 1_000),
    ] {
        assert_eq!(channel_freq_khz(band, na, channel), None);
    }
}
