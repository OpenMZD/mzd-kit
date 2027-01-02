// SPDX-License-Identifier: GPL-3.0-or-later
//! Unit tests for SVR4 newc CPIO overlay extraction and bounded gzip decompression.

#![forbid(unsafe_code)]

use super::*;
use flate2::Compression;
use flate2::write::GzEncoder;
use std::io::Write;

fn gzip_bytes(raw: &[u8]) -> Vec<u8> {
    let mut enc = GzEncoder::new(Vec::new(), Compression::default());
    enc.write_all(raw).unwrap();
    enc.finish().unwrap()
}

#[test]
fn extracts_mzd_boot_from_uncompressed_and_gzipped_stage2_overlay_and_rejects_symlinks() {
    let payload = b"\x7fELF-fake-mzd-boot-payload-bytes";
    let raw_cpio = build_newc_archive(&[
        CpioEntry {
            name: "bin/mzd-carrier",
            mode: CPIO_MODE_REG_EXEC,
            data: b"carrier",
        },
        CpioEntry {
            name: "mzd-boot",
            mode: CPIO_MODE_REG_EXEC,
            data: payload,
        },
    ])
    .unwrap();

    // Uncompressed newc extraction works for both `"mzd-boot"` and `"/mzd-boot"`.
    assert_eq!(
        extract_stage2_overlay_member(&raw_cpio, "mzd-boot", 1024 * 1024).unwrap(),
        payload
    );
    assert_eq!(
        extract_stage2_overlay_member(&raw_cpio, "/mzd-boot", 1024 * 1024).unwrap(),
        payload
    );

    // Missing member fails closed.
    assert!(extract_stage2_overlay_member(&raw_cpio, "no-such-bin", 1024 * 1024).is_err());

    // Symlink named `mzd-boot` (`S_IFLNK = 0o120_777`) MUST fail closed!
    let sym_cpio = build_newc_archive(&[CpioEntry {
        name: "mzd-boot",
        mode: 0o120_777,
        data: b"/tmp/evil",
    }])
    .unwrap();
    assert!(extract_stage2_overlay_member(&sym_cpio, "mzd-boot", 1024 * 1024).is_err());

    // Multi-member gzipped overlay extracts bit-exact payload and enforces zip-bomb cap + CRC/ISIZE.
    let gz = gzip_bytes(&raw_cpio);
    assert_eq!(
        extract_stage2_overlay_member(&gz, "mzd-boot", 1024 * 1024).unwrap(),
        payload
    );
    assert!(extract_stage2_overlay_member(&gz, "mzd-boot", 32).is_err());

    let mut bad_crc = gz.clone();
    let n = bad_crc.len();
    bad_crc[n - 6] ^= 0x01;
    assert!(matches!(
        extract_stage2_overlay_member(&bad_crc, "mzd-boot", 1024 * 1024),
        Err(OptionA2Error::IntegrityMismatch(_))
    ));

    let mut bad_isize = gz;
    bad_isize[n - 1] ^= 0x01;
    assert!(matches!(
        extract_stage2_overlay_member(&bad_isize, "mzd-boot", 1024 * 1024),
        Err(OptionA2Error::IntegrityMismatch(_))
    ));
}

#[test]
fn gzip_overlay_decompress_fits_under_128kib_stack_and_supports_multi_member() {
    let mut big_payload = Vec::with_capacity(140_000);
    big_payload.extend_from_slice(&[b'A'; 4096]);
    for i in 0..4096u32 {
        big_payload.extend_from_slice(format!("entry-{i:04}-mzd-stage2\n").as_bytes());
    }
    let cpio_a = build_newc_archive(&[CpioEntry {
        name: "bin/a",
        mode: CPIO_MODE_REG_EXEC,
        data: b"alpha",
    }])
    .unwrap();
    let cpio_b = build_newc_archive(&[CpioEntry {
        name: "mzd-boot",
        mode: CPIO_MODE_REG_EXEC,
        data: &big_payload,
    }])
    .unwrap();

    let mut multi_gz = gzip_bytes(&cpio_a);
    multi_gz.extend_from_slice(&gzip_bytes(&cpio_b));

    let expected = big_payload.clone();
    let handle = std::thread::Builder::new()
        .name("cpio-gzip-128k-stack".to_string())
        .stack_size(128 * 1024)
        .spawn(move || {
            let extracted =
                extract_stage2_overlay_member(&multi_gz, "mzd-boot", expected.len() + 4096)
                    .unwrap();
            assert_eq!(extracted, expected);
            assert!(extract_stage2_overlay_member(&multi_gz, "mzd-boot", 1024).is_err());
        })
        .expect("spawn 128 KiB stack thread");
    handle.join().expect("128 KiB stack thread panicked");
}

/// Raw SVR4 `newc` entry writer bypassing `validate_cpio_rel_path` so tests can synthesize
/// adversarial archives with `./mzd-boot`, `/mzd-boot`, or `..` traversal paths.
fn append_raw_newc_entry_unchecked(
    out: &mut Vec<u8>,
    ino: u32,
    mode: u32,
    name: &str,
    data: &[u8],
) {
    let name_bytes = name.as_bytes();
    let namesize = name_bytes.len() + 1;
    let hdr = format!(
        "070701{:08x}{:08x}{:08x}{:08x}{:08x}{:08x}{:08x}{:08x}{:08x}{:08x}{:08x}{:08x}{:08x}",
        ino,
        mode,
        0u32,
        0u32,
        1u32,
        0u32,
        data.len() as u32,
        0u32,
        0u32,
        0u32,
        0u32,
        namesize as u32,
        0u32,
    );
    out.extend_from_slice(hdr.as_bytes());
    out.extend_from_slice(name_bytes);
    out.push(0);
    let hdr_pad = align4(CPIO_NEWC_HDR_LEN + namesize) - (CPIO_NEWC_HDR_LEN + namesize);
    out.resize(out.len() + hdr_pad, 0u8);
    out.extend_from_slice(data);
    let data_pad = align4(data.len()) - data.len();
    out.resize(out.len() + data_pad, 0u8);
}

#[test]
fn extract_stage2_overlay_member_fails_closed_on_duplicate_or_concatenated_entries() {
    // 1. Exact duplicate `"mzd-boot"` entries in one archive MUST fail closed.
    let mut dup_same = Vec::new();
    append_newc_entry(
        &mut dup_same,
        1,
        CPIO_MODE_REG_EXEC,
        1,
        "mzd-boot",
        b"first",
    )
    .unwrap();
    append_newc_entry(
        &mut dup_same,
        2,
        CPIO_MODE_REG_EXEC,
        1,
        "mzd-boot",
        b"second",
    )
    .unwrap();
    append_newc_entry(&mut dup_same, 0, 0, 1, CPIO_TRAILER_NAME, &[]).unwrap();
    assert!(matches!(
        extract_stage2_overlay_member(&dup_same, "mzd-boot", 1024 * 1024),
        Err(OptionA2Error::InvalidInput(msg)) if msg.contains("duplicate")
    ));

    // 2. Alias duplicate (`"mzd-boot"` + `"./mzd-boot"` or `"/mzd-boot"`) MUST fail closed.
    let mut dup_alias = Vec::new();
    append_raw_newc_entry_unchecked(&mut dup_alias, 1, CPIO_MODE_REG_EXEC, "mzd-boot", b"one");
    append_raw_newc_entry_unchecked(&mut dup_alias, 2, CPIO_MODE_REG_EXEC, "./mzd-boot", b"two");
    append_raw_newc_entry_unchecked(&mut dup_alias, 0, 0, CPIO_TRAILER_NAME, &[]);
    assert!(matches!(
        extract_stage2_overlay_member(&dup_alias, "mzd-boot", 1024 * 1024),
        Err(OptionA2Error::InvalidInput(msg)) if msg.contains("duplicate")
    ));

    // 3. Regular `"mzd-boot"` followed by symlink `"mzd-boot"` MUST fail closed.
    let mut reg_then_sym = Vec::new();
    append_newc_entry(
        &mut reg_then_sym,
        1,
        CPIO_MODE_REG_EXEC,
        1,
        "mzd-boot",
        b"bin",
    )
    .unwrap();
    append_newc_entry(&mut reg_then_sym, 2, 0o120_777, 1, "mzd-boot", b"/evil").unwrap();
    append_newc_entry(&mut reg_then_sym, 0, 0, 1, CPIO_TRAILER_NAME, &[]).unwrap();
    assert!(matches!(
        extract_stage2_overlay_member(&reg_then_sym, "mzd-boot", 1024 * 1024),
        Err(OptionA2Error::InvalidInput(msg)) if msg.contains("duplicate")
    ));

    // 4. Concatenated CPIO archives (Linux unpack_to_rootfs shadow-overwrite attack) with
    //    `"mzd-boot"` in archive 1 and `"mzd-boot"` in archive 2 MUST fail closed.
    let mut concat_dup = build_newc_archive(&[CpioEntry {
        name: "mzd-boot",
        mode: CPIO_MODE_REG_EXEC,
        data: b"archive1",
    }])
    .unwrap();
    concat_dup.extend_from_slice(&[0u8; 16]); // NUL padding between concatenated archives
    concat_dup.extend_from_slice(
        &build_newc_archive(&[CpioEntry {
            name: "mzd-boot",
            mode: CPIO_MODE_REG_EXEC,
            data: b"archive2",
        }])
        .unwrap(),
    );
    assert!(matches!(
        extract_stage2_overlay_member(&concat_dup, "mzd-boot", 1024 * 1024),
        Err(OptionA2Error::InvalidInput(msg)) if msg.contains("duplicate")
    ));

    // 5. GNU-cpio 512-byte NUL trailer padding after a single unique `"mzd-boot"` MUST succeed,
    //    while non-zero trailing garbage MUST fail closed.
    let mut nul_padded = build_newc_archive(&[CpioEntry {
        name: "mzd-boot",
        mode: CPIO_MODE_REG_EXEC,
        data: b"clean-bin",
    }])
    .unwrap();
    nul_padded.resize(512, 0);
    assert_eq!(
        extract_stage2_overlay_member(&nul_padded, "mzd-boot", 1024 * 1024).unwrap(),
        b"clean-bin"
    );
    let mut bad_tail = nul_padded;
    bad_tail.extend_from_slice(b"GARBAGE");
    assert!(extract_stage2_overlay_member(&bad_tail, "mzd-boot", 1024 * 1024).is_err());

    // 6. Parent traversal entry `"foo/../mzd-boot"` MUST fail closed.
    let mut traversal = Vec::new();
    append_raw_newc_entry_unchecked(&mut traversal, 1, CPIO_MODE_REG_EXEC, "mzd-boot", b"ok");
    append_raw_newc_entry_unchecked(
        &mut traversal,
        2,
        CPIO_MODE_REG_EXEC,
        "foo/../mzd-boot",
        b"smuggled",
    );
    append_raw_newc_entry_unchecked(&mut traversal, 0, 0, CPIO_TRAILER_NAME, &[]);
    assert!(matches!(
        extract_stage2_overlay_member(&traversal, "mzd-boot", 1024 * 1024),
        Err(OptionA2Error::InvalidInput(msg)) if msg.contains("parent-traversal")
    ));
}
