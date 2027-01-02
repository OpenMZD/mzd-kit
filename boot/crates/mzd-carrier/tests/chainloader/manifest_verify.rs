// SPDX-License-Identifier: GPL-3.0-or-later
//! `manifest_verify` integration tests for `mzd-carrier`.

use crate::common::{
    Fixture, MzdFixtureSpec, TempDir, build_synthetic_fdt_v17, synthetic_dtb_bytes,
    synthetic_glk2_jump_module_bytes, synthetic_initramfs_bytes, synthetic_kexec_bytes,
    synthetic_zimage_bytes, write_test_mzd_bundle,
};
use mzd_carrier::manifest::{
    BootManifest, EscapeHatch, MANIFEST_SCHEMA_V2, ManifestError, PayloadKind, SafeRelPath,
    SafetyPolicy,
};
use mzd_carrier::platform::{CarrierPlatform, PlatformConfig};
use mzd_carrier::sha256::{Digest, Sha256};
use mzd_carrier::verify::{
    MAX_DTB_BYTES, VerifyError, verify_and_load_mzd_boot_payloads, verify_mzd_streaming,
};
use mzd_carrier::{DryRunOutcome, FallthroughReason, dry_run};
use std::fs;
use std::io::Cursor;
use std::process::Command;

#[test]
fn sha256_nist_fips_180_4_vectors_and_streaming() {
    assert_eq!(
        Sha256::hash_bytes(b"").to_hex(),
        "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
    );
    assert_eq!(
        Sha256::hash_bytes(b"abc").to_hex(),
        "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
    );
    let data: Vec<u8> = (0..150_000u32)
        .map(|i| ((i.wrapping_mul(31) ^ (i >> 3)) & 0xff) as u8)
        .collect();
    let expected = Sha256::hash_bytes(&data);
    let mut cur = Cursor::new(&data);
    let (stream_digest, len) = Sha256::hash_reader(&mut cur).unwrap();
    assert_eq!(len, data.len() as u64);
    assert_eq!(stream_digest, expected);

    let upper = "BA7816BF8F01CFEA414140DE5DAE2223B00361A396177A9CB410FF61F20015AD";
    let d = Digest::from_hex(upper).unwrap();
    assert_eq!(d, Sha256::hash_bytes(b"abc"));
    assert_ne!(d, Sha256::hash_bytes(b"abd"));
    assert!(Digest::from_hex_strict(&format!(" {upper} ")).is_err());
}

#[test]
fn manifest_parses_schema_v2_example_and_round_trips() {
    let h1 = "1".repeat(64);
    let h2 = "2".repeat(64);
    let h3 = "3".repeat(64);
    let h4 = "4".repeat(64);
    let doc = format!(
        "\
schema = 2 # schema v2
name = \"Greenlight OS 2.0.0\"
board = 'mazda-gen1-imx6q'

cmdline = \"console=ttymxc1,115200 quiet loglevel=4 root=/dev/sda2 ro # not a comment\"

[files]
\"boot/kexec.ko\" = \"{h1}\"
\"os/zImage\" = \"{h2}\"
\"os/board.dtb\" = \"{h3}\"
\"os/initramfs.cpio.gz\" = \"{h4}\"

[safety]
max_unsettled_boots = 2
defer_on_reverse = true
escape_hatch = \"hold-back\"
"
    );

    let crlf_bom = format!("\u{feff}{}", doc.replace('\n', "\r\n"));
    let parsed = BootManifest::parse_bundle(&crlf_bom).expect("parse schema v2 example");
    assert_eq!(parsed.schema, MANIFEST_SCHEMA_V2);
    assert_eq!(parsed.name, "Greenlight OS 2.0.0");
    assert_eq!(parsed.board, "mazda-gen1-imx6q");
    assert_eq!(
        parsed.cmdline.as_deref(),
        Some("console=ttymxc1,115200 quiet loglevel=4 root=/dev/sda2 ro # not a comment")
    );
    assert_eq!(parsed.safety.max_unsettled_boots, 2);
    assert!(parsed.safety.defer_on_reverse);
    assert_eq!(parsed.safety.escape_hatch, EscapeHatch::HoldBack);

    let serialized = parsed.to_bundle_toml_string();
    let reparsed = BootManifest::parse_bundle(&serialized).expect("round-trip parse");
    assert_eq!(parsed, reparsed);
}

#[test]
fn manifest_rejects_path_traversal_bad_schema_and_retired_keys() {
    for p in [
        "",
        "/boot/zImage",
        "../evil.ko",
        "boot/../evil.ko",
        "./boot/zImage",
        "boot//zImage",
        "boot\\zImage",
        "C:boot/zImage",
        "boot/z\0Image",
    ] {
        assert!(
            matches!(
                SafeRelPath::parse(p),
                Err(ManifestError::InvalidPath { .. })
            ),
            "expected InvalidPath for {p:?}"
        );
    }

    let h = "a".repeat(64);
    let base = format!(
        "schema = 2\nname = \"Greenlight\"\nboard = \"mazda-gen1-imx6q\"\n\
         [files]\n\"boot/kexec.ko\" = \"{h}\"\n\"os/zImage\" = \"{h}\"\n\
         \"os/board.dtb\" = \"{h}\"\n\"os/initramfs.cpio.gz\" = \"{h}\"\n"
    );
    assert!(BootManifest::parse_bundle(&base).is_ok());
    assert!(matches!(
        BootManifest::parse_bundle(&base.replace("schema = 2", "schema = 1")),
        Err(ManifestError::UnsupportedSchema {
            got: 1,
            expected: 2
        })
    ));
    assert!(matches!(
        BootManifest::parse_bundle(&base.replace(&format!("\"os/board.dtb\" = \"{h}\"\n"), "")),
        Err(ManifestError::MissingField("os/board.dtb"))
    ));
    assert!(BootManifest::parse_bundle(&format!("{base}\n[extra]\nfoo = \"bar\"\n")).is_err());
    assert!(
        BootManifest::parse_bundle(&format!("{base}\n[safety]\nmax_unsettled_boots = 0\n"))
            .is_err()
    );
    assert!(BootManifest::parse_bundle(&format!("{base}\"boot/loader.bin\" = \"{h}\"\n")).is_err());
    assert!(
        BootManifest::parse_bundle(&format!(
            "{base}\"boot/mzd-boot-initramfs.cpio.zst\" = \"{h}\"\n"
        ))
        .is_err()
    );
    let bad_cmdline = format!(
        "schema = 2\nname = \"G\"\nboard = \"b\"\ncmdline = \"console=ttymxc1\\u0007quiet\"\n\
         [files]\n\"os/zImage\" = \"{h}\"\n\"os/board.dtb\" = \"{h}\"\n"
    );
    assert!(BootManifest::parse_bundle(&bad_cmdline).is_err());
}

#[test]
fn verifier_detects_bad_hash_on_every_payload() {
    for kind in [
        PayloadKind::KexecModule,
        PayloadKind::Kernel,
        PayloadKind::Dtb,
        PayloadKind::Initramfs,
    ] {
        let dir = TempDir::new(&format!("bad-hash-{}", kind.as_key()));
        let ko = synthetic_kexec_bytes(b"KO");
        let kern = synthetic_zimage_bytes(b"KERN");
        let dtb = synthetic_dtb_bytes(b"DTB");
        let ir = synthetic_initramfs_bytes(b"IR");
        let bad_sha = Digest([0xaa; 32]);
        let mut spec = MzdFixtureSpec::new(
            "Tamper Test",
            Some(&ko),
            &kern,
            &dtb,
            Some(("os/initramfs.cpio.gz", &ir)),
        );
        match kind {
            PayloadKind::KexecModule => spec.kexec_sha_override = Some(bad_sha),
            PayloadKind::Kernel => spec.kernel_sha_override = Some(bad_sha),
            PayloadKind::Dtb => spec.dtb_sha_override = Some(bad_sha),
            PayloadKind::Initramfs => spec.initramfs_sha_override = Some(bad_sha),
            _ => unreachable!(),
        }
        let bundle = dir.path().join("tampered.mzd");
        write_test_mzd_bundle(&bundle, &spec);

        let err = verify_mzd_streaming(&bundle).unwrap_err();
        assert!(
            matches!(
                err,
                VerifyError::Bundle {
                    source: mzd_carrier::KexecError::IntegrityMismatch(_),
                    ..
                }
            ),
            "expected IntegrityMismatch for {kind}, got {err:?}"
        );
    }
}

#[test]
fn end_to_end_cli_verify_and_dry_run_interlocks() {
    let bin = env!("CARGO_BIN_EXE_mzd-carrier");
    let fix = Fixture::create("cli-mzd-e2e", SafetyPolicy::default());
    let bundle_s = fix.bundle_path.to_str().unwrap();

    // 1. CLI `verify --bundle`
    let verify_out = Command::new(bin)
        .args(["verify", "--bundle", bundle_s])
        .output()
        .expect("run mzd-carrier verify");
    assert!(
        verify_out.status.success(),
        "verify failed: {}",
        String::from_utf8_lossy(&verify_out.stderr)
    );
    assert!(String::from_utf8_lossy(&verify_out.stdout).contains("VERIFY_OK"));

    // 2. CLI `dry-run` with explicit idle Reverse GPIO file (active-low: '1' = idle)
    let rev_gpio = fix.boot_dir().join("sim-reverse-gpio");
    fs::write(&rev_gpio, "1\n").unwrap();
    let dry_ok = Command::new(bin)
        .args([
            "dry-run",
            "--bundle",
            bundle_s,
            "--reverse-gpio",
            rev_gpio.to_str().unwrap(),
        ])
        .output()
        .expect("run mzd-carrier dry-run");
    assert!(
        dry_ok.status.success(),
        "dry-run failed: {}",
        String::from_utf8_lossy(&dry_ok.stderr)
    );
    assert!(String::from_utf8_lossy(&dry_ok.stdout).contains("WOULD_CHAINLOAD"));

    // 3. Reverse asserted ('0') -> exit code 13
    fs::write(&rev_gpio, "0\n").unwrap();
    let dry_rev = Command::new(bin)
        .args([
            "dry-run",
            "--bundle",
            bundle_s,
            "--reverse-gpio",
            rev_gpio.to_str().unwrap(),
        ])
        .output()
        .expect("run dry-run reverse");
    assert_eq!(dry_rev.status.code(), Some(13));
    assert!(String::from_utf8_lossy(&dry_rev.stderr).contains("REVERSE_ENGAGED"));

    // 4. Escape flag present -> exit code 14
    fs::write(&rev_gpio, "1\n").unwrap();
    let esc_flag = fix.boot_dir().join("sim-escape-flag");
    fs::write(&esc_flag, "1").unwrap();
    let dry_esc = Command::new(bin)
        .args([
            "dry-run",
            "--bundle",
            bundle_s,
            "--reverse-gpio",
            rev_gpio.to_str().unwrap(),
            "--escape-flag",
            esc_flag.to_str().unwrap(),
        ])
        .output()
        .expect("run dry-run escape");
    assert_eq!(dry_esc.status.code(), Some(14));
    assert!(String::from_utf8_lossy(&dry_esc.stderr).contains("ESCAPE_HATCH_TRIGGERED"));

    // 5. Missing explicit --reverse-gpio -> exit 13
    let missing_gpio = fix.boot_dir().join("does-not-exist-gpio");
    let dry_missing = Command::new(bin)
        .args([
            "dry-run",
            "--bundle",
            bundle_s,
            "--reverse-gpio",
            missing_gpio.to_str().unwrap(),
        ])
        .output()
        .expect("run dry-run missing explicit reverse-gpio");
    assert_eq!(dry_missing.status.code(), Some(13));
    assert!(String::from_utf8_lossy(&dry_missing.stderr).contains("REVERSE_PROBE_FAILED"));
}

#[test]
fn cli_verify_exits_10_on_bundle_open_and_11_on_integrity_failure() {
    let bin = env!("CARGO_BIN_EXE_mzd-carrier");
    let dir = TempDir::new("cli-verify-exit-codes");

    let verify_missing = Command::new(bin)
        .args([
            "verify",
            "--bundle",
            dir.path().join("missing.mzd").to_str().unwrap(),
        ])
        .output()
        .expect("run verify on missing .mzd");
    assert_eq!(verify_missing.status.code(), Some(10));

    let bad_zip = dir.path().join("corrupt.mzd");
    fs::write(&bad_zip, b"not-a-zip").unwrap();
    let verify_bad_zip = Command::new(bin)
        .args(["verify", "--bundle", bad_zip.to_str().unwrap()])
        .output()
        .expect("run verify on corrupt .mzd");
    assert_eq!(verify_bad_zip.status.code(), Some(10));

    let ko = synthetic_kexec_bytes(b"KO");
    let kern = synthetic_zimage_bytes(b"KERN");
    let dtb = synthetic_dtb_bytes(b"DTB");
    let tampered_mzd = dir.path().join("tampered.mzd");
    let mut bad_spec = MzdFixtureSpec::new("Tampered CLI", Some(&ko), &kern, &dtb, None);
    bad_spec.kernel_sha_override = Some(Digest([0xbb; 32]));
    write_test_mzd_bundle(&tampered_mzd, &bad_spec);
    let verify_tampered = Command::new(bin)
        .args(["verify", "--bundle", tampered_mzd.to_str().unwrap()])
        .output()
        .expect("run verify on tampered .mzd");
    assert_eq!(verify_tampered.status.code(), Some(11));
}

#[test]
fn verifier_rejects_empty_payload_bad_magic_and_oversized_dtb() {
    let dir = TempDir::new("mzd-bad-payloads");
    let ok_ko = synthetic_kexec_bytes(b"OK-KO");
    let ok_kern = synthetic_zimage_bytes(b"OK-KERNEL-IMAGE");
    let ok_dtb = synthetic_dtb_bytes(b"OK-DTB");

    // 1. 0-byte kexec_module
    let b_empty = dir.path().join("empty-ko.mzd");
    write_test_mzd_bundle(
        &b_empty,
        &MzdFixtureSpec::new("EmptyKO", Some(b""), &ok_kern, &ok_dtb, None),
    );
    assert!(matches!(
        verify_mzd_streaming(&b_empty),
        Err(VerifyError::Bundle { .. })
    ));

    // 2. Bad ELF magic on kexec_module
    let bad_ko = b"NOT-AN-ELF-MODULE".repeat(16);
    let b_magic = dir.path().join("bad-ko.mzd");
    write_test_mzd_bundle(
        &b_magic,
        &MzdFixtureSpec::new("BadKO", Some(&bad_ko), &ok_kern, &ok_dtb, None),
    );
    assert!(matches!(
        verify_mzd_streaming(&b_magic),
        Err(VerifyError::Bundle { .. })
    ));

    // 3. Bad FDT magic on DTB
    let bad_dtb = b"NOT-A-DTB-HEADER".repeat(16);
    let b_dtb = dir.path().join("bad-dtb.mzd");
    write_test_mzd_bundle(
        &b_dtb,
        &MzdFixtureSpec::new("BadDTB", Some(&ok_ko), &ok_kern, &bad_dtb, None),
    );
    assert!(matches!(
        verify_mzd_streaming(&b_dtb),
        Err(VerifyError::Bundle { .. })
    ));

    // 4. Bad ARM zImage magic
    let bad_kern = b"NOT-A-KERNEL-IMAGE".repeat(16);
    let b_kern = dir.path().join("bad-kern.mzd");
    write_test_mzd_bundle(
        &b_kern,
        &MzdFixtureSpec::new("BadKern", Some(&ok_ko), &bad_kern, &ok_dtb, None),
    );
    assert!(matches!(
        verify_mzd_streaming(&b_kern),
        Err(VerifyError::Bundle { .. })
    ));

    // 5. Oversized DTB (> MAX_DTB_BYTES)
    let mut big_dtb = vec![0u8; (MAX_DTB_BYTES as usize) + 1];
    big_dtb[0..4].copy_from_slice(&mzd_carrier::verify::FDT_MAGIC);
    let b_big = dir.path().join("big-dtb.mzd");
    write_test_mzd_bundle(
        &b_big,
        &MzdFixtureSpec::new("BigDTB", Some(&ok_ko), &ok_kern, &big_dtb, None),
    );
    assert!(matches!(
        verify_mzd_streaming(&b_big),
        Err(VerifyError::Bundle { .. })
    ));

    // 6. Omitted initramfs succeeds in dry_run; omitted boot/kexec.ko fails closed in boot loader.
    let ko_jump = synthetic_glk2_jump_module_bytes(b"JUMP");
    let dtb_inplace = build_synthetic_fdt_v17(true, false, false);
    let b_no_ir = dir.path().join("no-ir.mzd");
    write_test_mzd_bundle(
        &b_no_ir,
        &MzdFixtureSpec::new("NoIR", Some(&ko_jump), &ok_kern, &dtb_inplace, None),
    );
    let rev = dir.path().join("rev");
    fs::write(&rev, "1\n").unwrap();
    let mut plat = CarrierPlatform::new(PlatformConfig {
        reverse_gpio_paths: vec![rev],
        explicit_reverse_gpio: true,
        reverse_gpio_export_num: None,
        escape_flag_paths: vec![],
        input_dev_dir: dir.path().join("no-input"),
        ..PlatformConfig::default()
    });
    assert!(matches!(
        dry_run(&b_no_ir, &mut plat),
        DryRunOutcome::WouldChainload { .. }
    ));

    let b_no_ko = dir.path().join("no-ko.mzd");
    write_test_mzd_bundle(
        &b_no_ko,
        &MzdFixtureSpec::new("NoKO", None, &ok_kern, &ok_dtb, None),
    );
    let err = verify_and_load_mzd_boot_payloads(&b_no_ko).unwrap_err();
    assert!(matches!(
        err,
        VerifyError::Missing {
            kind: PayloadKind::KexecModule,
            ..
        }
    ));
    let _ = FallthroughReason::ReverseEngaged;
}
