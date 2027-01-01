// SPDX-License-Identifier: GPL-3.0-or-later

use super::*;
use crate::vip::{encode_hw_command, VipLinkState, MSG_LAST_MODE_STATUS, MSG_VBS_READY};
use mzd_protocol::{
    AckStatus, HalCommand, HalEvent, HdRadioCommand, HdRadioState, HdRadioStatus, MediaSource,
};
use mzdd_core::bus::HwBusCommand;
use mzdd_core::engine::{EngineConfig, MzdCoreEngine};
use mzdd_core::reverse::DualSourceReverse;
use std::sync::Arc;

fn decode(decoder: &mut HdRadioDecoder, id: u16, payload: &[u8]) -> Option<HdRadioReport> {
    decoder.decode(&VipMessage::new(id, payload))
}

/// HD2 of a station with HD1 to HD3 plays digitally.
const HD2: [u8; 15] = [0x03, 1, 1, 1, 0, 1, 0, 0, 0, 0, 0, 1, 1, 1, 0];
const HD2_RECEPTION: HdReception = HdReception {
    in_hd: true,
    digital: true,
    lost: false,
    channel: 2,
    channels: 0b111,
};

fn status(payload: &[u8]) -> Option<(Option<bool>, Option<HdReception>)> {
    match decode(&mut HdRadioDecoder::default(), MSG_HD_STATUS, payload)? {
        HdRadioReport::Status { on, reception } => Some((on, reception)),
        other => panic!("{other:?}"),
    }
}

/// The answer about a song text, as the stock system puts it together.
fn song_pieces(kind: u8, text: &[u8]) -> Vec<VipMessage> {
    let mut all = [b' '; 128];
    all[..text.len()].copy_from_slice(text);
    let mut pieces = vec![[&[0x01, 0, 0, 0, kind, 0, text.len() as u8], &all[..4]].concat()];
    for (i, part) in all[4..].chunks(7).enumerate() {
        pieces.push([&[0x01, i as u8 + 1], part].concat());
    }
    assert_eq!(pieces.len(), 19);
    assert_eq!(pieces[18].len(), 7);
    let message = |p: &Vec<u8>| VipMessage::new(MSG_HD_SONG, p);
    pieces.iter().map(message).collect()
}

fn station_pieces(charset: u8, text: &[u8]) -> Vec<VipMessage> {
    let mut all = [0; 12];
    all[..text.len()].copy_from_slice(text);
    vec![
        VipMessage::new(
            MSG_HD_STATION,
            &[&[0x01, 0, 0, 0, 0, charset], &all[..5]].concat(),
        ),
        VipMessage::new(MSG_HD_STATION, &[&[0x01, 1], &all[5..]].concat()),
    ]
}

/// What comes out at the end.
fn put_together(decoder: &mut HdRadioDecoder, pieces: &[VipMessage]) -> Option<HdRadioReport> {
    let (last, before) = pieces.split_last().unwrap();
    for p in before {
        assert_eq!(decoder.decode(p), None, "not complete yet");
    }
    decoder.decode(last)
}

fn text_of(pieces: &[VipMessage]) -> (HdText, Option<String>) {
    match put_together(&mut HdRadioDecoder::default(), pieces) {
        Some(HdRadioReport::Text(kind, text)) => (kind, text),
        other => panic!("{other:?}"),
    }
}

#[test]
fn requests_have_the_layout_of_the_stock_system() {
    use HdRadioRequest::{QueryText, SetOn};
    for (request, id, bytes) in [
        (SetOn(false), 0x0183, [0xa0, 0x16, 1]),
        (SetOn(true), 0x0183, [0xa0, 0x16, 2]),
        (QueryText(HdText::Station), 0x01bd, [0xa0, 0x4b, 0xff]),
        (QueryText(HdText::Title), 0x019f, [0xa0, 0x53, 0]),
        (QueryText(HdText::Artist), 0x019f, [0xa0, 0x53, 1]),
        (QueryText(HdText::Album), 0x019f, [0xa0, 0x53, 2]),
    ] {
        let msg = encode_hd_radio_request(request);
        assert_eq!((msg.msg_id, msg.payload_slice()), (id, &bytes[..]));
    }
}

#[test]
fn status_has_the_channels_from_hd8_to_hd1() {
    assert_eq!(status(&HD2), Some((Some(true), Some(HD2_RECEPTION))));
    let mut last = HD2;
    (last[5], last[6]) = (7, 1);
    let reception = status(&last).unwrap().1.unwrap();
    assert_eq!((reception.channel, reception.channels), (8, 0b1000_0111));

    // Without digital sound, and without a signal for the chosen channel.
    let mut lost = HD2;
    (lost[2], lost[4]) = (0, 1);
    let reception = status(&lost).unwrap().1.unwrap();
    assert!(reception.in_hd && !reception.digital && reception.lost);
    // HD1 goes on with the analog sound.
    lost[5] = 0;
    assert!(!status(&lost).unwrap().1.unwrap().lost);
}

#[test]
fn status_only_has_the_parts_that_the_mask_names() {
    assert_eq!(status(&[0x01, 0]), Some((Some(false), None)));
    assert_eq!(status(&[0x01, 1, 1, 1]), Some((Some(true), None)));
    // The second part moves up.
    let mut alone = vec![0x02];
    alone.extend(&HD2[2..]);
    assert_eq!(status(&alone), Some((None, Some(HD2_RECEPTION))));
    // With an error it does not count, and nor does a channel that cannot be.
    for (at, value) in [(14, 1), (5, 8), (5, 0xff)] {
        let mut p = HD2;
        p[at] = value;
        assert_eq!(status(&p), Some((Some(true), None)));
    }
    for p in [&[][..], &[0x00, 1], &[0x01], &[0x01, 0xff], &HD2[..14]] {
        assert_eq!(status(p), None, "{p:02x?}");
    }
}

#[test]
fn announcements_name_the_texts_that_are_new() {
    let mut decoder = HdRadioDecoder::default();
    let mut news = |p: &[u8]| decode(&mut decoder, MSG_HD_NEWS, p);
    let song = [0x03, 0, 0, 1, 1, 0, 1, 1, 1, 1, 1, 4, 0];
    assert_eq!(
        news(&song),
        Some(HdRadioReport::News([false, true, true, false]))
    );
    let station = [0x01, 0, 1, 0, 0, 1];
    assert_eq!(
        news(&station),
        Some(HdRadioReport::News([true, false, false, true]))
    );
    // Genre, links and error rates are of no use here.
    assert_eq!(news(&[0x03, 1, 0, 0, 0, 0, 1, 1, 1, 1, 1, 4, 0]), None);
    for p in [&[0x02, 0, 1, 1, 1, 1][..], &[0x01, 0, 1, 1, 1], &[0x01]] {
        assert_eq!(news(p), None, "{p:02x?}");
    }
}

#[test]
fn song_texts_are_put_together_from_19_pieces() {
    let longest = "x".repeat(128);
    for (kind, what) in [(0, HdText::Title), (1, HdText::Artist), (2, HdText::Album)] {
        for text in ["A", "Aerials", "Chop Suey! (Live at some place)", &longest] {
            let pieces = song_pieces(kind, text.as_bytes());
            assert_eq!(text_of(&pieces), (what, Some(text.to_string())));
        }
    }
    assert_eq!(text_of(&song_pieces(0, b"")), (HdText::Title, None));
    let mut decoder = HdRadioDecoder::default();
    assert_eq!(put_together(&mut decoder, &song_pieces(3, b"Metal")), None);
}

#[test]
fn station_names_come_in_two_pieces() {
    let name = |charset, text: &[u8]| text_of(&station_pieces(charset, text));
    let is = |text: &str| (HdText::Station, Some(text.to_string()));
    assert_eq!(name(0, b"KROQ-FM"), is("KROQ-FM"));
    assert_eq!(name(0, b"TWELVE CHARS"), is("TWELVE CHARS"));
    assert_eq!(name(4, b"K\0R\0O\0Q\0"), is("KROQ"));
    assert_eq!(name(0, b""), (HdText::Station, None));
}

#[test]
fn texts_with_a_missing_piece_are_dropped() {
    let pieces = song_pieces(0, b"A title that needs some pieces");
    let mut decoder = HdRadioDecoder::default();
    for p in &pieces[1..] {
        assert_eq!(decoder.decode(p), None, "there was no first one");
    }
    for (i, p) in pieces.iter().enumerate() {
        if i != 7 {
            assert_eq!(decoder.decode(p), None);
        }
    }
    // The next one is whole again, also in the middle of another one.
    for p in &pieces[..5] {
        assert_eq!(decoder.decode(p), None);
    }
    assert!(put_together(&mut decoder, &pieces).is_some());

    let station = station_pieces(0, b"KROQ");
    assert_eq!(decoder.decode(&station[1]), None);
    assert_eq!(decoder.decode(&station[0]), None);
    assert_eq!(decoder.decode(&station[0]), None);
    assert!(decoder.decode(&station[1]).is_some());
    // Cut off, unknown, or without the bit that makes them count.
    for (id, p) in [
        (MSG_HD_SONG, &[0x01, 0, 0, 0, 0, 0, 9, b'A', b'B', b'C'][..]),
        (MSG_HD_SONG, &[0x01, 19, 0, 0, 0, 0, 0]),
        (MSG_HD_SONG, &[0x00, 0, 0, 0, 0, 0, 1, b'A', 0, 0, 0]),
        (MSG_HD_STATION, &[0x01, 0, 0, 0, 0, 0, b'K']),
        (MSG_HD_STATION, &[0x01, 2, 0, 0, 0, 0, 0, 0, 0]),
        (MSG_HD_SONG, &[0x01]),
    ] {
        assert_eq!(decode(&mut decoder, id, p), None, "{p:02x?}");
    }
}

#[test]
fn a_station_cannot_do_harm() {
    let title = |text: &[u8]| text_of(&song_pieces(0, text)).1;
    assert_eq!(title(b"Caf\xe9 del Mar").as_deref(), Some("Café del Mar"));
    assert_eq!(title(b"A\x1b[31m\r\nB\x07").as_deref(), Some("A[31mB"));
    assert_eq!(title(b"seen\0hidden").as_deref(), Some("seen"));
    assert_eq!(title(b"  padded   ").as_deref(), Some("padded"));
    assert_eq!(title(b"\x01\x02 \x9f"), None);
}

/// The whole way between the car's messages and a Guest: tune HD2, and see what plays there.
#[test]
fn a_guest_chooses_hd2_and_sees_its_song() {
    let answers_to = |request: &VipMessage| match (request.msg_id, request.payload_slice()) {
        // The amplifier plays the tuner.
        (0x01b4, [0xa0, 0x68, src, _]) => {
            vec![VipMessage::new(0x019d, &[0x01, *src, 0, 0])]
        }
        // It goes to the channel that is tuned, and announces what plays there.
        (0x01a1, [0xa0, 0x09, 12, 0, 0, 0, 1, 0]) => vec![
            VipMessage::new(MSG_HD_STATUS, &HD2),
            VipMessage::new(MSG_HD_NEWS, &[0x01, 0, 1, 1, 1, 1, 0, 0, 0, 0, 0]),
        ],
        (0x01bd, [0xa0, 0x4b, 0xff]) => station_pieces(0, b"MZD-FM"),
        (0x019f, [0xa0, 0x53, 0]) => song_pieces(0, b"Placeholder Song"),
        (0x019f, [0xa0, 0x53, 1]) => song_pieces(1, b"The Placeholders"),
        (0x019f, [0xa0, 0x53, 2]) => song_pieces(2, b""),
        _ => Vec::new(),
    };
    let mut link = VipLinkState::new();
    let mut engine =
        MzdCoreEngine::new(EngineConfig::default(), Arc::new(DualSourceReverse::new()));
    engine.set_hal_ready(true);
    let mut incoming = vec![
        VipMessage::empty(MSG_VBS_READY),
        VipMessage::new(MSG_LAST_MODE_STATUS, &[1, 0x23, 0x03, 0x03, 0]),
    ];
    let mut state = HdRadioState::default();
    let mut switched_on = 0;
    for now in (0..20_000).step_by(100) {
        let mut outputs = Vec::new();
        for message in std::mem::take(&mut incoming) {
            outputs.push(engine.on_bus_events(&link.handle_rx(message, now), now));
        }
        if now == 5_000 {
            for cmd in [
                HalCommand::SetMediaSource {
                    source: MediaSource::Tuner,
                },
                HalCommand::HdRadio(HdRadioCommand::Tune {
                    freq_khz: 89_900,
                    channel: 2,
                }),
            ] {
                let (ack, out) = engine.handle_command(cmd, now);
                assert_eq!(ack.status, AckStatus::Ok);
                outputs.push(out);
            }
        }
        outputs.push(engine.tick(now));
        for out in outputs {
            for event in out.hal_events {
                if let HalEvent::HdRadio(s) = event {
                    state = s;
                }
            }
            for command in out.bus_tx {
                if command == HwBusCommand::HdRadio(HdRadioRequest::SetOn(true)) {
                    switched_on += 1;
                }
                incoming.extend(answers_to(&encode_hw_command(command)));
            }
        }
    }
    assert_eq!(switched_on, 1);
    assert_eq!(
        state,
        HdRadioState {
            status: HdRadioStatus::Digital,
            on: true,
            channel: 2,
            channels: 0b111,
            station: Some("MZD-FM".into()),
            title: Some("Placeholder Song".into()),
            artist: Some("The Placeholders".into()),
            album: None,
        }
    );
}
