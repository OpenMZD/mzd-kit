// SPDX-License-Identifier: GPL-3.0-or-later
//! The car's built-in CD drive on the VIP link: [`DiscRequest`]s to frames, frames to [`DiscReport`]s.
//!
//! The layouts come from reading the stock firmware (`74.00.324A`; `libjcimod_cd` builds the
//! requests, `libjcimod_can` unpacks the reports) and are listed in `docs/VIP_SPI_MAP.md`. None of
//! them has been tried on a car yet. Messages about DVDs, parental locks, tests and software updates
//! are left out on purpose.

use crate::text::{latin1, readable, utf16};
use crate::vip::{
    VipMessage, MSG_CD_COMMAND, MSG_CD_FOLDER, MSG_CD_LIST_ENTRY, MSG_CD_LIST_REQ, MSG_CD_STATUS,
    MSG_CD_TEXT, MSG_CD_TEXT_AVAILABLE, MSG_CD_TEXT_REQ, MSG_CD_TIME, MSG_GENERIC_VIP_POLL_REQ,
    VBS_CMD_PREFIX,
};
use mzd_protocol::{
    DiscDrive, DiscEntry, DiscEntryKind, DiscFault, DiscKind, DiscPlayback, DiscRepeat, DiscShuffle,
};
use mzdd_core::disc::{DiscFolder, DiscNameKind, DiscPlace, DiscReport, DiscRequest, DiscStatus};

pub fn encode_disc_request(request: DiscRequest) -> VipMessage {
    let command =
        |what: u8, value: u8| VipMessage::new(MSG_CD_COMMAND, &[VBS_CMD_PREFIX, what, value]);
    match request {
        // Asks for the status that the VIP keeps, not the drive itself.
        DiscRequest::QueryStatus => {
            VipMessage::new(MSG_GENERIC_VIP_POLL_REQ, &MSG_CD_STATUS.to_le_bytes())
        }
        DiscRequest::Pause => command(0x60, 1),
        DiscRequest::Play => command(0x60, 2),
        DiscRequest::Next => command(0x60, 3),
        DiscRequest::Previous => command(0x60, 4),
        DiscRequest::FastForward => command(0x60, 5),
        DiscRequest::Rewind => command(0x60, 6),
        DiscRequest::Eject => command(0x60, 7),
        DiscRequest::SetRepeat(DiscRepeat::Track) => command(0x61, 1),
        DiscRequest::SetRepeat(DiscRepeat::Folder) => command(0x61, 2),
        DiscRequest::SetRepeat(DiscRepeat::Off) => command(0x61, 3),
        DiscRequest::SetShuffle(DiscShuffle::Folder) => command(0x62, 1),
        DiscRequest::SetShuffle(DiscShuffle::Disc) => command(0x62, 2),
        DiscRequest::SetShuffle(DiscShuffle::Off) => command(0x62, 3),
        DiscRequest::PlayTrack(track) => {
            let [lo, hi] = track.to_le_bytes();
            VipMessage::new(MSG_CD_COMMAND, &[VBS_CMD_PREFIX, 0x63, lo, hi])
        }
        DiscRequest::OpenFolder(DiscPlace::Root) => list_request(1, 1, 0, 0..0),
        DiscRequest::OpenFolder(DiscPlace::Parent) => list_request(2, 1, 0, 0..0),
        DiscRequest::OpenFolder(DiscPlace::Playing) => list_request(3, 1, 0, 0..0),
        DiscRequest::OpenFolder(DiscPlace::Inside(folder)) => list_request(4, 1, folder, 0..0),
        DiscRequest::ListTracks { from, to } => list_request(0, 2, 0, from..to.saturating_add(1)),
        DiscRequest::ListFolders { from, to } => list_request(0, 3, 0, from..to.saturating_add(1)),
        DiscRequest::QueryName(kind) => {
            VipMessage::new(MSG_CD_TEXT_REQ, &[VBS_CMD_PREFIX, 0x4f, name_code(kind)])
        }
    }
}

/// `place`: 0 = folder opened last, 1 = top, 2 = parent, 3 = playing, 4 = `folder` inside it.
/// `what`: 1 = open and count, 2 = names of the files, 3 = names of the folders.
fn list_request(place: u8, what: u8, folder: u16, range: std::ops::Range<u16>) -> VipMessage {
    let mut data = [VBS_CMD_PREFIX, 0xa7, place, what, 0, 0, 0, 0, 0, 0];
    data[4..6].copy_from_slice(&folder.to_le_bytes());
    data[6..8].copy_from_slice(&range.start.to_le_bytes());
    data[8..10].copy_from_slice(&range.end.to_le_bytes());
    VipMessage::new(MSG_CD_LIST_REQ, &data)
}

const fn name_code(kind: DiscNameKind) -> u8 {
    match kind {
        DiscNameKind::Track => 1,
        DiscNameKind::Artist => 3,
        DiscNameKind::Folder => 5,
        DiscNameKind::Disc => 6,
    }
}

/// Decodes the drive's messages and puts names together, which arrive in up to ten pieces.
#[derive(Debug, Default)]
pub struct DiscDecoder {
    text: Pieces,
    entry: Pieces,
    was_folder_change: bool,
}

impl DiscDecoder {
    pub fn decode(&mut self, msg: &VipMessage) -> Option<DiscReport> {
        let p = msg.payload_slice();
        // Like the stock unpacker: bit 0 of the mask says that the message counts, and then every
        // field has a fixed place.
        if p.first()? & 0x01 == 0 {
            return None;
        }
        match msg.msg_id {
            MSG_CD_STATUS => self.status(p),
            MSG_CD_TIME => time(p),
            MSG_CD_TEXT_AVAILABLE => {
                let has = |at: usize| p.get(at) == Some(&1);
                Some(DiscReport::NamesAvailable([has(3), has(5), has(7), has(8)]))
            }
            MSG_CD_TEXT => self.name(p),
            MSG_CD_FOLDER => {
                let fields = p.get(1..8)?;
                Some(DiscReport::Folder(DiscFolder {
                    is_root: fields[0] == 1,
                    number: u16_at(fields, 1),
                    tracks: u16_at(fields, 3),
                    folders: u16_at(fields, 5),
                }))
            }
            MSG_CD_LIST_ENTRY => self.list_entry(p),
            _ => None,
        }
    }

    fn status(&mut self, p: &[u8]) -> Option<DiscReport> {
        // The mask has a second byte here. Until byte 12 is 1 the drive is still starting.
        if p.len() < 13 || p[0] & 0x80 == 0 || p[12] != 1 {
            return None;
        }
        let operation = p[2];
        let (drive, playback) = match operation {
            // "No status" says as little as standby without a kind of disc.
            0 | 16 => (DiscDrive::Ready, Some(DiscPlayback::Stopped)),
            1 => (DiscDrive::Ejecting, None),
            // 11 and 12: the drive updates its software. Like the stock system, treat that as no
            // disc, so that nobody can disturb it.
            2 | 11 | 12 => (DiscDrive::Empty, None),
            3 | 4 => (DiscDrive::Loading, None),
            5 | 13..=15 => (DiscDrive::Ready, Some(DiscPlayback::Playing)),
            6 => (DiscDrive::Ready, Some(DiscPlayback::Paused)),
            7 => (DiscDrive::Ready, Some(DiscPlayback::Rewind)),
            8 => (DiscDrive::Ready, Some(DiscPlayback::FastForward)),
            9 | 10 => (DiscDrive::Ready, None),
            _ => return None,
        };
        let fault = match (p[5], p[6]) {
            // Nobody has built playback of DVDs, and there will be none.
            (_, 3 | 4) | (2..=4, _) => DiscFault::Unsupported,
            // 6: asked to eject without a disc.
            (0 | 6, _) => DiscFault::None,
            (1, _) => DiscFault::Unreadable,
            (5, _) => DiscFault::TooHot,
            _ => DiscFault::Other,
        };
        let has_disc = matches!(drive, DiscDrive::Loading | DiscDrive::Ready);
        let folder_change = operation == 10;
        let folder_changed = folder_change && !self.was_folder_change;
        self.was_folder_change = folder_change;
        Some(DiscReport::Status(DiscStatus {
            drive: if has_disc && fault != DiscFault::None {
                DiscDrive::Fault
            } else {
                drive
            },
            fault,
            kind: match p[6] {
                _ if operation == 0 => DiscKind::Unknown,
                1 => DiscKind::Audio,
                2 => DiscKind::Data,
                _ => DiscKind::Unknown,
            },
            playback,
            repeat: DiscRepeat::try_from(p[7]).unwrap_or_default(),
            shuffle: DiscShuffle::try_from(p[8]).unwrap_or_default(),
            folder_changed,
        }))
    }

    fn name(&mut self, p: &[u8]) -> Option<DiscReport> {
        let (piece, last) = (*p.get(1)?, *p.get(2)? == 1);
        let text = if piece == 0 {
            self.text.begin(*p.get(3)?, *p.get(4)?, 0);
            field(p, 6..10)
        } else if piece == LAST_PIECE {
            field(p, 3..7)
        } else {
            field(p, 3..10)
        };
        let name = self.text.add(piece, last, text)?;
        let kind = DiscNameKind::ALL
            .into_iter()
            .find(|k| name_code(*k) == self.text.what)?;
        Some(DiscReport::Name(kind, name))
    }

    fn list_entry(&mut self, p: &[u8]) -> Option<DiscReport> {
        let (piece, last) = (*p.get(1)?, *p.get(3)? == 1);
        let text = if piece == 0 {
            let fields = p.get(2..9)?;
            self.entry.begin(fields[2], fields[0], u16_at(fields, 3));
            field(p, 9..11)
        } else if piece == LAST_PIECE {
            field(p, 4..10)
        } else {
            field(p, 4..11)
        };
        let name = self.entry.add(piece, last, text)?;
        Some(DiscReport::Entry(DiscEntry {
            kind: match self.entry.what {
                0 => DiscEntryKind::Track,
                1 => DiscEntryKind::Folder,
                _ => return None,
            },
            index: self.entry.index,
            name: name.unwrap_or_default(),
        }))
    }
}

fn time(p: &[u8]) -> Option<DiscReport> {
    let elapsed = p.get(7..10)?;
    // 0xFF and the like: no time.
    if elapsed.iter().any(|&v| v > 99) {
        return None;
    }
    let [h, m, s] = [elapsed[0], elapsed[1], elapsed[2]].map(u32::from);
    Some(DiscReport::Time {
        track: u16_at(p, 1),
        elapsed_s: h * 3_600 + m * 60 + s,
    })
}

fn u16_at(p: &[u8], at: usize) -> u16 {
    u16::from_le_bytes([p[at], p[at + 1]])
}

/// As much of a text field as the message has.
fn field(p: &[u8], at: std::ops::Range<usize>) -> &[u8] {
    let end = at.end.min(p.len());
    p.get(at.start..end).unwrap_or_default()
}

const LAST_PIECE: u8 = 9;

/// A text of at most 64 bytes on its way. The first piece says what it is.
#[derive(Debug, Default)]
struct Pieces {
    encoding: u8,
    what: u8,
    index: u16,
    bytes: Vec<u8>,
    /// 0 = waiting for a first piece.
    next: u8,
}

impl Pieces {
    fn begin(&mut self, encoding: u8, what: u8, index: u16) {
        *self = Self {
            encoding,
            what,
            index,
            ..Self::default()
        };
    }

    /// Returns the text once it is complete. If a piece is missing, the rest is dropped.
    fn add(&mut self, piece: u8, last: bool, bytes: &[u8]) -> Option<Option<String>> {
        if piece != self.next || piece > LAST_PIECE {
            self.next = 0;
            return None;
        }
        self.bytes.extend_from_slice(bytes);
        if !last && piece < LAST_PIECE {
            self.next = piece + 1;
            return None;
        }
        self.next = 0;
        Some(readable_text(&self.bytes, self.encoding))
    }
}

fn readable_text(bytes: &[u8], encoding: u8) -> Option<String> {
    readable(&match encoding {
        0 => shift_jis(bytes),
        1 => latin1(bytes),
        2 | 3 => String::from_utf8_lossy(bytes).into_owned(),
        4 => utf16(bytes, u16::from_be_bytes),
        5 => utf16(bytes, u16::from_le_bytes),
        _ => return None,
    })
}

/// Only the part that is ASCII; every other character becomes U+FFFD.
fn shift_jis(bytes: &[u8]) -> String {
    let mut text = String::new();
    let mut rest = bytes.iter();
    while let Some(&b) = rest.next() {
        if b.is_ascii() {
            text.push(char::from(b));
            continue;
        }
        if matches!(b, 0x81..=0x9f | 0xe0..=0xfc) {
            rest.next();
        }
        text.push(char::REPLACEMENT_CHARACTER);
    }
    text
}

#[cfg(test)]
mod tests;
