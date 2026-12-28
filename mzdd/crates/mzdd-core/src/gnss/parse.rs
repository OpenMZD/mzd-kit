// SPDX-License-Identifier: GPL-3.0-or-later
//! Pure safe NMEA-0183 field parsing and GPS 1024-week rollover normalization helpers.

#![forbid(unsafe_code)]

use crate::time::{civil_to_utc_ms, normalize_gps_week_rollover};
use mzd_protocol::is_valid_gnss_nmea_sentence;

pub(super) fn verify_nmea_checksum(sentence: &str) -> Option<&str> {
    if !sentence.bytes().all(|b| (0x20..=0x7E).contains(&b)) {
        return None;
    }
    let rest = sentence.strip_prefix('$')?;
    let (body, hex) = rest.split_once('*')?;
    if hex.len() != 2 || body.contains('$') || body.contains('*') {
        return None;
    }
    let expected = u8::from_str_radix(hex, 16).ok()?;
    let actual = body.bytes().fold(0u8, |acc, b| acc ^ b);
    (actual == expected).then_some(body)
}

/// Convert NMEA `DDMM.MMMMM` (lat) or `DDDMM.MMMMM` (lon) + hemisphere into `1e-7` degrees.
pub(super) fn parse_nmea_coord(raw: &str, hemi: &str, is_lat: bool) -> Option<i32> {
    if raw.is_empty() {
        return None;
    }
    let deg_digits = if is_lat { 2 } else { 3 };
    let dot_pos = raw.find('.').unwrap_or(raw.len());
    if dot_pos < deg_digits + 2 {
        return None;
    }
    let deg_split = dot_pos - 2;
    if deg_split != deg_digits {
        return None;
    }
    let deg: f64 = raw[..deg_split].parse().ok()?;
    let min: f64 = raw[deg_split..].parse().ok()?;
    if !deg.is_finite() || !min.is_finite() || deg < 0.0 || !(0.0..60.0).contains(&min) {
        return None;
    }
    let sign = match (is_lat, hemi) {
        (true, "N") | (false, "E") => 1.0,
        (true, "S") | (false, "W") => -1.0,
        _ => return None,
    };
    let val = sign * (deg + min / 60.0);
    let max_abs = if is_lat { 90.0 } else { 180.0 };
    if val.abs() > max_abs {
        return None;
    }
    let scaled = (val * 1e7).round();
    let max_e7 = if is_lat { 900_000_000 } else { 1_800_000_000 };
    let e7 = (scaled as i64).clamp(-max_e7, max_e7) as i32;
    Some(e7)
}

pub(super) fn parse_meters_to_mm(s: &str) -> Option<i32> {
    if s.is_empty() {
        return None;
    }
    let m: f64 = s.parse().ok()?;
    if !m.is_finite() || m.abs() > 1_000_000.0 {
        return None;
    }
    Some((m * 1000.0).round() as i32)
}

pub(super) fn parse_knots_to_cm_s(s: &str) -> Option<u32> {
    if s.is_empty() {
        return None;
    }
    let kts: f64 = s.parse().ok()?;
    if !kts.is_finite() || kts < 0.0 || kts > 10_000.0 {
        return None;
    }
    // 1 international knot = 1852 m / 3600 s = 51.444444... cm/s
    Some((kts * (185_200.0 / 3_600.0)).round() as u32)
}

pub(super) fn parse_kph_to_cm_s(s: &str) -> Option<u32> {
    if s.is_empty() {
        return None;
    }
    let kph: f64 = s.parse().ok()?;
    if !kph.is_finite() || kph < 0.0 || kph > 20_000.0 {
        return None;
    }
    Some((kph * (100_000.0 / 3_600.0)).round() as u32)
}

pub(super) fn parse_heading_mdeg(s: &str) -> Option<u32> {
    if s.is_empty() {
        return None;
    }
    let deg: f64 = s.parse().ok()?;
    if !deg.is_finite() || !(0.0..=360.0).contains(&deg) {
        return None;
    }
    Some(((deg * 1000.0).round() as u32).min(360_000))
}

pub(super) fn parse_hdop_e2(s: &str) -> Option<u16> {
    if s.is_empty() {
        return None;
    }
    let h: f64 = s.parse().ok()?;
    if !h.is_finite() || h < 0.0 {
        return None;
    }
    Some((h * 100.0).round().min(f64::from(u16::MAX)) as u16)
}

/// Convert signed days since `1970-01-01` back to proleptic Gregorian `(year, month, day)`
/// (Howard Hinnant's exact inverse civil-calendar formula).
fn civil_from_days(z: i64) -> (i32, u32, u32) {
    let z = z + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097) as u64; // [0, 146096]
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365; // [0, 399]
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100); // [0, 365]
    let mp = (5 * doy + 2) / 153; // [0, 11]
    let d = doy - (153 * mp + 2) / 5 + 1; // [1, 31]
    let m = if mp < 10 { mp + 3 } else { mp - 9 }; // [1, 12]
    let year = y + if m <= 2 { 1 } else { 0 };
    (year as i32, m as u32, d as u32)
}

/// If a valid `$xxRMC` sentence carries a 1024-week rolled-over date (`< rollover_floor_ms`),
/// rewrite its `DDMMYY` field to the unfolded date and recompute the `*XX` XOR checksum so
/// downstream consumers receive a consistent modern date.
pub(super) fn normalize_rmc_rollover_sentence(
    sentence: &str,
    time_str: &str,
    date_str: &str,
    rollover_floor_ms: i64,
) -> Option<String> {
    if date_str.len() != 6 || time_str.len() < 6 {
        return None;
    }
    let hour: u32 = time_str[0..2].parse().ok()?;
    let min: u32 = time_str[2..4].parse().ok()?;
    let sec: u32 = time_str[4..6].parse().ok()?;
    let day: u32 = date_str[0..2].parse().ok()?;
    let month: u32 = date_str[2..4].parse().ok()?;
    let yy: u32 = date_str[4..6].parse().ok()?;
    let year = if yy >= 80 {
        1900 + yy as i32
    } else {
        2000 + yy as i32
    };
    let raw_utc = civil_to_utc_ms(year, month, day, hour, min, sec, 0)?;
    let unfolded = normalize_gps_week_rollover(raw_utc, rollover_floor_ms);
    if unfolded == raw_utc {
        return None;
    }
    let days = unfolded.div_euclid(86_400_000);
    let (ny, nm, nd) = civil_from_days(days);
    let new_dmy = format!("{nd:02}{nm:02}{:02}", ny.rem_euclid(100));

    let body = verify_nmea_checksum(sentence)?;
    let mut parts: Vec<&str> = body.split(',').collect();
    if parts.len() < 10 {
        return None;
    }
    parts[9] = &new_dmy;
    let new_body = parts.join(",");
    let csum = new_body.bytes().fold(0u8, |acc, b| acc ^ b);
    let rebuilt = format!("${new_body}*{csum:02X}");
    is_valid_gnss_nmea_sentence(&rebuilt).then_some(rebuilt)
}
