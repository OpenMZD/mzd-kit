// SPDX-License-Identifier: GPL-3.0-or-later
//! Unit tests for SVR4 newc CPIO builder & parser.

use super::*;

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

    // Gzipped overlay (via system gzip when present) extracts bit-exact payload.
    if let Ok(mut child) = std::process::Command::new("gzip")
        .args(["-6", "-c"])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .spawn()
    {
        use std::io::Write;
        if let Some(mut stdin) = child.stdin.take() {
            stdin.write_all(&raw_cpio).unwrap();
        }
        let out = child.wait_with_output().unwrap();
        assert!(out.status.success());
        assert_eq!(
            extract_stage2_overlay_member(&out.stdout, "mzd-boot", 1024 * 1024).unwrap(),
            payload
        );
        // Bound enforcement fails closed.
        assert!(extract_stage2_overlay_member(&out.stdout, "mzd-boot", 32).is_err());
    }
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
    push_zeros(out, hdr_pad);
    out.extend_from_slice(data);
    let data_pad = align4(data.len()) - data.len();
    push_zeros(out, data_pad);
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
