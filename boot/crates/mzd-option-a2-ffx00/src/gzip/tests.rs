// SPDX-License-Identifier: GPL-3.0-or-later
//! Unit tests for pure-safe RFC 1952 gzip + RFC 1951 DEFLATE decompression.

#![forbid(unsafe_code)]

use super::*;

const GZIP_ID1: u8 = 0x1f;
const GZIP_ID2: u8 = 0x8b;
const GZIP_CM_DEFLATE: u8 = 8;
const F_HCRC: u8 = 0x02;
const F_EXTRA: u8 = 0x04;
const F_NAME: u8 = 0x08;
const F_COMMENT: u8 = 0x10;

/// Static fixed-Huffman vector ("Hello, world!\n" compressed with fixed Huffman `btype=1`).
/// Verified via RFC 1952 gzip (34 bytes, IEEE CRC-32 = 0x7b55a718).
const FIXED_HELLO_GZ: &[u8] = &[
    0x1f, 0x8b, 0x08, 0x00, 0x00, 0x00, 0x00, 0x00, 0x02, 0xff, 0xf3, 0x48, 0xcd, 0xc9, 0xc9, 0xd7,
    0x51, 0x28, 0xcf, 0x2f, 0xca, 0x49, 0x51, 0xe4, 0x02, 0x00, 0x18, 0xa7, 0x55, 0x7b, 0x0e, 0x00,
    0x00, 0x00,
];

fn crc32_ieee(data: &[u8]) -> u32 {
    crc32fast::hash(data)
}

/// Build a valid single-member RFC 1952 gzip wrapping stored (`btype=0`) DEFLATE blocks,
/// optionally including FEXTRA, FNAME, FCOMMENT, and FHCRC.
fn wrap_gzip_stored(payload: &[u8], with_optional_headers: bool) -> Vec<u8> {
    let mut out = Vec::new();
    let flg = if with_optional_headers {
        F_EXTRA | F_NAME | F_COMMENT | F_HCRC
    } else {
        0
    };
    out.extend_from_slice(&[GZIP_ID1, GZIP_ID2, GZIP_CM_DEFLATE, flg, 0, 0, 0, 0, 0, 3]);
    if with_optional_headers {
        out.extend_from_slice(&4u16.to_le_bytes());
        out.extend_from_slice(b"MZD!");
        out.extend_from_slice(b"stage2-overlay.cpio\0");
        out.extend_from_slice(b"test comment\0");
        let hcrc = (crc32_ieee(&out) & 0xffff) as u16;
        out.extend_from_slice(&hcrc.to_le_bytes());
    }
    let chunks: Vec<&[u8]> = if payload.is_empty() {
        vec![&[]]
    } else {
        payload.chunks(65_535).collect()
    };
    for (i, ch) in chunks.iter().enumerate() {
        let bfinal = u8::from(i + 1 == chunks.len());
        out.push(bfinal); // btype=00 stored
        let len = ch.len() as u16;
        out.extend_from_slice(&len.to_le_bytes());
        out.extend_from_slice(&(!len).to_le_bytes());
        out.extend_from_slice(ch);
    }
    out.extend_from_slice(&crc32_ieee(payload).to_le_bytes());
    out.extend_from_slice(&(payload.len() as u32).to_le_bytes());
    out
}

#[test]
fn decompresses_stored_fixed_dynamic_and_real_gzip_streams_with_fail_closed_checks() {
    // 1. Stored block (empty + multi-chunk + all optional RFC 1952 header fields + FHCRC)
    let empty_gz = wrap_gzip_stored(b"", true);
    assert_eq!(decompress_gzip_bounded(&empty_gz, 1024).unwrap(), b"");

    let mut big = vec![0u8; 140_000];
    for (i, b) in big.iter_mut().enumerate() {
        *b = ((i * 37) ^ (i >> 5)) as u8;
    }
    let big_gz = wrap_gzip_stored(&big, true);
    assert_eq!(decompress_gzip_bounded(&big_gz, 200_000).unwrap(), big);

    // 2. Multi-member concatenated gzip
    let mut concat = wrap_gzip_stored(b"hello ", false);
    concat.extend_from_slice(&wrap_gzip_stored(b"mazda-stage2!", true));
    assert_eq!(
        decompress_gzip_bounded(&concat, 1024).unwrap(),
        b"hello mazda-stage2!"
    );

    // 3. Fixed-Huffman + overlapping RLE back-reference (real `printf 'A%.0s' {1..2000} | gzip -9`)
    //    AND Dynamic-Huffman stream via system `gzip` if available in test environment.
    let sample_payload: Vec<u8> = {
        let mut v = Vec::new();
        v.extend_from_slice(&[b'A'; 4096]);
        for i in 0..4096u32 {
            v.extend_from_slice(&format!("entry-{i:04}-greenlight-stage2\n").into_bytes());
        }
        for i in 0..8192usize {
            v.push(((i.wrapping_mul(251)) ^ (i >> 3)) as u8);
        }
        v
    };
    if let Ok(mut child) = std::process::Command::new("gzip")
        .args(["-9", "-c"])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .spawn()
    {
        use std::io::Write;
        if let Some(mut stdin) = child.stdin.take() {
            stdin.write_all(&sample_payload).unwrap();
        }
        let out = child.wait_with_output().unwrap();
        assert!(out.status.success());
        let decoded = decompress_gzip_bounded(&out.stdout, sample_payload.len() + 64).unwrap();
        assert_eq!(decoded, sample_payload);

        // Hard max_output_bytes zip-bomb bound MUST fail closed!
        assert!(decompress_gzip_bounded(&out.stdout, sample_payload.len() - 1).is_err());

        // 1-bit CRC corruption MUST fail closed!
        let mut bad_crc = out.stdout.clone();
        let n = bad_crc.len();
        bad_crc[n - 6] ^= 0x01;
        assert!(matches!(
            decompress_gzip_bounded(&bad_crc, sample_payload.len() + 64),
            Err(OptionA2Error::IntegrityMismatch(_))
        ));

        // 1-byte ISIZE mismatch MUST fail closed!
        let mut bad_isize = out.stdout.clone();
        bad_isize[n - 1] ^= 0x01;
        assert!(matches!(
            decompress_gzip_bounded(&bad_isize, sample_payload.len() + 64),
            Err(OptionA2Error::IntegrityMismatch(_))
        ));

        // Truncated stream MUST fail closed!
        assert!(decompress_gzip_bounded(&out.stdout[..n - 9], sample_payload.len()).is_err());
    }

    // 4. Static fixed-Huffman vector ("Hello, world!\n" compressed with fixed Huffman `btype=1`)
    assert_eq!(
        decompress_gzip_bounded(FIXED_HELLO_GZ, 64).unwrap(),
        b"Hello, world!\n"
    );

    // 5. Bad magic / reserved flag / bad FHCRC MUST fail closed!
    assert!(decompress_gzip_bounded(b"not-a-gzip-stream-at-all", 64).is_err());
    let mut bad_flg = empty_gz.clone();
    bad_flg[3] |= 0x20;
    assert!(decompress_gzip_bounded(&bad_flg, 64).is_err());
    let mut bad_hcrc = empty_gz;
    bad_hcrc[10] ^= 0xff;
    assert!(matches!(
        decompress_gzip_bounded(&bad_hcrc, 64),
        Err(OptionA2Error::IntegrityMismatch(_))
    ));
}

#[test]
fn truncated_fextra_and_second_member_header_fail_closed() {
    // Truncated FEXTRA with huge u16::MAX xlen MUST fail closed cleanly.
    let mut trunc_fextra = vec![
        GZIP_ID1,
        GZIP_ID2,
        GZIP_CM_DEFLATE,
        F_EXTRA,
        0,
        0,
        0,
        0,
        0,
        3,
    ];
    trunc_fextra.extend_from_slice(&u16::MAX.to_le_bytes());
    trunc_fextra.extend_from_slice(&[0u8; 16]);
    assert!(matches!(
        decompress_gzip_bounded(&trunc_fextra, 1024),
        Err(OptionA2Error::IntegrityMismatch(_))
    ));

    // Truncated second member header (< 10 bytes after valid first member) MUST fail closed.
    let mut trunc_member2 = wrap_gzip_stored(b"ok", false);
    trunc_member2.extend_from_slice(&[GZIP_ID1, GZIP_ID2, GZIP_CM_DEFLATE]);
    assert!(matches!(
        decompress_gzip_bounded(&trunc_member2, 1024),
        Err(OptionA2Error::IntegrityMismatch(_))
    ));
}

#[test]
fn decompress_gzip_bounded_fits_under_128kib_stack() {
    use std::io::Write;

    let mut payload = Vec::with_capacity(140_000);
    payload.extend_from_slice(&[b'A'; 4096]);
    for i in 0..4096u32 {
        payload.extend_from_slice(format!("entry-{i:04}-greenlight-stage2\n").as_bytes());
    }
    for i in 0..16_384usize {
        payload.push(((i.wrapping_mul(37)) ^ (i >> 5)) as u8);
    }

    let stored_gz = wrap_gzip_stored(&payload, true);
    let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::best());
    encoder.write_all(&payload).unwrap();
    let huffman_gz = encoder.finish().unwrap();

    let handle = std::thread::Builder::new()
        .name("gzip-128k-stack".to_string())
        .stack_size(128 * 1024)
        .spawn(move || {
            assert_eq!(
                decompress_gzip_bounded(FIXED_HELLO_GZ, 64).unwrap(),
                b"Hello, world!\n"
            );
            assert_eq!(
                decompress_gzip_bounded(&stored_gz, payload.len() + 64).unwrap(),
                payload
            );
            assert_eq!(
                decompress_gzip_bounded(&huffman_gz, payload.len() + 64).unwrap(),
                payload
            );
        })
        .expect("spawn 128 KiB stack thread");
    handle.join().expect("128 KiB stack thread panicked");
}
