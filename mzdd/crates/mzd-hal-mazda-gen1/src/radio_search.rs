// SPDX-License-Identifier: GPL-3.0-or-later
//! The tuner's own search on the VIP link: [`RadioSearchRequest`]s to frames, its list of stations
//! to [`ListedStation`]s.
//!
//! Like for [HD Radio](crate::hd_radio), the layouts come from reading the stock firmware
//! (`74.00.324A`; `libjcimod_radio` and `libjcimod_can` build the requests, `libjcimod_can` unpacks
//! the list) and are listed in `docs/VIP_SPI_MAP.md`. The list works in a 2016 CX-5. How the tuner
//! reports what it does has not been compared with frames from a car, so [`TunerLog`] keeps some for
//! the flight recorder.

use crate::text::{latin1, readable};
use crate::vip::{
    VipMessage, MSG_HD_NEWS, MSG_HD_SONG, MSG_HD_STATION, MSG_HD_STATUS, MSG_RADIO_CONTROL,
    MSG_RADIO_LIST_ENTRY, MSG_RADIO_LIST_REQ, MSG_RADIO_RECEPTION, MSG_RADIO_TUNE_SEEK,
    MSG_RDS_STATUS, MSG_TUNER_STATUS, VBS_CMD_PREFIX,
};
use mzd_protocol::RadioBand;
use mzdd_core::bus::{format_hex_bytes, HwBusEvent};
use mzdd_core::radio_search::{ListedStation, RadioSearchRequest};
use std::collections::BTreeMap;

pub fn encode_radio_search_request(request: RadioSearchRequest) -> VipMessage {
    let (id, what, value) = match request {
        RadioSearchRequest::StopSeek => (MSG_RADIO_TUNE_SEEK, 0x03, 1),
        RadioSearchRequest::List(on) => (MSG_RADIO_CONTROL, 0x11, if on { 1 } else { 3 }),
        RadioSearchRequest::Station { band, number } => {
            let band = match band {
                RadioBand::Am => 1,
                RadioBand::Fm => 2,
            };
            return VipMessage::new(MSG_RADIO_LIST_REQ, &[VBS_CMD_PREFIX, 0x3f, band, number]);
        }
    };
    VipMessage::new(id, &[VBS_CMD_PREFIX, what, value])
}

/// Puts a station of the list together, which arrives in three pieces.
#[derive(Debug, Default)]
pub struct StationDecoder {
    station: Option<ListedStation>,
    name: Vec<u8>,
}

impl StationDecoder {
    pub fn decode(&mut self, payload: &[u8]) -> Option<ListedStation> {
        let &[mask, piece, ref fields @ ..] = payload else {
            return None;
        };
        if mask & 0x01 == 0 {
            return None;
        }
        match (piece, fields) {
            (0, &[band, number, channel_lo, channel_hi, ..]) => {
                let band = match band {
                    1 => Some(RadioBand::Am),
                    2 => Some(RadioBand::Fm),
                    _ => None,
                };
                self.name.clear();
                self.station = band.map(|band| ListedStation {
                    band,
                    number,
                    channel: u16::from_le_bytes([channel_lo, channel_hi]),
                    name: None,
                });
                None
            }
            (1, name) if name.len() == 7 && self.name.is_empty() => {
                self.name.extend_from_slice(name);
                None
            }
            (2, &[last, ..]) => {
                let mut station = self.station.take()?;
                let mut name = std::mem::take(&mut self.name);
                if name.len() == 7 {
                    name.push(last);
                    station.name = readable(&latin1(&name));
                }
                Some(station)
            }
            _ => None,
        }
    }
}

const LOGGED: [u16; 8] = [
    MSG_RADIO_LIST_ENTRY,
    MSG_RADIO_RECEPTION,
    MSG_RDS_STATUS,
    MSG_TUNER_STATUS,
    MSG_HD_STATUS,
    MSG_HD_NEWS,
    MSG_HD_SONG,
    MSG_HD_STATION,
];
/// The flight recorder has little room, and the start of the car must stay in it.
const LINES_EACH: u8 = 25;

/// What the tuner says, as it came. Repetitions are left out, and so is all that comes too often.
#[derive(Debug, Default)]
pub struct TunerLog {
    seen: BTreeMap<u16, (u8, Vec<u8>)>,
}

impl TunerLog {
    pub fn note(&mut self, msg: &VipMessage) -> Option<HwBusEvent> {
        if !LOGGED.contains(&msg.msg_id) {
            return None;
        }
        let payload = msg.payload_slice();
        let mut key = payload.to_vec();
        if msg.msg_id == MSG_TUNER_STATUS && key.len() == 13 {
            // Not each channel that it only passes, and not each word of a name that keeps changing.
            let has_name = key[5..].iter().any(|&b| b > b' ');
            if !matches!(key[1], 1 | 8) {
                key[3..5].fill(0);
            }
            key.truncate(5);
            key.push(u8::from(has_name));
        }
        let (lines, last) = self.seen.entry(msg.msg_id).or_default();
        if *lines == LINES_EACH || *last == key {
            return None;
        }
        *lines += 1;
        *last = key;
        let hex = format_hex_bytes(payload);
        Some(HwBusEvent::TunerRaw(format!("rx {:04x}:{hex}", msg.msg_id)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::vip::{encode_hw_command, VipLinkState};
    use mzdd_core::bus::HwBusCommand;
    use mzdd_core::radio_search::TunerMode;

    fn pieces(band: u8, number: u8, channel: u16, name: &[u8; 8]) -> [VipMessage; 3] {
        let [lo, hi] = channel.to_le_bytes();
        let message = |p: &[u8]| VipMessage::new(MSG_RADIO_LIST_ENTRY, p);
        [
            message(&[0x01, 0, band, number, lo, hi, 0x34, 0x12, 0]),
            message(&[&[0x01, 1], &name[..7]].concat()),
            message(&[0x01, 2, name[7]]),
        ]
    }

    #[test]
    fn requests_look_like_those_of_the_stock_system() {
        for (request, id, payload) in [
            (RadioSearchRequest::StopSeek, 0x0192, &[0xa0, 0x03, 1][..]),
            (RadioSearchRequest::List(true), 0x0182, &[0xa0, 0x11, 1]),
            (RadioSearchRequest::List(false), 0x0182, &[0xa0, 0x11, 3]),
            (
                RadioSearchRequest::Station {
                    band: RadioBand::Fm,
                    number: 1,
                },
                0x0193,
                &[0xa0, 0x3f, 2, 1],
            ),
            (
                RadioSearchRequest::Station {
                    band: RadioBand::Am,
                    number: 10,
                },
                0x0193,
                &[0xa0, 0x3f, 1, 10],
            ),
        ] {
            let msg = encode_hw_command(HwBusCommand::RadioSearch(request));
            assert_eq!((msg.msg_id, msg.payload_slice()), (id, payload));
        }
    }

    #[test]
    fn a_station_is_complete_with_its_third_piece() {
        let mut link = VipLinkState::new();
        let mut listed = |messages: &[VipMessage]| -> Vec<ListedStation> {
            let events = messages.iter().flat_map(|m| link.handle_rx(*m, 0));
            events
                .filter_map(|e| match e {
                    HwBusEvent::ListedStation(s) => Some(s),
                    _ => None,
                })
                .collect()
        };
        let station = |band, number, channel, name: Option<&str>| ListedStation {
            band,
            number,
            channel,
            name: name.map(str::to_owned),
        };
        let kiss = pieces(2, 1, 36, b"KISS FM ");
        assert_eq!(listed(&kiss[..2]), []);
        assert_eq!(
            listed(&kiss[2..]),
            [station(RadioBand::Fm, 1, 36, Some("KISS FM"))]
        );
        assert_eq!(
            listed(&pieces(1, 2, 49, b"        ")),
            [station(RadioBand::Am, 2, 49, None)]
        );
        assert_eq!(
            listed(&pieces(2, 3, 0, &[0; 8])),
            [station(RadioBand::Fm, 3, 0, None)]
        );
        // A name that lost a piece is no name; a band that nobody knows is no station.
        assert_eq!(
            listed(&[kiss[0], kiss[2]]),
            [station(RadioBand::Fm, 1, 36, None)]
        );
        assert_eq!(listed(&pieces(7, 1, 36, b"KISS FM ")), []);
        assert_eq!(listed(&kiss[1..]), []);
    }

    #[test]
    fn half_messages_do_no_harm() {
        let mut decoder = StationDecoder::default();
        for first in 0..=u8::MAX {
            for piece in 0..=u8::MAX {
                for len in 0..=9 {
                    let payload = [first, piece, 2, 1, 36, 0, 0, 0, 0];
                    let _ = decoder.decode(&payload[..len]);
                }
            }
        }
    }

    #[test]
    fn the_recorder_gets_each_station_once_and_not_every_channel_on_the_way() {
        let mut link = VipLinkState::new();
        let mut raw = |mode, channel: u8, name: &[u8; 8]| -> Vec<String> {
            let payload = [&[0x07, mode, 0, channel, 0], &name[..]].concat();
            let events = link.handle_rx(VipMessage::new(MSG_TUNER_STATUS, &payload), 0);
            assert!(events.iter().any(
                |e| matches!(e, HwBusEvent::TunerChannel { mode: m, .. } if *m == match mode {
                    1 => TunerMode::Settled,
                    6 => TunerMode::Seeking,
                    _ => TunerMode::Other,
                })
            ));
            events
                .into_iter()
                .filter_map(|e| match e {
                    HwBusEvent::TunerRaw(message) => Some(message),
                    _ => None,
                })
                .collect()
        };
        assert_eq!(
            raw(1, 12, b"        "),
            ["rx 0198:0701000c002020202020202020"]
        );
        assert!(raw(1, 12, b"        ").is_empty());
        assert_eq!(raw(1, 12, b"KEXA    ").len(), 1);
        assert!(raw(1, 12, b"NOW ON: ").is_empty());
        assert_eq!(raw(6, 13, b"        ").len(), 1);
        for channel in 14..40 {
            assert!(raw(6, channel, b"        ").is_empty());
        }
        for channel in 40..100 {
            let _ = raw(8, channel, b"        ");
        }
        assert!(raw(1, 12, b"        ").is_empty(), "enough is enough");
    }
}
