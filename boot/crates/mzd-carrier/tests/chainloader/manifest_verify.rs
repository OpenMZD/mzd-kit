// SPDX-License-Identifier: GPL-3.0-or-later
//! `manifest_verify` integration tests for `mzd-carrier`.

use crate::common::{
    Fixture, TempDir, build_synthetic_fdt_v17, minimal_valid_fdt_with_chosen_bootargs,
    synthetic_dtb_bytes, synthetic_glk2_jump_module_bytes, synthetic_initramfs_bytes,
    synthetic_kexec_bytes, synthetic_zimage_bytes, synthetic_zimage_with_end_header,
};
use mzd_carrier::manifest::{
    BootManifest, DEFAULT_MANIFEST_FILENAME, EscapeHatch, KexecMode, ManifestError, PayloadKind,
    SafeRelPath, SafetyPolicy,
};
use mzd_carrier::pack::{PackOptions, discover_artifacts, pack_boot_dir};
use mzd_carrier::platform::{MockPlatform, PlatformEvent};
use mzd_carrier::sha256::{Digest, Sha256};
use mzd_carrier::state::{BootStatus, load_state, state_file_path};
use mzd_carrier::verify::{
    MAX_DTB_BYTES, UIMAGE_MAGIC_BE, VerifyError, verify_all_streaming,
    verify_and_load_boot_payloads,
};
use mzd_carrier::{BootOutcome, DryRunOutcome, FallthroughReason, dry_run, execute_boot};
use std::fs;
use std::io::Cursor;
use std::path::PathBuf;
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
    for kind in PayloadKind::ALL {
        let fix = Fixture::create(
            &format!("bad-hash-{}", kind.as_key()),
            SafetyPolicy::default(),
        );
        let manifest = BootManifest::from_file(&fix.manifest_path).unwrap();
        let rel = match kind {
            PayloadKind::KexecModule => manifest
                .kexec_module
                .as_ref()
                .expect("fixture includes kexec_module"),
            PayloadKind::Kernel => &manifest.kernel,
            PayloadKind::Dtb => &manifest.dtb,
            PayloadKind::Initramfs => manifest
                .initramfs
                .as_ref()
                .expect("embedded fixture includes initramfs"),
            PayloadKind::Stage1Bin => manifest
                .stage1_bin
                .as_ref()
                .expect("fixture includes stage1_bin"),
            PayloadKind::Stage2Overlay => manifest
                .stage2_overlay
                .as_ref()
                .expect("fixture includes stage2_overlay"),
            PayloadKind::SlotInitramfs => manifest
                .slot_initramfs
                .as_ref()
                .expect("fixture includes slot_initramfs"),
        };
        let target = rel.join_under(fix.boot_dir());
        let mut bytes = fs::read(&target).unwrap();
        bytes[0] ^= 0xff; // flip 1 byte
        fs::write(&target, bytes).unwrap();

        let err = verify_all_streaming(fix.boot_dir(), &manifest).unwrap_err();
        assert!(
            matches!(err, VerifyError::HashMismatch { kind: k, .. } if k == kind),
            "expected HashMismatch for {kind}, got {err:?}"
        );

        // Both `dry_run` AND `execute_boot` MUST fail closed on every payload (all 4, incl. initramfs)!
        let mut mock = MockPlatform::with_state_inspection(fix.boot_dir());
        let dry = dry_run(fix.boot_dir(), &fix.manifest_path, &mut mock);
        assert!(matches!(
            dry,
            DryRunOutcome::WouldFallthrough {
                reason: FallthroughReason::Integrity(VerifyError::HashMismatch { kind: k, .. }),
                ..
            } if k == kind
        ));

        let mut mock_boot = MockPlatform::with_state_inspection(fix.boot_dir());
        let out = execute_boot(fix.boot_dir(), &fix.manifest_path, "", &mut mock_boot);
        assert!(matches!(
            out,
            BootOutcome::FallthroughToStock {
                reason: FallthroughReason::Integrity(VerifyError::HashMismatch { kind: k, .. })
            } if k == kind
        ));
        assert!(
            !state_file_path(fix.boot_dir()).exists(),
            "bad hash must NOT burn an anti-bootloop attempt"
        );
        assert!(!mock_boot.events.iter().any(|e| matches!(
            e,
            PlatformEvent::QuiesceStorage | PlatformEvent::KexecLoadModule { .. }
        )));
    }
}

#[test]
fn verifier_rejects_missing_file_symlink_and_directory() {
    // Missing file
    let fix = Fixture::create("missing-file", SafetyPolicy::default());
    let manifest = BootManifest::from_file(&fix.manifest_path).unwrap();
    fs::remove_file(manifest.kernel.join_under(fix.boot_dir())).unwrap();
    assert!(matches!(
        verify_all_streaming(fix.boot_dir(), &manifest),
        Err(VerifyError::Missing {
            kind: PayloadKind::Kernel,
            ..
        })
    ));

    // Directory masquerading as payload
    fs::create_dir(manifest.kernel.join_under(fix.boot_dir())).unwrap();
    assert!(matches!(
        verify_all_streaming(fix.boot_dir(), &manifest),
        Err(VerifyError::NotRegularFile {
            kind: PayloadKind::Kernel,
            ..
        })
    ));

    // Symlink escaping boot_dir
    #[cfg(unix)]
    {
        let fix_sym = Fixture::create("symlink-escape", SafetyPolicy::default());
        let outside = TempDir::new("outside-secret");
        let outside_file = outside.path().join("fake.dtb");
        let manifest_sym = BootManifest::from_file(&fix_sym.manifest_path).unwrap();
        let dtb_path = manifest_sym.dtb.join_under(fix_sym.boot_dir());
        fs::copy(&dtb_path, &outside_file).unwrap();
        fs::remove_file(&dtb_path).unwrap();
        std::os::unix::fs::symlink(&outside_file, &dtb_path).unwrap();

        assert!(matches!(
            verify_all_streaming(fix_sym.boot_dir(), &manifest_sym),
            Err(VerifyError::SymlinkRejected {
                kind: PayloadKind::Dtb,
                ..
            })
        ));
    }
}

fn assert_cli_dry_run_interlocks_settle_and_tamper(bin: &str, sd_card: &std::path::Path) {
    // 3. CLI `dry-run` with explicit idle Reverse GPIO file (active-low: '1' = idle)
    let rev_gpio = sd_card.join("sim-reverse-gpio");
    fs::write(&rev_gpio, "1\n").unwrap();
    let dry_ok = Command::new(bin)
        .args([
            "dry-run",
            "--boot-dir",
            sd_card.to_str().unwrap(),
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

    // 4. CLI `dry-run` with Reverse asserted ('0' = engaged) -> exit code 13!
    fs::write(&rev_gpio, "0\n").unwrap();
    let dry_rev = Command::new(bin)
        .args([
            "dry-run",
            "--boot-dir",
            sd_card.to_str().unwrap(),
            "--reverse-gpio",
            rev_gpio.to_str().unwrap(),
        ])
        .output()
        .expect("run dry-run reverse");
    assert_eq!(dry_rev.status.code(), Some(13));
    assert!(String::from_utf8_lossy(&dry_rev.stderr).contains("REVERSE_ENGAGED"));

    // 5. CLI `dry-run` with escape flag present -> exit code 14!
    fs::write(&rev_gpio, "1\n").unwrap();
    let esc_flag = sd_card.join("sim-escape-flag");
    fs::write(&esc_flag, "1").unwrap();
    let dry_esc = Command::new(bin)
        .args([
            "dry-run",
            "--boot-dir",
            sd_card.to_str().unwrap(),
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

    // 6. CLI `settle`
    let settle_out = Command::new(bin)
        .args(["settle", "--boot-dir", sd_card.to_str().unwrap()])
        .output()
        .expect("run mzd-carrier settle");
    assert!(settle_out.status.success());
    assert!(String::from_utf8_lossy(&settle_out.stdout).contains("SETTLE_OK"));

    // 7. Tamper with packed initramfs -> `verify` returns exit code 11!
    let initramfs_packed = sd_card.join("boot/initramfs-hw11.cpio.gz");
    let mut raw = fs::read(&initramfs_packed).unwrap();
    raw[10] ^= 0x01;
    fs::write(&initramfs_packed, raw).unwrap();

    let verify_bad = Command::new(bin)
        .args(["verify", "--boot-dir", sd_card.to_str().unwrap()])
        .output()
        .expect("run verify after tamper");
    assert_eq!(verify_bad.status.code(), Some(11));
    assert!(String::from_utf8_lossy(&verify_bad.stderr).contains("INTEGRITY_FAILED"));
}

#[test]
fn end_to_end_cli_pack_verify_dry_run_settle_and_tamper_detection() {
    let bin = env!("CARGO_BIN_EXE_mzd-carrier");
    let artifacts = TempDir::new("cli-artifacts");
    let sd_card = TempDir::new("cli-cmuboot");

    fs::write(
        artifacts.path().join("oc_kexec_greenlight-hw11.ko"),
        synthetic_kexec_bytes(b"KEXEC-BINARY-CONTENT"),
    )
    .unwrap();
    fs::write(
        artifacts.path().join("zImage-7.3.7-greenlight-hw11"),
        synthetic_zimage_bytes(b"ZIMAGE-CONTENT"),
    )
    .unwrap();
    fs::write(
        artifacts.path().join("imx6q-mazda-cmu.dtb"),
        synthetic_dtb_bytes(b"DTB-CONTENT"),
    )
    .unwrap();
    fs::write(
        artifacts.path().join("initramfs-hw11.cpio.gz"),
        synthetic_initramfs_bytes(b"INITRAMFS-CONTENT"),
    )
    .unwrap();

    // Auto-discovery helper picks all 4 cleanly
    let discovered = discover_artifacts(artifacts.path(), None, None, None, None).unwrap();
    assert!(
        discovered
            .kexec_module
            .ends_with("oc_kexec_greenlight-hw11.ko")
    );
    assert!(discovered.kernel.ends_with("zImage-7.3.7-greenlight-hw11"));
    assert!(discovered.dtb.ends_with("imx6q-mazda-cmu.dtb"));
    assert!(discovered.initramfs.ends_with("initramfs-hw11.cpio.gz"));

    // 1. CLI `pack`
    let pack_out = Command::new(bin)
        .args([
            "pack",
            "--artifact-dir",
            artifacts.path().to_str().unwrap(),
            "--out-dir",
            sd_card.path().to_str().unwrap(),
            "--name",
            "Greenlight OS 0.1.0 Test",
            "--max-unsettled-boots",
            "3",
        ])
        .output()
        .expect("run mzd-carrier pack");
    assert!(
        pack_out.status.success(),
        "pack failed: {}",
        String::from_utf8_lossy(&pack_out.stderr)
    );
    assert!(sd_card.path().join(DEFAULT_MANIFEST_FILENAME).is_file());

    // 2. CLI `verify`
    let verify_out = Command::new(bin)
        .args(["verify", "--boot-dir", sd_card.path().to_str().unwrap()])
        .output()
        .expect("run mzd-carrier verify");
    assert!(
        verify_out.status.success(),
        "verify failed: {}",
        String::from_utf8_lossy(&verify_out.stderr)
    );
    assert!(String::from_utf8_lossy(&verify_out.stdout).contains("VERIFY_OK"));

    assert_cli_dry_run_interlocks_settle_and_tamper(bin, sd_card.path());
}

#[test]
fn pack_in_place_and_missing_manifest_fallthrough() {
    let dir = TempDir::new("in-place");
    let boot = dir.path().join("boot");
    fs::create_dir_all(&boot).unwrap();

    let kexec = boot.join("oc_kexec.ko");
    let kernel = boot.join("zImage-7.3.7");
    let dtb = boot.join("imx6q-mazda-cmu.dtb");
    let initramfs = boot.join("initramfs.cpio.gz");

    fs::write(&kexec, synthetic_kexec_bytes(b"in-place-kexec")).unwrap();
    fs::write(&kernel, synthetic_zimage_bytes(b"in-place-kernel")).unwrap();
    fs::write(&dtb, synthetic_dtb_bytes(b"in-place-dtb")).unwrap();
    fs::write(&initramfs, synthetic_initramfs_bytes(b"in-place-initramfs")).unwrap();

    // Before packing, missing manifest must cleanly fall through with code 10.
    let mut mock = MockPlatform::default();
    let missing_out = execute_boot(
        dir.path(),
        &dir.path().join(DEFAULT_MANIFEST_FILENAME),
        "",
        &mut mock,
    );
    assert!(matches!(
        missing_out,
        BootOutcome::FallthroughToStock { ref reason } if reason.exit_code() == 10
    ));
    assert!(mock.events.is_empty());

    // Pack in place
    let packed = pack_boot_dir(&PackOptions {
        out_dir: dir.path().to_path_buf(),
        name: "Greenlight In-Place".to_string(),
        board: "mazda-gen1-imx6q".to_string(),
        cmdline: None,
        kexec_mode: None,
        safety: SafetyPolicy::default(),
        kexec_module_src: kexec,
        kernel_src: kernel,
        dtb_src: dtb,
        initramfs_src: initramfs,
        boot_subdir: "boot".to_string(),
        in_place: true,
    })
    .unwrap();
    assert_eq!(
        packed
            .manifest
            .kexec_module
            .as_ref()
            .map(SafeRelPath::as_str),
        Some("boot/oc_kexec.ko")
    );
    assert_eq!(packed.state.status, BootStatus::Settled);

    // Boot succeeds after in-place pack
    let mut mock2 = MockPlatform::with_state_inspection(dir.path());
    let ok = execute_boot(dir.path(), &packed.manifest_path, "debug=0", &mut mock2);
    assert!(matches!(ok, BootOutcome::Chainloaded { .. }));
    assert_eq!(mock2.last_kexec_params.as_deref(), Some("debug=0"));
}

#[test]
fn manifest_symlink_is_rejected() {
    #[cfg(unix)]
    {
        let fix = Fixture::create("manifest-symlink", SafetyPolicy::default());
        let dir2 = TempDir::new("manifest-symlink-link");
        let link = dir2.path().join(DEFAULT_MANIFEST_FILENAME);
        std::os::unix::fs::symlink(&fix.manifest_path, &link).unwrap();
        assert!(BootManifest::from_file(&link).is_err());
    }
}

#[test]
fn verifier_rejects_empty_payload_oversized_dtb_and_invalid_magic_before_step_5() {
    // 1. 0-byte kexec_module (even with matching SHA-256 of empty bytes) must fail closed before Step 5!
    let fix_empty = Fixture::create("empty-kexec", SafetyPolicy::default());
    let mut m_empty = BootManifest::from_file(&fix_empty.manifest_path).unwrap();
    let kexec_path = m_empty
        .kexec_module
        .as_ref()
        .expect("kexec_module")
        .join_under(fix_empty.boot_dir());
    fs::write(&kexec_path, b"").unwrap();
    m_empty.sha256.kexec_module = Some(Sha256::hash_bytes(b""));
    fs::write(&fix_empty.manifest_path, m_empty.to_toml_string()).unwrap();

    let mut mock = MockPlatform::with_state_inspection(fix_empty.boot_dir());
    let out = execute_boot(
        fix_empty.boot_dir(),
        &fix_empty.manifest_path,
        "",
        &mut mock,
    );
    assert!(matches!(
        out,
        BootOutcome::FallthroughToStock {
            reason: FallthroughReason::Integrity(VerifyError::EmptyPayload {
                kind: PayloadKind::KexecModule,
                ..
            })
        }
    ));
    assert!(load_state(fix_empty.boot_dir()).unwrap().is_none());
    assert!(!mock.events.contains(&PlatformEvent::QuiesceStorage));

    // 2. Bad ELF magic on kexec_module (with matching SHA-256)
    let fix_magic = Fixture::create("bad-magic", SafetyPolicy::default());
    let mut m_magic = BootManifest::from_file(&fix_magic.manifest_path).unwrap();
    let bad_ko = b"NOT-AN-ELF-MODULE".repeat(16);
    fs::write(
        m_magic
            .kexec_module
            .as_ref()
            .expect("kexec_module")
            .join_under(fix_magic.boot_dir()),
        &bad_ko,
    )
    .unwrap();
    m_magic.sha256.kexec_module = Some(Sha256::hash_bytes(&bad_ko));
    assert!(matches!(
        verify_all_streaming(fix_magic.boot_dir(), &m_magic),
        Err(VerifyError::InvalidMagic {
            kind: PayloadKind::KexecModule,
            ..
        })
    ));

    // 3. Bad FDT magic on DTB (with matching SHA-256)
    let fix_dtb = Fixture::create("bad-dtb-magic", SafetyPolicy::default());
    let mut m_dtb = BootManifest::from_file(&fix_dtb.manifest_path).unwrap();
    let bad_dtb = b"NOT-A-DTB-HEADER".repeat(16);
    fs::write(m_dtb.dtb.join_under(fix_dtb.boot_dir()), &bad_dtb).unwrap();
    m_dtb.sha256.dtb = Sha256::hash_bytes(&bad_dtb);
    assert!(matches!(
        verify_all_streaming(fix_dtb.boot_dir(), &m_dtb),
        Err(VerifyError::InvalidMagic {
            kind: PayloadKind::Dtb,
            ..
        })
    ));

    // 4. Bad ARM zImage magic and U-Boot uImage are both rejected (GLK2 requires ARM zImage!)
    let fix_kern = Fixture::create("bad-kernel-magic", SafetyPolicy::default());
    let mut m_kern = BootManifest::from_file(&fix_kern.manifest_path).unwrap();
    let bad_kern = b"NOT-A-KERNEL-IMAGE".repeat(16);
    fs::write(m_kern.kernel.join_under(fix_kern.boot_dir()), &bad_kern).unwrap();
    m_kern.sha256.kernel = Sha256::hash_bytes(&bad_kern);
    assert!(matches!(
        verify_all_streaming(fix_kern.boot_dir(), &m_kern),
        Err(VerifyError::InvalidMagic {
            kind: PayloadKind::Kernel,
            ..
        })
    ));

    let mut uimage = UIMAGE_MAGIC_BE.to_vec();
    uimage.extend_from_slice(&[0u8; 4096]);
    fs::write(m_kern.kernel.join_under(fix_kern.boot_dir()), &uimage).unwrap();
    m_kern.sha256.kernel = Sha256::hash_bytes(&uimage);
    assert!(matches!(
        verify_all_streaming(fix_kern.boot_dir(), &m_kern),
        Err(VerifyError::InvalidMagic {
            kind: PayloadKind::Kernel,
            ..
        })
    ));

    // 5. DTB exceeding MAX_DTB_BYTES (4 MiB) is rejected
    let fix_big = Fixture::create("big-dtb", SafetyPolicy::default());
    let m_big = BootManifest::from_file(&fix_big.manifest_path).unwrap();
    let dtb_p = m_big.dtb.join_under(fix_big.boot_dir());
    let f = fs::File::create(&dtb_p).unwrap();
    f.set_len(MAX_DTB_BYTES + 1).unwrap();
    assert!(matches!(
        verify_all_streaming(fix_big.boot_dir(), &m_big),
        Err(VerifyError::TooLarge {
            kind: PayloadKind::Dtb,
            ..
        })
    ));
}

#[test]
fn manifest_rejects_control_chars_in_cmdline_and_pack_accepts_root_boot_subdir() {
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

    // Pack with --boot-subdir "/" normalizes cleanly to root of out_dir
    let src = TempDir::new("root-subdir-src");
    let out = TempDir::new("root-subdir-out");
    let kexec = src.path().join("oc_kexec.ko");
    let kernel = src.path().join("zImage-7.3.7");
    let dtb = src.path().join("imx6q-mazda-cmu.dtb");
    let initramfs = src.path().join("initramfs.cpio.gz");
    fs::write(&kexec, synthetic_kexec_bytes(b"root-k")).unwrap();
    fs::write(&kernel, synthetic_zimage_bytes(b"root-zimage-pad!")).unwrap();
    fs::write(&dtb, synthetic_dtb_bytes(b"root-d")).unwrap();
    fs::write(&initramfs, synthetic_initramfs_bytes(b"root-i")).unwrap();

    let packed = pack_boot_dir(&PackOptions {
        out_dir: out.path().to_path_buf(),
        name: "Greenlight Root".to_string(),
        board: "mazda-gen1-imx6q".to_string(),
        cmdline: None,
        kexec_mode: None,
        safety: SafetyPolicy::default(),
        kexec_module_src: kexec,
        kernel_src: kernel,
        dtb_src: dtb,
        initramfs_src: initramfs,
        boot_subdir: "/".to_string(),
        in_place: false,
    })
    .expect("pack with boot_subdir '/' should succeed");
    assert_eq!(
        packed
            .manifest
            .kexec_module
            .as_ref()
            .map(SafeRelPath::as_str),
        Some("oc_kexec.ko")
    );

    // CLI dry-run with explicit nonexistent --reverse-gpio MUST fail closed with exit code 13
    let bin = env!("CARGO_BIN_EXE_mzd-carrier");
    let missing_gpio = out.path().join("does-not-exist-gpio");
    let dry_missing = Command::new(bin)
        .args([
            "dry-run",
            "--boot-dir",
            out.path().to_str().unwrap(),
            "--reverse-gpio",
            missing_gpio.to_str().unwrap(),
        ])
        .output()
        .expect("run dry-run missing explicit reverse-gpio");
    assert_eq!(dry_missing.status.code(), Some(13));
    assert!(String::from_utf8_lossy(&dry_missing.stderr).contains("REVERSE_PROBE_FAILED"));
}

#[test]
fn discover_artifacts_prefers_oc_kexec_jump_and_accepts_xz_initramfs() {
    let dir = TempDir::new("discover-jump-xz");
    fs::write(dir.path().join("oc_kexec_greenlight-hw11.ko"), b"old").unwrap();
    fs::write(dir.path().join("oc_kexec_jump-hw11.ko"), b"jump").unwrap();
    fs::write(dir.path().join("zImage-7.3.7-greenlight-hw11"), b"z").unwrap();
    fs::write(dir.path().join("zImage-7.3.7-greenlight-hw11-dtb"), b"zd").unwrap();
    fs::write(dir.path().join("imx6q-mazda-cmu.dtb"), b"dtb").unwrap();
    fs::write(dir.path().join("initramfs-hw11.cpio.xz"), b"xz").unwrap();

    let d = discover_artifacts(dir.path(), None, None, None, None).unwrap();
    assert!(d.kexec_module.ends_with("oc_kexec_jump-hw11.ko"));
    assert!(d.kernel.ends_with("zImage-7.3.7-greenlight-hw11"));
    assert!(d.dtb.ends_with("imx6q-mazda-cmu.dtb"));
    assert!(d.initramfs.ends_with("initramfs-hw11.cpio.xz"));
}

#[test]
fn pack_auto_kexec_mode_detects_jump_case_insensitively() {
    let src = TempDir::new("auto-jump-case-src");
    let out = TempDir::new("auto-jump-case-out");
    let kexec_src = src.path().join("OC_KEXEC_JUMP-HW11.KO");
    let kernel_src = src.path().join("zImage-7.3.7-greenlight-hw11");
    let dtb_src = src.path().join("imx6q-mazda-cmu.dtb");
    let initramfs_src = src.path().join("initramfs-hw11.cpio.xz");
    fs::write(&kexec_src, synthetic_kexec_bytes(b"JUMP-UPPER")).unwrap();
    fs::write(&kernel_src, synthetic_zimage_with_end_header(8192, b"")).unwrap();
    fs::write(&dtb_src, synthetic_dtb_bytes(b"DTB")).unwrap();
    fs::write(&initramfs_src, b"\xfd7zXZ\x00XZ").unwrap();

    let packed = pack_boot_dir(&PackOptions {
        out_dir: out.path().to_path_buf(),
        name: "Greenlight Case Test".to_string(),
        board: "mazda-gen1-imx6q".to_string(),
        cmdline: None,
        kexec_mode: None,
        safety: SafetyPolicy::default(),
        kexec_module_src: kexec_src,
        kernel_src,
        dtb_src,
        initramfs_src,
        boot_subdir: "boot".to_string(),
        in_place: false,
    })
    .expect("pack uppercase jump module");

    assert_eq!(packed.manifest.kexec_mode, KexecMode::Staged);
    let raw_toml = fs::read_to_string(&packed.manifest_path).unwrap();
    assert!(raw_toml.contains("kexec_mode = \"staged\""));
}

#[test]
fn sha256_unrolled_matches_fips_180_4_million_a_and_arbitrary_chunks() {
    // Official NIST FIPS 180-4 vector: 1,000,000 repetitions of 'a'
    let million_a = vec![b'a'; 1_000_000];
    let one_shot = Sha256::hash_bytes(&million_a);
    assert_eq!(
        one_shot.to_hex(),
        "cdc76e5c9914fb9281a1c7e284d73e67f1809a48a497200e046d39ccc7112cd0"
    );

    // Prime and unaligned chunk boundaries must match single-shot bit-for-bit.
    for step in [1usize, 7, 63, 64, 65, 1021, 65_537] {
        let mut h = Sha256::new();
        for chunk in million_a.chunks(step) {
            h.update(chunk);
        }
        assert_eq!(h.finalize(), one_shot, "mismatch for chunk size {step}");
    }
}

#[test]
fn discover_artifacts_supports_uncompressed_cpio_and_lz4_initramfs() {
    // 1. Raw uncompressed `.cpio` preferred even when legacy `.cpio.gz` is present alongside it
    let d1 = TempDir::new("discover-raw-cpio");
    fs::write(d1.path().join("oc_kexec_jump.ko"), b"ko").unwrap();
    fs::write(d1.path().join("zImage-7.3.7-greenlight"), b"z").unwrap();
    fs::write(d1.path().join("imx6q-mazda-cmu.dtb"), b"dtb").unwrap();
    fs::write(d1.path().join("initramfs-mazda.cpio"), b"cpio").unwrap();
    fs::write(d1.path().join("initramfs-mazda.cpio.gz"), b"gz").unwrap();

    let found1 = discover_artifacts(d1.path(), None, None, None, None).unwrap();
    assert_eq!(
        found1.initramfs.file_name().and_then(|n| n.to_str()),
        Some("initramfs-mazda.cpio")
    );

    // 2. `.cpio.lz4` auto-discovered cleanly when it's the sole initramfs
    let d2 = TempDir::new("discover-lz4-cpio");
    fs::write(d2.path().join("oc_kexec_jump.ko"), b"ko").unwrap();
    fs::write(d2.path().join("zImage-7.3.7-greenlight"), b"z").unwrap();
    fs::write(d2.path().join("imx6q-mazda-cmu.dtb"), b"dtb").unwrap();
    fs::write(d2.path().join("initramfs-mazda.cpio.lz4"), b"lz4").unwrap();

    let found2 = discover_artifacts(d2.path(), None, None, None, None).unwrap();
    assert_eq!(
        found2.initramfs.file_name().and_then(|n| n.to_str()),
        Some("initramfs-mazda.cpio.lz4")
    );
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
    let src = work.path().join("src");
    fs::create_dir_all(&src).unwrap();

    let ko_jump = src.join("oc_kexec_jump-hw11.ko");
    let ko_emb = src.join("oc_kexec_legacy.ko");
    let kernel = src.join("zImage-7.3.7-greenlight");
    let dtb = src.join("imx6q-mazda-cmu.dtb");
    fs::write(
        &ko_jump,
        synthetic_glk2_jump_module_bytes(b"P1-2-STAGED-JUMP"),
    )
    .unwrap();
    fs::write(&ko_emb, synthetic_kexec_bytes(b"P1-2-EMBEDDED-KO")).unwrap();
    fs::write(&kernel, synthetic_zimage_bytes(b"P1-2-ZIMAGE-7.3.7")).unwrap();
    fs::write(&dtb, build_synthetic_fdt_v17(true, false, false)).unwrap();

    // 1. Staged mode with empty initramfs_src -> clean 3-payload CMUBOOT + verify + dry_run + GLK2 boot!
    let out_staged = work.path().join("cmuboot-staged");
    let packed = pack_boot_dir(&PackOptions {
        out_dir: out_staged.clone(),
        name: "Greenlight OS v1.1".to_string(),
        board: "mazda-gen1-imx6q".to_string(),
        cmdline: None,
        kexec_mode: Some(KexecMode::Staged),
        safety: SafetyPolicy::default(),
        kexec_module_src: ko_jump.clone(),
        kernel_src: kernel.clone(),
        dtb_src: dtb.clone(),
        initramfs_src: PathBuf::new(),
        boot_subdir: "boot".to_string(),
        in_place: false,
    })
    .expect("staged mode must allow omitting standalone initramfs");

    assert!(packed.manifest.initramfs.is_none());
    assert!(packed.manifest.sha256.initramfs.is_none());
    assert_eq!(packed.report.payloads.len(), 3);
    let toml_text = fs::read_to_string(&packed.manifest_path).unwrap();
    assert!(!toml_text.contains("initramfs"));

    let mut mock = MockPlatform::default();
    assert!(matches!(
        dry_run(&out_staged, &packed.manifest_path, &mut mock),
        DryRunOutcome::WouldChainload { .. }
    ));
    let boot_out = execute_boot(&out_staged, &packed.manifest_path, "", &mut mock);
    let summary = match boot_out {
        BootOutcome::Chainloaded {
            staged_summary: Some(s),
            ..
        } => s,
        other => panic!("expected GLK2 Chainloaded without standalone initramfs, got {other:?}"),
    };
    assert!(summary.cached_v2);
    assert!(summary.in_place_boot);

    // 2. CLI `mzd-carrier pack --no-initramfs` works end-to-end with --artifact-dir!
    fs::write(src.join("initramfs-hw11.cpio"), b"070701dummy-raw-cpio").unwrap();
    let cli_out_dir = work.path().join("cmuboot-cli-no-initrd");
    let bin = env!("CARGO_BIN_EXE_mzd-carrier");
    let cli_pack = Command::new(bin)
        .args([
            "pack",
            "--artifact-dir",
            src.to_str().unwrap(),
            "--kexec-module",
            ko_jump.to_str().unwrap(),
            "--no-initramfs",
            "--out-dir",
            cli_out_dir.to_str().unwrap(),
        ])
        .output()
        .expect("run CLI pack --no-initramfs");
    assert!(
        cli_pack.status.success(),
        "CLI pack --no-initramfs failed: {}",
        String::from_utf8_lossy(&cli_pack.stderr)
    );
    assert!(!cli_out_dir.join("boot/initramfs-hw11.cpio").exists());
    let cli_verify = Command::new(bin)
        .args(["verify", "--boot-dir", cli_out_dir.to_str().unwrap()])
        .output()
        .expect("run CLI verify");
    assert!(cli_verify.status.success());

    // 3. Removed `kexec_mode = "embedded"` MUST be rejected fail-closed by manifest parser AND CLI pack!
    let cli_emb = Command::new(bin)
        .args([
            "pack",
            "--artifact-dir",
            src.to_str().unwrap(),
            "--kexec-mode",
            "embedded",
            "--out-dir",
            work.path().join("cmuboot-emb-fail").to_str().unwrap(),
        ])
        .output()
        .expect("run CLI pack --kexec-mode embedded");
    assert!(
        !cli_emb.status.success(),
        "CLI pack --kexec-mode embedded must fail closed"
    );
    let _ = ko_emb;

    // 4. Manifest parser rejects partial initramfs and removed `kexec_mode = "embedded"`!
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
    fs::write(dir.path().join("zImage"), &kernel_bytes).unwrap();
    fs::write(dir.path().join("board.dtb"), &dtb_bytes).unwrap();

    let toml = format!(
        "schema = 1\nname = \"LiveUSB\"\nboard = \"mazda-gen1-imx6q\"\n\
         kernel = \"zImage\"\ndtb = \"board.dtb\"\n\
         [sha256]\nkernel = \"{}\"\ndtb = \"{}\"\n",
        Sha256::hash_bytes(&kernel_bytes),
        Sha256::hash_bytes(&dtb_bytes),
    );
    let live_manifest = BootManifest::parse_live_usb(&toml).expect("live-usb manifest parses");
    assert!(live_manifest.kexec_module.is_none());

    let err = verify_and_load_boot_payloads(dir.path(), &live_manifest)
        .expect_err("carrier loader must fail closed when kexec_module is omitted");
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
