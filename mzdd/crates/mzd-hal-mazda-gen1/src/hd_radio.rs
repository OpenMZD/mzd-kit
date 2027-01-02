// SPDX-License-Identifier: GPL-3.0-or-later
//! HD Radio on the VIP link: [`HdRadioRequest`]s to frames, the tuner's frames to
//! [`HdRadioReport`]s.
//!
//! Like for the [CD drive](crate::disc), the layouts come from reading the stock firmware
//! (`74.00.324A`; `libjcimod_radio` builds the requests, `libjcimod_can` unpacks the reports) and are
//! listed in `docs/VIP_SPI_MAP.md`. None of them has been compared with frames from a car.

use crate::text::{latin1, readable, utf16};
use crate::vip::{
    VipMessage, MSG_HD_NEWS, MSG_HD_SONG, MSG_HD_SONG_REQ, MSG_HD_STATION, MSG_HD_STATION_REQ,
    MSG_HD_STATUS, MSG_RADIO_FEATURES, VBS_CMD_PREFIX,
};
use mzdd_core::hd_radio::{HdRadioReport, HdRadioRequest, HdReception, HdText};

pub fn encode_hd_radio_request(request: HdRadioRequest) -> VipMessage {
    let (id, what, value) = match request {
        HdRadioRequest::SetOn(on) => (MSG_RADIO_FEATURES, 0x16, if on { 2 } else { 1 }),
        HdRadioRequest::QueryText(HdText::Station) => (MSG_HD_STATION_REQ, 0x4b, 0xff),
        HdRadioRequest::QueryText(HdText::Title) => (MSG_HD_SONG_REQ, 0x53, 0),
        HdRadioRequest::QueryText(HdText::Artist) => (MSG_HD_SONG_REQ, 0x53, 1),
        HdRadioRequest::QueryText(HdText::Album) => (MSG_HD_SONG_REQ, 0x53, 2),
    };
    VipMessage::new(id, &[VBS_CMD_PREFIX, what, value])
}

/// Decodes what the tuner says about HD Radio, and puts texts together, which arrive in pieces.
#[derive(Debug, Default)]
pub struct HdRadioDecoder {
    song: Pieces,
    station: Pieces,
}

impl HdRadioDecoder {
    pub fn decode(&mut self, msg: &VipMessage) -> Option<HdRadioReport> {
        let p = msg.payload_slice();
        let (&mask, fields) = p.split_first()?;
        if msg.msg_id == MSG_HD_STATUS {
            return status(mask, fields);
        }
        if mask & 0x01 == 0 {
            return None;
        }
        match msg.msg_id {
            MSG_HD_NEWS => {
                let flags = fields.get(1..5)?;
                let news = [0, 1, 2, 3].map(|i| flags[i] == 1);
                news.contains(&true).then_some(HdRadioReport::News(news))
            }
            MSG_HD_SONG => self.song(fields),
            MSG_HD_STATION => self.station(fields),
            _ => None,
        }
    }

    /// Always 19 pieces for 128 characters, however long the text is.
    fn song(&mut self, fields: &[u8]) -> Option<HdRadioReport> {
        let piece = *fields.first()?;
        let text = match piece {
            0 => {
                self.song.begin(*fields.get(3)?);
                self.song.len = usize::from(*fields.get(5)?);
                fields.get(6..10)?
            }
            1..=17 => fields.get(1..8)?,
            _ => fields.get(1..6)?,
        };
        let text = self.song.add(piece, 18, text)?;
        let kind = match self.song.what {
            0 => HdText::Title,
            1 => HdText::Artist,
            2 => HdText::Album,
            _ => return None,
        };
        let text = &text[..self.song.len.min(text.len())];
        Some(HdRadioReport::Text(kind, readable(&latin1(text))))
    }

    /// Two pieces for 12 bytes.
    fn station(&mut self, fields: &[u8]) -> Option<HdRadioReport> {
        let piece = *fields.first()?;
        let text = match piece {
            0 => {
                self.station.begin(*fields.get(4)?);
                fields.get(5..10)?
            }
            _ => fields.get(1..8)?,
        };
        let text = self.station.add(piece, 1, text)?;
        let text = match self.station.what {
            0 => latin1(&text),
            _ => utf16(&text, u16::from_le_bytes),
        };
        Some(HdRadioReport::Text(HdText::Station, readable(&text)))
    }
}

/// The mask says which of the two parts are there. The second one moves up if the first is not.
fn status(mask: u8, fields: &[u8]) -> Option<HdRadioReport> {
    let (on, rest) = match mask & 0x01 {
        0 => (None, fields),
        _ => {
            let (&on, rest) = fields.split_first()?;
            ((on < 2).then_some(on == 1), rest)
        }
    };
    let reception = match mask & 0x02 {
        0 => None,
        _ => reception(rest.get(..13)?),
    };
    (on.is_some() || reception.is_some()).then_some(HdRadioReport::Status { on, reception })
}

fn reception(p: &[u8]) -> Option<HdReception> {
    let (channel, error) = (p[3], p[12]);
    if error != 0 || channel > 7 {
        return None;
    }
    // One byte for each channel, from HD8 down to HD1.
    let channels = p[4..12]
        .iter()
        .fold(0, |bits, &exists| bits << 1 | u8::from(exists == 1));
    Some(HdReception {
        digital: p[0] == 1,
        in_hd: p[1] == 1,
        // HD1 goes on with the analog sound.
        lost: p[2] == 1 && channel > 0,
        channel: channel + 1,
        channels,
    })
}

/// A text on its way. If a piece is missing, the rest is dropped.
#[derive(Debug, Default)]
struct Pieces {
    /// Kind or encoding, from the first piece.
    what: u8,
    len: usize,
    bytes: Vec<u8>,
    /// 0 = waiting for a first piece.
    next: u8,
}

impl Pieces {
    fn begin(&mut self, what: u8) {
        *self = Self {
            what,
            ..Self::default()
        };
    }

    /// Returns the text with its last piece.
    fn add(&mut self, piece: u8, last: u8, text: &[u8]) -> Option<Vec<u8>> {
        if piece != self.next {
            self.next = 0;
            return None;
        }
        self.bytes.extend_from_slice(text);
        self.next = if piece == last { 0 } else { piece + 1 };
        (piece == last).then(|| std::mem::take(&mut self.bytes))
    }
}

#[cfg(test)]
mod tests;
