// SPDX-License-Identifier: GPL-3.0-or-later
//! Unit tests for PID-1 USB Stage 2 self-upgrade (`execve`) validation and staging.

use super::*;
use crate::OptionA2Error;
use crate::cpio::{CPIO_MODE_REG_EXEC, CpioEntry, build_newc_archive};
use crate::path_a::tests::write_stored_test_zip;
use crate::sha256::Sha256;
use mzd_boot_menu::mzd_boot_kexec::kexec::BUNDLE_README_TEXT;
use std::fs;
use std::os::unix::fs::PermissionsExt;

/// Build a minimal valid static ARM32 little-endian ELF32 binary (`EM_ARM=40`, `ET_EXEC=2`,
/// 1 `PT_LOAD` segment, zero `PT_INTERP`) parameterized by `tag_byte` so tests can generate
/// distinct valid ELF images with different SHA-256 digests.
fn make_synthetic_static_arm32_elf(tag_byte: u8) -> Vec<u8> {
    let mut elf = vec![0u8; 4096];
    elf[0..4].copy_from_slice(b"\x7fELF");
    elf[4] = 1; // ELFCLASS32
    elf[5] = 1; // ELFDATA2LSB
    elf[6] = 1; // EV_CURRENT
    elf[16..18].copy_from_slice(&2u16.to_le_bytes()); // ET_EXEC
    elf[18..20].copy_from_slice(&40u16.to_le_bytes()); // EM_ARM
    elf[20..24].copy_from_slice(&1u32.to_le_bytes()); // e_version
    elf[28..32].copy_from_slice(&52u32.to_le_bytes()); // e_phoff
    elf[40..42].copy_from_slice(&52u16.to_le_bytes()); // e_ehsize
    elf[42..44].copy_from_slice(&32u16.to_le_bytes()); // e_phentsize
    elf[44..46].copy_from_slice(&1u16.to_le_bytes()); // e_phnum

    // Program header 0: PT_LOAD covering [0..4096]
    elf[52..56].copy_from_slice(&1u32.to_le_bytes()); // p_type = PT_LOAD
    elf[56..60].copy_from_slice(&0u32.to_le_bytes()); // p_offset
    elf[68..72].copy_from_slice(&4096u32.to_le_bytes()); // p_filesz
    elf[72..76].copy_from_slice(&4096u32.to_le_bytes()); // p_memsz
    elf[128..256].fill(tag_byte);
    elf
}

fn make_synthetic_dynamic_arm32_elf() -> Vec<u8> {
    let mut elf = make_synthetic_static_arm32_elf(0x33);
    elf[44..46].copy_from_slice(&2u16.to_le_bytes()); // 2 program headers
    // Program header 1: PT_INTERP @ offset 512
    let interp = b"/lib/ld-linux-armhf.so.3\0";
    elf[512..512 + interp.len()].copy_from_slice(interp);
    let ph1 = 52 + 32;
    elf[ph1..ph1 + 4].copy_from_slice(&3u32.to_le_bytes()); // p_type = PT_INTERP
    elf[ph1 + 4..ph1 + 8].copy_from_slice(&512u32.to_le_bytes());
    elf[ph1 + 16..ph1 + 20].copy_from_slice(&(interp.len() as u32).to_le_bytes());
    elf
}

fn make_temp_reexec_dir(prefix: &str) -> PathBuf {
    let base = std::env::temp_dir().join(format!(
        "{prefix}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let _ = fs::remove_dir_all(&base);
    fs::create_dir_all(&base).unwrap();
    base
}

fn maybe_gzip_overlay(cpio_bytes: Vec<u8>) -> (Vec<u8>, &'static str) {
    if let Ok(mut child) = std::process::Command::new("gzip")
        .args(["-6", "-c"])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .spawn()
    {
        use std::io::Write;
        if let Some(mut stdin) = child.stdin.take() {
            stdin.write_all(&cpio_bytes).unwrap();
        }
        let out = child.wait_with_output().unwrap();
        assert!(out.status.success());
        (out.stdout, "boot/recovery.cpio.gz")
    } else {
        (cpio_bytes, "boot/recovery.cpio")
    }
}

fn write_mzd_reexec_fixture(
    out: &Path,
    overlay_bytes: &[u8],
    recovery_entry: &str,
    tamper_manifest_sha: bool,
) -> String {
    let mut zimg = vec![0u8; 256];
    zimg[0x24..0x28].copy_from_slice(&crate::ARM_ZIMAGE_MAGIC_LE);
    zimg[0x28..0x2c].copy_from_slice(&0u32.to_le_bytes());
    zimg[0x2c..0x30].copy_from_slice(&256u32.to_le_bytes());
    let k_sha = Sha256::hash_bytes(&zimg);

    let mut dtb = vec![0u8; 64];
    dtb[0..4].copy_from_slice(&crate::FDT_MAGIC_BE);
    dtb[4..8].copy_from_slice(&64u32.to_be_bytes());
    dtb[8..12].copy_from_slice(&40u32.to_be_bytes());
    dtb[12..16].copy_from_slice(&60u32.to_be_bytes());
    dtb[16..20].copy_from_slice(&40u32.to_be_bytes());
    dtb[20..24].copy_from_slice(&17u32.to_be_bytes());
    dtb[24..28].copy_from_slice(&16u32.to_be_bytes());
    dtb[32..36].copy_from_slice(&0u32.to_be_bytes());
    dtb[36..40].copy_from_slice(&20u32.to_be_bytes());
    dtb[40..44].copy_from_slice(&1u32.to_be_bytes());
    dtb[44..48].copy_from_slice(&0u32.to_be_bytes());
    dtb[48..52].copy_from_slice(&2u32.to_be_bytes());
    dtb[52..56].copy_from_slice(&9u32.to_be_bytes());
    let d_sha = Sha256::hash_bytes(&dtb);

    let payload = vec![0x11u8; 256];
    let s1 = mzd_boot_layout::mzd1::build_synthetic_mzd1_image(2, 0, 0, 2, &payload);
    let s1_sha = Sha256::hash_bytes(&s1);

    let ov_sha = if tamper_manifest_sha {
        "ff".repeat(32)
    } else {
        Sha256::hash_bytes(overlay_bytes).to_hex()
    };

    let manifest = format!(
        "schema = 2\nid = \"greenlight\"\nname = \"Greenlight\"\nversion = \"2.0.0\"\nboard = \"mazda-gen1-imx6q\"\n\
         [files]\n\"os/zImage\" = \"{k_sha}\"\n\"os/board.dtb\" = \"{d_sha}\"\n\"boot/loader.bin\" = \"{s1_sha}\"\n\"{recovery_entry}\" = \"{ov_sha}\"\n"
    );
    write_stored_test_zip(
        out,
        &[
            ("README.txt", BUNDLE_README_TEXT.as_bytes()),
            ("manifest.toml", manifest.as_bytes()),
            ("os/zImage", &zimg),
            ("os/board.dtb", &dtb),
            ("boot/loader.bin", &s1),
            (recovery_entry, overlay_bytes),
        ],
    );
    ov_sha
}

#[test]
fn usb_reexec_argv_and_loop_guard_prevent_double_exec() {
    let base = make_temp_reexec_dir("mzd-usb-reexec-guard");
    let sentinel = base.join("reexeced");

    // Fresh boot: neither flag nor sentinel active.
    let orig = vec!["/mzd-boot".to_string()];
    assert!(!is_usb_reexec_active(&orig, &sentinel));

    // Built argv carries `/mzd-boot` + `--usb-reexec` exactly once.
    let reexec_argv = build_usb_reexec_argv(&orig);
    assert_eq!(
        reexec_argv,
        vec!["/mzd-boot".to_string(), USB_REEXEC_FLAG.to_string()]
    );
    assert!(is_usb_reexec_active(&reexec_argv, &sentinel));

    // Idempotent when called on args already containing `--usb-reexec`, and normalizes unknown argv0.
    let weird = vec![
        "/tmp/custom-path".to_string(),
        USB_REEXEC_FLAG.to_string(),
        "--extra".to_string(),
    ];
    assert_eq!(
        build_usb_reexec_argv(&weird),
        vec![
            "/mzd-boot".to_string(),
            USB_REEXEC_FLAG.to_string(),
            "--extra".to_string()
        ]
    );

    // Sentinel file alone blocks re-exec even if argv lacks `--usb-reexec`.
    fs::write(&sentinel, b"done\n").unwrap();
    assert!(is_usb_reexec_active(&orig, &sentinel));

    let _ = fs::remove_dir_all(&base);
}

#[test]
fn usb_reexec_staging_handles_identical_and_newer_gzipped_upgrade() {
    let base = make_temp_reexec_dir("mzd-usb-reexec-stage-ok");
    let old_elf = make_synthetic_static_arm32_elf(0x11);
    let new_elf = make_synthetic_static_arm32_elf(0x22);
    let old_sha = Sha256::hash_bytes(&old_elf);
    let new_sha = Sha256::hash_bytes(&new_elf);

    let self_exe = base.join("self-mzd-boot");
    fs::write(&self_exe, &old_elf).unwrap();
    let staged = base.join("mzd-boot-usb-exec");
    let sentinel = base.join("reexeced");
    let argv = vec!["/mzd-boot".to_string()];

    // 1. Matching SHA-256 -> UpToDate (zero staging, removes any stale staged file).
    let same_cpio = build_newc_archive(&[CpioEntry {
        name: "mzd-boot",
        mode: CPIO_MODE_REG_EXEC,
        data: &old_elf,
    }])
    .unwrap();
    let b_same = base.join("bundle-same.mzd");
    let same_ov_sha = write_mzd_reexec_fixture(&b_same, &same_cpio, "boot/recovery.cpio", false);
    fs::write(&staged, b"stale").unwrap();
    assert_eq!(
        stage_verified_mzd_overlay_for_reexec(
            &b_same,
            Some(&same_ov_sha),
            &self_exe,
            &staged,
            &sentinel,
            &argv,
        )
        .expect("identical SHA must succeed as UpToDate"),
        UsbReexecDecision::UpToDate { sha256: old_sha }
    );
    assert!(!staged.exists(), "stale staged file must be removed");

    // 2. Different SHA-256 inside gzipped `boot/recovery.cpio.gz` -> ReadyToExec with exact SHA,
    //    0700 perms, and readback bytes!
    let new_cpio = build_newc_archive(&[CpioEntry {
        name: "mzd-boot",
        mode: CPIO_MODE_REG_EXEC,
        data: &new_elf,
    }])
    .unwrap();
    let (ov_bytes, ov_name) = maybe_gzip_overlay(new_cpio);
    let b_new = base.join("bundle-new.mzd");
    let new_ov_sha = write_mzd_reexec_fixture(&b_new, &ov_bytes, ov_name, false);
    let dec = stage_verified_mzd_overlay_for_reexec(
        &b_new,
        Some(&new_ov_sha),
        &self_exe,
        &staged,
        &sentinel,
        &argv,
    )
    .expect("newer verified .mzd mzd-boot must stage cleanly");
    assert_eq!(
        dec,
        UsbReexecDecision::ReadyToExec {
            staged_path: staged.clone(),
            old_sha256: old_sha,
            new_sha256: new_sha,
            size_bytes: new_elf.len(),
        }
    );
    assert_eq!(fs::read(&staged).unwrap(), new_elf);
    assert_eq!(
        fs::metadata(&staged).unwrap().permissions().mode() & 0o777,
        0o700
    );

    // 3. Loop prevention: `--usb-reexec` argv OR sentinel file short-circuits immediately.
    let argv_reexec = build_usb_reexec_argv(&argv);
    assert_eq!(
        stage_verified_mzd_overlay_for_reexec(
            &b_new,
            Some(&new_ov_sha),
            &self_exe,
            &staged,
            &sentinel,
            &argv_reexec,
        )
        .unwrap(),
        UsbReexecDecision::AlreadyReexeced
    );
    fs::write(&sentinel, b"1\n").unwrap();
    assert_eq!(
        stage_verified_mzd_overlay_for_reexec(
            &b_new,
            Some(&new_ov_sha),
            &self_exe,
            &staged,
            &sentinel,
            &argv,
        )
        .unwrap(),
        UsbReexecDecision::AlreadyReexeced
    );

    let _ = fs::remove_dir_all(&base);
}

#[test]
fn usb_reexec_staging_fails_closed_on_corrupt_elf_wrong_arch_and_bad_sums() {
    let base = make_temp_reexec_dir("mzd-usb-reexec-stage-fail");
    let old_elf = make_synthetic_static_arm32_elf(0x11);
    let new_elf = make_synthetic_static_arm32_elf(0x22);
    let self_exe = base.join("self-mzd-boot");
    fs::write(&self_exe, &old_elf).unwrap();
    let staged = base.join("mzd-boot-usb-exec");
    let sentinel = base.join("reexeced");
    let argv = vec!["/mzd-boot".to_string()];

    // 1. Corrupt / non-ELF payload inside a validly hashed overlay MUST fail closed!
    let bad_cpio = build_newc_archive(&[CpioEntry {
        name: "mzd-boot",
        mode: CPIO_MODE_REG_EXEC,
        data: b"#!/bin/sh\necho not an elf\n",
    }])
    .unwrap();
    let b_corrupt = base.join("bundle-corrupt-elf.mzd");
    write_mzd_reexec_fixture(&b_corrupt, &bad_cpio, "boot/recovery.cpio", false);
    assert!(
        stage_verified_mzd_overlay_for_reexec(
            &b_corrupt, None, &self_exe, &staged, &sentinel, &argv
        )
        .is_err()
    );

    // 2. Dynamically-linked ARM32 ELF (has PT_INTERP) MUST fail closed for Stock 3.0.35 PID 1!
    let dyn_elf = make_synthetic_dynamic_arm32_elf();
    assert!(validate_stage2_arm32_static_elf(&dyn_elf).is_err());

    // 3. Wrong-architecture ELF (x86_64 e_machine=62) MUST fail closed!
    let mut x86_elf = make_synthetic_static_arm32_elf(0x44);
    x86_elf[18..20].copy_from_slice(&62u16.to_le_bytes());
    assert!(validate_stage2_arm32_static_elf(&x86_elf).is_err());

    // 4. Tampered manifest.toml [files] SHA-256 MUST fail closed!
    let new_cpio = build_newc_archive(&[CpioEntry {
        name: "mzd-boot",
        mode: CPIO_MODE_REG_EXEC,
        data: &new_elf,
    }])
    .unwrap();
    let (ov_bytes, ov_name) = maybe_gzip_overlay(new_cpio);
    let b_bad_sha = base.join("bundle-bad-sha.mzd");
    write_mzd_reexec_fixture(&b_bad_sha, &ov_bytes, ov_name, true);
    assert!(matches!(
        stage_verified_mzd_overlay_for_reexec(
            &b_bad_sha, None, &self_exe, &staged, &sentinel, &argv
        ),
        Err(OptionA2Error::IntegrityMismatch(_))
    ));

    // 5. TOCTOU expected_overlay_sha256 mismatch and symlinked .mzd MUST fail closed!
    let b_ok = base.join("bundle-ok.mzd");
    write_mzd_reexec_fixture(&b_ok, &ov_bytes, ov_name, false);
    assert!(matches!(
        stage_verified_mzd_overlay_for_reexec(
            &b_ok,
            Some(&"aa".repeat(32)),
            &self_exe,
            &staged,
            &sentinel,
            &argv,
        ),
        Err(OptionA2Error::IntegrityMismatch(_))
    ));
    let sym_bundle = base.join("symlink-bundle.mzd");
    std::os::unix::fs::symlink(&b_ok, &sym_bundle).unwrap();
    assert!(
        stage_verified_mzd_overlay_for_reexec(
            &sym_bundle,
            None,
            &self_exe,
            &staged,
            &sentinel,
            &argv,
        )
        .is_err()
    );

    let _ = fs::remove_dir_all(&base);
}

#[test]
fn validate_stage2_arm32_static_elf_unconditionally_rejects_any_pt_interp_phdr() {
    // Baseline valid static ARM32 ELF passes.
    let valid = make_synthetic_static_arm32_elf(0x55);
    assert!(validate_stage2_arm32_static_elf(&valid).is_ok());

    // 1. Standard PT_INTERP ("/lib/ld-linux-armhf.so.3") fails closed.
    let std_dyn = make_synthetic_dynamic_arm32_elf();
    assert!(parse_elf_pt_interp(&std_dyn).is_some());
    let err = validate_stage2_arm32_static_elf(&std_dyn).unwrap_err();
    assert!(matches!(err, OptionA2Error::InvalidInput(_)));
    assert!(err.to_string().contains("PT_INTERP"));

    // 2. Malformed PT_INTERP with p_filesz = 0 (invisible to parse_elf_pt_interp string
    //    heuristics) MUST still fail closed unconditionally.
    let mut zero_len_interp = make_synthetic_static_arm32_elf(0x66);
    zero_len_interp[44..46].copy_from_slice(&2u16.to_le_bytes()); // e_phnum = 2
    let ph1 = 52 + 32;
    zero_len_interp[ph1..ph1 + 4].copy_from_slice(&3u32.to_le_bytes()); // p_type = PT_INTERP
    zero_len_interp[ph1 + 4..ph1 + 8].copy_from_slice(&512u32.to_le_bytes()); // p_offset
    zero_len_interp[ph1 + 16..ph1 + 20].copy_from_slice(&0u32.to_le_bytes()); // p_filesz = 0
    assert_eq!(parse_elf_pt_interp(&zero_len_interp), None);
    assert!(matches!(
        validate_stage2_arm32_static_elf(&zero_len_interp),
        Err(OptionA2Error::InvalidInput(msg)) if msg.contains("PT_INTERP")
    ));

    // 3. Malformed PT_INTERP with non-'/' relative interpreter string (also invisible to
    //    parse_elf_pt_interp) MUST still fail closed unconditionally.
    let mut rel_interp = make_synthetic_static_arm32_elf(0x77);
    rel_interp[44..46].copy_from_slice(&2u16.to_le_bytes()); // e_phnum = 2
    let bad_path = b"relative/ld-linux.so.3\0";
    rel_interp[512..512 + bad_path.len()].copy_from_slice(bad_path);
    rel_interp[ph1..ph1 + 4].copy_from_slice(&3u32.to_le_bytes()); // p_type = PT_INTERP
    rel_interp[ph1 + 4..ph1 + 8].copy_from_slice(&512u32.to_le_bytes()); // p_offset
    rel_interp[ph1 + 16..ph1 + 20].copy_from_slice(&(bad_path.len() as u32).to_le_bytes());
    assert_eq!(parse_elf_pt_interp(&rel_interp), None);
    assert!(matches!(
        validate_stage2_arm32_static_elf(&rel_interp),
        Err(OptionA2Error::InvalidInput(msg)) if msg.contains("PT_INTERP")
    ));

    // 4. Malformed PT_INTERP pointing past EOF (also invisible to parse_elf_pt_interp) MUST
    //    still fail closed unconditionally.
    let mut oob_interp = make_synthetic_static_arm32_elf(0x88);
    oob_interp[44..46].copy_from_slice(&2u16.to_le_bytes()); // e_phnum = 2
    oob_interp[ph1..ph1 + 4].copy_from_slice(&3u32.to_le_bytes()); // p_type = PT_INTERP
    oob_interp[ph1 + 4..ph1 + 8].copy_from_slice(&999_999u32.to_le_bytes()); // p_offset > len
    oob_interp[ph1 + 16..ph1 + 20].copy_from_slice(&32u32.to_le_bytes());
    assert_eq!(parse_elf_pt_interp(&oob_interp), None);
    assert!(matches!(
        validate_stage2_arm32_static_elf(&oob_interp),
        Err(OptionA2Error::InvalidInput(msg)) if msg.contains("PT_INTERP")
    ));
}
