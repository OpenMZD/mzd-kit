// SPDX-License-Identifier: GPL-3.0-or-later
//! `vault_handoff` integration tests for `mzd-carrier`.

use crate::common::{TempDir, b64_encode_test, encode_glp1_frame};
use std::fs;
use std::process::Command;

fn assert_vault_glv1_tamper_overflow_and_traversal_rejections(wire: &[u8]) {
    use mzd_carrier::{
        MAX_VAULT_HANDOFF_BYTES, VaultBundle, VaultEntry, VaultEntryKind, VaultHandoffError,
    };

    // Empty all-zero slot -> EmptySlot
    assert!(matches!(
        VaultBundle::decode(&[0u8; MAX_VAULT_HANDOFF_BYTES]),
        Err(VaultHandoffError::EmptySlot)
    ));

    // Single-bit flip in payload -> CrcMismatch
    let mut flipped = wire.to_vec();
    let last = flipped.len() - 1;
    flipped[last] ^= 0x01;
    assert!(matches!(
        VaultBundle::decode(&flipped),
        Err(VaultHandoffError::CrcMismatch { .. })
    ));

    // Bad magic -> InvalidMagic
    let mut bad_magic = wire.to_vec();
    bad_magic[0] = b'X';
    assert!(matches!(
        VaultBundle::decode(&bad_magic),
        Err(VaultHandoffError::InvalidMagic(_))
    ));

    // Bad version -> UnsupportedVersion
    let mut bad_ver = wire.to_vec();
    bad_ver[4] = 99;
    assert!(matches!(
        VaultBundle::decode(&bad_ver),
        Err(VaultHandoffError::UnsupportedVersion(99))
    ));

    // >8 KiB overflow rejected cleanly
    let huge = VaultBundle {
        entries: vec![VaultEntry {
            kind: VaultEntryKind::CarPlayHomeKitFile,
            mode: 0o600,
            rel_path: "huge.bin".to_string(),
            data: vec![0xaa; MAX_VAULT_HANDOFF_BYTES],
        }],
    };
    assert!(matches!(
        huge.encode(),
        Err(VaultHandoffError::Overflow { .. })
    ));

    // Path traversal & invalid PSK/MAC rejected
    for bad_path in ["../escape", "/etc/passwd", "a/../b", ""] {
        let bad = VaultBundle {
            entries: vec![VaultEntry {
                kind: VaultEntryKind::BluezFile,
                mode: 0o600,
                rel_path: bad_path.to_string(),
                data: b"x".to_vec(),
            }],
        };
        assert!(
            matches!(bad.encode(), Err(VaultHandoffError::InvalidEntry(_))),
            "bad path {bad_path:?} MUST be rejected"
        );
    }
    let bad_psk = VaultBundle {
        entries: vec![VaultEntry {
            kind: VaultEntryKind::WiFiPsk,
            mode: 0o600,
            rel_path: String::new(),
            data: b"short".to_vec(),
        }],
    };
    assert!(matches!(
        bad_psk.encode(),
        Err(VaultHandoffError::InvalidEntry(_))
    ));
    let bad_mac = VaultBundle {
        entries: vec![VaultEntry {
            kind: VaultEntryKind::LastBtMac,
            mode: 0o644,
            rel_path: String::new(),
            data: b"not-a-mac".to_vec(),
        }],
    };
    assert!(matches!(
        bad_mac.encode(),
        Err(VaultHandoffError::InvalidEntry(_))
    ));
}

#[test]
fn vault_glv1_roundtrip_crc_tamper_overflow_and_path_traversal() {
    use mzd_carrier::{MAX_VAULT_HANDOFF_BYTES, VaultBundle, VaultEntry, VaultEntryKind};

    let bundle = VaultBundle {
        entries: vec![
            VaultEntry {
                kind: VaultEntryKind::WiFiPsk,
                mode: 0o600,
                rel_path: String::new(),
                data: b"MazdaCarPlayPSK2026!".to_vec(),
            },
            VaultEntry {
                kind: VaultEntryKind::Timezone,
                mode: 0o644,
                rel_path: String::new(),
                data: b"CST6CDT,M3.2.0,M11.1.0".to_vec(),
            },
            VaultEntry {
                kind: VaultEntryKind::LastBtMac,
                mode: 0o644,
                rel_path: String::new(),
                data: b"AA:BB:CC:DD:EE:FF".to_vec(),
            },
            VaultEntry {
                kind: VaultEntryKind::BluezFile,
                mode: 0o600,
                rel_path: "11:22:33:44:55:66/AA:BB:CC:DD:EE:FF/info".to_string(),
                data: b"[LinkKey]\nKey=0123456789ABCDEF0123456789ABCDEF\n".to_vec(),
            },
            VaultEntry {
                kind: VaultEntryKind::CarPlayHomeKitFile,
                mode: 0o600,
                rel_path: "pairings/controller-1.bin".to_string(),
                data: vec![0x42; 64],
            },
        ],
    };

    let wire = bundle.encode().expect("valid bundle encodes within 8 KiB");
    assert!(wire.len() <= MAX_VAULT_HANDOFF_BYTES);

    // Padded 8 KiB RAM slot round-trips identically
    let mut slot = vec![0u8; MAX_VAULT_HANDOFF_BYTES];
    slot[..wire.len()].copy_from_slice(&wire);
    let decoded = VaultBundle::decode(&slot).expect("decode valid GLV1 slot");
    assert_eq!(decoded.entries.len(), 5);
    assert_eq!(decoded.entries[0].data, b"MazdaCarPlayPSK2026!");
    assert_eq!(
        decoded.entries[3].rel_path,
        "11:22:33:44:55:66/AA:BB:CC:DD:EE:FF/info"
    );

    assert_vault_glv1_tamper_overflow_and_traversal_rejections(&wire);
}

#[cfg(unix)]
fn populate_gl_data_with_corrupt_bluez_primary(
    data_dir: &std::path::Path,
    bz_bytes: &[u8],
    hk_bytes: &[u8],
) {
    use mzd_carrier::crc32_ieee;

    let vaults_dir = data_dir.join("vaults");
    fs::create_dir_all(&vaults_dir).unwrap();

    // 1. settings.glp with timezone
    let settings_json =
        r#"{"schema_version":1,"timezone":"CST6CDT,M3.2.0,M11.1.0","theme":"dark"}"#;
    fs::write(
        data_dir.join("settings.glp"),
        encode_glp1_frame(settings_json, 1, 2, 1765000000),
    )
    .unwrap();

    // 2. carplay_pairings.glp with wifi_wpa2_passphrase & bt_mac
    let pairings_json = r#"{"wifi_wpa2_passphrase":"GreenlightFastBoot2026!","devices":[{"bt_mac":"aa:bb:cc:dd:ee:ff"}]}"#;
    fs::write(
        data_dir.join("carplay_pairings.glp"),
        encode_glp1_frame(pairings_json, 1, 3, 1765000001),
    )
    .unwrap();

    // 3. vaults/bluez.vault CORRUPTED primary -> MUST recover seamlessly from bluez.vault.bak!
    let bz_json = format!(
        r#"{{"vault_name":"bluez","content_crc32":0,"total_raw_bytes":{},"files":[{{"rel_path":"11:22:33:44:55:66/AA:BB:CC:DD:EE:FF/info","mode":384,"size_bytes":{},"crc32":{},"data_b64":"{}"}}]}}"#,
        bz_bytes.len(),
        bz_bytes.len(),
        crc32_ieee(bz_bytes),
        b64_encode_test(bz_bytes)
    );
    fs::write(
        vaults_dir.join("bluez.vault"),
        b"CORRUPT-PRIMARY-TORN-WRITE",
    )
    .unwrap();
    fs::write(
        vaults_dir.join("bluez.vault.bak"),
        encode_glp1_frame(&bz_json, 1, 4, 1765000002),
    )
    .unwrap();

    // 4. vaults/carplay-homekit.vault
    let hk_json = format!(
        r#"{{"vault_name":"carplay-homekit","content_crc32":0,"total_raw_bytes":{},"files":[{{"rel_path":"accessory.key","mode":384,"size_bytes":{},"crc32":{},"data_b64":"{}"}}]}}"#,
        hk_bytes.len(),
        hk_bytes.len(),
        crc32_ieee(hk_bytes),
        b64_encode_test(hk_bytes)
    );
    fs::write(
        vaults_dir.join("carplay-homekit.vault"),
        encode_glp1_frame(&hk_json, 1, 5, 1765000003),
    )
    .unwrap();
}

#[cfg(unix)]
fn assert_vault_unpack_scrub_and_empty_corrupt(
    bin: &str,
    work: &std::path::Path,
    backing: &std::path::Path,
    bz_bytes: &[u8],
    hk_bytes: &[u8],
) {
    use mzd_carrier::MAX_VAULT_HANDOFF_BYTES;
    use std::os::unix::fs::PermissionsExt;

    let run_dir = work.join("run-greenlight");
    let bluez_dir = work.join("var-lib-bluetooth");
    let carplay_dir = work.join("var-lib-carplay");
    let unpack_out = Command::new(bin)
        .args([
            "vault-unpack",
            "--dev",
            backing.to_str().unwrap(),
            "--phys",
            "0x0",
            "--scrub",
            "--run-dir",
            run_dir.to_str().unwrap(),
            "--bluez-dir",
            bluez_dir.to_str().unwrap(),
            "--carplay-dir",
            carplay_dir.to_str().unwrap(),
        ])
        .output()
        .expect("run vault-unpack");
    assert!(
        unpack_out.status.success(),
        "vault-unpack failed: stdout={} stderr={}",
        String::from_utf8_lossy(&unpack_out.stdout),
        String::from_utf8_lossy(&unpack_out.stderr)
    );
    let unpack_stdout = String::from_utf8_lossy(&unpack_out.stdout);
    assert!(unpack_stdout.contains("VAULT_UNPACKED: entries=5 wifi_psk=1 bluez_files=1 carplay_files=1 timezone=1 last_bt_mac=1 scrubbed=1"));

    assert_eq!(
        fs::read_to_string(run_dir.join("wifi-psk")).unwrap(),
        "GreenlightFastBoot2026!\n"
    );
    assert_eq!(
        fs::metadata(run_dir.join("wifi-psk"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o600
    );
    assert_eq!(
        fs::read_to_string(run_dir.join("timezone")).unwrap(),
        "CST6CDT,M3.2.0,M11.1.0\n"
    );
    assert_eq!(
        fs::read_to_string(run_dir.join("last-bt-mac")).unwrap(),
        "AA:BB:CC:DD:EE:FF\n"
    );
    assert_eq!(
        fs::read_to_string(carplay_dir.join("bt-last.txt")).unwrap(),
        "AA:BB:CC:DD:EE:FF\n"
    );
    assert!(run_dir.join("vault-unpacked").exists());
    let bz_restored = bluez_dir.join("11:22:33:44:55:66/AA:BB:CC:DD:EE:FF/info");
    assert_eq!(fs::read(&bz_restored).unwrap(), bz_bytes);
    assert_eq!(
        fs::metadata(&bz_restored).unwrap().permissions().mode() & 0o777,
        0o600
    );
    let hk_restored = carplay_dir.join("accessory.key");
    assert_eq!(fs::read(&hk_restored).unwrap(), hk_bytes);
    assert_eq!(
        fs::metadata(&hk_restored).unwrap().permissions().mode() & 0o777,
        0o600
    );
    assert!(
        fs::read(backing).unwrap().iter().all(|&b| b == 0),
        "vault RAM slot MUST be zero-scrubbed after --scrub!"
    );

    // 8. Re-running vault-unpack on now-empty slot MUST print VAULT_EMPTY and exit 0!
    let empty_out = Command::new(bin)
        .args([
            "vault-unpack",
            "--dev",
            backing.to_str().unwrap(),
            "--phys",
            "0",
            "--scrub",
            "--run-dir",
            work.join("run-empty").to_str().unwrap(),
        ])
        .output()
        .expect("run vault-unpack on empty slot");
    assert!(empty_out.status.success());
    assert!(String::from_utf8_lossy(&empty_out.stdout).contains("VAULT_EMPTY:"));

    // 9. Corrupt slot -> VAULT_EMPTY + exit 0 + slot scrubbed to zeros!
    let mut corrupt = vec![0xdeu8; MAX_VAULT_HANDOFF_BYTES];
    corrupt[0..4].copy_from_slice(b"GLV1");
    fs::write(backing, &corrupt).unwrap();
    let corrupt_out = Command::new(bin)
        .args([
            "vault-unpack",
            "--dev",
            backing.to_str().unwrap(),
            "--phys",
            "0",
            "--scrub",
            "--run-dir",
            work.join("run-corrupt").to_str().unwrap(),
        ])
        .output()
        .expect("run vault-unpack on corrupt slot");
    assert!(corrupt_out.status.success());
    assert!(String::from_utf8_lossy(&corrupt_out.stdout).contains("VAULT_EMPTY:"));
    assert!(fs::read(backing).unwrap().iter().all(|&b| b == 0));
}

#[cfg(unix)]
#[test]
fn vault_collect_from_gl_data_glp1_with_bak_fallback_and_cli_pack_unpack_scrub_e2e() {
    use mzd_carrier::{MAX_VAULT_HANDOFF_BYTES, write_vault_handoff_mem};
    use std::os::unix::fs::PermissionsExt;

    let work = TempDir::new("vault-cli-e2e");
    let data_dir = work.path().join("gl-data/greenlight-data");
    let bz_bytes = b"[General]\nName=iPhone 17\n[LinkKey]\nKey=AABBCCDDEEFF00112233445566778899\n";
    let hk_bytes = b"homekit-ltpk-ed25519-secret-material";
    populate_gl_data_with_corrupt_bluez_primary(&data_dir, bz_bytes, hk_bytes);

    // 5. Run real CLI `mzd-carrier vault-pack --data-dir ... --out ...`
    let bin = env!("CARGO_BIN_EXE_mzd-carrier");
    let vault_out = work.path().join("cmuboot/mzd-vault.bin");
    fs::create_dir_all(vault_out.parent().unwrap()).unwrap();
    let pack_out = Command::new(bin)
        .args([
            "vault-pack",
            "--data-dir",
            work.path().join("gl-data").to_str().unwrap(),
            "--out",
            vault_out.to_str().unwrap(),
        ])
        .output()
        .expect("run vault-pack");
    assert!(
        pack_out.status.success(),
        "vault-pack failed: stdout={} stderr={}",
        String::from_utf8_lossy(&pack_out.stdout),
        String::from_utf8_lossy(&pack_out.stderr)
    );
    let pack_stdout = String::from_utf8_lossy(&pack_out.stdout);
    assert!(pack_stdout.contains("VAULT_PACK_OK:"));
    assert!(pack_stdout.contains("entries=5"));
    let blob = fs::read(&vault_out).unwrap();
    assert!(blob.len() <= MAX_VAULT_HANDOFF_BYTES);
    assert_eq!(
        fs::metadata(&vault_out).unwrap().permissions().mode() & 0o777,
        0o600
    );

    // 6. Stage blob into 8 KiB backing file (simulating physical DDR3 0x37ff2000)
    let backing = work.path().join("ddr3-vault.bin");
    fs::write(&backing, vec![0u8; MAX_VAULT_HANDOFF_BYTES]).unwrap();
    write_vault_handoff_mem(&backing, 0, Some(&blob)).unwrap();

    // 7-9. Unpack, verify permissions/files/scrub, then empty & corrupt re-runs.
    assert_vault_unpack_scrub_and_empty_corrupt(bin, work.path(), &backing, bz_bytes, hk_bytes);
}

#[cfg(unix)]
#[test]
fn vault_handoff_mem_rejects_unaligned_symlink_and_oversized_inputs() {
    use mzd_carrier::{MAX_VAULT_HANDOFF_BYTES, read_vault_handoff_mem, write_vault_handoff_mem};
    use std::os::unix::fs::symlink;

    let d = TempDir::new("vault-mem-safety");
    let backing = d.path().join("mem.bin");
    fs::write(&backing, vec![0u8; MAX_VAULT_HANDOFF_BYTES]).unwrap();

    // Unaligned offset rejected
    assert!(write_vault_handoff_mem(&backing, 128, None).is_err());
    assert!(read_vault_handoff_mem(Some(&backing), 128, false).is_err());

    // Oversized blob rejected
    let too_big = vec![0u8; MAX_VAULT_HANDOFF_BYTES + 1];
    assert!(write_vault_handoff_mem(&backing, 0, Some(&too_big)).is_err());

    // Symlink target rejected (O_NOFOLLOW)
    let link = d.path().join("mem-link");
    symlink(&backing, &link).unwrap();
    assert!(write_vault_handoff_mem(&link, 0, None).is_err());
    assert!(read_vault_handoff_mem(Some(&link), 0, false).is_err());
}

#[test]
fn vault_collect_selects_highest_last_seen_bt_mac_and_honors_last_paired_file() {
    use mzd_carrier::{VaultEntryKind, VaultPackSources, collect_vault_bundle};

    let work = TempDir::new("vault-multi-phone-mac");
    let base = work.path().join("greenlight-data");
    fs::create_dir_all(&base).unwrap();

    // Multi-phone carplay_pairings.glp: second phone has higher last_seen_epoch_s -> MUST win!
    let pairings_json = r#"{
  "wifi_wpa2_passphrase": "GreenlightMultiPhone26!",
  "controllers": [
    {"controller_id": "old", "bt_mac": "11:11:11:11:11:11", "last_seen_epoch_s": 1700000100},
    {"controller_id": "newest", "bt_mac": "de:ad:be:ef:00:02", "last_seen_epoch_s": 1765009999},
    {"controller_id": "mid", "bt_mac": "22:22:22:22:22:22", "last_seen_epoch_s": 1750000500}
  ]
}"#;
    fs::write(
        base.join("carplay_pairings.glp"),
        encode_glp1_frame(pairings_json, 1, 1, 1765010000),
    )
    .unwrap();

    let bundle1 = collect_vault_bundle(&VaultPackSources {
        data_dir: Some(work.path().to_path_buf()),
        ..VaultPackSources::default()
    })
    .expect("collect multi-phone bundle");
    let mac1 = bundle1
        .entries
        .iter()
        .find(|e| e.kind == VaultEntryKind::LastBtMac)
        .expect("LastBtMac present");
    assert_eq!(
        mac1.data, b"DE:AD:BE:EF:00:02",
        "must pick controller with highest last_seen_epoch_s"
    );

    // Explicit plain-text `last_paired_iphone_mac` takes priority 1 (matches lib-runtime.sh:256-270)!
    fs::write(base.join("last_paired_iphone_mac"), "aa:11:bb:22:cc:33\n").unwrap();
    let bundle2 = collect_vault_bundle(&VaultPackSources {
        data_dir: Some(work.path().to_path_buf()),
        ..VaultPackSources::default()
    })
    .expect("collect bundle with explicit last_paired_iphone_mac");
    let mac2 = bundle2
        .entries
        .iter()
        .find(|e| e.kind == VaultEntryKind::LastBtMac)
        .expect("LastBtMac present");
    assert_eq!(mac2.data, b"AA:11:BB:22:CC:33");
}

#[cfg(unix)]
fn populate_paired_gl_data_tree(good_data: &std::path::Path) {
    use mzd_carrier::crc32_ieee;

    fs::create_dir_all(good_data.join("vaults")).unwrap();
    fs::write(
        good_data.join("settings.glp"),
        encode_glp1_frame(r#"{"timezone":"America/Chicago"}"#, 1, 1, 1765000000),
    )
    .unwrap();
    fs::write(
        good_data.join("carplay_pairings.glp"),
        encode_glp1_frame(
            r#"{"wifi_wpa2_passphrase":"MazdaPopulatedVault2026!","controllers":[{"bt_mac":"AA:BB:CC:DD:EE:FF","last_seen_epoch_s":1765000100}]}"#,
            1,
            1,
            1765000001,
        ),
    )
    .unwrap();
    let bz = b"[LinkKey]\nKey=00112233445566778899AABBCCDDEEFF\n";
    let bz_json = format!(
        r#"{{"vault_name":"bluez","content_crc32":0,"total_raw_bytes":{},"files":[{{"rel_path":"11:22:33:44:55:66/AA:BB:CC:DD:EE:FF/info","mode":384,"size_bytes":{},"crc32":{},"data_b64":"{}"}}]}}"#,
        bz.len(),
        bz.len(),
        crc32_ieee(bz),
        b64_encode_test(bz)
    );
    fs::write(
        good_data.join("vaults/bluez.vault"),
        encode_glp1_frame(&bz_json, 1, 1, 1765000002),
    )
    .unwrap();
}

#[cfg(unix)]
fn assert_vault_pack_clobber_and_library_guards(
    bin: &str,
    work: &std::path::Path,
    out_file: &std::path::Path,
    empty_data: &std::path::Path,
    populated_bytes: &[u8],
) {
    use mzd_carrier::{
        VaultBundle, VaultEntry, VaultEntryKind, VaultHandoffError, VaultPackWriteOutcome,
        write_vault_cache_guarded,
    };
    use std::os::unix::fs::symlink;

    // 4. Empty --data-dir against existing populated vault MUST refuse and keep populated bytes!
    let clobber_empty = Command::new(bin)
        .args([
            "vault-pack",
            "--data-dir",
            empty_data.to_str().unwrap(),
            "--out",
            out_file.to_str().unwrap(),
        ])
        .output()
        .expect("run empty clobber attempt");
    assert_eq!(clobber_empty.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&clobber_empty.stderr).contains("VAULT_PACK_REFUSED:"));
    assert_eq!(
        fs::read(out_file).unwrap(),
        populated_bytes,
        "existing populated vault MUST remain bit-for-bit intact on refused empty clobber!"
    );

    // 5. Simulated Trial-2 USB hijack (44 B timezone/PSK-only dir with 0 BlueZ & 0 CarPlay files)
    let hijack_data = work.join("usb-hijack/greenlight-data");
    fs::create_dir_all(&hijack_data).unwrap();
    fs::write(hijack_data.join("timezone"), "America/Chicago\n").unwrap();
    let clobber_44b = Command::new(bin)
        .args([
            "vault-pack",
            "--data-dir",
            work.join("usb-hijack").to_str().unwrap(),
            "--out",
            out_file.to_str().unwrap(),
        ])
        .output()
        .expect("run 44B clobber attempt");
    assert_eq!(clobber_44b.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&clobber_44b.stderr).contains("VAULT_PACK_REFUSED:"));
    assert_eq!(
        fs::read(out_file).unwrap(),
        populated_bytes,
        "existing populated vault MUST remain bit-for-bit intact on 44B USB-hijack clobber!"
    );

    // 6. Explicit `--allow-empty` permits intentional reset/overwrite
    let override_res = Command::new(bin)
        .args([
            "vault-pack",
            "--data-dir",
            work.join("usb-hijack").to_str().unwrap(),
            "--out",
            out_file.to_str().unwrap(),
            "--allow-empty",
        ])
        .output()
        .expect("run --allow-empty override");
    assert!(override_res.status.success());
    assert!(String::from_utf8_lossy(&override_res.stdout).contains("VAULT_PACK_OK:"));
    assert_ne!(fs::read(out_file).unwrap(), populated_bytes);

    // 7. Library-level guard checks: symlink rejected, PSK-only downgraded to TZ-only rejected
    let psk_vault = work.join("psk-only.bin");
    let b_psk = VaultBundle {
        entries: vec![VaultEntry {
            kind: VaultEntryKind::WiFiPsk,
            mode: 0o600,
            rel_path: String::new(),
            data: b"OnlyWifiPsk2026!".to_vec(),
        }],
    };
    assert!(matches!(
        write_vault_cache_guarded(&psk_vault, &b_psk, false),
        Ok(VaultPackWriteOutcome::Written { .. })
    ));
    let b_tz_only = VaultBundle {
        entries: vec![VaultEntry {
            kind: VaultEntryKind::Timezone,
            mode: 0o644,
            rel_path: String::new(),
            data: b"UTC0".to_vec(),
        }],
    };
    assert!(matches!(
        write_vault_cache_guarded(&psk_vault, &b_tz_only, false),
        Err(VaultHandoffError::RefusedClobber(_))
    ));
    let sym = work.join("vault-symlink.bin");
    symlink(&psk_vault, &sym).unwrap();
    assert!(matches!(
        write_vault_cache_guarded(&sym, &b_psk, true),
        Err(VaultHandoffError::Io(_))
    ));
}

#[cfg(unix)]
#[test]
fn p0_2_vault_pack_refuses_empty_and_populated_clobber_with_zero_wear_skip() {
    let work = TempDir::new("vault-pack-p0-2-guard");
    let bin = env!("CARGO_BIN_EXE_mzd-carrier");
    let out_file = work.path().join("mzd-vault.bin");
    let empty_data = work.path().join("empty-data");
    fs::create_dir_all(&empty_data).unwrap();

    // 1. Empty --data-dir on non-existent --out MUST refuse (exit 2) and NOT create the file!
    let empty_res = Command::new(bin)
        .args([
            "vault-pack",
            "--data-dir",
            empty_data.to_str().unwrap(),
            "--out",
            out_file.to_str().unwrap(),
        ])
        .output()
        .expect("run vault-pack on empty dir");
    assert_eq!(
        empty_res.status.code(),
        Some(2),
        "empty vault-pack must exit 2, got {:?} stderr={}",
        empty_res.status.code(),
        String::from_utf8_lossy(&empty_res.stderr)
    );
    assert!(String::from_utf8_lossy(&empty_res.stderr).contains("VAULT_PACK_REFUSED:"));
    assert!(
        !out_file.exists(),
        "refused empty vault-pack must never create --out"
    );

    // 2. Populate a realistic paired GL_DATA tree and pack it cleanly
    populate_paired_gl_data_tree(&work.path().join("good-data/greenlight-data"));

    let ok_res = Command::new(bin)
        .args([
            "vault-pack",
            "--data-dir",
            work.path().join("good-data").to_str().unwrap(),
            "--out",
            out_file.to_str().unwrap(),
        ])
        .output()
        .expect("run populated vault-pack");
    assert!(ok_res.status.success());
    assert!(String::from_utf8_lossy(&ok_res.stdout).contains("VAULT_PACK_OK:"));
    let populated_bytes = fs::read(&out_file).unwrap();
    assert!(populated_bytes.len() > 100);

    // 3. Re-running vault-pack with identical data hits zero-wear VAULT_PACK_UNCHANGED!
    let same_res = Command::new(bin)
        .args([
            "vault-pack",
            "--data-dir",
            work.path().join("good-data").to_str().unwrap(),
            "--out",
            out_file.to_str().unwrap(),
        ])
        .output()
        .expect("run unchanged vault-pack");
    assert!(same_res.status.success());
    assert!(String::from_utf8_lossy(&same_res.stdout).contains("VAULT_PACK_UNCHANGED:"));
    assert_eq!(fs::read(&out_file).unwrap(), populated_bytes);

    assert_vault_pack_clobber_and_library_guards(
        bin,
        work.path(),
        &out_file,
        &empty_data,
        &populated_bytes,
    );
}

#[cfg(target_os = "linux")]
#[test]
fn linux_platform_stage_vault_and_clear_scrubs_backing_mem_cleanly() {
    use mzd_carrier::{
        ChainloadPlatform, DEFAULT_VAULT_CACHE_FILENAME, MAX_VAULT_HANDOFF_BYTES, PlatformConfig,
        VaultBundle, VaultEntry, VaultEntryKind, platform::LinuxPlatform, read_vault_handoff_mem,
    };

    let d = TempDir::new("linux-plat-vault");
    let backing = d.path().join("ddr3-vault.bin");
    fs::write(&backing, vec![0u8; MAX_VAULT_HANDOFF_BYTES]).unwrap();

    let bundle = VaultBundle {
        entries: vec![VaultEntry {
            kind: VaultEntryKind::WiFiPsk,
            mode: 0o600,
            rel_path: String::new(),
            data: b"LinuxPlatformVaultTest2026".to_vec(),
        }],
    };
    let wire = bundle.encode().unwrap();
    fs::write(d.path().join(DEFAULT_VAULT_CACHE_FILENAME), &wire).unwrap();

    let mut plat = LinuxPlatform::new(PlatformConfig {
        dev_mem_path: backing.clone(),
        vault_phys_offset: 0,
        ..PlatformConfig::default()
    });

    let staged_len = plat.stage_vault_for_boot(d.path()).expect("stage vault");
    assert_eq!(staged_len, wire.len());
    let raw = read_vault_handoff_mem(Some(&backing), 0, false).unwrap();
    let decoded = VaultBundle::decode(&raw).expect("decode staged vault");
    assert_eq!(decoded.entries.len(), 1);
    assert_eq!(decoded.entries[0].data, b"LinuxPlatformVaultTest2026");

    plat.clear_staged_vault().expect("scrub vault");
    assert!(fs::read(&backing).unwrap().iter().all(|&b| b == 0));
}

#[test]
fn vault_stage_prefers_mzd_vault_and_falls_back_to_legacy() {
    use mzd_carrier::platform::ChainloadPlatform;
    use mzd_carrier::{
        DEFAULT_VAULT_CACHE_FILENAME, LEGACY_VAULT_CACHE_FILENAME, MockPlatform, VaultBundle,
        VaultEntry, VaultEntryKind,
    };

    assert_eq!(DEFAULT_VAULT_CACHE_FILENAME, "mzd-vault.bin");
    assert_eq!(LEGACY_VAULT_CACHE_FILENAME, "greenlight-vault.bin");

    let work = TempDir::new("vault-legacy-fallback");
    let legacy_bundle = VaultBundle {
        entries: vec![VaultEntry {
            kind: VaultEntryKind::Timezone,
            mode: 0o644,
            rel_path: String::new(),
            data: b"UTC0".to_vec(),
        }],
    };
    let legacy_bytes = legacy_bundle.encode().unwrap();
    fs::write(work.path().join(LEGACY_VAULT_CACHE_FILENAME), &legacy_bytes).unwrap();

    // 1. Only legacy greenlight-vault.bin exists -> staged read-only as migration fallback.
    let mut plat = MockPlatform::default();
    let n = plat.stage_vault_for_boot(work.path()).unwrap();
    assert_eq!(n, legacy_bytes.len());
    assert_eq!(
        plat.mock_vault_blob.as_deref(),
        Some(legacy_bytes.as_slice())
    );

    // 2. When mzd-vault.bin exists alongside legacy file -> mzd-vault.bin takes priority.
    let primary_bundle = VaultBundle {
        entries: vec![VaultEntry {
            kind: VaultEntryKind::Timezone,
            mode: 0o644,
            rel_path: String::new(),
            data: b"CST6CDT".to_vec(),
        }],
    };
    let primary_bytes = primary_bundle.encode().unwrap();
    fs::write(
        work.path().join(DEFAULT_VAULT_CACHE_FILENAME),
        &primary_bytes,
    )
    .unwrap();
    let mut plat2 = MockPlatform::default();
    let n2 = plat2.stage_vault_for_boot(work.path()).unwrap();
    assert_eq!(n2, primary_bytes.len());
    assert_eq!(
        plat2.mock_vault_blob.as_deref(),
        Some(primary_bytes.as_slice())
    );
}

#[test]
fn vault_glp1_rejects_u32_overflow_crc32_without_truncation() {
    use mzd_carrier::{VaultHandoffError, VaultPackSources, collect_vault_bundle, crc32_ieee};

    let work = TempDir::new("vault-crc32-overflow");
    let vaults_dir = work.path().join("greenlight-data/vaults");
    fs::create_dir_all(&vaults_dir).unwrap();

    let payload = b"[LinkKey]\nKey=00112233445566778899AABBCCDDEEFF\n";
    let truncated_match_crc: u64 = (1u64 << 32) | u64::from(crc32_ieee(payload));
    let bad_json = format!(
        r#"{{"vault_name":"bluez","content_crc32":0,"total_raw_bytes":{},"files":[{{"rel_path":"11:22:33:44:55:66/AA:BB:CC:DD:EE:FF/info","mode":384,"size_bytes":{},"crc32":{},"data_b64":"{}"}}]}}"#,
        payload.len(),
        payload.len(),
        truncated_match_crc,
        b64_encode_test(payload)
    );
    fs::write(
        vaults_dir.join("bluez.vault"),
        encode_glp1_frame(&bad_json, 1, 1, 1765000010),
    )
    .unwrap();

    let err = collect_vault_bundle(&VaultPackSources {
        data_dir: Some(work.path().to_path_buf()),
        ..VaultPackSources::default()
    })
    .expect_err("crc32 > u32::MAX must fail closed rather than silently truncate");
    assert!(matches!(err, VaultHandoffError::InvalidEntry(_)), "{err:?}");
}
