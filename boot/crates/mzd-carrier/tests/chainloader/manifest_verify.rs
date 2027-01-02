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
use mzd_carrier::platform::{MockPlatform, PlatformEvent};
use mzd_carrier::sha256::{Digest, Sha256};
use mzd_carrier::state::{load_state, state_file_path};
use mzd_carrier::verify::{
    MAX_DTB_BYTES, UIMAGE_MAGIC_BE, VerifyError, verify_and_load_mzd_boot_payloads,
    verify_mzd_streaming,
};
use mzd_carrier::{BootOutcome, DryRunOutcome, FallthroughReason, dry_run, execute_boot};
use std::fs;
use std::io::Cursor;
use std::process::Command;

#[test]
fn sha256_nist_fips_180_4_vectors() {
    assert_eq!(
        Sha256::hash_bytes(b"").to_hex(),
        "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
    );
    assert_eq!(
        Sha256::hash_bytes(b"abc").to_hex(),
        "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
    );
    assert_eq!(
        Sha256::hash_bytes(b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq").to_hex(),
        "248d6a61d20638b8e5c026930c3e6039a33ce45964ff2167f6ecedd419db06c1"
    );
    assert_eq!(
        Sha256::hash_bytes(
            b"abcdefghbcdefghicdefghijdefghijkefghijklfghijklmghijklmnhijklmnoijklmnopjklmnopqklmnopqrlmnopqrsmnopqrstnopqrstu"
        )
        .to_hex(),
        "cf5b16a778af8380036ce59e7b0492370b249b11e8f07a51afac45037afee9d1"
    );
    // 1,000,000 repetitions of 'a' (NIST vector)
    let mut h = Sha256::new();
    let chunk = [b'a'; 1000];
    for _ in 0..1000 {
        h.update(&chunk);
    }
    assert_eq!(
        h.finalize().to_hex(),
        "cdc76e5c9914fb9281a1c7e284d73e67f1809a48a497200e046d39ccc7112cd0"
    );
}

#[test]
fn sha256_streaming_matches_across_arbitrary_chunk_boundaries() {
    // Exercise 55/56/63/64/65-byte block padding edges plus multi-buffer 150 KiB stream.
    let data: Vec<u8> = (0..150_000u32)
        .map(|i| ((i.wrapping_mul(31) ^ (i >> 3)) & 0xff) as u8)
        .collect();
    let expected = Sha256::hash_bytes(&data);

    for chunk_size in [1usize, 7, 55, 56, 63, 64, 65, 127, 4096] {
        let mut h = Sha256::new();
        for c in data.chunks(chunk_size) {
            h.update(c);
        }
        assert_eq!(
            h.finalize(),
            expected,
            "mismatch at chunk_size={chunk_size}"
        );
    }

    let mut cur = Cursor::new(&data);
    let (stream_digest, len) = Sha256::hash_reader(&mut cur).unwrap();
    assert_eq!(len, data.len() as u64);
    assert_eq!(stream_digest, expected);
}

#[test]
fn digest_hex_validation() {
    let upper = "BA7816BF8F01CFEA414140DE5DAE2223B00361A396177A9CB410FF61F20015AD";
    let d = Digest::from_hex(upper).unwrap();
    assert_eq!(d.to_hex(), upper.to_ascii_lowercase());
    assert!(d.ct_eq(&Sha256::hash_bytes(b"abc")));
    assert!(!d.ct_eq(&Sha256::hash_bytes(b"abd")));

    assert!(Digest::from_hex_strict("short").is_err());
    assert!(Digest::from_hex_strict(&"g".repeat(64)).is_err());
    assert!(Digest::from_hex_strict(&format!(" {} ", "a".repeat(62))).is_err());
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

    // Also test CRLF line endings + UTF-8 BOM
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
fn manifest_rejects_path_traversal_and_absolute_paths() {
    let bad_paths = [
        "",
        "/boot/zImage",
        "/etc/passwd",
        "../evil.ko",
        "boot/../evil.ko",
        "boot/../../etc/passwd",
        "./boot/zImage",
        "boot/./zImage",
        "boot//zImage",
        "boot/zImage/",
        "boot\\zImage",
        "C:boot/zImage",
        "boot/z\0Image",
    ];
    for p in bad_paths {
        assert!(
            matches!(
                SafeRelPath::parse(p),
                Err(ManifestError::InvalidPath { .. })
            ),
            "expected InvalidPath for {p:?}"
        );
    }

    assert!(SafeRelPath::parse("oc_kexec.ko").is_ok());
    assert!(SafeRelPath::parse("boot/zImage-7.3.7-greenlight").is_ok());
    assert!(SafeRelPath::parse("a/b/c/initramfs.cpio.gz").is_ok());
}

#[test]
fn manifest_rejects_bad_schema_missing_sha256_unknown_keys_and_invalid_safety() {
    let h = "a".repeat(64);
    let base = format!(
        "\
schema = 2
name = \"Greenlight\"
board = \"mazda-gen1-imx6q\"
[files]
\"boot/kexec.ko\" = \"{h}\"
\"os/zImage\" = \"{h}\"
\"os/board.dtb\" = \"{h}\"
\"os/initramfs.cpio.gz\" = \"{h}\"
"
    );
    assert!(BootManifest::parse_bundle(&base).is_ok());

    // Wrong schema version (v1 rejected fail-closed)
    let bad_schema = base.replace("schema = 2", "schema = 1");
    assert!(matches!(
        BootManifest::parse_bundle(&bad_schema),
        Err(ManifestError::UnsupportedSchema {
            got: 1,
            expected: 2
        })
    ));

    // Missing required DTB entry
    let missing_dtb = base.replace(&format!("\"os/board.dtb\" = \"{h}\"\n"), "");
    assert!(matches!(
        BootManifest::parse_bundle(&missing_dtb),
        Err(ManifestError::MissingField("os/board.dtb"))
    ));

    // Unknown table
    let unknown_table = format!("{base}\n[extra]\nfoo = \"bar\"\n");
    assert!(matches!(
        BootManifest::parse_bundle(&unknown_table),
        Err(ManifestError::Toml(ref msg)) if msg.contains("extra")
    ));

    // Unknown key
    let unknown_key = format!("extra_key = \"nope\"\n{base}");
    assert!(matches!(
        BootManifest::parse_bundle(&unknown_key),
        Err(ManifestError::Toml(ref msg)) if msg.contains("extra_key")
    ));

    // Duplicate key
    let dup_key = format!("schema = 2\n{base}");
    assert!(matches!(
        BootManifest::parse_bundle(&dup_key),
        Err(ManifestError::Toml(ref msg)) if msg.contains("duplicate")
    ));

    // Duplicate table
    let dup_table = format!("{base}\n[files]\n\"os/extra\" = \"{h}\"\n");
    assert!(matches!(
        BootManifest::parse_bundle(&dup_table),
        Err(ManifestError::Toml(ref msg)) if msg.contains("duplicate")
    ));

    // Path traversal inside manifest
    let trav = base.replace("boot/kexec.ko", "boot/../../tmp/evil.ko");
    assert!(matches!(
        BootManifest::parse_bundle(&trav),
        Err(ManifestError::InvalidPath { .. })
    ));

    // Zero max_unsettled_boots rejected
    let zero_attempts = format!("{base}\n[safety]\nmax_unsettled_boots = 0\n");
    assert!(matches!(
        BootManifest::parse_bundle(&zero_attempts),
        Err(ManifestError::InvalidValue { .. })
    ));

    // Unknown escape_hatch rejected
    let bad_hatch = format!("{base}\n[safety]\nescape_hatch = \"magic-button\"\n");
    assert!(matches!(
        BootManifest::parse_bundle(&bad_hatch),
        Err(ManifestError::Toml(ref msg)) if msg.contains("magic-button")
    ));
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
            matches!(err, VerifyError::HashMismatch { kind: k, .. } if k == kind),
            "expected HashMismatch for {kind}, got {err:?}"
        );

        let mut mock = MockPlatform::with_state_inspection(dir.path());
        let dry = dry_run(&bundle, &mut mock);
        assert!(matches!(
            dry,
            DryRunOutcome::WouldFallthrough {
                reason: FallthroughReason::Integrity(VerifyError::HashMismatch { kind: k, .. }),
                ..
            } if k == kind
        ));

        let mut mock_boot = MockPlatform::with_state_inspection(dir.path());
        let out = execute_boot(&bundle, "", &mut mock_boot);
        assert!(matches!(
            out,
            BootOutcome::FallthroughToStock {
                reason: FallthroughReason::Integrity(VerifyError::HashMismatch { kind: k, .. })
            } if k == kind
        ));
        assert!(!state_file_path(dir.path()).exists());
        assert!(!mock_boot.events.iter().any(|e| matches!(
            e,
            PlatformEvent::QuiesceStorage | PlatformEvent::KexecLoadModule { .. }
        )));
    }
}

#[test]
fn end_to_end_cli_verify_dry_run_settle_and_tamper_detection() {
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

    // 3. CLI `dry-run` with Reverse asserted ('0' = engaged) -> exit code 13!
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

    // 4. CLI `dry-run` with escape flag present -> exit code 14!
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
    fs::remove_file(&esc_flag).unwrap();

    // 5. CLI `settle --bundle`
    let settle_out = Command::new(bin)
        .args(["settle", "--bundle", bundle_s])
        .output()
        .expect("run mzd-carrier settle");
    assert!(settle_out.status.success());
    assert!(String::from_utf8_lossy(&settle_out.stdout).contains("SETTLE_OK"));

    // 6. Missing explicit --reverse-gpio fails closed with exit 13!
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

    // 7. Missing `.mzd` file cleanly falls through with exit 10 in engine `execute_boot`.
    let mut mock = MockPlatform::default();
    let missing_out = execute_boot(&fix.boot_dir().join("missing.mzd"), "", &mut mock);
    assert!(matches!(
        missing_out,
        BootOutcome::FallthroughToStock { ref reason } if reason.exit_code() == 10
    ));
    assert!(mock.events.is_empty());
}

#[test]
fn cli_verify_exits_10_on_bundle_open_and_11_on_integrity_failure() {
    let bin = env!("CARGO_BIN_EXE_mzd-carrier");
    let dir = TempDir::new("cli-verify-exit-codes");

    let missing_mzd = dir.path().join("missing.mzd");
    let verify_missing = Command::new(bin)
        .args(["verify", "--bundle", missing_mzd.to_str().unwrap()])
        .output()
        .expect("run verify on missing .mzd");
    assert_eq!(verify_missing.status.code(), Some(10));
    assert!(
        String::from_utf8_lossy(&verify_missing.stderr).contains("VERIFY_FAIL [MANIFEST_INVALID]")
    );

    let bad_zip = dir.path().join("corrupt.mzd");
    fs::write(&bad_zip, b"not-a-zip").unwrap();
    let verify_bad_zip = Command::new(bin)
        .args(["verify", "--bundle", bad_zip.to_str().unwrap()])
        .output()
        .expect("run verify on corrupt .mzd");
    assert_eq!(verify_bad_zip.status.code(), Some(10));
    assert!(
        String::from_utf8_lossy(&verify_bad_zip.stderr).contains("VERIFY_FAIL [MANIFEST_INVALID]")
    );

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
    assert!(
        String::from_utf8_lossy(&verify_tampered.stderr).contains("VERIFY_FAIL [INTEGRITY_FAILED]")
    );
}

#[test]
fn bundle_symlink_is_rejected() {
    #[cfg(unix)]
    {
        let dir = TempDir::new("bundle-symlink");
        let ko = synthetic_kexec_bytes(b"KO");
        let kern = synthetic_zimage_bytes(b"KERN");
        let dtb = synthetic_dtb_bytes(b"DTB");
        let real = dir.path().join("real.mzd");
        write_test_mzd_bundle(
            &real,
            &MzdFixtureSpec::new("Sym", Some(&ko), &kern, &dtb, None),
        );
        let link = dir.path().join("link.mzd");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        assert!(matches!(
            verify_mzd_streaming(&link),
            Err(VerifyError::BundleOpen { .. })
        ));
    }
}

#[test]
fn verifier_rejects_empty_payload_oversized_dtb_and_invalid_magic_before_step_5() {
    let dir = TempDir::new("mzd-bad-payloads");
    let ok_ko = synthetic_kexec_bytes(b"OK-KO");
    let ok_kern = synthetic_zimage_bytes(b"OK-KERN");
    let ok_dtb = synthetic_dtb_bytes(b"OK-DTB");

    // 1. 0-byte kexec_module (even with matching SHA-256) fails closed before Step 5!
    let b_empty = dir.path().join("empty-ko.mzd");
    write_test_mzd_bundle(
        &b_empty,
        &MzdFixtureSpec::new("EmptyKO", Some(b""), &ok_kern, &ok_dtb, None),
    );
    let mut mock = MockPlatform::with_state_inspection(dir.path());
    let out = execute_boot(&b_empty, "", &mut mock);
    assert!(
        matches!(
            out,
            BootOutcome::FallthroughToStock {
                reason: FallthroughReason::Integrity(VerifyError::EmptyPayload {
                    kind: PayloadKind::KexecModule,
                    ..
                })
            }
        ),
        "expected fail-closed empty kexec_module rejection, got {out:?}"
    );
    assert!(load_state(dir.path()).unwrap().is_none());
    assert!(!mock.events.contains(&PlatformEvent::QuiesceStorage));

    // 2. Bad ELF magic on kexec_module (with matching SHA-256)
    let bad_ko = b"NOT-AN-ELF-MODULE".repeat(16);
    let b_magic = dir.path().join("bad-ko.mzd");
    write_test_mzd_bundle(
        &b_magic,
        &MzdFixtureSpec::new("BadKO", Some(&bad_ko), &ok_kern, &ok_dtb, None),
    );
    assert!(matches!(
        verify_mzd_streaming(&b_magic),
        Err(VerifyError::InvalidMagic {
            kind: PayloadKind::KexecModule,
            ..
        })
    ));

    // 3. Bad FDT magic on DTB (with matching SHA-256)
    let bad_dtb = b"NOT-A-DTB-HEADER".repeat(16);
    let b_dtb = dir.path().join("bad-dtb.mzd");
    write_test_mzd_bundle(
        &b_dtb,
        &MzdFixtureSpec::new("BadDTB", Some(&ok_ko), &ok_kern, &bad_dtb, None),
    );
    assert!(matches!(
        verify_mzd_streaming(&b_dtb),
        Err(VerifyError::InvalidMagic {
            kind: PayloadKind::Dtb,
            ..
        })
    ));

    // 4. Bad ARM zImage magic and U-Boot uImage are both rejected!
    let bad_kern = b"NOT-A-KERNEL-IMAGE".repeat(16);
    let b_kern = dir.path().join("bad-kern.mzd");
    write_test_mzd_bundle(
        &b_kern,
        &MzdFixtureSpec::new("BadKern", Some(&ok_ko), &bad_kern, &ok_dtb, None),
    );
    assert!(matches!(
        verify_mzd_streaming(&b_kern),
        Err(VerifyError::InvalidMagic {
            kind: PayloadKind::Kernel,
            ..
        })
    ));

    let mut uimage = UIMAGE_MAGIC_BE.to_vec();
    uimage.extend_from_slice(&[0u8; 4096]);
    let b_uimg = dir.path().join("uimage.mzd");
    write_test_mzd_bundle(
        &b_uimg,
        &MzdFixtureSpec::new("UImage", Some(&ok_ko), &uimage, &ok_dtb, None),
    );
    assert!(matches!(
        verify_mzd_streaming(&b_uimg),
        Err(VerifyError::InvalidMagic {
            kind: PayloadKind::Kernel,
            ..
        })
    ));

    // 5. DTB exceeding MAX_DTB_BYTES (4 MiB) is rejected
    let mut big_dtb = vec![0u8; (MAX_DTB_BYTES as usize) + 1];
    big_dtb[0..4].copy_from_slice(&mzd_carrier::verify::FDT_MAGIC);
    let b_big = dir.path().join("big-dtb.mzd");
    write_test_mzd_bundle(
        &b_big,
        &MzdFixtureSpec::new("BigDTB", Some(&ok_ko), &ok_kern, &big_dtb, None),
    );
    assert!(matches!(
        verify_mzd_streaming(&b_big),
        Err(VerifyError::Bundle {
            kind: PayloadKind::Dtb,
            ..
        })
    ));
}

#[test]
fn manifest_rejects_control_chars_in_cmdline() {
    let h = "b".repeat(64);
    let bad_cmdline_esc = format!(
        "\
schema = 2
name = \"Greenlight\"
board = \"mazda-gen1-imx6q\"
cmdline = \"console=ttymxc1\\u0007quiet\"
[files]
\"boot/kexec.ko\" = \"{h}\"
\"os/zImage\" = \"{h}\"
\"os/board.dtb\" = \"{h}\"
\"os/initramfs.cpio.gz\" = \"{h}\"
"
    );
    assert!(matches!(
        BootManifest::parse_bundle(&bad_cmdline_esc),
        Err(ManifestError::InvalidValue { .. })
    ));

    let bad_cmdline_raw = bad_cmdline_esc.replace("\\u0007", "\x07");
    assert!(matches!(
        BootManifest::parse_bundle(&bad_cmdline_raw),
        Err(ManifestError::Toml(_))
    ));
}

#[test]
fn sha256_unrolled_matches_fips_180_4_million_a_and_arbitrary_chunks() {
    let million_a = vec![b'a'; 1_000_000];
    let one_shot = Sha256::hash_bytes(&million_a);
    assert_eq!(
        one_shot.to_hex(),
        "cdc76e5c9914fb9281a1c7e284d73e67f1809a48a497200e046d39ccc7112cd0"
    );

    for step in [1usize, 7, 63, 64, 65, 1021, 65_537] {
        let mut h = Sha256::new();
        for chunk in million_a.chunks(step) {
            h.update(chunk);
        }
        assert_eq!(h.finalize(), one_shot, "mismatch for chunk size {step}");
    }
}

fn assert_retired_v1_keys_and_duplicate_slots_fail_closed() {
    let dummy_hex = "a".repeat(64);
    let legacy_kexec_mode = format!(
        "schema = 2\nname = \"x\"\nboard = \"b\"\nkexec_mode = \"embedded\"\n\
         [files]\n\"boot/kexec.ko\" = \"{dummy_hex}\"\n\"os/zImage\" = \"{dummy_hex}\"\n\"os/board.dtb\" = \"{dummy_hex}\"\n"
    );
    assert!(matches!(
        BootManifest::parse_bundle(&legacy_kexec_mode),
        Err(ManifestError::Toml(ref msg)) if msg.contains("kexec_mode")
    ));

    let dup_initramfs = format!(
        "schema = 2\nname = \"x\"\nboard = \"b\"\n\
         [files]\n\"os/zImage\" = \"{dummy_hex}\"\n\"os/board.dtb\" = \"{dummy_hex}\"\n\
         \"os/initramfs.cpio.zst\" = \"{dummy_hex}\"\n\"os/initramfs.cpio.gz\" = \"{dummy_hex}\"\n"
    );
    assert!(matches!(
        BootManifest::parse_bundle(&dup_initramfs),
        Err(ManifestError::InvalidPath { .. })
    ));
}

#[test]
fn p1_2_staged_mode_allows_omitted_initramfs_while_embedded_and_partial_fail_closed() {
    let work = TempDir::new("staged-no-initramfs");
    let ko_jump = synthetic_glk2_jump_module_bytes(b"P1-2-STAGED-JUMP");
    let kernel = synthetic_zimage_bytes(b"P1-2-ZIMAGE-7.3.7");
    let dtb = build_synthetic_fdt_v17(true, false, false);

    let bundle = work.path().join("greenlight-no-initrd.mzd");
    let manifest = write_test_mzd_bundle(
        &bundle,
        &MzdFixtureSpec::new("Greenlight OS v1.1", Some(&ko_jump), &kernel, &dtb, None),
    );
    assert!(manifest.initramfs.is_none());
    assert!(manifest.sha256.initramfs.is_none());

    let mut mock = MockPlatform::default();
    assert!(matches!(
        dry_run(&bundle, &mut mock),
        DryRunOutcome::WouldChainload { .. }
    ));
    let boot_out = execute_boot(&bundle, "", &mut mock);
    let summary = match boot_out {
        BootOutcome::Chainloaded {
            staged_summary: Some(s),
            ..
        } => s,
        other => panic!("expected GLK2 Chainloaded without standalone initramfs, got {other:?}"),
    };
    assert!(summary.cached_v2);
    assert!(summary.in_place_boot);

    assert_retired_v1_keys_and_duplicate_slots_fail_closed();
}

#[test]
fn manifest_rejects_retired_v1_keys_and_enforces_bootloader_recovery_pairing() {
    let h = "1".repeat(64);
    let base = format!(
        "schema = 2\n\
         id = \"greenlight\"\n\
         name = \"Greenlight\"\n\
         version = \"2.0.0\"\n\
         board = \"mazda-gen1-imx6q\"\n\
         \n\
         [files]\n\
         \"boot/kexec.ko\" = \"{h}\"\n\
         \"os/zImage\" = \"{h}\"\n\
         \"os/board.dtb\" = \"{h}\"\n\
         \"os/initramfs.cpio.zst\" = \"{h}\"\n"
    );

    let paired =
        format!("{base}\"boot/loader.bin\" = \"{h}\"\n\"boot/recovery.cpio.gz\" = \"{h}\"\n");
    let parsed = BootManifest::parse_bundle(&paired).expect("paired bootloader/recovery parses");
    assert_eq!(
        parsed.stage1_bin.as_ref().map(|p| p.as_str()),
        Some("boot/loader.bin")
    );
    assert_eq!(
        parsed.stage2_overlay.as_ref().map(|p| p.as_str()),
        Some("boot/recovery.cpio.gz")
    );
    assert_eq!(
        BootManifest::parse_bundle(&parsed.to_bundle_toml_string()).unwrap(),
        parsed
    );

    let only_loader = format!("{base}\"boot/loader.bin\" = \"{h}\"\n");
    assert!(BootManifest::parse_bundle(&only_loader).is_err());

    let only_recovery = format!("{base}\"boot/recovery.cpio.gz\" = \"{h}\"\n");
    assert!(BootManifest::parse_bundle(&only_recovery).is_err());

    let retired_entry = format!("{base}\"boot/mzd-boot-initramfs.cpio.zst\" = \"{h}\"\n");
    assert!(BootManifest::parse_bundle(&retired_entry).is_err());

    assert!(
        BootManifest::parse_bundle(&base.replace("id = \"greenlight\"", "id = \"Bad ID\""))
            .is_err()
    );
}

#[test]
fn verify_and_load_boot_payloads_fails_closed_without_kexec_module() {
    let dir = TempDir::new("missing-kexec-module");
    let kernel_bytes = synthetic_zimage_bytes(b"LIVE-USB-NO-KO");
    let dtb_bytes = synthetic_dtb_bytes(b"LIVE-USB-DTB");
    let mzd_path = dir.path().join("no-ko.mzd");
    let manifest = write_test_mzd_bundle(
        &mzd_path,
        &MzdFixtureSpec::new("LiveUSB", None, &kernel_bytes, &dtb_bytes, None),
    );
    assert!(manifest.kexec_module.is_none());

    let err = verify_and_load_mzd_boot_payloads(&mzd_path)
        .expect_err("carrier loader must fail closed when boot/kexec.ko is omitted");
    assert!(
        matches!(
            err,
            VerifyError::Missing {
                kind: PayloadKind::KexecModule,
                ..
            }
        ),
        "{err:?}"
    );
}
