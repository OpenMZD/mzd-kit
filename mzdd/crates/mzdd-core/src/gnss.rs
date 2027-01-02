// SPDX-License-Identifier: GPL-3.0-or-later
//! Board-agnostic NMEA-0183 GNSS epoch assembler (`mzd-kit#22` / `EvtGnssFix` `0x0017`).
//!
//! Strictly implements **"signals, not decisions"** with `#![forbid(unsafe_code)]`:
//! - Rejects corrupted `*XX` XOR checksums, non-ASCII / control bytes, and oversized lines fail-closed.
//! - Ignores proprietary/auxiliary sentences (`$PSTM*`, `$GPGSA`, `$GPGSV`, `$GPTXT`, `$PERD*`).
//! - Assembles 1 Hz epochs from `$xxRMC`, `$xxGGA`, `$xxVTG`, `$xxHDT`, and `$xxZDA` (supporting
//!   both ST Teseo II `STA8088` `RMC -> GGA -> VTG` and u-blox `GGA -> RMC -> VTG` orderings).
//! - Unfolds 1024-week GPS rollovers on both `utc_ms` and forwarded `$xxRMC` NMEA sentences below
//!   the API, and keeps void (`V` / quality `0`) epochs fail-closed (`fix_quality = Invalid`,
//!   coordinates cleared) while still reporting verified live NMEA lines for diagnostics.

#![forbid(unsafe_code)]

mod parse;
#[cfg(test)]
mod tests;

use crate::time::{verify_nmea_checksum, NmeaTimeParser, MAZDA_GEN1_GNSS_EPOCH_FLOOR_MS};
use mzd_protocol::{
    is_valid_gnss_nmea_sentence, GnssFixObservation, GnssFixQuality, TimeObservation, TimeSource,
    MAX_GNSS_NMEA_SENTENCE_BYTES,
};
use parse::{
    normalize_rmc_rollover_sentence, parse_hdop_e2, parse_heading_mdeg, parse_knots_to_cm_s,
    parse_kph_to_cm_s, parse_meters_to_mm, parse_nmea_coord,
};

const MAX_RAW_LINE_BYTES: usize = 128;

/// Completed 1 Hz GNSS epoch emitted by [`GnssNmeaParser`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GnssEpoch {
    pub fix: GnssFixObservation,
    pub time_obs: Option<TimeObservation>,
}

/// Pure safe bounded NMEA-0183 epoch assembler producing both [`GnssFixObservation`] (`0x0017`)
/// and [`TimeObservation`] (`0x0014`, `TimeSource::Gnss`).
#[derive(Debug, Clone)]
pub struct GnssNmeaParser {
    buf: Vec<u8>,
    time_parser: NmeaTimeParser,
    pending: Option<PendingEpoch>,
}

#[derive(Debug, Clone)]
struct PendingEpoch {
    utc_hms: Option<String>,
    last_rx_mono_ms: u64,
    rmc_valid: Option<bool>,
    gga_quality: Option<GnssFixQuality>,
    satellites: u8,
    lat_e7: Option<i32>,
    lon_e7: Option<i32>,
    alt_mm: Option<i32>,
    geoid_sep_mm: Option<i32>,
    speed_cm_s: Option<u32>,
    heading_mdeg: Option<u32>,
    hdop_e2: Option<u16>,
    utc_ms: Option<i64>,
    time_obs: Option<TimeObservation>,
    nmea_gga: Option<String>,
    nmea_rmc: Option<String>,
    nmea_vtg: Option<String>,
    nmea_hdt: Option<String>,
}

impl PendingEpoch {
    fn new(now_mono_ms: u64, utc_hms: Option<String>) -> Self {
        Self {
            utc_hms,
            last_rx_mono_ms: now_mono_ms,
            rmc_valid: None,
            gga_quality: None,
            satellites: 0,
            lat_e7: None,
            lon_e7: None,
            alt_mm: None,
            geoid_sep_mm: None,
            speed_cm_s: None,
            heading_mdeg: None,
            hdop_e2: None,
            utc_ms: None,
            time_obs: None,
            nmea_gga: None,
            nmea_rmc: None,
            nmea_vtg: None,
            nmea_hdt: None,
        }
    }

    fn finish(self) -> GnssEpoch {
        let fix_quality = match (self.gga_quality, self.rmc_valid) {
            (_, Some(false)) => GnssFixQuality::Invalid,
            (Some(GnssFixQuality::Invalid), _) => GnssFixQuality::Invalid,
            (Some(q), _) => q,
            (None, Some(true)) => GnssFixQuality::Gps,
            (None, None) => GnssFixQuality::Invalid,
        };
        let valid_fix = !matches!(fix_quality, GnssFixQuality::Invalid)
            && self.lat_e7.is_some()
            && self.lon_e7.is_some();

        let mut nmea_sentences = Vec::with_capacity(4);
        for slot in [self.nmea_gga, self.nmea_rmc, self.nmea_vtg, self.nmea_hdt]
            .into_iter()
            .flatten()
        {
            if is_valid_gnss_nmea_sentence(&slot) {
                nmea_sentences.push(slot);
            }
        }

        let fix = if valid_fix {
            GnssFixObservation {
                observed_mono_ms: self.last_rx_mono_ms,
                utc_ms: self.utc_ms,
                fix_quality,
                satellites: self.satellites,
                lat_e7: self.lat_e7,
                lon_e7: self.lon_e7,
                alt_mm: self.alt_mm,
                geoid_sep_mm: self.geoid_sep_mm,
                speed_cm_s: self.speed_cm_s,
                heading_mdeg: self.heading_mdeg,
                hdop_e2: self.hdop_e2,
                nmea_sentences,
            }
        } else {
            // Fail closed on void/unfixed epochs: NEVER surface stale cached coordinates as valid,
            // while still preserving satellite count, HDOP, and verified raw NMEA for diagnostics.
            GnssFixObservation {
                observed_mono_ms: self.last_rx_mono_ms,
                utc_ms: None,
                fix_quality: GnssFixQuality::Invalid,
                satellites: self.satellites,
                lat_e7: None,
                lon_e7: None,
                alt_mm: None,
                geoid_sep_mm: None,
                speed_cm_s: None,
                heading_mdeg: None,
                hdop_e2: self.hdop_e2,
                nmea_sentences,
            }
        };

        let time_obs = match self.time_obs {
            Some(obs) => Some(obs),
            None if !valid_fix && self.gga_quality.is_some() => Some(TimeObservation::invalid(
                TimeSource::Gnss,
                self.last_rx_mono_ms,
            )),
            None => None,
        };

        GnssEpoch { fix, time_obs }
    }
}

impl Default for GnssNmeaParser {
    fn default() -> Self {
        Self::new(MAZDA_GEN1_GNSS_EPOCH_FLOOR_MS)
    }
}

impl GnssNmeaParser {
    pub fn new(rollover_floor_ms: i64) -> Self {
        Self {
            buf: Vec::with_capacity(MAX_RAW_LINE_BYTES),
            time_parser: NmeaTimeParser::new(rollover_floor_ms),
            pending: None,
        }
    }

    /// Feed raw UART bytes and append any completed GNSS epochs into `out`.
    pub fn push_bytes_into(&mut self, data: &[u8], now_mono_ms: u64, out: &mut Vec<GnssEpoch>) {
        for &b in data {
            if b == b'\r' || b == b'\n' {
                if !self.buf.is_empty() {
                    let len = self.buf.len().min(MAX_RAW_LINE_BYTES);
                    let mut line_copy = [0u8; MAX_RAW_LINE_BYTES];
                    line_copy[..len].copy_from_slice(&self.buf[..len]);
                    self.buf.clear();
                    if let Ok(line) = std::str::from_utf8(&line_copy[..len]) {
                        let trimmed = line.trim();
                        if !trimmed.is_empty() {
                            self.ingest_sentence(trimmed, now_mono_ms, out);
                        }
                    }
                }
            } else if b == b'$' {
                // Resync immediately on a new NMEA start delimiter (recovers mid-line UART attach).
                self.buf.clear();
                self.buf.push(b);
            } else if self.buf.len() < MAX_RAW_LINE_BYTES {
                if !self.buf.is_empty() {
                    self.buf.push(b);
                }
            } else {
                // Oversized/corrupt line: drop fail-closed until the next `$`.
                self.buf.clear();
            }
        }
    }

    /// Convenience wrapper returning completed epochs as a `Vec`.
    pub fn push_bytes(&mut self, data: &[u8], now_mono_ms: u64) -> Vec<GnssEpoch> {
        let mut out = Vec::new();
        self.push_bytes_into(data, now_mono_ms, &mut out);
        out
    }

    /// Flush a pending epoch when no new NMEA sentence arrived for `>= idle_ms`
    /// (supports receivers that omit `$xxVTG`).
    pub fn flush_if_idle(&mut self, now_mono_ms: u64, idle_ms: u64, out: &mut Vec<GnssEpoch>) {
        let should_flush = self
            .pending
            .as_ref()
            .is_some_and(|p| now_mono_ms.saturating_sub(p.last_rx_mono_ms) >= idle_ms);
        if should_flush {
            if let Some(p) = self.pending.take() {
                out.push(p.finish());
            }
        }
    }

    /// Unconditionally flush any pending epoch (useful on clean shutdown or tests).
    pub fn flush_pending(&mut self, out: &mut Vec<GnssEpoch>) {
        if let Some(p) = self.pending.take() {
            out.push(p.finish());
        }
    }

    fn ingest_sentence(&mut self, sentence: &str, now_mono_ms: u64, out: &mut Vec<GnssEpoch>) {
        if sentence.len() > MAX_GNSS_NMEA_SENTENCE_BYTES {
            return;
        }
        let Some(body) = verify_nmea_checksum(sentence) else {
            return;
        };
        let mut fields = body.split(',');
        let Some(tag) = fields.next() else {
            return;
        };
        if tag.len() != 5 || !tag.bytes().all(|b| b.is_ascii_uppercase()) {
            return;
        }
        let kind = &tag[2..5];
        match kind {
            "RMC" => self.ingest_rmc(sentence, body, now_mono_ms, out),
            "GGA" => self.ingest_gga(sentence, body, now_mono_ms, out),
            "VTG" => self.ingest_vtg(sentence, body, now_mono_ms, out),
            "HDT" => self.ingest_hdt(sentence, body, now_mono_ms),
            "ZDA" => self.ingest_zda(sentence, now_mono_ms),
            _ => {} // Silently ignore $PSTM*, $GPGSA, $GPGSV, $GPTXT, etc.
        }
    }

    fn ensure_epoch_for_timestamp(
        &mut self,
        utc_hms: Option<&str>,
        slot_occupied: impl Fn(&PendingEpoch) -> bool,
        now_mono_ms: u64,
        out: &mut Vec<GnssEpoch>,
    ) -> &mut PendingEpoch {
        let need_new = match self.pending.as_ref() {
            None => true,
            Some(p) => {
                if slot_occupied(p) {
                    true
                } else {
                    match (p.utc_hms.as_deref(), utc_hms) {
                        (Some(prev), Some(cur)) if !prev.is_empty() && !cur.is_empty() => {
                            prev != cur
                        }
                        _ => false,
                    }
                }
            }
        };
        if need_new {
            if let Some(prev) = self.pending.take() {
                out.push(prev.finish());
            }
            let hms = utc_hms.filter(|s| !s.is_empty()).map(str::to_owned);
            self.pending = Some(PendingEpoch::new(now_mono_ms, hms));
        }
        let p = self.pending.as_mut().expect("pending epoch initialized");
        if p.utc_hms.is_none() {
            if let Some(hms) = utc_hms.filter(|s| !s.is_empty()) {
                p.utc_hms = Some(hms.to_owned());
            }
        }
        p.last_rx_mono_ms = now_mono_ms;
        p
    }

    fn ingest_rmc(
        &mut self,
        sentence: &str,
        body: &str,
        now_mono_ms: u64,
        out: &mut Vec<GnssEpoch>,
    ) {
        let parts: Vec<&str> = body.split(',').collect();
        if parts.len() < 10 {
            return;
        }
        let time_str = parts[1];
        let status = parts[2];
        let is_active = match status {
            "A" => true,
            "V" => false,
            _ => return,
        };
        let lat = parse_nmea_coord(parts[3], parts[4], true);
        let lon = parse_nmea_coord(parts[5], parts[6], false);
        let speed_cm_s = parse_knots_to_cm_s(parts[7]);
        let heading_mdeg = parse_heading_mdeg(parts[8]);
        let date_str = parts[9];

        let time_obs = self.time_parser.parse_sentence(sentence, now_mono_ms);
        let normalized_sentence = if is_active {
            time_obs
                .as_ref()
                .filter(|obs| obs.valid)
                .and_then(|obs| obs.utc_ms)
                .and_then(|utc_ms| normalize_rmc_rollover_sentence(body, date_str, utc_ms))
                .unwrap_or_else(|| sentence.to_owned())
        } else {
            sentence.to_owned()
        };

        let epoch = self.ensure_epoch_for_timestamp(
            Some(time_str),
            |p| p.nmea_rmc.is_some(),
            now_mono_ms,
            out,
        );
        epoch.rmc_valid = Some(is_active);
        epoch.nmea_rmc = Some(normalized_sentence);
        if let Some(obs) = time_obs {
            if obs.valid {
                epoch.utc_ms = obs.utc_ms;
            }
            epoch.time_obs = Some(obs);
        }
        if is_active {
            if let (Some(la), Some(lo)) = (lat, lon) {
                epoch.lat_e7 = Some(la);
                epoch.lon_e7 = Some(lo);
            }
            if let Some(s) = speed_cm_s {
                epoch.speed_cm_s.get_or_insert(s);
            }
            if let Some(h) = heading_mdeg {
                epoch.heading_mdeg.get_or_insert(h);
            }
        }
    }

    fn ingest_gga(
        &mut self,
        sentence: &str,
        body: &str,
        now_mono_ms: u64,
        out: &mut Vec<GnssEpoch>,
    ) {
        let parts: Vec<&str> = body.split(',').collect();
        if parts.len() < 12 {
            return;
        }
        let time_str = parts[1];
        let lat = parse_nmea_coord(parts[2], parts[3], true);
        let lon = parse_nmea_coord(parts[4], parts[5], false);
        let quality = match parts[6].parse::<u8>().ok() {
            Some(0) | None => GnssFixQuality::Invalid,
            Some(1) => GnssFixQuality::Gps,
            Some(2 | 4 | 5) => GnssFixQuality::Dgps,
            Some(6) => GnssFixQuality::DeadReckoning,
            Some(_) => GnssFixQuality::Gps,
        };
        let sats = parts[7].parse::<u8>().unwrap_or(0);
        let hdop_e2 = parse_hdop_e2(parts[8]);
        let alt_mm = parse_meters_to_mm(parts[9]);
        let geoid_sep_mm = parts.get(11).and_then(|s| parse_meters_to_mm(s));

        let epoch = self.ensure_epoch_for_timestamp(
            Some(time_str),
            |p| p.nmea_gga.is_some(),
            now_mono_ms,
            out,
        );
        epoch.gga_quality = Some(quality);
        epoch.satellites = sats;
        epoch.nmea_gga = Some(sentence.to_owned());
        if let Some(h) = hdop_e2 {
            epoch.hdop_e2 = Some(h);
        }
        if !matches!(quality, GnssFixQuality::Invalid) {
            if let (Some(la), Some(lo)) = (lat, lon) {
                epoch.lat_e7 = Some(la);
                epoch.lon_e7 = Some(lo);
            }
            if let Some(a) = alt_mm {
                epoch.alt_mm = Some(a);
            }
            if let Some(g) = geoid_sep_mm {
                epoch.geoid_sep_mm = Some(g);
            }
        }
    }

    fn ingest_vtg(
        &mut self,
        sentence: &str,
        body: &str,
        now_mono_ms: u64,
        out: &mut Vec<GnssEpoch>,
    ) {
        let parts: Vec<&str> = body.split(',').collect();
        if parts.len() < 8 {
            return;
        }
        let heading_mdeg = parse_heading_mdeg(parts[1]);
        // Prefer km/h field (index 7) for direct metric conversion, fall back to knots (index 5).
        let speed_cm_s = parse_kph_to_cm_s(parts[7]).or_else(|| parse_knots_to_cm_s(parts[5]));

        let Some(epoch) = self.pending.as_mut() else {
            return;
        };
        epoch.last_rx_mono_ms = now_mono_ms;
        epoch.nmea_vtg = Some(sentence.to_owned());
        if let Some(s) = speed_cm_s {
            epoch.speed_cm_s = Some(s);
        }
        if let Some(h) = heading_mdeg {
            // Do not overwrite an explicit true-heading $xxHDT if already present.
            if epoch.nmea_hdt.is_none() {
                epoch.heading_mdeg = Some(h);
            }
        }
        // ST Teseo II STA8088 (`RMC -> GGA -> VTG`) and u-blox (`GGA -> RMC -> VTG`) complete the
        // core navigation burst on `$xxVTG`: emit immediately with 0 ms idle wait!
        if epoch.nmea_rmc.is_some() && epoch.nmea_gga.is_some() {
            if let Some(done) = self.pending.take() {
                out.push(done.finish());
            }
        }
    }

    fn ingest_hdt(&mut self, sentence: &str, body: &str, now_mono_ms: u64) {
        let parts: Vec<&str> = body.split(',').collect();
        if parts.len() < 3 || parts[2] != "T" {
            return;
        }
        let Some(hdg) = parse_heading_mdeg(parts[1]) else {
            return;
        };
        let Some(epoch) = self.pending.as_mut() else {
            return;
        };
        epoch.last_rx_mono_ms = now_mono_ms;
        epoch.heading_mdeg = Some(hdg);
        epoch.nmea_hdt = Some(sentence.to_owned());
    }

    fn ingest_zda(&mut self, sentence: &str, now_mono_ms: u64) {
        let Some(obs) = self.time_parser.parse_sentence(sentence, now_mono_ms) else {
            return;
        };
        if let Some(epoch) = self.pending.as_mut() {
            epoch.last_rx_mono_ms = now_mono_ms;
            if obs.valid {
                epoch.utc_ms = obs.utc_ms;
            }
            epoch.time_obs = Some(obs);
        }
    }
}
