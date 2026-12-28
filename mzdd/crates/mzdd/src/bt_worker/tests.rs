// SPDX-License-Identifier: GPL-3.0-or-later
//! Unit tests for systemic Bluetooth adapter name resolution & atomic export.

use super::*;
use std::fs;
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

fn unique_tmp_dir(tag: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let dir =
        std::env::temp_dir().join(format!("mzd-bt-name-{tag}-{}-{nanos}", std::process::id()));
    fs::create_dir_all(&dir).unwrap();
    dir
}

#[test]
fn guest_toml_parser_extracts_guest_name_and_ignores_other_sections() {
    let toml = r#"
# comment
[other]
name = "Wrong Section"

[guest]
id = "greenlight"
name = "Greenlight OS" # inline comment
version = "2.0.0"

[runtime]
name = "Also Wrong"
"#;
    assert_eq!(
        parse_guest_toml_name(toml).as_deref(),
        Some("Greenlight OS")
    );
    assert_eq!(
        parse_guest_toml_name("[guest]\nname = 'Hello CMU'\n").as_deref(),
        Some("Hello CMU")
    );
    assert_eq!(parse_guest_toml_name("[runtime]\nmzdd = true\n"), None);
}

#[test]
fn derive_bt_name_handles_greenlight_hello_cmu_semver_and_existing_mazda_prefix() {
    assert_eq!(
        derive_bt_name_from_os_name("Greenlight OS").as_deref(),
        Some("Mazda Greenlight")
    );
    assert_eq!(
        derive_bt_name_from_os_name("Greenlight OS 2.0.0").as_deref(),
        Some("Mazda Greenlight")
    );
    assert_eq!(
        derive_bt_name_from_os_name("Greenlight 2.0.0").as_deref(),
        Some("Mazda Greenlight")
    );
    assert_eq!(
        derive_bt_name_from_os_name("Hello CMU").as_deref(),
        Some("Mazda Hello CMU")
    );
    assert_eq!(
        derive_bt_name_from_os_name("Hello CMU v0.1.0-rc1").as_deref(),
        Some("Mazda Hello CMU")
    );
    assert_eq!(
        derive_bt_name_from_os_name("Mazda OpenDash 1.2.3").as_deref(),
        Some("Mazda OpenDash")
    );
    assert_eq!(derive_bt_name_from_os_name("Mazda"), None);
}

#[test]
fn bt_adapter_name_resolution_priority_symlink_rejection_and_fallback() {
    let dir = unique_tmp_dir("prio");
    let bt_file = dir.join("bt-name");
    let os_file = dir.join("os-name");
    let guest_toml = dir.join("guest.toml");
    let missing = dir.join("missing");

    // Fallback when nothing is present: "Mazda Connect" (NEVER "Mazda mzd-kit").
    assert_eq!(
        resolve_bt_adapter_name_from_sources(None, None, &missing, None, &missing, &missing),
        "Mazda Connect"
    );

    // 3c. /etc/mzd/guest.toml `[guest] name` -> "Mazda Greenlight"
    fs::write(
        &guest_toml,
        "[guest]\nid = \"greenlight\"\nname = \"Greenlight OS\"\n",
    )
    .unwrap();
    assert_eq!(
        resolve_bt_adapter_name_from_sources(None, None, &missing, None, &missing, &guest_toml),
        "Mazda Greenlight"
    );

    // 3b. /etc/mzd/os-name overrides guest.toml
    fs::write(&os_file, "Hello CMU 0.1.0\n").unwrap();
    assert_eq!(
        resolve_bt_adapter_name_from_sources(None, None, &missing, None, &os_file, &guest_toml),
        "Mazda Hello CMU"
    );

    // 2. /etc/mzd/bt-name overrides OS name (when regular non-symlink)
    fs::write(&bt_file, "My Custom Roadster\n").unwrap();
    assert_eq!(
        resolve_bt_adapter_name_from_sources(None, None, &bt_file, None, &os_file, &guest_toml),
        "My Custom Roadster"
    );

    // Symlink at /etc/mzd/bt-name MUST be rejected and fall through to OS name!
    #[cfg(unix)]
    {
        let link_bt = dir.join("bt-name-link");
        std::os::unix::fs::symlink(&bt_file, &link_bt).unwrap();
        assert_eq!(
            resolve_bt_adapter_name_from_sources(None, None, &link_bt, None, &os_file, &guest_toml),
            "Mazda Hello CMU"
        );
    }

    // 1b. MZD_BT_NAME overrides /etc/mzd/bt-name
    assert_eq!(
        resolve_bt_adapter_name_from_sources(
            None,
            Some("Env Mazda"),
            &bt_file,
            None,
            &os_file,
            &guest_toml
        ),
        "Env Mazda"
    );

    // 1a. CLI --bt-name overrides everything
    assert_eq!(
        resolve_bt_adapter_name_from_sources(
            Some("CLI Mazda"),
            Some("Env Mazda"),
            &bt_file,
            None,
            &os_file,
            &guest_toml
        ),
        "CLI Mazda"
    );

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn export_bt_adapter_name_writes_atomically_0644_and_rejects_symlinks() {
    use std::os::unix::fs::PermissionsExt;

    let dir = std::env::temp_dir().join(format!("mzd-bt-export-test-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();

    let target = dir.join("bt-name");
    export_bt_adapter_name_atomic(&target, "  Mazda   Greenlight\n").unwrap();
    assert_eq!(fs::read_to_string(&target).unwrap(), "Mazda Greenlight\n");
    let mode = fs::symlink_metadata(&target).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o644);

    // Clean overwrite of an existing regular file
    export_bt_adapter_name_atomic(&target, "Mazda Hello CMU").unwrap();
    assert_eq!(fs::read_to_string(&target).unwrap(), "Mazda Hello CMU\n");

    // Reject symlinked target fail-closed
    let decoy = dir.join("decoy");
    fs::write(&decoy, "do-not-touch\n").unwrap();
    let link_target = dir.join("bt-name-link");
    std::os::unix::fs::symlink(&decoy, &link_target).unwrap();
    assert!(export_bt_adapter_name_atomic(&link_target, "Mazda Bad").is_err());
    assert_eq!(fs::read_to_string(&decoy).unwrap(), "do-not-touch\n");

    // Reject symlinked parent directory fail-closed
    let real_sub = dir.join("real-sub");
    fs::create_dir_all(&real_sub).unwrap();
    let link_dir = dir.join("link-sub");
    std::os::unix::fs::symlink(&real_sub, &link_dir).unwrap();
    assert!(export_bt_adapter_name_atomic(&link_dir.join("bt-name"), "Mazda Bad").is_err());

    // Reject blank name
    assert!(export_bt_adapter_name_atomic(&target, "   \r\n").is_err());

    let _ = fs::remove_dir_all(&dir);
}
