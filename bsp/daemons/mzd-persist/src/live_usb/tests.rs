// SPDX-License-Identifier: GPL-3.0-or-later
//! Unit tests for on-demand FAT32 Live-USB persistence, GLV1 handoff cache, and shader cache.

use super::glv1::{GLV1_KIND_WIFI_PSK, Glv1Entry, decode_glv1_bytes, encode_glv1_entries};
use super::*;
use crate::integrity::IntegrityError;
use crate::schema::{PairedController, validate_wpa2_passphrase};
use crate::shader_archive::{DEFAULT_MESA_BUILD_ID, ShaderCacheOutcome};
use crate::storage::{MockStoragePlatform, StorageOp, SysBlockInfo};
use std::fs;
use std::sync::atomic::{AtomicU64, Ordering};

static LIVE_USB_TEST_SEQ: AtomicU64 = AtomicU64::new(1);

struct TestDir(PathBuf);
impl TestDir {
    fn new(label: &str) -> Self {
        let n = LIVE_USB_TEST_SEQ.fetch_add(1, Ordering::Relaxed);
        let p = std::env::temp_dir().join(format!(
            "gl-liveusb-test-{label}-{}-{n}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&p);
        fs::create_dir_all(&p).unwrap();
        Self(p)
    }
    fn path(&self) -> &Path {
        &self.0
    }
}
impl Drop for TestDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn seed_live_usb_root(root: &Path) {
    fs::write(root.join("greenlight.mzd"), b"PK\x03\x04mock-mzd-bundle").unwrap();
    // Seed an unrelated user media file to prove we never touch it.
    fs::write(root.join("USER_MUSIC.MP3"), b"ID3-keep-me-untouched").unwrap();
}

fn usb_sys_block() -> SysBlockInfo {
    SysBlockInfo {
        removable: Some(true),
        sysfs_target: Some(
            "/sys/devices/soc0/soc/2100000.bus/2184200.usb/ci_hdrc.1/usb1/1-1/1-1:1.0/host0/target0:0:0/0:0:0:0/block/sda".to_string(),
        ),
        device_type: None,
    }
}

fn mock_usb_platform(dev: &str) -> MockStoragePlatform {
    let mut p = MockStoragePlatform::default();
    p.existing_devices.push(PathBuf::from(dev));
    p.sys_blocks.insert("sda".to_string(), usb_sys_block());
    p
}

fn seed_paired_drive_one(tmp: &TestDir, usb: &Path, store: &LiveUsbStore) -> String {
    let bz_rt1 = tmp.path().join("bluez-boot1");
    let cp_rt1 = tmp.path().join("carplay-boot1");
    fs::create_dir_all(bz_rt1.join("AA:BB:CC:DD:EE:01/11:22:33:44:55:66")).unwrap();
    fs::write(
        bz_rt1.join("AA:BB:CC:DD:EE:01/11:22:33:44:55:66/info"),
        b"[LinkKey]\nKey=0123456789ABCDEF0123456789ABCDEF\n",
    )
    .unwrap();
    fs::create_dir_all(&cp_rt1).unwrap();
    fs::write(cp_rt1.join("homekit.bin"), b"HAP-LTPK-SECRET-BYTES").unwrap();

    let mut plat = MockStoragePlatform::default();
    let mut settings = UserSettings::default();
    settings.display.timezone = "America/Chicago".to_string();
    settings.audio.media_volume = 37;
    let mut pairings = CarPlayPairingRegistry::default();
    pairings
        .upsert_controller(PairedController {
            controller_id: "iphone-17-pro".to_string(),
            ltpk_hex: "aa".repeat(32),
            device_name: Some("Test Phone".to_string()),
            bt_mac: Some("11:22:33:44:55:66".to_string()),
            is_admin: true,
            paired_epoch_s: 1_765_000_000,
            last_seen_epoch_s: 1_765_000_500,
        })
        .unwrap();

    let burst = store
        .commit_burst_rw(
            &mut plat,
            &LiveUsbBurstRequest {
                settings: Some((settings, 0)),
                pairings: Some((pairings, 0)),
                ensure_wifi_psk: true,
                vaults_to_clear: Vec::new(),
                vaults_to_sync: vec![
                    VaultBinding::bluez(&bz_rt1),
                    VaultBinding::carplay_homekit(&cp_rt1),
                ],
                shader_cache: None,
                allow_vault_shrink: false,
                lock_timeout: DEFAULT_USB_LOCK_TIMEOUT,
            },
        )
        .unwrap();
    let psk = burst.wifi_psk.clone().unwrap();
    assert!(burst.wifi_psk_generated);
    assert!(matches!(
        burst.vault_cache,
        LiveUsbVaultCacheOutcome::Written { entries: 5, .. }
    ));

    let glv1_raw = fs::read(usb.join(LIVE_USB_VAULT_CACHE_FILENAME)).unwrap();
    let dec = decode_glv1_bytes(&glv1_raw).unwrap();
    assert_eq!(dec.pairing_file_counts(), (1, 1));
    assert!(dec.has_wifi_psk());
    psk
}

#[test]
fn rejects_all_forbidden_internal_flash_devices() {
    let tmp = TestDir::new("forbidden");
    let mnt = tmp.path().join("mnt");
    let lock = tmp.path().join("usb.lock");

    for bad in [
        "/dev/mmcblk0",
        "/dev/mmcblk0p1",
        "/dev/mmcblk0boot0",
        "/dev/mmcblk0boot1",
        "/dev/mmcblk0rpmb",
        "/dev/mtd0",
        "/dev/mtdblock2",
        "/dev/ubi0_0",
        "/dev/ffx00",
        "/dev/nvme0n1p1",
        "/dev/loop0",
        "/dev/sda1/../mmcblk0boot1",
        "sda1",
    ] {
        let err =
            LiveUsbStore::open(bad, &mnt, &lock, LiveUsbPolicy::HardwareLiveUsbOnly).unwrap_err();
        assert!(
            matches!(err, LiveUsbError::ForbiddenDevice(_)),
            "expected ForbiddenDevice for {bad}, got {err:?}"
        );
    }

    fs::create_dir_all(&mnt).unwrap();
    seed_live_usb_root(&mnt);
    let store =
        LiveUsbStore::open("/dev/sda1", &mnt, &lock, LiveUsbPolicy::HardwareLiveUsbOnly).unwrap();

    let mut internal_ctrl_plat = MockStoragePlatform::default();
    internal_ctrl_plat
        .existing_devices
        .push(PathBuf::from("/dev/sda1"));
    internal_ctrl_plat.sys_blocks.insert(
        "sda".to_string(),
        SysBlockInfo {
            removable: Some(true),
            sysfs_target: Some("/sys/devices/soc0/soc/2100000.bus/2198000.mmc/block/sda".into()),
            device_type: None,
        },
    );
    let err = store.load_state_ro(&mut internal_ctrl_plat).unwrap_err();
    assert!(matches!(err, LiveUsbError::ForbiddenDevice(_)));
    assert!(
        internal_ctrl_plat.ops.is_empty(),
        "forbidden device must never be mounted"
    );

    let mut non_removable_plat = MockStoragePlatform::default();
    non_removable_plat
        .existing_devices
        .push(PathBuf::from("/dev/sda1"));
    non_removable_plat.sys_blocks.insert(
        "sda".to_string(),
        SysBlockInfo {
            removable: Some(false),
            sysfs_target: Some("/sys/devices/pci0000:00/ata1/block/sda".into()),
            device_type: None,
        },
    );
    let err = store.load_state_ro(&mut non_removable_plat).unwrap_err();
    assert!(matches!(err, LiveUsbError::ForbiddenDevice(_)));
    assert!(non_removable_plat.ops.is_empty());
}

#[test]
fn rejects_usb_missing_boot_markers_and_unmounts_cleanly() {
    let tmp = TestDir::new("missing-markers");
    let mnt = tmp.path().join("mnt");
    let lock = tmp.path().join("usb.lock");
    fs::create_dir_all(&mnt).unwrap();
    fs::write(mnt.join("song.mp3"), b"music").unwrap();

    let store =
        LiveUsbStore::open("/dev/sda1", &mnt, &lock, LiveUsbPolicy::HardwareLiveUsbOnly).unwrap();
    let mut plat = mock_usb_platform("/dev/sda1");
    let err = store.load_state_ro(&mut plat).unwrap_err();
    assert!(matches!(err, LiveUsbError::MissingBootMarkers(_)));
    assert_eq!(
        plat.ops,
        vec![
            StorageOp::MountRemovableRo {
                dev: PathBuf::from("/dev/sda1"),
                mount_point: mnt.clone(),
                fstype: "vfat".to_string(),
            },
            StorageOp::Umount(mnt.clone()),
        ]
    );
    assert!(!mnt.join("greenlight-data").exists());
    assert!(!mnt.join(LIVE_USB_VAULT_CACHE_FILENAME).exists());
}

#[test]
fn mock_hardware_mount_burst_mounts_syncs_remounts_ro_and_unmounts_every_time() {
    let tmp = TestDir::new("hw-burst");
    let mnt = tmp.path().join("mnt");
    let lock = tmp.path().join("usb.lock");
    fs::create_dir_all(&mnt).unwrap();
    seed_live_usb_root(&mnt);

    let store =
        LiveUsbStore::open("/dev/sda1", &mnt, &lock, LiveUsbPolicy::HardwareLiveUsbOnly).unwrap();
    let mut plat = mock_usb_platform("/dev/sda1");

    let (psk, generated) = store.ensure_wifi_psk(&mut plat).unwrap();
    assert!(generated);
    assert!(validate_wpa2_passphrase(&psk).is_ok());
    assert!(mnt.join("greenlight-data/wifi_psk").is_file());
    assert!(mnt.join("greenlight-data/carplay_pairings.glp").is_file());
    assert!(mnt.join(LIVE_USB_VAULT_CACHE_FILENAME).is_file());

    assert_eq!(
        plat.ops,
        vec![
            StorageOp::MountRemovableRo {
                dev: PathBuf::from("/dev/sda1"),
                mount_point: mnt.clone(),
                fstype: "vfat".to_string(),
            },
            StorageOp::Umount(mnt.clone()),
            StorageOp::MountRemovable {
                dev: PathBuf::from("/dev/sda1"),
                mount_point: mnt.clone(),
                fstype: "vfat".to_string(),
            },
            StorageOp::SyncFilesystem(mnt.clone()),
            StorageOp::RemountReadOnly(mnt.clone()),
            StorageOp::Umount(mnt.clone()),
        ]
    );

    plat.ops.clear();
    let (psk2, generated2) = store.ensure_wifi_psk(&mut plat).unwrap();
    assert!(!generated2);
    assert_eq!(psk2, psk);
    assert_eq!(
        plat.ops,
        vec![
            StorageOp::MountRemovableRo {
                dev: PathBuf::from("/dev/sda1"),
                mount_point: mnt.clone(),
                fstype: "vfat".to_string(),
            },
            StorageOp::Umount(mnt.clone()),
        ]
    );

    assert_eq!(
        fs::read(mnt.join("greenlight.mzd")).unwrap(),
        b"PK\x03\x04mock-mzd-bundle"
    );
    assert_eq!(
        fs::read(mnt.join("USER_MUSIC.MP3")).unwrap(),
        b"ID3-keep-me-untouched"
    );
}

#[test]
fn pair_reboot_restore_and_accidental_empty_sync_does_not_clobber() {
    let tmp = TestDir::new("lifecycle-restore");
    let usb = tmp.path().join("usb");
    let lock = tmp.path().join("usb.lock");
    fs::create_dir_all(&usb).unwrap();
    seed_live_usb_root(&usb);

    let store = LiveUsbStore::open(&usb, &usb, &lock, LiveUsbPolicy::ExplicitRootDir).unwrap();
    let psk = seed_paired_drive_one(&tmp, &usb, &store);
    let mut plat = MockStoragePlatform::default();

    let bz_rt2 = tmp.path().join("bluez-boot2");
    let cp_rt2 = tmp.path().join("carplay-boot2");
    let psk_out2 = tmp.path().join("run2/wifi-psk");
    let tz_out2 = tmp.path().join("run2/timezone");
    let mac_out2 = tmp.path().join("run2/last-bt-mac");

    let restored = store
        .restore_runtime_ro(
            &mut plat,
            &[
                VaultBinding::bluez(&bz_rt2),
                VaultBinding::carplay_homekit(&cp_rt2),
            ],
            Some(&psk_out2),
            Some(&tz_out2),
            Some(&mac_out2),
            None,
        )
        .unwrap();
    assert!(restored.wifi_psk_restored);
    assert_eq!(fs::read_to_string(&psk_out2).unwrap(), psk);
    assert_eq!(
        fs::read_to_string(&tz_out2).unwrap().trim(),
        "America/Chicago"
    );
    assert_eq!(
        fs::read_to_string(&mac_out2).unwrap().trim(),
        "11:22:33:44:55:66"
    );
    assert_eq!(
        fs::read(cp_rt2.join("homekit.bin")).unwrap(),
        b"HAP-LTPK-SECRET-BYTES"
    );
    assert!(
        bz_rt2
            .join("AA:BB:CC:DD:EE:01/11:22:33:44:55:66/info")
            .is_file()
    );

    let loaded = store.load_state_ro(&mut plat).unwrap();
    assert_eq!(loaded.settings.audio.media_volume, 37);
    assert_eq!(loaded.pairings.controllers.len(), 1);
    assert_eq!(loaded.wifi_psk.as_deref(), Some(psk.as_str()));

    let bz_empty = tmp.path().join("bluez-empty");
    let cp_empty = tmp.path().join("carplay-empty");
    fs::create_dir_all(&bz_empty).unwrap();
    fs::create_dir_all(&cp_empty).unwrap();
    let _ = store
        .commit_burst_rw(
            &mut plat,
            &LiveUsbBurstRequest {
                vaults_to_sync: vec![
                    VaultBinding::bluez(&bz_empty),
                    VaultBinding::carplay_homekit(&cp_empty),
                ],
                allow_vault_shrink: false,
                ..LiveUsbBurstRequest::default()
            },
        )
        .unwrap();
    let dec_after_accidental =
        decode_glv1_bytes(&fs::read(usb.join(LIVE_USB_VAULT_CACHE_FILENAME)).unwrap()).unwrap();
    assert_eq!(dec_after_accidental.pairing_file_counts(), (1, 1));
}

#[test]
fn explicit_forget_clears_vaults_shrinks_glv1_and_never_resurrects() {
    let tmp = TestDir::new("lifecycle-forget");
    let usb = tmp.path().join("usb");
    let lock = tmp.path().join("usb.lock");
    fs::create_dir_all(&usb).unwrap();
    seed_live_usb_root(&usb);

    let store = LiveUsbStore::open(&usb, &usb, &lock, LiveUsbPolicy::ExplicitRootDir).unwrap();
    let psk = seed_paired_drive_one(&tmp, &usb, &store);
    let mut plat = MockStoragePlatform::default();

    let bz_rt2 = tmp.path().join("bluez-boot2");
    let cp_rt2 = tmp.path().join("carplay-boot2");
    let _ = store
        .restore_runtime_ro(
            &mut plat,
            &[
                VaultBinding::bluez(&bz_rt2),
                VaultBinding::carplay_homekit(&cp_rt2),
            ],
            None,
            None,
            None,
            None,
        )
        .unwrap();

    let loaded = store.load_state_ro(&mut plat).unwrap();
    let mut cleared_pairings = loaded.pairings.clone();
    cleared_pairings.controllers.clear();
    let clear_out = store
        .commit_burst_rw(
            &mut plat,
            &LiveUsbBurstRequest {
                pairings: Some((cleared_pairings, loaded.pairings_gen)),
                vaults_to_clear: vec![VaultKind::Bluez, VaultKind::CarPlayHomeKit],
                vaults_to_sync: vec![
                    VaultBinding::bluez(&bz_rt2),
                    VaultBinding::carplay_homekit(&cp_rt2),
                ],
                allow_vault_shrink: true,
                ..LiveUsbBurstRequest::default()
            },
        )
        .unwrap();
    assert_eq!(clear_out.cleared_vaults.len(), 2);
    assert!(matches!(
        clear_out.vault_cache,
        LiveUsbVaultCacheOutcome::Written { entries: 2, .. }
    ));

    let dec_cleared =
        decode_glv1_bytes(&fs::read(usb.join(LIVE_USB_VAULT_CACHE_FILENAME)).unwrap()).unwrap();
    assert_eq!(dec_cleared.pairing_file_counts(), (0, 0));
    assert!(dec_cleared.has_wifi_psk());
    assert!(!usb.join("greenlight-data/last_paired_iphone_mac").exists());

    let bz_rt3 = tmp.path().join("bluez-boot3");
    let cp_rt3 = tmp.path().join("carplay-boot3");
    let psk_out3 = tmp.path().join("run3/wifi-psk");
    let mac_out3 = tmp.path().join("run3/last-bt-mac");
    let restored3 = store
        .restore_runtime_ro(
            &mut plat,
            &[
                VaultBinding::bluez(&bz_rt3),
                VaultBinding::carplay_homekit(&cp_rt3),
            ],
            Some(&psk_out3),
            None,
            Some(&mac_out3),
            None,
        )
        .unwrap();
    assert!(restored3.wifi_psk_restored);
    assert_eq!(fs::read_to_string(&psk_out3).unwrap(), psk);
    assert!(!mac_out3.exists());
    assert!(!cp_rt3.join("homekit.bin").exists());
    assert!(
        !bz_rt3
            .join("AA:BB:CC:DD:EE:01/11:22:33:44:55:66/info")
            .exists()
    );
}

#[test]
fn shared_flock_blocks_concurrent_holder_until_released() {
    let tmp = TestDir::new("flock");
    let lock_path = tmp.path().join("usb-fat32.lock");

    let guard = UsbFat32Lock::acquire(&lock_path, Duration::from_secs(1)).unwrap();
    let err = UsbFat32Lock::acquire(&lock_path, Duration::from_millis(60))
        .err()
        .expect("second lock must time out while first holder holds flock");
    assert!(matches!(err, LiveUsbError::LockTimeout { .. }));

    drop(guard);
    let _guard2 = UsbFat32Lock::acquire(&lock_path, Duration::from_millis(200)).unwrap();
}

#[test]
fn device_file_rejects_symlinks_and_internal_flash() {
    let tmp = TestDir::new("devfile");
    let good = tmp.path().join("live-usb-dev");
    fs::write(&good, b"/dev/sda1\n").unwrap();
    assert_eq!(
        read_live_usb_device_file(&good).unwrap(),
        Some(PathBuf::from("/dev/sda1"))
    );

    let bad = tmp.path().join("bad-dev");
    fs::write(&bad, b"/dev/mmcblk0p1\n").unwrap();
    assert!(matches!(
        read_live_usb_device_file(&bad).unwrap_err(),
        LiveUsbError::ForbiddenDevice(_)
    ));

    let link = tmp.path().join("link-dev");
    std::os::unix::fs::symlink(&good, &link).unwrap();
    assert!(matches!(
        read_live_usb_device_file(&link).unwrap_err(),
        LiveUsbError::Integrity(IntegrityError::SymlinkRejected { .. })
    ));
}

fn setup_shader_fixture(label: &str) -> (TestDir, PathBuf, PathBuf, LiveUsbStore) {
    let tmp = TestDir::new(label);
    let usb = tmp.path().join("usb");
    fs::create_dir_all(&usb).unwrap();
    fs::write(usb.join("greenlight.mzd"), b"PK\x03\x04mock-mzd").unwrap();

    let src = tmp.path().join("shaders-src");
    fs::create_dir_all(src.join("ab")).unwrap();
    fs::write(src.join("ab/0123456789abcdef"), b"GC2000-NIR-ISA-SHADER-01").unwrap();
    fs::write(src.join("index"), b"MESA-INDEX-BYTES").unwrap();

    let store = LiveUsbStore::open(
        &usb,
        tmp.path().join("mnt"),
        tmp.path().join("usb-fat32.lock"),
        LiveUsbPolicy::ExplicitRootDir,
    )
    .unwrap();
    (tmp, usb, src, store)
}

#[test]
fn live_usb_mesa_shader_cache_roundtrip_and_zero_wear_skip() {
    let (tmp, usb, src, store) = setup_shader_fixture("liveusb-shaders-rt");
    let mut plat = MockStoragePlatform::default();

    let empty_src = tmp.path().join("shaders-empty");
    fs::create_dir_all(&empty_src).unwrap();
    let out_empty = store
        .commit_burst_rw(
            &mut plat,
            &LiveUsbBurstRequest {
                shader_cache: Some((empty_src, DEFAULT_MESA_BUILD_ID.to_string())),
                ..LiveUsbBurstRequest::default()
            },
        )
        .unwrap();
    assert_eq!(out_empty.shader_cache, ShaderCacheOutcome::Empty);
    assert!(
        plat.ops.is_empty(),
        "empty shader cache must perform 0 mounts"
    );

    let out1 = store
        .commit_burst_rw(
            &mut plat,
            &LiveUsbBurstRequest {
                shader_cache: Some((src.clone(), DEFAULT_MESA_BUILD_ID.to_string())),
                ..LiveUsbBurstRequest::default()
            },
        )
        .unwrap();
    assert!(matches!(
        out1.shader_cache,
        ShaderCacheOutcome::Saved {
            seq: 1,
            file_count: 2,
            truncated_to_budget: false,
            ..
        }
    ));
    let glm1_path = usb
        .join("greenlight-data")
        .join(LIVE_USB_SHADER_CACHE_FILENAME);
    assert!(glm1_path.is_file());

    let mtime_before = fs::metadata(&glm1_path).unwrap().modified().unwrap();
    plat.ops.clear();
    let out2 = store
        .commit_burst_rw(
            &mut plat,
            &LiveUsbBurstRequest {
                shader_cache: Some((src, DEFAULT_MESA_BUILD_ID.to_string())),
                ..LiveUsbBurstRequest::default()
            },
        )
        .unwrap();
    assert!(matches!(
        out2.shader_cache,
        ShaderCacheOutcome::Unchanged { seq: 1, .. }
    ));
    assert_eq!(
        fs::metadata(&glm1_path).unwrap().modified().unwrap(),
        mtime_before
    );
    assert!(
        !plat.ops.iter().any(|op| matches!(
            op,
            StorageOp::MountRemovable { .. } | StorageOp::SyncFilesystem(_)
        )),
        "unchanged steady-state shader check must never mount FAT32 read-write"
    );

    let dst_ok = tmp.path().join("shaders-restored");
    let rep = store
        .restore_runtime_ro(
            &mut plat,
            &[],
            None,
            None,
            None,
            Some((&dst_ok, DEFAULT_MESA_BUILD_ID)),
        )
        .unwrap();
    assert!(matches!(
        rep.shader_cache,
        ShaderCacheOutcome::Restored {
            seq: 1,
            file_count: 2,
            ..
        }
    ));
    assert_eq!(
        fs::read(dst_ok.join("ab/0123456789abcdef")).unwrap(),
        b"GC2000-NIR-ISA-SHADER-01"
    );
    assert_eq!(fs::read(dst_ok.join("index")).unwrap(), b"MESA-INDEX-BYTES");
}

#[test]
fn live_usb_mesa_shader_cache_build_id_mismatch_and_corruption_healing() {
    let (tmp, usb, src, store) = setup_shader_fixture("liveusb-shaders-heal");
    let mut plat = MockStoragePlatform::default();

    let _ = store
        .commit_burst_rw(
            &mut plat,
            &LiveUsbBurstRequest {
                shader_cache: Some((src.clone(), DEFAULT_MESA_BUILD_ID.to_string())),
                ..LiveUsbBurstRequest::default()
            },
        )
        .unwrap();
    let glm1_path = usb
        .join("greenlight-data")
        .join(LIVE_USB_SHADER_CACHE_FILENAME);

    let dst_mismatch = tmp.path().join("shaders-mismatch");
    let rep_mis = store
        .restore_runtime_ro(
            &mut plat,
            &[],
            None,
            None,
            None,
            Some((&dst_mismatch, "mesa-25.0.0-etnaviv")),
        )
        .unwrap();
    assert!(matches!(
        rep_mis.shader_cache,
        ShaderCacheOutcome::BuildIdMismatch { .. }
    ));
    assert!(!dst_mismatch.exists());

    let out_upgrade = store
        .commit_burst_rw(
            &mut plat,
            &LiveUsbBurstRequest {
                shader_cache: Some((src.clone(), "mesa-25.0.0-etnaviv".to_string())),
                ..LiveUsbBurstRequest::default()
            },
        )
        .unwrap();
    assert!(matches!(
        out_upgrade.shader_cache,
        ShaderCacheOutcome::Saved { seq: 2, .. }
    ));

    let mut corrupt = fs::read(&glm1_path).unwrap();
    let last = corrupt.len() - 1;
    corrupt[last] ^= 0xFF;
    fs::write(&glm1_path, &corrupt).unwrap();

    let dst_corrupt = tmp.path().join("shaders-corrupt");
    let rep_corrupt = store
        .restore_runtime_ro(
            &mut plat,
            &[],
            None,
            None,
            None,
            Some((&dst_corrupt, "mesa-25.0.0-etnaviv")),
        )
        .unwrap();
    assert!(matches!(
        rep_corrupt.shader_cache,
        ShaderCacheOutcome::CorruptIgnored(_)
    ));

    let out_heal = store
        .commit_burst_rw(
            &mut plat,
            &LiveUsbBurstRequest {
                shader_cache: Some((src, "mesa-25.0.0-etnaviv".to_string())),
                ..LiveUsbBurstRequest::default()
            },
        )
        .unwrap();
    assert!(matches!(
        out_heal.shader_cache,
        ShaderCacheOutcome::Saved { seq: 1, .. }
    ));
}

#[test]
fn mzd_marker_skips_dotfiles_rejects_symlinks_and_non_zip_and_restores_legacy_vault() {
    use std::os::unix::fs::MetadataExt;

    let tmp = TestDir::new("liveusb-mzd-marker");
    let usb = tmp.path().join("usb");
    fs::create_dir_all(&usb).unwrap();
    let expected_dev = fs::symlink_metadata(&usb).unwrap().dev();

    // Dot-file `._ghost.mzd` and non-ZIP `bogus.mzd` must fail closed.
    fs::write(usb.join("._ghost.mzd"), b"PK\x03\x04appledouble").unwrap();
    fs::write(usb.join("bogus.mzd"), b"not-a-zip").unwrap();
    assert!(matches!(
        verify_live_usb_markers(&usb, expected_dev),
        Err(LiveUsbError::MissingBootMarkers(_))
    ));

    // Symlink `*.mzd` must be rejected with `SymlinkRejected`.
    let outside = tmp.path().join("outside.mzd");
    fs::write(&outside, b"PK\x03\x04outside").unwrap();
    let sym = usb.join("symlink.mzd");
    std::os::unix::fs::symlink(&outside, &sym).unwrap();
    assert!(matches!(
        verify_live_usb_markers(&usb, expected_dev),
        Err(LiveUsbError::SymlinkRejected(_))
    ));
    fs::remove_file(&sym).unwrap();

    // Regular PK\x03\x04 `.mzd` passes and restores legacy vault cache filename cleanly.
    fs::write(usb.join("greenlight.mzd"), b"PK\x03\x04valid").unwrap();
    verify_live_usb_markers(&usb, expected_dev).unwrap();

    let encoded = encode_glv1_entries(&[Glv1Entry {
        kind: GLV1_KIND_WIFI_PSK,
        mode: 0o600,
        rel_path: String::new(),
        data: b"LegacyFallbackPsk12345!".to_vec(),
    }])
    .unwrap();
    fs::write(usb.join(LEGACY_LIVE_USB_VAULT_CACHE_FILENAME), &*encoded).unwrap();

    let store = LiveUsbStore::open(
        &usb,
        tmp.path().join("mnt"),
        tmp.path().join("usb-fat32.lock"),
        LiveUsbPolicy::ExplicitRootDir,
    )
    .unwrap();
    let mut plat = MockStoragePlatform::default();
    let psk_out = tmp.path().join("run/wifi-psk");
    let restored = store
        .restore_runtime_ro(&mut plat, &[], Some(&psk_out), None, None, None)
        .unwrap();
    assert!(restored.wifi_psk_restored);
    assert_eq!(
        fs::read_to_string(&psk_out).unwrap(),
        "LegacyFallbackPsk12345!"
    );
}
