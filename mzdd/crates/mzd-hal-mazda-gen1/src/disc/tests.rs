// SPDX-License-Identifier: GPL-3.0-or-later

use super::*;
use crate::vip::{encode_hw_command, VipLinkState, MSG_SYS_HELLO};
use mzd_protocol::{DiscNames, HalEvent};
use mzdd_core::engine::{EngineConfig, MzdCoreEngine};
use mzdd_core::reverse::DualSourceReverse;
use std::sync::Arc;

fn decode(decoder: &mut DiscDecoder, id: u16, payload: &[u8]) -> Option<DiscReport> {
    decoder.decode(&VipMessage::new(id, payload))
}

#[test]
fn requests_have_the_layout_of_the_stock_system() {
    use DiscRequest as R;
    let wire = |request| {
        let msg = encode_disc_request(request);
        (msg.msg_id, msg.payload_slice().to_vec())
    };
    for (request, id, bytes) in [
        (R::QueryStatus, 0x01d5, &[0xa4, 0x01][..]),
        (R::Pause, 0x01a2, &[0xa0, 0x60, 1]),
        (R::Play, 0x01a2, &[0xa0, 0x60, 2]),
        (R::Next, 0x01a2, &[0xa0, 0x60, 3]),
        (R::Previous, 0x01a2, &[0xa0, 0x60, 4]),
        (R::FastForward, 0x01a2, &[0xa0, 0x60, 5]),
        (R::Rewind, 0x01a2, &[0xa0, 0x60, 6]),
        (R::Eject, 0x01a2, &[0xa0, 0x60, 7]),
        (R::SetRepeat(DiscRepeat::Track), 0x01a2, &[0xa0, 0x61, 1]),
        (R::SetRepeat(DiscRepeat::Folder), 0x01a2, &[0xa0, 0x61, 2]),
        (R::SetRepeat(DiscRepeat::Off), 0x01a2, &[0xa0, 0x61, 3]),
        (R::SetShuffle(DiscShuffle::Folder), 0x01a2, &[0xa0, 0x62, 1]),
        (R::SetShuffle(DiscShuffle::Disc), 0x01a2, &[0xa0, 0x62, 2]),
        (R::SetShuffle(DiscShuffle::Off), 0x01a2, &[0xa0, 0x62, 3]),
        (R::PlayTrack(0x0102), 0x01a2, &[0xa0, 0x63, 0x02, 0x01]),
        (
            R::OpenFolder(DiscPlace::Root),
            0x018e,
            &[0xa0, 0xa7, 1, 1, 0, 0, 0, 0, 0, 0],
        ),
        (
            R::OpenFolder(DiscPlace::Parent),
            0x018e,
            &[0xa0, 0xa7, 2, 1, 0, 0, 0, 0, 0, 0],
        ),
        (
            R::OpenFolder(DiscPlace::Playing),
            0x018e,
            &[0xa0, 0xa7, 3, 1, 0, 0, 0, 0, 0, 0],
        ),
        (
            R::OpenFolder(DiscPlace::Inside(3)),
            0x018e,
            &[0xa0, 0xa7, 4, 1, 3, 0, 0, 0, 0, 0],
        ),
        // The end is the first one that is not wanted.
        (
            R::ListTracks { from: 1, to: 300 },
            0x018e,
            &[0xa0, 0xa7, 0, 2, 0, 0, 1, 0, 0x2d, 0x01],
        ),
        (
            R::ListFolders { from: 2, to: 5 },
            0x018e,
            &[0xa0, 0xa7, 0, 3, 0, 0, 2, 0, 6, 0],
        ),
        (R::QueryName(DiscNameKind::Track), 0x01a8, &[0xa0, 0x4f, 1]),
        (R::QueryName(DiscNameKind::Artist), 0x01a8, &[0xa0, 0x4f, 3]),
        (R::QueryName(DiscNameKind::Folder), 0x01a8, &[0xa0, 0x4f, 5]),
        (R::QueryName(DiscNameKind::Disc), 0x01a8, &[0xa0, 0x4f, 6]),
    ] {
        assert_eq!(wire(request), (id, bytes.to_vec()), "{request:?}");
    }
}

/// `0x01A4` with this operation, error, kind of disc, repeat and random.
fn status_frame([operation, error, kind, repeat, random]: [u8; 5]) -> [u8; 16] {
    let mut p = [0; 16];
    (p[0], p[1], p[12]) = (0xff, 0x03, 1);
    (p[2], p[5], p[6], p[7], p[8]) = (operation, error, kind, repeat, random);
    p
}

fn status(fields: [u8; 5]) -> DiscStatus {
    match decode(
        &mut DiscDecoder::default(),
        MSG_CD_STATUS,
        &status_frame(fields),
    ) {
        Some(DiscReport::Status(status)) => status,
        other => panic!("{fields:?}: {other:?}"),
    }
}

#[test]
fn status_says_what_the_drive_does() {
    use DiscPlayback::{FastForward, Paused, Playing, Rewind, Stopped};
    for (operation, drive, playback) in [
        (1, DiscDrive::Ejecting, None),
        (2, DiscDrive::Empty, None),
        (3, DiscDrive::Loading, None),
        (4, DiscDrive::Loading, None),
        (5, DiscDrive::Ready, Some(Playing)),
        (6, DiscDrive::Ready, Some(Paused)),
        (7, DiscDrive::Ready, Some(Rewind)),
        (8, DiscDrive::Ready, Some(FastForward)),
        (9, DiscDrive::Ready, None),
        (10, DiscDrive::Ready, None),
        (11, DiscDrive::Empty, None),
        (12, DiscDrive::Empty, None),
        (13, DiscDrive::Ready, Some(Playing)),
        (16, DiscDrive::Ready, Some(Stopped)),
    ] {
        let s = status([operation, 0, 1, 0, 0]);
        assert_eq!((s.drive, s.playback), (drive, playback), "{operation}");
        assert_eq!(s.fault, DiscFault::None);
        assert_eq!(s.kind, DiscKind::Audio);
    }
    let s = status([5, 0, 2, 2, 1]);
    assert_eq!(s.kind, DiscKind::Data);
    assert_eq!(s.repeat, DiscRepeat::Folder);
    assert_eq!(s.shuffle, DiscShuffle::Folder);

    // The drive has nothing to say about a disc.
    for fields in [[0, 0, 1, 0, 0], [16, 0, 0, 0, 0]] {
        let s = status(fields);
        assert_eq!(s.drive, DiscDrive::Ready);
        assert_eq!(s.kind, DiscKind::Unknown);
        assert_eq!(s.playback, Some(Stopped));
    }
}

#[test]
fn status_says_why_a_disc_cannot_be_played() {
    for (error, kind, fault) in [
        (1, 0, DiscFault::Unreadable),
        (2, 0, DiscFault::Unsupported),
        (5, 1, DiscFault::TooHot),
        (77, 1, DiscFault::Other),
        // A DVD.
        (0, 3, DiscFault::Unsupported),
        (0, 4, DiscFault::Unsupported),
    ] {
        let s = status([4, error, kind, 0, 0]);
        assert_eq!((s.drive, s.fault), (DiscDrive::Fault, fault), "{error}");
    }
    // The disc is on its way out: that counts more than what was wrong with it.
    assert_eq!(status([1, 1, 0, 0, 0]).drive, DiscDrive::Ejecting);
    assert_eq!(status([2, 1, 0, 0, 0]).drive, DiscDrive::Empty);
    // The eject button was pressed without a disc.
    assert_eq!(status([2, 6, 0, 0, 0]).fault, DiscFault::None);
}

#[test]
fn status_that_says_nothing_is_ignored() {
    let mut decoder = DiscDecoder::default();
    let valid = status_frame([5, 0, 1, 0, 0]);
    let mut starting = valid;
    starting[12] = 0;
    let mut masked = valid;
    masked[0] = 0xfe;
    let mut short_mask = valid;
    short_mask[0] = 0x7f;
    for p in [&starting[..], &masked, &short_mask, &valid[..12], &[]] {
        assert_eq!(decode(&mut decoder, MSG_CD_STATUS, p), None, "{p:02x?}");
    }
    assert_eq!(
        decode(&mut decoder, MSG_CD_STATUS, &status_frame([99, 0, 1, 0, 0])),
        None
    );
}

#[test]
fn a_folder_change_is_reported_once() {
    let mut decoder = DiscDecoder::default();
    let mut changed = |operation| {
        let frame = status_frame([operation, 0, 2, 0, 0]);
        match decode(&mut decoder, MSG_CD_STATUS, &frame) {
            Some(DiscReport::Status(s)) => s.folder_changed,
            other => panic!("{other:?}"),
        }
    };
    assert_eq!(
        [5, 10, 10, 5, 10].map(&mut changed),
        [false, true, false, false, true]
    );
}

#[test]
fn time_and_folder_have_fixed_places() {
    let mut decoder = DiscDecoder::default();
    assert_eq!(
        decode(
            &mut decoder,
            MSG_CD_TIME,
            &[0x01, 0x04, 0x01, 0, 0, 59, 59, 1, 2, 3]
        ),
        Some(DiscReport::Time {
            track: 0x0104,
            elapsed_s: 3_723,
        })
    );
    for p in [
        &[0x01, 1, 0, 0, 0, 3, 30, 0xff, 0xff, 0xff][..],
        &[0x00, 1, 0, 0, 0, 3, 30, 0, 0, 1],
        &[0x01, 1, 0, 0, 0, 3, 30, 0, 0],
    ] {
        assert_eq!(decode(&mut decoder, MSG_CD_TIME, p), None);
    }
    assert_eq!(
        decode(
            &mut decoder,
            MSG_CD_FOLDER,
            &[0x01, 1, 7, 0, 0x2c, 0x01, 3, 0]
        ),
        Some(DiscReport::Folder(DiscFolder {
            number: 7,
            folders: 3,
            tracks: 300,
            is_root: true,
        }))
    );
    assert_eq!(
        decode(
            &mut decoder,
            MSG_CD_TEXT_AVAILABLE,
            &[0x01, 0, 0, 1, 1, 0, 1, 0, 1]
        ),
        Some(DiscReport::NamesAvailable([true, false, false, true]))
    );
}

/// `text` in pieces for `0x0181`, as the stock system puts them together.
fn name_pieces(encoding: u8, what: u8, text: &[u8]) -> Vec<Vec<u8>> {
    let mut rest = text;
    let mut pieces = Vec::new();
    for piece in 0..=LAST_PIECE {
        let room = match piece {
            0 | LAST_PIECE => 4,
            _ => 7,
        };
        let (now, later) = rest.split_at(rest.len().min(room));
        rest = later;
        let mut p = vec![0x01, piece, u8::from(rest.is_empty())];
        if piece == 0 {
            p.extend([encoding, what, 0]);
        }
        p.extend(now);
        p.resize(10, 0);
        pieces.push(p);
        if rest.is_empty() {
            break;
        }
    }
    pieces
}

/// Send the name of a track, and return what comes out at the end.
fn send_name(decoder: &mut DiscDecoder, encoding: u8, text: &[u8]) -> Option<DiscReport> {
    let pieces = name_pieces(encoding, 1, text);
    let (last, before) = pieces.split_last().unwrap();
    for p in before {
        assert_eq!(decode(decoder, MSG_CD_TEXT, p), None, "not complete yet");
    }
    decode(decoder, MSG_CD_TEXT, last)
}

fn name_of(encoding: u8, text: &[u8]) -> Option<String> {
    match send_name(&mut DiscDecoder::default(), encoding, text) {
        Some(DiscReport::Name(DiscNameKind::Track, name)) => name,
        other => panic!("{other:?}"),
    }
}

#[test]
fn names_are_put_together_from_their_pieces() {
    for text in ["A", "Four", "Eleven char", "A name that needs a few pieces"] {
        assert_eq!(name_of(3, text.as_bytes()).as_deref(), Some(text));
    }
    let longest = "x".repeat(64);
    assert_eq!(name_of(2, longest.as_bytes()), Some(longest));
}

/// The whole way between the car's messages and a Guest. In a try from USB, the drive has told
/// Mazda's system which names there are, and it does not tell us again.
#[test]
fn the_names_of_a_disc_that_was_there_before_us_arrive() {
    let answers_to = |request: &VipMessage| -> Vec<VipMessage> {
        let name = match (request.msg_id, request.payload_slice()) {
            (0x01d5, [0xa4, 0x01]) => {
                return vec![VipMessage::new(
                    MSG_CD_STATUS,
                    &status_frame([5, 0, 1, 0, 0]),
                )]
            }
            (0x01a8, [0xa0, 0x4f, 1]) => (1, "Test Tone Tango"),
            (0x01a8, [0xa0, 0x4f, 3]) => (3, "The Placeholders"),
            (0x01a8, [0xa0, 0x4f, 6]) => (6, "Sample Disc One"),
            _ => return Vec::new(),
        };
        name_pieces(2, name.0, name.1.as_bytes())
            .iter()
            .map(|p| VipMessage::new(MSG_CD_TEXT, p))
            .collect()
    };

    let mut link = VipLinkState::new();
    let mut engine =
        MzdCoreEngine::new(EngineConfig::default(), Arc::new(DualSourceReverse::new()));
    let mut incoming = vec![VipMessage::empty(MSG_SYS_HELLO)];
    let mut names = DiscNames::default();
    for now in (0..10_000).step_by(100) {
        if now % 1_000 == 0 {
            let second = (now / 1_000) as u8;
            let time = [0x01, 1, 0, 0, 0, 3, 7, 0, 0, second];
            incoming.push(VipMessage::new(MSG_CD_TIME, &time));
        }
        for message in std::mem::take(&mut incoming) {
            let _ = engine.on_bus_events(&link.handle_rx(message, now), now);
        }
        let out = engine.tick(now);
        for event in out.hal_events {
            if let HalEvent::DiscNames(n) = event {
                names = n;
            }
        }
        for command in out.bus_tx {
            incoming.extend(answers_to(&encode_hw_command(command)));
        }
    }
    assert_eq!(names.track.as_deref(), Some("Test Tone Tango"));
    assert_eq!(names.artist.as_deref(), Some("The Placeholders"));
    assert_eq!(names.disc.as_deref(), Some("Sample Disc One"));
    assert_eq!(names.folder, None);
}

#[test]
fn names_with_a_missing_piece_are_dropped() {
    let mut decoder = DiscDecoder::default();
    let first = [0x01, 0, 0, 3, 1, 0, b'L', b'o', b's', b't'];
    let piece = |n: u8, last: u8| {
        let mut p = [b'x'; 10];
        p[..3].copy_from_slice(&[0x01, n, last]);
        p
    };
    // Nothing to go on from.
    assert_eq!(decode(&mut decoder, MSG_CD_TEXT, &piece(1, 1)), None);
    // One is missing, and the rest of it does not become a name either.
    assert_eq!(decode(&mut decoder, MSG_CD_TEXT, &first), None);
    assert_eq!(decode(&mut decoder, MSG_CD_TEXT, &piece(2, 0)), None);
    assert_eq!(decode(&mut decoder, MSG_CD_TEXT, &piece(1, 1)), None);
    // The next name is whole again, also in the middle of another one.
    assert_eq!(decode(&mut decoder, MSG_CD_TEXT, &first), None);
    assert_eq!(
        send_name(&mut decoder, 3, b"Found"),
        Some(DiscReport::Name(
            DiscNameKind::Track,
            Some("Found".to_string())
        ))
    );
}

#[test]
fn names_are_read_in_the_encoding_of_the_disc() {
    let text = |encoding, bytes: &[u8]| name_of(encoding, bytes);
    assert_eq!(text(1, b"Caf\xe9").as_deref(), Some("Café"));
    assert_eq!(text(3, "Café".as_bytes()).as_deref(), Some("Café"));
    assert_eq!(text(4, &[0, b'H', 0x26, 0x6b]).as_deref(), Some("H♫"));
    assert_eq!(text(5, &[b'H', 0, 0x6b, 0x26]).as_deref(), Some("H♫"));
    // Kanji are not read, the rest of the name is.
    assert_eq!(text(0, b"\x93\xfa Mix").as_deref(), Some("\u{fffd} Mix"));
    assert_eq!(text(0, b"\x93\xfa\x96\x7b"), None);
    // UTF-32 and what is not known.
    assert_eq!(text(6, b"\0\0\0A"), None);
    assert_eq!(text(200, b"what"), None);
}

#[test]
fn names_cannot_do_harm() {
    let text = |bytes: &[u8]| name_of(3, bytes);
    assert_eq!(text(b"A\x1b[31m\r\nB\x07").as_deref(), Some("A[31mB"));
    assert_eq!(text(b"seen\0hidden").as_deref(), Some("seen"));
    assert_eq!(
        text("a\u{202e}b\u{2066}c\u{200b}d\u{feff}".as_bytes()).as_deref(),
        Some("abcd")
    );
    assert_eq!(text(b"  padded   ").as_deref(), Some("padded"));
    assert_eq!(text(b"half \xe2\x99").as_deref(), Some("half"));
    for empty in [&b""[..], b"\0\0\0\0", b"   ", b"\x01\x02", b"\xff\xfe\xfd"] {
        assert_eq!(text(empty), None, "{empty:02x?}");
    }
    // Half of a surrogate pair.
    assert_eq!(
        name_of(4, &[0xd8, 0x3d, 0, b'!']).as_deref(),
        Some("\u{fffd}!")
    );
}

#[test]
fn list_entries_carry_their_place() {
    let mut decoder = DiscDecoder::default();
    let first = |what, last, encoding| [0x01, 0, what, last, encoding, 2, 1, 9, 1, b'M', b'y'];
    let mut rest = [0; 11];
    rest[..9].copy_from_slice(&[0x01, 1, 0, 1, b' ', b's', b'o', b'n', b'g']);
    assert_eq!(
        decode(&mut decoder, MSG_CD_LIST_ENTRY, &first(0, 0, 3)),
        None
    );
    let entry = |kind, name: &str| {
        Some(DiscReport::Entry(DiscEntry {
            kind,
            index: 0x0102,
            name: name.to_string(),
        }))
    };
    assert_eq!(
        decode(&mut decoder, MSG_CD_LIST_ENTRY, &rest),
        entry(DiscEntryKind::Track, "My song")
    );
    assert_eq!(
        decode(&mut decoder, MSG_CD_LIST_ENTRY, &first(1, 1, 3)),
        entry(DiscEntryKind::Folder, "My")
    );
    // It is still there if its name cannot be read.
    assert_eq!(
        decode(&mut decoder, MSG_CD_LIST_ENTRY, &first(1, 1, 200)),
        entry(DiscEntryKind::Folder, "")
    );
    // The name of the opened folder, which nobody asks for.
    assert_eq!(
        decode(&mut decoder, MSG_CD_LIST_ENTRY, &first(2, 1, 3)),
        None
    );
}

/// Whatever arrives: no panic, and no name that is longer than the drive can send.
#[test]
fn any_message_is_survived() {
    let mut decoder = DiscDecoder::default();
    let mut random = 1u32;
    for round in 0..200_000 {
        let mut p = [0u8; 16];
        for b in &mut p {
            random = random.wrapping_mul(1_103_515_245).wrapping_add(12_345);
            *b = (random >> 16) as u8;
        }
        // Mostly valid masks and piece numbers, or hardly anything gets through.
        p[0] |= 0x81;
        p[1] %= 11;
        let id = [
            MSG_CD_TEXT,
            MSG_CD_FOLDER,
            MSG_CD_LIST_ENTRY,
            MSG_CD_STATUS,
            MSG_CD_TIME,
            MSG_CD_TEXT_AVAILABLE,
        ][round % 6];
        let len = (random >> 8) as usize % 17;
        let name = match decode(&mut decoder, id, &p[..len]) {
            Some(DiscReport::Name(_, name)) => name.unwrap_or_default(),
            Some(DiscReport::Entry(entry)) => entry.name,
            _ => continue,
        };
        assert!(name.chars().count() <= 64, "{name:?}");
        assert!(!name.chars().any(crate::text::is_invisible), "{name:?}");
    }
}
