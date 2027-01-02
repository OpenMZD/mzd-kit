// SPDX-License-Identifier: GPL-3.0-or-later

#![forbid(unsafe_code)]

use super::*;

const H_K: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
const H_D: &str = "fedcba9876543210fedcba9876543210fedcba9876543210fedcba9876543210";
const H_IR: &str = "1111111111111111111111111111111111111111111111111111111111111111";
const H_LDR: &str = "2222222222222222222222222222222222222222222222222222222222222222";
const H_REC: &str = "3333333333333333333333333333333333333333333333333333333333333333";
const H_EI: &str = "4444444444444444444444444444444444444444444444444444444444444444";
const H_KO: &str = "5555555555555555555555555555555555555555555555555555555555555555";

fn sample_v2_manifest() -> String {
    format!(
        "schema = 2\n\
         id = \"greenlight\"\n\
         name = \"Greenlight OS\"\n\
         version = \"2.0.0\"\n\
         mzd_boot_version = \"2.0.0\"\n\
         board = \"mazda-gen1-imx6q\"\n\
         install_tips = [\"Hold Back on startup for Boot Menu\", \"Reverse camera stays active\"]\n\
         \n\
         [files]\n\
         \"os/zImage\" = \"{H_K}\"\n\
         \"os/board.dtb\" = \"{H_D}\"\n\
         \"os/initramfs.cpio.zst\" = \"{H_IR}\"\n\
         \"boot/loader.bin\" = \"{H_LDR}\"\n\
         \"boot/recovery.cpio.gz\" = \"{H_REC}\"\n\
         \"boot/early-init.cpio.lz4\" = \"{H_EI}\"\n\
         \"boot/kexec.ko\" = \"{H_KO}\"\n\
         \n\
         [safety]\n\
         max_unsettled_boots = 2\n\
         defer_on_reverse = true\n\
         escape_hatch = \"hold-back\"\n"
    )
}

#[test]
fn parses_and_roundtrips_schema_v2_bundle_manifest_with_install_tips() {
    let v2 = sample_v2_manifest();
    let parsed = parse_bundle_manifest(&v2).expect("parse schema v2 [files] manifest");
    assert_eq!(parsed.schema, MANIFEST_SCHEMA_V2);
    assert_eq!(parsed.id.as_deref(), Some("greenlight"));
    assert_eq!(parsed.kernel.as_str(), "os/zImage");
    assert_eq!(parsed.dtb.as_str(), "os/board.dtb");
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

    // Accepts UTF-8 BOM + CRLF line endings cleanly.
    let bom_crlf = format!("\u{feff}{}", v2.replace('\n', "\r\n"));
    assert_eq!(parse_bundle_manifest(&bom_crlf).unwrap(), parsed);
}

#[test]
fn optional_name_version_and_id_validation() {
    let base = format!(
        "schema = 2\nboard = \"mazda-gen1-imx6q\"\n[files]\n\"os/zImage\" = \"{H_K}\"\n\"os/board.dtb\" = \"{H_D}\"\n"
    );
    let unnamed = parse_bundle_manifest(&base).expect("unnamed manifest");
    assert_eq!(unnamed.name, DEFAULT_UNNAMED_OS);
    assert_eq!(unnamed.version, None);
    assert_eq!(unnamed.display_name(), "<unnamed>");

    let blank = format!("name = \"   \"\nversion = \"  \"\nmzd_boot_version = \" \"\n{base}");
    let m2 = parse_bundle_manifest(&blank).expect("blank optional fields");
    assert_eq!(m2.name, DEFAULT_UNNAMED_OS);
    assert_eq!(m2.version, None);
    assert_eq!(m2.mzd_boot_version, None);

    let with_ver = format!("name = \"Greenlight\"\nversion = \"0.5.0\"\n{base}");
    let m3 = parse_bundle_manifest(&with_ver).expect("name + version");
    assert_eq!(m3.display_name(), "Greenlight 0.5.0");

    let too_long = format!(
        "version = \"{}\"\n{base}",
        "0".repeat(MAX_VERSION_BYTES + 1)
    );
    assert!(parse_bundle_manifest(&too_long).is_err());

    let bad_mb_ver = format!(
        "mzd_boot_version = \"{}\"\n{base}",
        "0".repeat(MAX_VERSION_BYTES + 1)
    );
    assert!(parse_bundle_manifest(&bad_mb_ver).is_err());

    assert!(parse_bundle_manifest(&format!("id = \"Upper\"\n{base}")).is_err());
    assert!(parse_bundle_manifest(&format!("id = \"-dash\"\n{base}")).is_err());
}

#[test]
fn rejects_schema_v1_unknown_paths_unpaired_slots_duplicates_and_bad_tips() {
    let v2 = sample_v2_manifest();

    // Schema v1 rejected fail-closed.
    assert!(matches!(
        parse_bundle_manifest(&v2.replace("schema = 2", "schema = 1")),
        Err(ManifestError::UnsupportedSchema {
            got: 1,
            expected: 2
        })
    ));

    // Unknown file path, duplicate slot, unpaired loader, unknown key/table, duplicate table,
    // and control chars all fail closed.
    assert!(parse_bundle_manifest(&format!("{v2}\n\"os/mystery.bin\" = \"{H_K}\"\n")).is_err());
    assert!(parse_bundle_manifest(&format!("evil = \"1\"\n{v2}")).is_err());
    assert!(parse_bundle_manifest(&format!("{v2}\n[extra]\nfoo = \"bar\"\n")).is_err());
    assert!(parse_bundle_manifest(&format!("{v2}\n[safety]\ndefer_on_reverse = false\n")).is_err());
    assert!(parse_bundle_manifest(&format!("cmdline = \"quiet\\u0007\"\n{v2}")).is_err());

    let dup_slot = v2.replace(
        &format!("\"os/initramfs.cpio.zst\" = \"{H_IR}\"\n"),
        &format!("\"os/initramfs.cpio.zst\" = \"{H_IR}\"\n\"os/initramfs.cpio\" = \"{H_IR}\"\n"),
    );
    assert!(parse_bundle_manifest(&dup_slot).is_err());

    let unpaired_rec = v2.replace(&format!("\"boot/recovery.cpio.gz\" = \"{H_REC}\"\n"), "");
    assert!(parse_bundle_manifest(&unpaired_rec).is_err());

    let unpaired_ldr = v2.replace(&format!("\"boot/loader.bin\" = \"{H_LDR}\"\n"), "");
    assert!(parse_bundle_manifest(&unpaired_ldr).is_err());

    let long_tip = "x".repeat(MAX_INSTALL_TIP_BYTES + 1);
    let bad_tip = format!(
        "schema = 2\nname = \"Demo\"\nboard = \"mazda-gen1-imx6q\"\ninstall_tips = [\"{long_tip}\"]\n[files]\n\"os/zImage\" = \"{H_K}\"\n\"os/board.dtb\" = \"{H_D}\"\n"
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
