// SPDX-License-Identifier: GPL-3.0-or-later

#![forbid(unsafe_code)]

use super::*;

const VALID_DRIVE10_TOML: &str = r#"
schema = 1
name = "Greenlight OS 2.0.0"
board = "mazda-gen1-imx6q"
kexec_mode = "staged"

kexec_module = "boot/oc_kexec_jump-hw11.ko"
kernel = "boot/zImage-7.3.7-greenlight-hw11"
dtb = "boot/imx6q-mazda-cmu.dtb"

[sha256]
kexec_module = "1abb7d6890cfb5256a696251937d4bcd2101c4c5f4cd6d1faaa4c4556b2d5d09"
kernel = "1306a070708e79042672ea4bf7cae30bc03d9edf9390582bedadf57f8ded33d8"
dtb = "fa8c090a5c08e35099743c0bc9f0875567c30b46bc0eb5897040d52ba0d7635a"

[safety]
max_unsettled_boots = 2
defer_on_reverse = true
escape_hatch = "hold-back"
"#;

#[test]
fn parses_real_drive10_live_usb_manifest() {
    let m = parse_manifest(VALID_DRIVE10_TOML).expect("valid manifest");
    assert_eq!(m.schema, 1);
    assert_eq!(m.kernel, PathBuf::from("boot/zImage-7.3.7-greenlight-hw11"));
    assert_eq!(m.dtb, PathBuf::from("boot/imx6q-mazda-cmu.dtb"));
    assert!(m.initramfs.is_none());
    assert!(m.safety.defer_on_reverse);
}

#[test]
fn rejects_traversal_absolute_and_unknown_keys() {
    assert!(parse_manifest(&VALID_DRIVE10_TOML.replace("boot/zImage", "../zImage")).is_err());
    assert!(parse_manifest(&VALID_DRIVE10_TOML.replace("boot/zImage", "/boot/zImage")).is_err());
    assert!(parse_manifest(&format!("{VALID_DRIVE10_TOML}\nevil = \"1\"\n")).is_err());
    assert!(parse_manifest(&VALID_DRIVE10_TOML.replace("schema = 1", "schema = 2")).is_err());
}

#[test]
fn optional_name_falls_back_to_unnamed_and_formats_optional_version() {
    let without_name = VALID_DRIVE10_TOML.replace("name = \"Greenlight OS 2.0.0\"\n", "");
    let m = parse_manifest(&without_name).expect("manifest without name");
    assert_eq!(m.name, DEFAULT_UNNAMED_OS);
    assert_eq!(m.version, None);
    assert_eq!(m.display_name(), "<unnamed>");

    let blank_name = VALID_DRIVE10_TOML.replace("Greenlight OS 2.0.0", "   ");
    let m2 = parse_manifest(&blank_name).expect("manifest with blank name");
    assert_eq!(m2.name, DEFAULT_UNNAMED_OS);
    assert_eq!(m2.display_name(), "<unnamed>");

    let with_ver = VALID_DRIVE10_TOML.replace(
        "name = \"Greenlight OS 2.0.0\"",
        "name = \"Greenlight\"\nversion = \"0.5.0\"",
    );
    let m3 = parse_manifest(&with_ver).expect("manifest with name + version");
    assert_eq!(m3.name, "Greenlight");
    assert_eq!(m3.version.as_deref(), Some("0.5.0"));
    assert_eq!(m3.display_name(), "Greenlight 0.5.0");

    let blank_ver = VALID_DRIVE10_TOML.replace(
        "name = \"Greenlight OS 2.0.0\"",
        "name = \"Greenlight\"\nversion = \"   \"",
    );
    let m4 = parse_manifest(&blank_ver).expect("manifest with blank version");
    assert_eq!(m4.version, None);
    assert_eq!(m4.display_name(), "Greenlight");

    let too_long_ver = VALID_DRIVE10_TOML.replace(
        "name = \"Greenlight OS 2.0.0\"",
        "name = \"Greenlight\"\nversion = \"01234567890123456789012345\"",
    );
    assert!(parse_manifest(&too_long_ver).is_err());

    let with_mb_ver = VALID_DRIVE10_TOML.replace(
        "name = \"Greenlight OS 2.0.0\"",
        "name = \"Greenlight\"\nversion = \"0.5.0\"\nmzd_boot_version = \"0.5.0\"",
    );
    let m5 = parse_manifest(&with_mb_ver).expect("manifest with mzd_boot_version");
    assert_eq!(m5.mzd_boot_version.as_deref(), Some("0.5.0"));

    let blank_mb_ver = VALID_DRIVE10_TOML.replace(
        "name = \"Greenlight OS 2.0.0\"",
        "name = \"Greenlight\"\nmzd_boot_version = \"  \"",
    );
    assert_eq!(
        parse_manifest(&blank_mb_ver).unwrap().mzd_boot_version,
        None
    );

    let bad_mb_ver = VALID_DRIVE10_TOML.replace(
        "name = \"Greenlight OS 2.0.0\"",
        "name = \"Greenlight\"\nmzd_boot_version = \"01234567890123456789012345\"",
    );
    assert!(parse_manifest(&bad_mb_ver).is_err());
}

#[test]
fn retired_mzd_boot_initramfs_key_is_rejected_fail_closed() {
    let mb_sha = "3333333333333333333333333333333333333333333333333333333333333333";
    let paired = VALID_DRIVE10_TOML
        .replace(
            "dtb = \"boot/imx6q-mazda-cmu.dtb\"",
            "dtb = \"boot/imx6q-mazda-cmu.dtb\"\nmzd_boot_initramfs = \"boot/mzd-boot-initramfs.cpio.zst\"",
        )
        .replace(
            "dtb = \"fa8c090a5c08e35099743c0bc9f0875567c30b46bc0eb5897040d52ba0d7635a\"",
            &format!(
                "dtb = \"fa8c090a5c08e35099743c0bc9f0875567c30b46bc0eb5897040d52ba0d7635a\"\nmzd_boot_initramfs = \"{mb_sha}\""
            ),
        );
    assert!(parse_manifest(&paired).is_err());
}

#[test]
fn optional_id_and_rootfs_tar_sha256_parse_and_fail_closed_on_bad_values() {
    let rf_sha = "4444444444444444444444444444444444444444444444444444444444444444";
    let with_id_and_tar = VALID_DRIVE10_TOML
        .replace("schema = 1\n", "schema = 1\nid = \"greenlight\"\n")
        .replace(
            "dtb = \"fa8c090a5c08e35099743c0bc9f0875567c30b46bc0eb5897040d52ba0d7635a\"",
            &format!(
                "dtb = \"fa8c090a5c08e35099743c0bc9f0875567c30b46bc0eb5897040d52ba0d7635a\"\nrootfs_tar = \"{rf_sha}\""
            ),
        );
    let parsed = parse_manifest(&with_id_and_tar).expect("valid id + rootfs_tar");
    assert_eq!(parsed.id.as_deref(), Some("greenlight"));
    assert_eq!(
        parsed.rootfs_tar_sha256.map(|d| d.to_hex()),
        Some(rf_sha.to_string())
    );

    // Alias `rootfs_tar_sha256` under [sha256] also parses cleanly
    let with_alias = with_id_and_tar.replace("rootfs_tar =", "rootfs_tar_sha256 =");
    let parsed_alias = parse_manifest(&with_alias).expect("alias rootfs_tar_sha256");
    assert_eq!(
        parsed_alias.rootfs_tar_sha256.map(|d| d.to_hex()),
        Some(rf_sha.to_string())
    );

    // Duplicate rootfs_tar + rootfs_tar_sha256 MUST fail closed
    let dup = with_id_and_tar.replace(
        &format!("rootfs_tar = \"{rf_sha}\""),
        &format!("rootfs_tar = \"{rf_sha}\"\nrootfs_tar_sha256 = \"{rf_sha}\""),
    );
    assert!(parse_manifest(&dup).is_err());

    // Invalid id (uppercase / spaces / leading dash) MUST fail closed
    assert!(
        parse_manifest(&with_id_and_tar.replace("id = \"greenlight\"", "id = \"Greenlight\""))
            .is_err()
    );
    assert!(
        parse_manifest(&with_id_and_tar.replace("id = \"greenlight\"", "id = \"-bad\"")).is_err()
    );
}

#[test]
fn two_stage_stage1_bin_and_stage2_overlay_must_be_paired() {
    let s1_sha = "1111111111111111111111111111111111111111111111111111111111111111";
    let ov_sha = "2222222222222222222222222222222222222222222222222222222222222222";
    let paired = VALID_DRIVE10_TOML
        .replace(
            "dtb = \"boot/imx6q-mazda-cmu.dtb\"",
            "dtb = \"boot/imx6q-mazda-cmu.dtb\"\nstage1_bin = \"mzd-stage1.bin\"\nstage2_overlay = \"stage2-overlay.cpio.gz\"",
        )
        .replace(
            "dtb = \"fa8c090a5c08e35099743c0bc9f0875567c30b46bc0eb5897040d52ba0d7635a\"",
            &format!(
                "dtb = \"fa8c090a5c08e35099743c0bc9f0875567c30b46bc0eb5897040d52ba0d7635a\"\nstage1_bin = \"{s1_sha}\"\nstage2_overlay = \"{ov_sha}\""
            ),
        );
    let parsed = parse_manifest(&paired).expect("paired two-stage manifest parses");
    assert_eq!(
        parsed.stage1_bin.as_deref(),
        Some(std::path::Path::new("mzd-stage1.bin"))
    );
    assert_eq!(
        parsed.stage2_overlay.as_deref(),
        Some(std::path::Path::new("stage2-overlay.cpio.gz"))
    );

    let only_stage1 = VALID_DRIVE10_TOML
        .replace(
            "dtb = \"boot/imx6q-mazda-cmu.dtb\"",
            "dtb = \"boot/imx6q-mazda-cmu.dtb\"\nstage1_bin = \"mzd-stage1.bin\"",
        )
        .replace(
            "dtb = \"fa8c090a5c08e35099743c0bc9f0875567c30b46bc0eb5897040d52ba0d7635a\"",
            &format!(
                "dtb = \"fa8c090a5c08e35099743c0bc9f0875567c30b46bc0eb5897040d52ba0d7635a\"\nstage1_bin = \"{s1_sha}\""
            ),
        );
    let err1 = parse_manifest(&only_stage1).expect_err("stage1_bin without stage2_overlay");
    assert!(err1.to_string().contains("stage1_bin"), "{err1}");

    let only_overlay = VALID_DRIVE10_TOML
        .replace(
            "dtb = \"boot/imx6q-mazda-cmu.dtb\"",
            "dtb = \"boot/imx6q-mazda-cmu.dtb\"\nstage2_overlay = \"stage2-overlay.cpio.gz\"",
        )
        .replace(
            "dtb = \"fa8c090a5c08e35099743c0bc9f0875567c30b46bc0eb5897040d52ba0d7635a\"",
            &format!(
                "dtb = \"fa8c090a5c08e35099743c0bc9f0875567c30b46bc0eb5897040d52ba0d7635a\"\nstage2_overlay = \"{ov_sha}\""
            ),
        );
    let err2 = parse_manifest(&only_overlay).expect_err("stage2_overlay without stage1_bin");
    assert!(err2.to_string().contains("stage2_overlay"), "{err2}");
}

#[test]
fn rejects_duplicate_table_unknown_table_and_control_chars_while_accepting_bom_crlf() {
    let bom_crlf = format!("\u{feff}{}", VALID_DRIVE10_TOML.replace('\n', "\r\n"));
    let parsed = parse_manifest(&bom_crlf).expect("BOM + CRLF manifest parses");
    assert_eq!(parsed.schema, 1);

    let dup_table = format!("{VALID_DRIVE10_TOML}\n[safety]\ndefer_on_reverse = false\n");
    assert!(matches!(
        BootManifest::parse(&dup_table),
        Err(ManifestError::Toml(ref msg)) if msg.contains("duplicate")
    ));

    let dup_key = format!("schema = 1\n{VALID_DRIVE10_TOML}");
    assert!(matches!(
        BootManifest::parse(&dup_key),
        Err(ManifestError::Toml(ref msg)) if msg.contains("duplicate")
    ));

    let unknown_table = format!("{VALID_DRIVE10_TOML}\n[extra]\nfoo = \"bar\"\n");
    assert!(matches!(
        BootManifest::parse(&unknown_table),
        Err(ManifestError::Toml(ref msg)) if msg.contains("extra")
    ));

    let esc_ctrl = format!("{VALID_DRIVE10_TOML}\ncmdline = \"quiet\\u0007\"\n");
    assert!(parse_manifest(&esc_ctrl).is_err());

    let boot = BootManifest::parse(VALID_DRIVE10_TOML).expect("BootManifest round-trip");
    let roundtrip = BootManifest::parse(&boot.to_toml_string()).expect("reparse to_toml_string");
    assert_eq!(roundtrip, boot);
}

#[test]
fn parses_and_roundtrips_schema_v2_bundle_manifest_with_install_tips() {
    let h_k = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
    let h_d = "fedcba9876543210fedcba9876543210fedcba9876543210fedcba9876543210";
    let h_ir = "1111111111111111111111111111111111111111111111111111111111111111";
    let h_ldr = "2222222222222222222222222222222222222222222222222222222222222222";
    let h_rec = "3333333333333333333333333333333333333333333333333333333333333333";
    let h_ei = "4444444444444444444444444444444444444444444444444444444444444444";
    let h_ko = "5555555555555555555555555555555555555555555555555555555555555555";
    let v2 = format!(
        "schema = 2\n\
         id = \"greenlight\"\n\
         name = \"Greenlight OS\"\n\
         version = \"2.0.0\"\n\
         mzd_boot_version = \"2.0.0\"\n\
         board = \"mazda-gen1-imx6q\"\n\
         install_tips = [\"Hold Back on startup for Boot Menu\", \"Reverse camera stays active\"]\n\
         \n\
         [files]\n\
         \"os/zImage\" = \"{h_k}\"\n\
         \"os/board.dtb\" = \"{h_d}\"\n\
         \"os/initramfs.cpio.zst\" = \"{h_ir}\"\n\
         \"boot/loader.bin\" = \"{h_ldr}\"\n\
         \"boot/recovery.cpio.gz\" = \"{h_rec}\"\n\
         \"boot/early-init.cpio.lz4\" = \"{h_ei}\"\n\
         \"boot/kexec.ko\" = \"{h_ko}\"\n\
         \n\
         [safety]\n\
         max_unsettled_boots = 2\n\
         defer_on_reverse = true\n\
         escape_hatch = \"hold-back\"\n"
    );

    let parsed = parse_bundle_manifest(&v2).expect("parse schema v2 [files] manifest");
    assert_eq!(parsed.schema, MANIFEST_SCHEMA_V2);
    assert_eq!(parsed.kernel.as_str(), "os/zImage");
    assert_eq!(
        parsed.stage1_bin.as_ref().map(SafeRelPath::as_str),
        Some("boot/loader.bin")
    );
    assert_eq!(
        parsed.stage2_overlay.as_ref().map(SafeRelPath::as_str),
        Some("boot/recovery.cpio.gz")
    );
    assert_eq!(
        parsed.install_tips,
        vec![
            "Hold Back on startup for Boot Menu",
            "Reverse camera stays active"
        ]
    );

    let serialized = parsed.to_bundle_toml_string();
    assert!(serialized.contains("[files]"));
    assert!(serialized.contains("\"boot/loader.bin\""));
    assert!(!serialized.contains("stage1_bin"));
    assert_eq!(parse_bundle_manifest(&serialized).unwrap(), parsed);

    // Unknown file path, duplicate slot, unpaired loader, and invalid tips fail closed.
    let unknown_path = format!("{v2}\n\"os/mystery.bin\" = \"{h_k}\"\n");
    assert!(parse_bundle_manifest(&unknown_path).is_err());

    let dup_slot = v2.replace(
        &format!("\"os/initramfs.cpio.zst\" = \"{h_ir}\"\n"),
        &format!("\"os/initramfs.cpio.zst\" = \"{h_ir}\"\n\"os/initramfs.cpio\" = \"{h_ir}\"\n"),
    );
    assert!(parse_bundle_manifest(&dup_slot).is_err());

    let unpaired = v2.replace(&format!("\"boot/recovery.cpio.gz\" = \"{h_rec}\"\n"), "");
    assert!(parse_bundle_manifest(&unpaired).is_err());

    let long_tip = "x".repeat(MAX_INSTALL_TIP_BYTES + 1);
    let bad_tip = format!(
        "schema = 2\nname = \"Demo\"\nboard = \"mazda-gen1-imx6q\"\ninstall_tips = [\"{long_tip}\"]\n[files]\n\"os/zImage\" = \"{h_k}\"\n\"os/board.dtb\" = \"{h_d}\"\n"
    );
    assert!(parse_bundle_manifest(&bad_tip).is_err());

    // Control chars and non-ASCII Unicode whitespace must fail closed BEFORE trimming.
    assert_eq!(validate_install_tip("  Valid Tip  ").unwrap(), "Valid Tip");
    for bad in [
        "\tLeading tab",
        "Trailing newline\n",
        "Trailing cr\r",
        "\u{00a0}Leading NBSP",
        "Trailing NBSP\u{00a0}",
    ] {
        assert!(
            validate_install_tip(bad).is_err(),
            "expected `{bad:?}` rejected before trim"
        );
    }
}
