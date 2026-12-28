// SPDX-License-Identifier: GPL-3.0-or-later
//! Unit tests for `GnssNmeaParser`.

use super::*;
use crate::time::civil_to_utc_ms;

fn make_nmea(body: &str) -> String {
    let c = body.bytes().fold(0u8, |acc, b| acc ^ b);
    format!("${body}*{c:02X}\r\n")
}

#[test]
fn sta8088_live_void_epoch_stays_fail_closed_and_ignores_proprietary_pstm() {
    let mut p = GnssNmeaParser::default();
    // Verbatim ST Teseo II STA8088 indoor bench stream (no antenna, RMC->GGA->VTG->GSA->GSV + $PSTM*).
    let stream = concat!(
        "$PSTMCPU,100,-1,98*4E\r\n",
        "$GPRMC,182957.000,V,3414.41764,N,07752.90102,W,0.0,0.0,060726,,,N*6E\r\n",
        "$GPGGA,182957.000,3414.41764,N,07752.90102,W,0,00,99.0,006.99,M,-33.8,M,,*63\r\n",
        "$GPVTG,0.0,T,,M,0.0,N,0.0,K,N*02\r\n",
        "$GPGSA,A,1,,,,,,,,,,,,,99.0,99.0,99.0*00\r\n",
    );
    let epochs = p.push_bytes(stream.as_bytes(), 12_000);
    assert_eq!(epochs.len(), 1);
    let ep = &epochs[0];
    assert_eq!(ep.fix.fix_quality, GnssFixQuality::Invalid);
    assert!(!ep.fix.has_valid_fix());
    assert_eq!(ep.fix.lat_e7, None);
    assert_eq!(ep.fix.lon_e7, None);
    assert_eq!(ep.fix.utc_ms, None);
    assert_eq!(ep.fix.satellites, 0);
    assert_eq!(ep.fix.hdop_e2, Some(9_900));
    // Verified NMEA lines preserved (GGA, RMC, VTG), zero $PSTM* or $GPGSA leaked.
    assert_eq!(ep.fix.nmea_sentences.len(), 3);
    assert!(ep.fix.nmea_sentences[0].starts_with("$GPGGA,"));
    assert!(ep.fix.nmea_sentences[1].starts_with("$GPRMC,"));
    assert!(ep.fix.nmea_sentences[2].starts_with("$GPVTG,"));
    assert_eq!(
        ep.time_obs,
        Some(TimeObservation::invalid(TimeSource::Gnss, 12_000))
    );
}

#[test]
fn sta8088_valid_fix_unfolds_1024_week_rollover_and_rejects_corrupt_checksum() {
    let mut p = GnssNmeaParser::default();
    // Corrupt checksum MUST be rejected fail-closed.
    let corrupt = "$GPRMC,153045.250,A,3414.41764,N,07752.90102,W,12.50,180.25,250806,,,A*00\r\n";
    assert!(p.push_bytes(corrupt.as_bytes(), 5_000).is_empty());

    // Rolled-over 2006-08-25 + 1024 weeks == 2026-04-10!
    let mut stream = String::new();
    stream.push_str("garbage_before_sync");
    stream.push_str(&make_nmea(
        "GPRMC,153045.250,A,3414.41764,N,07752.90102,W,12.50,180.25,250806,,,A",
    ));
    stream.push_str(&make_nmea(
        "GPGGA,153045.250,3414.41764,N,07752.90102,W,1,09,1.25,12.34,M,-33.80,M,,",
    ));
    stream.push_str(&make_nmea("GPVTG,180.25,T,,M,12.50,N,23.15,K,A"));

    let epochs = p.push_bytes(stream.as_bytes(), 25_000);
    assert_eq!(epochs.len(), 1);
    let ep = &epochs[0];
    assert!(ep.fix.has_valid_fix());
    assert_eq!(ep.fix.fix_quality, GnssFixQuality::Gps);
    assert_eq!(ep.fix.satellites, 9);
    assert_eq!(ep.fix.lat_e7, Some(342_402_940));
    assert_eq!(ep.fix.lon_e7, Some(-778_816_837));
    assert_eq!(ep.fix.alt_mm, Some(12_340));
    assert_eq!(ep.fix.geoid_sep_mm, Some(-33_800));
    assert_eq!(ep.fix.speed_cm_s, Some(643)); // 23.15 kph -> 643 cm/s
    assert_eq!(ep.fix.heading_mdeg, Some(180_250));
    assert_eq!(ep.fix.hdop_e2, Some(125));
    assert_eq!(ep.fix.utc_ms, civil_to_utc_ms(2026, 4, 10, 15, 30, 45, 250));
    // Forwarded $GPRMC sentence has its date unfolded to 100426 with valid recomputed checksum!
    let rmc = ep
        .fix
        .nmea_sentences
        .iter()
        .find(|s| s.starts_with("$GPRMC,"))
        .expect("rmc present");
    assert!(rmc.contains(",100426,"), "expected unfolded date in {rmc}");
    assert!(is_valid_gnss_nmea_sentence(rmc));

    let tobs = ep.time_obs.expect("time obs emitted");
    assert_eq!(tobs.source, TimeSource::Gnss);
    assert!(tobs.valid);
    assert_eq!(tobs.utc_ms, civil_to_utc_ms(2026, 4, 10, 15, 30, 45, 250));
}

#[test]
fn ublox_order_and_idle_flush_without_vtg_work_cleanly() {
    let mut p = GnssNmeaParser::default();
    let mut s = String::new();
    s.push_str(&make_nmea(
        "GNGGA,120000.00,4304.3800,N,08924.0700,W,2,11,0.95,260.5,M,-34.2,M,,",
    ));
    s.push_str(&make_nmea(
        "GNRMC,120000.00,A,4304.3800,N,08924.0700,W,0.0,90.0,100426,,,D",
    ));
    s.push_str(&make_nmea("GPHDT,91.5,T"));

    // Without VTG, epoch stays buffered until idle timeout or next timestamp.
    let mut out = Vec::new();
    p.push_bytes_into(s.as_bytes(), 1_000, &mut out);
    assert!(out.is_empty());
    p.flush_if_idle(1_100, 150, &mut out);
    assert!(out.is_empty());
    p.flush_if_idle(1_160, 150, &mut out);
    assert_eq!(out.len(), 1);
    assert_eq!(out[0].fix.fix_quality, GnssFixQuality::Dgps);
    assert_eq!(out[0].fix.satellites, 11);
    assert_eq!(out[0].fix.heading_mdeg, Some(91_500)); // HDT overrides RMC course
    assert_eq!(out[0].fix.nmea_sentences.len(), 3);
}
