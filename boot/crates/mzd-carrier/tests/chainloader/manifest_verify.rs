// SPDX-License-Identifier: GPL-3.0-or-later
//! `manifest_verify` integration tests for `mzd-carrier`.

use crate::common::{
    Fixture, MzdFixtureSpec, TempDir, build_synthetic_fdt_v17,
    minimal_valid_fdt_with_chosen_bootargs, synthetic_dtb_bytes, synthetic_glk2_jump_module_bytes,
    synthetic_initramfs_bytes, synthetic_kexec_bytes, synthetic_zimage_bytes,
    write_test_mzd_bundle,
};
use mzd_carrier::manifest::{
    BootManifest, DEFAULT_MANIFEST_FILENAME, EscapeHatch, ManifestError, PayloadKind, SafeRelPath,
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
fn manifest_parses_boot_spec_example_and_round_trips() {
    let h1 = "1".repeat(64);
    let h2 = "2".repeat(64);
    let h3 = "3".repeat(64);
    let h4 = "4".repeat(64);
    let doc = format!(
        "\
schema = 1 # schema v1
name = \"Greenlight OS 0.1.0\"
board = 'mazda-gen1-imx6q'

# Files relative to the boot partition root
kexec_module = \"boot/oc_kexec.ko\"
kernel = \"boot/zImage-7.3.7-greenlight\"
dtb = \"boot/imx6q-mazda-cmu.dtb\"
initramfs = \"boot/initramfs.cpio.gz\"

cmdline = \"console=ttymxc1,115200 quiet loglevel=4 root=/dev/sda2 ro # not a comment\"

[sha256]
kexec_module = \"{h1}\"
kernel = \"{h2}\"
dtb = \"{h3}\"
initramfs = \"{h4}\"

[safety]
max_unsettled_boots = 2
defer_on_reverse = true
escape_hatch = \"hold-back\"
"
    );

    // Also test CRLF line endings + UTF-8 BOM (Windows-edited FAT32 SD card!)
    let crlf_bom = format!("\u{feff}{}", doc.replace('\n', "\r\n"));
    let parsed = BootManifest::parse(&crlf_bom).expect("parse spec example");
    assert_eq!(parsed.schema, 1);
    assert_eq!(parsed.name, "Greenlight OS 0.1.0");
    assert_eq!(parsed.board, "mazda-gen1-imx6q");
    assert_eq!(
        parsed.cmdline.as_deref(),
        Some("console=ttymxc1,115200 quiet loglevel=4 root=/dev/sda2 ro # not a comment")
    );
    assert_eq!(parsed.safety.max_unsettled_boots, 2);
    assert!(parsed.safety.defer_on_reverse);
    assert_eq!(parsed.safety.escape_hatch, EscapeHatch::HoldBack);

    let serialized = parsed.to_toml_string();
    let reparsed = BootManifest::parse(&serialized).expect("round-trip parse");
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
schema = 1
name = \"Greenlight\"
board = \"mazda-gen1-imx6q\"
kexec_module = \"boot/oc_kexec.ko\"
kernel = \"boot/zImage\"
dtb = \"boot/cmu.dtb\"
initramfs = \"boot/initramfs.cpio.gz\"
[sha256]
kexec_module = \"{h}\"
kernel = \"{h}\"
dtb = \"{h}\"
initramfs = \"{h}\"
"
    );
    assert!(BootManifest::parse(&base).is_ok());

    // Wrong schema version
    let bad_schema = base.replace("schema = 1", "schema = 2");
    assert!(matches!(
        BootManifest::parse(&bad_schema),
        Err(ManifestError::UnsupportedSchema {
            got: 2,
            expected: 1
        })
    ));

    // Missing one of the 4 required SHA-256 entries
    let missing_dtb_sha = base.replace(&format!("dtb = \"{h}\"\n"), "");
    assert!(matches!(
        BootManifest::parse(&missing_dtb_sha),
        Err(ManifestError::MissingField("sha256.dtb"))
    ));

    // Unknown table
    let unknown_table = format!("{base}\n[extra]\nfoo = \"bar\"\n");
    assert!(matches!(
        BootManifest::parse(&unknown_table),
        Err(ManifestError::Toml(ref msg)) if msg.contains("extra")
    ));

    // Unknown key
    let unknown_key = format!("{base}\nextra_key = \"nope\"\n");
    assert!(matches!(
        BootManifest::parse(&unknown_key),
        Err(ManifestError::Toml(ref msg)) if msg.contains("extra_key")
    ));

    // Duplicate key
    let dup_key = format!("schema = 1\n{base}");
    assert!(matches!(
        BootManifest::parse(&dup_key),
        Err(ManifestError::Toml(ref msg)) if msg.contains("duplicate")
    ));

    // Duplicate table
    let dup_table = format!("{base}\n[sha256]\nextra = \"{h}\"\n");
    assert!(matches!(
        BootManifest::parse(&dup_table),
        Err(ManifestError::Toml(ref msg)) if msg.contains("duplicate")
    ));

    // Path traversal inside manifest
    let trav = base.replace("boot/oc_kexec.ko", "boot/../../tmp/evil.ko");
    assert!(matches!(
        BootManifest::parse(&trav),
        Err(ManifestError::InvalidPath { .. })
    ));

    // Zero max_unsettled_boots rejected
    let zero_attempts = format!("{base}\n[safety]\nmax_unsettled_boots = 0\n");
    assert!(matches!(
        BootManifest::parse(&zero_attempts),
        Err(ManifestError::InvalidValue { .. })
    ));

    // Unknown escape_hatch rejected
    let bad_hatch = format!("{base}\n[safety]\nescape_hatch = \"magic-button\"\n");
    assert!(matches!(
        BootManifest::parse(&bad_hatch),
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
fn manifest_symlink_is_rejected() {
    #[cfg(unix)]
    {
        let dir = TempDir::new("manifest-symlink");
        let real = dir.path().join("real.toml");
        fs::write(&real, "schema = 1\n").unwrap();
        let link = dir.path().join(DEFAULT_MANIFEST_FILENAME);
        std::os::unix::fs::symlink(&real, &link).unwrap();
        assert!(BootManifest::from_file(&link).is_err());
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
schema = 1
name = \"Greenlight\"
board = \"mazda-gen1-imx6q\"
kexec_module = \"oc_kexec.ko\"
kernel = \"zImage\"
dtb = \"cmu.dtb\"
initramfs = \"initramfs.cpio.gz\"
cmdline = \"console=ttymxc1\\u0007quiet\"
[sha256]
kexec_module = \"{h}\"
kernel = \"{h}\"
dtb = \"{h}\"
initramfs = \"{h}\"
"
    );
    assert!(matches!(
        BootManifest::parse(&bad_cmdline_esc),
        Err(ManifestError::InvalidValue { .. })
    ));

    let bad_cmdline_raw = bad_cmdline_esc.replace("\\u0007", "\x07");
    assert!(matches!(
        BootManifest::parse(&bad_cmdline_raw),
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

fn assert_partial_initramfs_and_embedded_manifest_rejections() {
    let dummy_hex = "a".repeat(64);
    let partial_path_only = format!(
        "schema = 1\nname = \"x\"\nboard = \"b\"\nkexec_mode = \"staged\"\n\
         kexec_module = \"boot/k.ko\"\nkernel = \"boot/z\"\ndtb = \"boot/d.dtb\"\ninitramfs = \"boot/i.cpio\"\n\
         [sha256]\nkexec_module = \"{dummy_hex}\"\nkernel = \"{dummy_hex}\"\ndtb = \"{dummy_hex}\"\n"
    );
    assert!(matches!(
        BootManifest::parse(&partial_path_only),
        Err(ManifestError::MissingField("sha256.initramfs"))
    ));

    let partial_sha_only = format!(
        "schema = 1\nname = \"x\"\nboard = \"b\"\nkexec_mode = \"staged\"\n\
         kexec_module = \"boot/k.ko\"\nkernel = \"boot/z\"\ndtb = \"boot/d.dtb\"\n\
         [sha256]\nkexec_module = \"{dummy_hex}\"\nkernel = \"{dummy_hex}\"\ndtb = \"{dummy_hex}\"\ninitramfs = \"{dummy_hex}\"\n"
    );
    assert!(matches!(
        BootManifest::parse(&partial_sha_only),
        Err(ManifestError::MissingField("initramfs"))
    ));

    let embedded_rejected = format!(
        "schema = 1\nname = \"x\"\nboard = \"b\"\nkexec_mode = \"embedded\"\n\
         kexec_module = \"boot/k.ko\"\nkernel = \"boot/z\"\ndtb = \"boot/d.dtb\"\n\
         [sha256]\nkexec_module = \"{dummy_hex}\"\nkernel = \"{dummy_hex}\"\ndtb = \"{dummy_hex}\"\n"
    );
    assert!(matches!(
        BootManifest::parse(&embedded_rejected),
        Err(ManifestError::Toml(ref msg)) if msg.contains("embedded")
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

    assert_partial_initramfs_and_embedded_manifest_rejections();
}

#[test]
fn manifest_rejects_retired_mzd_boot_initramfs_key_fail_closed() {
    let ko = [0x7f, b'E', b'L', b'F', 1, 1, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0];
    let kern = vec![0x55u8; 64];
    let dtb = minimal_valid_fdt_with_chosen_bootargs("console=ttymxc1,115200");
    let live_ir = b"070701-live-usb-guest-initramfs";
    let slim_mb_ir = b"070701-retired-mzd-boot-initramfs";

    let manifest_txt = format!(
        "schema = 1\n\
         name = \"Greenlight\"\n\
         version = \"0.5.0\"\n\
         mzd_boot_version = \"0.4.0\"\n\
         board = \"mazda-gen1-imx6q\"\n\
         kexec_mode = \"staged\"\n\
         kexec_module = \"oc_kexec_jump.ko\"\n\
         kernel = \"zImage\"\n\
         dtb = \"board.dtb\"\n\
         initramfs = \"guest-initramfs.cpio.zst\"\n\
         mzd_boot_initramfs = \"mzd-boot-initramfs.cpio.zst\"\n\
         \n\
         [sha256]\n\
         kexec_module = \"{}\"\n\
         kernel = \"{}\"\n\
         dtb = \"{}\"\n\
         initramfs = \"{}\"\n\
         mzd_boot_initramfs = \"{}\"\n",
        Sha256::hash_bytes(&ko),
        Sha256::hash_bytes(&kern),
        Sha256::hash_bytes(&dtb),
        Sha256::hash_bytes(live_ir),
        Sha256::hash_bytes(slim_mb_ir),
    );

    assert!(matches!(
        BootManifest::parse(&manifest_txt),
        Err(ManifestError::Toml(ref msg)) if msg.contains("mzd_boot_initramfs")
    ));

    let sha_only =
        manifest_txt.replace("mzd_boot_initramfs = \"mzd-boot-initramfs.cpio.zst\"\n", "");
    assert!(matches!(
        BootManifest::parse(&sha_only),
        Err(ManifestError::Toml(ref msg)) if msg.contains("mzd_boot_initramfs")
    ));
}

#[test]
fn p0_1_carrier_and_kexec_both_parse_mzd_pack_id_and_rootfs_tar_sha256() {
    let rf_sha = "5555555555555555555555555555555555555555555555555555555555555555";
    let k_sha = "1111111111111111111111111111111111111111111111111111111111111111";
    let d_sha = "2222222222222222222222222222222222222222222222222222222222222222";
    let ir_sha = "3333333333333333333333333333333333333333333333333333333333333333";
    let ko_sha = "4444444444444444444444444444444444444444444444444444444444444444";

    let toml = format!(
        "schema = 1\n\
         id = \"greenlight\"\n\
         name = \"Greenlight\"\n\
         version = \"0.5.0\"\n\
         board = \"mazda-gen1-imx6q\"\n\
         kexec_module = \"oc_kexec_jump.ko\"\n\
         kernel = \"zImage\"\n\
         dtb = \"imx6q-mazda-cmu.dtb\"\n\
         initramfs = \"guest-initramfs.cpio.zst\"\n\
         \n\
         [sha256]\n\
         kexec_module = \"{ko_sha}\"\n\
         kernel = \"{k_sha}\"\n\
         dtb = \"{d_sha}\"\n\
         initramfs = \"{ir_sha}\"\n\
         rootfs_tar = \"{rf_sha}\"\n\
         \n\
         [safety]\n\
         max_unsettled_boots = 2\n\
         defer_on_reverse = true\n\
         escape_hatch = \"hold-back\"\n"
    );

    // 1. Both mzd-carrier AND mzd-boot-kexec MUST accept the exact mzd-pack manifest schema!
    let c_manifest = BootManifest::parse(&toml).expect("mzd-carrier parses mzd-pack manifest");
    assert_eq!(c_manifest.id.as_deref(), Some("greenlight"));
    assert_eq!(
        c_manifest.sha256.rootfs_tar.map(|d| d.to_hex()),
        Some(rf_sha.to_string())
    );
    let k_manifest =
        mzd_boot_kexec::manifest::parse_manifest(&toml).expect("mzd-boot-kexec parses manifest");
    assert_eq!(k_manifest.id, c_manifest.id);
    assert_eq!(
        k_manifest.rootfs_tar_sha256.map(|d| d.to_hex()),
        c_manifest.sha256.rootfs_tar.map(|d| d.to_hex())
    );

    // Round-trip via BootManifest::to_toml_string() preserves both fields cleanly!
    let rt = BootManifest::parse(&c_manifest.to_toml_string()).expect("roundtrip to_toml_string");
    assert_eq!(rt, c_manifest);

    // Alias `rootfs_tar_sha256` also accepted; duplicate fails closed; invalid id fails closed!
    let alias_toml = toml.replace("rootfs_tar =", "rootfs_tar_sha256 =");
    assert_eq!(
        BootManifest::parse(&alias_toml)
            .expect("alias")
            .sha256
            .rootfs_tar
            .map(|d| d.to_hex()),
        Some(rf_sha.to_string())
    );
    let dup_toml = toml.replace(
        &format!("rootfs_tar = \"{rf_sha}\""),
        &format!("rootfs_tar = \"{rf_sha}\"\nrootfs_tar_sha256 = \"{rf_sha}\""),
    );
    assert!(BootManifest::parse(&dup_toml).is_err());
    assert!(BootManifest::parse(&toml.replace("id = \"greenlight\"", "id = \"Bad ID\"")).is_err());
}

#[test]
fn manifest_two_stage_stage1_bin_and_stage2_overlay_must_be_paired() {
    let base = concat!(
        "schema = 1\n",
        "name = \"Greenlight\"\n",
        "board = \"mazda-cmu-gen1\"\n",
        "kexec_mode = \"staged\"\n",
        "kexec_module = \"boot/oc_kexec_jump.ko\"\n",
        "kernel = \"boot/zImage\"\n",
        "dtb = \"boot/board.dtb\"\n",
    );
    let sha_base = concat!(
        "\n[sha256]\n",
        "kexec_module = \"1111111111111111111111111111111111111111111111111111111111111111\"\n",
        "kernel = \"2222222222222222222222222222222222222222222222222222222222222222\"\n",
        "dtb = \"3333333333333333333333333333333333333333333333333333333333333333\"\n",
    );
    let s1_sha = "4444444444444444444444444444444444444444444444444444444444444444";
    let ov_sha = "5555555555555555555555555555555555555555555555555555555555555555";

    let paired = format!(
        "{base}stage1_bin = \"mzd-stage1.bin\"\nstage2_overlay = \"stage2-overlay.cpio.gz\"\n{sha_base}stage1_bin = \"{s1_sha}\"\nstage2_overlay = \"{ov_sha}\"\n"
    );
    let parsed = BootManifest::parse(&paired).expect("paired two-stage manifest parses");
    assert_eq!(
        parsed.stage1_bin.as_ref().map(|p| p.as_str()),
        Some("mzd-stage1.bin")
    );
    assert_eq!(
        parsed.stage2_overlay.as_ref().map(|p| p.as_str()),
        Some("stage2-overlay.cpio.gz")
    );

    let only_s1 =
        format!("{base}stage1_bin = \"mzd-stage1.bin\"\n{sha_base}stage1_bin = \"{s1_sha}\"\n");
    let err1 = BootManifest::parse(&only_s1).expect_err("stage1_bin without stage2_overlay");
    assert!(
        err1.to_string().contains("stage1_bin and stage2_overlay"),
        "{err1}"
    );

    let only_ov = format!(
        "{base}stage2_overlay = \"stage2-overlay.cpio.gz\"\n{sha_base}stage2_overlay = \"{ov_sha}\"\n"
    );
    let err2 = BootManifest::parse(&only_ov).expect_err("stage2_overlay without stage1_bin");
    assert!(
        err2.to_string().contains("stage1_bin and stage2_overlay"),
        "{err2}"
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
