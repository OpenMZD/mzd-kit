// SPDX-License-Identifier: GPL-3.0-or-later
use super::*;
use mzd_protocol::{HalEvent, VehicleRegion};
use mzdd_core::engine::{EngineConfig, MzdCoreEngine};
use mzdd_core::rds::RdsRawGroup;
use mzdd_core::reverse::DualSourceReverse;
use std::sync::Arc;

#[test]
fn crc16_kermit_matches_standard_check_vector_and_bitwise_reference() {
    assert_eq!(sdlp_crc16(&[]), 0x0000);
    // Canonical CRC-16/KERMIT check value for ASCII "123456789" is 0x2189.
    assert_eq!(sdlp_crc16(b"123456789"), 0x2189);

    // Verify table implementation matches direct bit-by-bit poly 0x8408 over arbitrary bytes.
    let sample = [0x01u8, 0x00, 0x15, 0x00, 0x7E, 0x7D, 0xAA, 0x55, 0xFF, 0x00];
    let mut bit_crc = 0u16;
    for &b in &sample {
        bit_crc ^= b as u16;
        for _ in 0..8 {
            if (bit_crc & 1) != 0 {
                bit_crc = (bit_crc >> 1) ^ 0x8408;
            } else {
                bit_crc >>= 1;
            }
        }
    }
    assert_eq!(sdlp_crc16(&sample), bit_crc);
}

#[test]
fn literal_escape_roundtrip_handles_7d_7e_without_ppp_xor() {
    // Payload deliberately embeds both 0x7D and 0x7E, and seq=0x7E / flags=0x7D.
    let payload = [0x7Du8, 0x7E, 0x7D, 0x7D, 0x7E, 0x7E, 0x00, 0xFF];
    let wire = encode_sdlp_frame(0x04, 0x7D, 0x7E, &payload).expect("encode");

    // Verify literal escaping on the wire (7D 7D and 7D 7E — never PPP 7D 5D / 7D 5E).
    assert_eq!(wire[0], SDLP_FRAME_SEP);
    assert_eq!(*wire.last().unwrap(), SDLP_FRAME_SEP);
    assert!(wire[1..wire.len() - 1]
        .windows(2)
        .any(|w| w == [0x7D, 0x7D]));
    assert!(wire[1..wire.len() - 1]
        .windows(2)
        .any(|w| w == [0x7D, 0x7E]));
    assert!(!wire[1..wire.len() - 1]
        .windows(2)
        .any(|w| w == [0x7D, 0x5D]));
    assert!(!wire[1..wire.len() - 1]
        .windows(2)
        .any(|w| w == [0x7D, 0x5E]));

    // Feed byte-by-byte into streaming decoder.
    let mut dec = SdlpDecoder::new();
    let frames = dec.push_bytes(&wire);
    assert_eq!(frames.len(), 1);
    assert_eq!(frames[0].msg_id, 0x04);
    assert_eq!(frames[0].flags, 0x7D);
    assert_eq!(frames[0].seq, 0x7E);
    assert_eq!(frames[0].payload, payload);
    assert_eq!(dec.stats().frames_ok, 1);
    assert_eq!(dec.stats().escape_errors, 0);

    // Verify a PPP-style XOR escape (0x7D 0x5E) is rejected as InvalidEscape, NOT decoded as 0x7E!
    let mut ppp_corrupt = vec![0x7E, 0x04, 0x00, 0x07, 0x00, 0x7D, 0x5E, 0x00, 0x00, 0x7E];
    let mut got_err = None;
    for b in ppp_corrupt.drain(..) {
        if let Some(Err(e)) = dec.push_byte(b) {
            got_err = Some(e);
        }
    }
    assert_eq!(got_err, Some(SdlpError::InvalidEscape(0x5E)));
    assert_eq!(dec.stats().escape_errors, 1);
}

#[test]
fn malformed_frames_crc_length_overflow_and_clean_recovery() {
    let mut dec = SdlpDecoder::new();

    // 1. Consecutive 0x7E idle delimiters produce nothing and record zero errors.
    assert!(dec.push_bytes(&[0x7E, 0x7E, 0x7E]).is_empty());
    assert_eq!(dec.stats(), SdlpStats::default());

    // 2. Too-short frame (< 7 bytes) -> InvalidLength.
    let mut events = Vec::new();
    dec.feed_bytes_ref(&[0x7E, 0x01, 0x02, 0x03, 0x7E], |r| {
        events.push(r.map(SdlpFrameRef::to_owned));
    });
    assert_eq!(
        events,
        vec![Err(SdlpError::InvalidLength {
            actual: 3,
            declared: None
        })]
    );
    assert_eq!(dec.stats().length_errors, 1);

    // 3. Corrupted CRC -> CrcMismatch.
    let mut bad_crc = encode_sdlp_frame(0x05, 0, 1, &[1, 2, 3, 4]).unwrap();
    let crc_idx = bad_crc.len() - 2;
    bad_crc[crc_idx] ^= 0x01;
    events.clear();
    dec.feed_bytes_ref(&bad_crc, |r| events.push(r.map(SdlpFrameRef::to_owned)));
    assert!(matches!(
        events.as_slice(),
        [Err(SdlpError::CrcMismatch { .. })]
    ));
    assert_eq!(dec.stats().crc_errors, 1);

    // 4. Valid CRC over mismatched header total_len -> InvalidLength { actual, declared: Some(...) }.
    let mut bad_len_raw = vec![0x05, 0x00, 0x99, 0x00, 0x02, 1, 2, 3, 4];
    let crc = sdlp_crc16(&bad_len_raw);
    bad_len_raw.extend_from_slice(&crc.to_be_bytes());
    let mut bad_len_wire = vec![0x7E];
    bad_len_wire.extend_from_slice(&bad_len_raw);
    bad_len_wire.push(0x7E);
    events.clear();
    dec.feed_bytes_ref(&bad_len_wire, |r| {
        events.push(r.map(SdlpFrameRef::to_owned))
    });
    assert_eq!(
        events,
        vec![Err(SdlpError::InvalidLength {
            actual: 11,
            declared: Some(0x99),
        })]
    );
    assert_eq!(dec.stats().length_errors, 2);

    // 5. Overflow (> 1024 B) taints frame once and recovers cleanly on next 0x7E.
    let mut overflow = vec![0x7E];
    overflow.extend(std::iter::repeat(0x41u8).take(SDLP_MAX_FRAME_LEN + 25));
    overflow.push(0x7E);
    events.clear();
    dec.feed_bytes_ref(&overflow, |r| events.push(r.map(SdlpFrameRef::to_owned)));
    assert_eq!(events, vec![Err(SdlpError::FrameOverflow)]);
    assert_eq!(dec.stats().overflow_errors, 1);

    // 6. Immediately following valid frame decodes cleanly after all error conditions.
    let good = encode_sdlp_frame(0x05, 0, 9, &[0x01, 0x82, 0x03, 0xE8]).unwrap();
    let decoded = dec.push_bytes(&good);
    assert_eq!(decoded.len(), 1);
    assert_eq!(decoded[0].seq, 9);
    assert_eq!(dec.stats().frames_ok, 1);
}

#[test]
fn max_1024_byte_frame_boundary_roundtrips_cleanly() {
    let max_payload = vec![0x7Eu8; SDLP_MAX_PAYLOAD_LEN];
    assert!(matches!(
        encode_sdlp_frame(0x02, 0, 0, &vec![0u8; SDLP_MAX_PAYLOAD_LEN + 1]),
        Err(SdlpError::PayloadTooLarge(1018))
    ));

    let wire = encode_sdlp_frame(0x02, 0, 42, &max_payload).expect("1017 B payload fits");
    let mut dec = SdlpDecoder::new();
    let frames = dec.push_bytes(&wire);
    assert_eq!(frames.len(), 1);
    assert_eq!(frames[0].payload.len(), SDLP_MAX_PAYLOAD_LEN);
    assert_eq!(frames[0].payload, max_payload);
}

#[test]
fn rds_tmc_0x01_end_to_end_through_sdlp_decoder_and_core_engine() {
    let mk_ps = |pi: u16, pty: u8, seg: u8, c0: u8, c1: u8| RdsRawGroup {
        block_a: pi,
        block_b: ((pty as u16 & 0x1F) << 5) | (seg as u16 & 0x03),
        block_c: 0,
        block_d: u16::from_be_bytes([c0, c1]),
    };
    let mk_rt_2a = |pi: u16, pty: u8, seg: u8, chunk: [u8; 4]| RdsRawGroup {
        block_a: pi,
        block_b: (2u16 << 12) | ((pty as u16 & 0x1F) << 5) | (seg as u16 & 0x0F),
        block_c: u16::from_be_bytes([chunk[0], chunk[1]]),
        block_d: u16::from_be_bytes([chunk[2], chunk[3]]),
    };
    let tmc_8a = RdsRawGroup {
        block_a: 0x54A1,
        block_b: (8u16 << 12) | (5u16 << 5) | 0x0001,
        block_c: 0x2010,
        block_d: 0x0408,
    };

    let groups = vec![
        mk_ps(0x54A1, 5, 0, b'K', b'E'),
        mk_ps(0x54A1, 5, 1, b'X', b'P'),
        mk_ps(0x54A1, 5, 2, b' ', b'F'),
        mk_ps(0x54A1, 5, 3, b'M', b' '),
        mk_rt_2a(0x54A1, 5, 0, *b"Seat"),
        mk_rt_2a(0x54A1, 5, 1, *b"tle "),
        mk_rt_2a(0x54A1, 5, 2, *b"90.3"),
        mk_rt_2a(0x54A1, 5, 3, [0x0D, b' ', b' ', b' ']),
        tmc_8a,
    ];
    let payload = encode_rds_tmc_payload([0x10, 0x20, 0x30, 0x40, 0x50], &groups).unwrap();
    let wire = encode_sdlp_frame(SDLP_MSG_RDS_TMC, 0x00, 0x11, &payload).unwrap();

    let mut dec = SdlpDecoder::new();
    let mut engine = MzdCoreEngine::new(
        EngineConfig {
            region: VehicleRegion::NorthAmerica,
            ..Default::default()
        },
        Arc::new(DualSourceReverse::new()),
    );

    let mut emitted = Vec::new();
    dec.feed_bytes_ref(&wire, |res| {
        let frame = res.expect("valid SDLP frame");
        match decode_sdlp_payload(frame).expect("valid 0x01 payload") {
            SdlpMessage::RdsTmc(tmc) => {
                assert_eq!(tmc.header, [0x10, 0x20, 0x30, 0x40, 0x50]);
                assert_eq!(tmc.group_count, 9);
                let decoded_groups: Vec<RdsRawGroup> = tmc.groups().collect();
                assert_eq!(decoded_groups, groups);
                if let Some(evt) = engine.on_rds_groups(&decoded_groups) {
                    emitted.push(evt);
                }
            }
            other => panic!("expected RdsTmc, got {other:?}"),
        }
    });

    assert_eq!(emitted.len(), 1, "burst should coalesce into one EvtTuner");
    match &emitted[0] {
        HalEvent::Tuner {
            station,
            radio_text,
            pty,
            ..
        } => {
            assert_eq!(station.as_deref(), Some("KEXP FM"));
            assert_eq!(radio_text.as_deref(), Some("Seattle 90.3"));
            assert_eq!(pty.as_deref(), Some("Rock"));
        }
        other => panic!("expected HalEvent::Tuner, got {other:?}"),
    }

    // Truncated 0x01 frame (group_count says 2, only 1 group present) MUST fail closed!
    let bad_payload = [0, 0, 0, 0, 0, 2, 0x12, 0x34, 0x00, 0x00, 0, 0, 0, 0];
    let bad_frame = SdlpFrameRef {
        msg_id: SDLP_MSG_RDS_TMC,
        flags: 0,
        seq: 1,
        payload: &bad_payload,
    };
    assert_eq!(
        decode_sdlp_payload(bad_frame),
        Err(SdlpPayloadError::LengthMismatch {
            msg_id: SDLP_MSG_RDS_TMC,
            expected: 22,
            actual: 14,
        })
    );
}

#[test]
fn hd_radio_basic_sis_tune_status_vics_and_dsqm_decode_cleanly() {
    // 1. HD Main Tuner (0x02) BasicSIS (hd_msg_id = 8) with 2 TLVs: Type 1 + Type 0 (Station ID).
    let mut sis_data = vec![0u8; 10];
    sis_data[9] = 2; // param_count = 2
                     // TLV 0: param_type = 1, status = 0, len = 4, value = b"KEXP"
    sis_data.extend_from_slice(&[1, 0, 4, b'K', b'E', b'X', b'P']);
    // TLV 1: param_type = 0 (Station ID), status = 0, len = 4, value = 0x01020304
    sis_data.extend_from_slice(&[0, 0, 4, 0x01, 0x02, 0x03, 0x04]);

    let mut hd_payload = vec![8u8, 0x00, 0x01, 0x02];
    hd_payload.extend_from_slice(&(sis_data.len() as u16).to_be_bytes());
    hd_payload.extend_from_slice(&sis_data);

    let wire = encode_sdlp_frame(SDLP_MSG_HD_MAIN_TUNER, 0, 3, &hd_payload).unwrap();
    let mut dec = SdlpDecoder::new();
    let frames = dec.push_bytes(&wire);
    let SdlpMessage::HdRadio(hd) = decode_sdlp_payload(frames[0].as_ref()).unwrap() else {
        panic!("expected HdRadio");
    };
    assert_eq!(hd.tuner, HdTunerId::Main);
    assert_eq!(hd.sub_kind, HdSubKind::BasicSis);
    let sis = hd.parse_basic_sis().expect("valid BasicSIS");
    assert_eq!(sis.param_count, 2);
    assert_eq!(sis.station_id, Some(0x0102_0304));
    let tlvs: Vec<_> = sis.tlvs().collect();
    assert_eq!(tlvs.len(), 2);
    assert_eq!(tlvs[0].param_type, 1);
    assert_eq!(tlvs[0].value, b"KEXP");
    assert_eq!(tlvs[1].param_type, 0);

    // Malformed BasicSIS TLV length exceeding slice fails closed (None).
    let mut bad_sis = vec![0u8; 10];
    bad_sis[9] = 1;
    bad_sis.extend_from_slice(&[0, 0, 20, 0x01, 0x02]);
    let mut bad_hd_payload = vec![8u8, 0, 0, 0];
    bad_hd_payload.extend_from_slice(&(bad_sis.len() as u16).to_be_bytes());
    bad_hd_payload.extend_from_slice(&bad_sis);
    let bad_hd_ref = SdlpFrameRef {
        msg_id: SDLP_MSG_HD_SUB_TUNER,
        flags: 0,
        seq: 4,
        payload: &bad_hd_payload,
    };
    let SdlpMessage::HdRadio(bad_hd) = decode_sdlp_payload(bad_hd_ref).unwrap() else {
        panic!("expected HdRadio");
    };
    assert_eq!(bad_hd.tuner, HdTunerId::Sub);
    assert_eq!(bad_hd.parse_basic_sis(), None);

    // 2. HD Sub-Tuner (0x03) TuneGetStatus (hd_msg_id = 9) mode 0 (offset 19) & mode 2 (offset 6).
    let mut tgs_data = vec![0u8; 20];
    tgs_data[1] = 0;
    tgs_data[19] = 0x5A;
    let mut tgs_payload = vec![9u8, 0, 0, 0];
    tgs_payload.extend_from_slice(&(tgs_data.len() as u16).to_be_bytes());
    tgs_payload.extend_from_slice(&tgs_data);
    let tgs_ref = SdlpFrameRef {
        msg_id: SDLP_MSG_HD_SUB_TUNER,
        flags: 0,
        seq: 5,
        payload: &tgs_payload,
    };
    let SdlpMessage::HdRadio(tgs) = decode_sdlp_payload(tgs_ref).unwrap() else {
        panic!("expected HdRadio");
    };
    assert_eq!(
        tgs.parse_tune_get_status(),
        Some(HdTuneStatus {
            mode: 0,
            sub_status: Some(0x5A)
        })
    );

    // 3. Japan FM VICS (0x04).
    let vics_wire = encode_sdlp_frame(
        SDLP_MSG_JAPAN_VICS,
        0,
        6,
        &[0x01, 0x02, 0x00, 0x03, 0xAA, 0xBB, 0xCC],
    )
    .unwrap();
    let vics_frames = dec.push_bytes(&vics_wire);
    assert_eq!(
        decode_sdlp_payload(vics_frames[0].as_ref()).unwrap(),
        SdlpMessage::JapanVics(SdlpVicsMessage {
            header_b0: 0x01,
            header_b1: 0x02,
            declared_len: 3,
            body: &[0xAA, 0xBB, 0xCC],
        })
    );

    // 4. HD Radio DSQM (0x05): channel = bits [6:0], flag_msb = bit [7], dsqm = BE16.
    let dsqm_wire = encode_sdlp_frame(SDLP_MSG_HD_DSQM, 0, 7, &[0x01, 0x83, 0x12, 0x34]).unwrap();
    let dsqm_frames = dec.push_bytes(&dsqm_wire);
    assert_eq!(
        decode_sdlp_payload(dsqm_frames[0].as_ref()).unwrap(),
        SdlpMessage::HdDsqm(SdlpDsqmMessage {
            status: 0x01,
            channel: 3,
            flag_msb: true,
            dsqm: 0x1234,
        })
    );
}

#[test]
fn deterministic_fuzz_stream_never_panics_and_resyncs_cleanly() {
    let mut dec = SdlpDecoder::new();
    let mut state: u32 = 0x5EED_1234;
    for _ in 0..8192 {
        state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        let b = match (state >> 24) as u8 {
            0..=25 => SDLP_FRAME_SEP,
            26..=51 => SDLP_FRAME_ESC,
            other => other,
        };
        dec.feed_byte_ref(b, |res| {
            if let Ok(frame) = res {
                let _ = decode_sdlp_payload(frame);
            }
        });
    }

    // Send a separator followed by a valid frame; decoder must resync immediately.
    let mut recovery = vec![SDLP_FRAME_SEP];
    recovery
        .extend(encode_sdlp_frame(SDLP_MSG_HD_DSQM, 0, 0xFE, &[0x00, 0x01, 0x00, 0x2A]).unwrap());
    let frames = dec.push_bytes(&recovery);
    assert_eq!(frames.len(), 1);
    assert_eq!(frames[0].msg_id, SDLP_MSG_HD_DSQM);
    assert_eq!(frames[0].seq, 0xFE);
}
