// SPDX-License-Identifier: GPL-3.0-or-later
//! Real file-backed `Mzb1BootControlStore`, Guard #3 storage-classifier, battery-floor,
//! boot-transition, and carrier-arg tests for Stage 2 `mzd-boot` (zero fake OS mocks).

use super::session::refresh_menu_state_from_store;
use super::*;
use crate::fb_progress::FbProgressKind;
use crate::path_a::PathAProgressPhase;
use crate::sha256::Sha256;
use mzd_boot_layout::classifier::CmuStorageState;
use mzd_boot_layout::mzb1::{MZB1_STAGE1_ABI_V2, Mzb1ControlBlock, Mzb1NextAction};
use mzd_boot_layout::mzb1_io::write_mzb1_atomic_to_boot1;
use mzd_boot_layout::os_meta::{DefaultOs, OS_META_REL_PATH, OsMeta, save_os_meta_atomic};
use mzd_boot_layout::{
    FactoryMbrLayout, HARDWARE_EMMC_TOTAL_SECTORS, MBR_ENTRY_SIZE, MBR_SIG_OFFSET, MBR_SIGNATURE,
    MBR_TABLE_OFFSET, RegionProfile,
};
use mzd_boot_menu::state::{DefaultOsChoice, ReturnScreen, Screen, UsbBundleInfo};
use std::fs;
use std::path::{Path, PathBuf};

struct TempDir(PathBuf);

impl TempDir {
    fn new(label: &str) -> Self {
        let dir = std::env::temp_dir().join(format!(
            "mzd-stage2-test-{label}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn synthetic_factory_mbr() -> [u8; 512] {
    let factory = FactoryMbrLayout::hardware_factory();
    let mut mbr = [0u8; 512];
    for (idx, part) in [factory.p1, factory.p2].iter().enumerate() {
        let off = MBR_TABLE_OFFSET + idx * MBR_ENTRY_SIZE;
        mbr[off + 4] = part.partition_type;
        mbr[off + 8..off + 12].copy_from_slice(&(part.start_sector as u32).to_le_bytes());
        mbr[off + 12..off + 16].copy_from_slice(&(part.sector_count as u32).to_le_bytes());
    }
    mbr[MBR_SIG_OFFSET..512].copy_from_slice(&MBR_SIGNATURE);
    mbr
}

fn synthetic_ffx00_stock_bytes() -> Vec<u8> {
    let mut ffx = vec![0xfeu8; crate::FFX00_TOTAL_BYTES as usize];
    ffx[0..4].copy_from_slice(&0x424f_4f54u32.to_le_bytes());
    ffx[4..8].copy_from_slice(&3u32.to_le_bytes());
    for (idx, (k, pbytes, start, nsec)) in [
        (0u32, 2_404_776u32, 1u32, 4_697u32),
        (2u32, 125u32, 4_698u32, 1u32),
        (1u32, 1_579_277u32, 4_699u32, 3_085u32),
    ]
    .iter()
    .enumerate()
    {
        let off = 0x40 + idx * 20;
        ffx[off..off + 4].copy_from_slice(&k.to_le_bytes());
        ffx[off + 4..off + 8].copy_from_slice(&20u32.to_le_bytes());
        ffx[off + 8..off + 12].copy_from_slice(&pbytes.to_le_bytes());
        ffx[off + 12..off + 16].copy_from_slice(&start.to_le_bytes());
        ffx[off + 16..off + 20].copy_from_slice(&nsec.to_le_bytes());
    }
    ffx
}

fn synthetic_ffx00_stage1_bytes() -> Vec<u8> {
    let mut ffx = synthetic_ffx00_stock_bytes();
    let s1_s0 = crate::build_option_a2_toob_sector(78_548, 154, 23).unwrap();
    ffx[..512].copy_from_slice(&s1_s0);
    ffx
}

fn sample_usb_bundle(name: &str, ver: &str) -> UsbBundleInfo {
    UsbBundleInfo {
        bundle_path: PathBuf::from("/run/mzd-boot/usb/greenlight.mzd"),
        id: Some("greenlight".to_string()),
        name: name.to_string(),
        version: Some(ver.to_string()),
        kernel_sha256: "b".repeat(64),
        dtb_sha256: "c".repeat(64),
        initramfs_sha256: Some("e".repeat(64)),
        two_stage: None,
        cmdline: Some("console=ttymxc1,115200".to_string()),
        bundled_mzd_boot_sha256: None,
        bundled_mzd_boot_version: None,
        install_tips: Vec::new(),
        rootfs_install_error: None,
    }
}

#[test]
fn stage2_mzb1_empty_store_and_carrier_arg_contracts() {
    let tmp = TempDir::new("mzb1-empty-store");
    let mut empty_store = Mzb1BootControlStore::new(tmp.path(), None, None, true, false);
    assert!(empty_store.load().unwrap().is_none());
    assert!(empty_store.save_default_os(DefaultOsChoice::Stock).is_err());

    fs::create_dir_all(tmp.path().join("mzd-boot")).unwrap();
    let na_path = empty_store.next_action_path();
    fs::write(&na_path, "confirm-restore\n").unwrap();
    assert_eq!(
        empty_store.consume_next_action(),
        Some(Stage2BootIntent::ConfirmRestore)
    );
    assert!(
        !na_path.exists(),
        "next-action must be unlinked immediately"
    );
    assert_eq!(empty_store.consume_next_action(), None);

    // Helper contracts (Two-Stage p4-only; legacy 3-part p3-as-OS-data is retired!)
    assert_eq!(select_stage2_os_data_dev(true), Some("/dev/mmcblk0p4"));
    assert_eq!(select_stage2_os_data_dev(false), None);

    let try_args = build_stage2_try_usb_args(Path::new("/run/mzd-boot/usb/greenlight.mzd"), None);
    assert_eq!(try_args[0], "boot");
    assert!(try_args.contains(&"--bundle".to_string()));
    assert!(try_args.contains(&"/run/mzd-boot/usb/greenlight.mzd".to_string()));
    assert!(try_args.contains(&"mzd_boot.live_usb=1".to_string()));
    assert!(!try_args.contains(&"--kexec-module".to_string()));

    let stock_file_args = build_stage2_boot_stock_args(
        Path::new("/tmp/p3/mzd-boot/factory/stock-zimage"),
        Path::new("/tmp/p3/mzd-boot/factory/stock-initrd"),
        Path::new("/lib/mzd-boot/oc_kexec_jump.ko"),
        StockCmdlineSource::File(Path::new("/tmp/p3/mzd-boot/factory/stock-cmdline")),
    );
    assert_eq!(stock_file_args[0], "kexec-stock");
    assert!(stock_file_args.contains(&"--via-kexec-module".to_string()));
    assert!(stock_file_args.contains(&"--cmdline-file".to_string()));

    let sanitized = sanitize_stock_cmdline_fallback(
        "console=ttymxc1,115200 video=mxcfb0:dev=ldb,LDB-WVGA rdinit=/mzd-boot usbcore.authorized_default=1 mzd_boot.stock_pid1=1 mzd.bench=1 gl_fh.x=1 dmfc=3",
    )
    .expect("sanitized fallback cmdline");
    assert_eq!(
        sanitized,
        "console=ttymxc1,115200 video=mxcfb0:dev=ldb,LDB-WVGA dmfc=3"
    );
    assert_eq!(
        sanitize_stock_cmdline_fallback("rdinit=/mzd-boot mzd.bench=1"),
        None
    );

    let stock_inline_args = build_stage2_boot_stock_args(
        Path::new("/tmp/p3/mzd-boot/factory/stock-zimage"),
        Path::new("/tmp/p3/mzd-boot/factory/stock-initrd"),
        Path::new("/lib/mzd-boot/oc_kexec_jump.ko"),
        StockCmdlineSource::Inline(&sanitized),
    );
    assert!(stock_inline_args.contains(&"--cmdline".to_string()));
    assert!(stock_inline_args.contains(&sanitized));
    assert_eq!(
        build_stage2_wdog_reset_args(),
        vec![
            "wdog-reset".to_string(),
            "--confirm-wdog1-warm-reset".to_string()
        ]
    );
}

#[test]
fn stage2_action_env_and_battery_floor_contracts() {
    let parsed = crate::pid1_helper::parse_action_env(
        "GL_FH_ACTION=stage2-menu\nGL_FH_INITIAL_SCREEN=confirm-install\nGL_FH_CARRIER_BIN=/bin/mzd-carrier\nGL_FH_KEXEC_MODULE=/lib/mzd-boot/oc_kexec_jump.ko\nGL_FH_BENCH_STDIN=1\n",
    )
    .expect("parse stage2-menu action.env");
    match parsed {
        crate::pid1_helper::FlashHelperConfig::Stage2Menu {
            initial_screen,
            carrier_bin_path,
            kexec_module_path,
            bench_stdin,
            cancel_exits_to_stock,
            ..
        } => {
            assert_eq!(initial_screen, Stage2InitialScreen::ConfirmInstall);
            assert_eq!(carrier_bin_path, Some(PathBuf::from("/bin/mzd-carrier")));
            assert_eq!(
                kexec_module_path,
                Some(PathBuf::from("/lib/mzd-boot/oc_kexec_jump.ko"))
            );
            assert!(bench_stdin);
            assert!(cancel_exits_to_stock);
        }
    }

    let parsed_override = crate::pid1_helper::parse_action_env(
        "GL_FH_ACTION=stage2-menu\nGL_FH_INITIAL_SCREEN=confirm-install\nGL_FH_CANCEL_EXITS_TO_STOCK=0\n",
    )
    .expect("parse stage2-menu with explicit cancel_exits_to_stock=0");
    match parsed_override {
        crate::pid1_helper::FlashHelperConfig::Stage2Menu {
            cancel_exits_to_stock,
            ..
        } => assert!(!cancel_exits_to_stock),
    }

    assert_eq!(check_stage2_battery_mv(Some(10_999)), Err(10_999));
    assert_eq!(check_stage2_battery_mv(Some(11_000)), Ok(()));
    assert_eq!(check_stage2_battery_mv(Some(14_200)), Ok(()));
    assert_eq!(check_stage2_battery_mv(None), Ok(()));
}

#[test]
fn mzb1_boot_control_store_alternates_boot1_sectors_and_bridges_stage1_intents() {
    let tmp = TempDir::new("mzb1-store");
    let data_root = tmp.path().join("p4");
    fs::create_dir_all(&data_root).unwrap();
    let boot1 = tmp.path().join("boot1.img");
    fs::write(&boot1, vec![0u8; 4 * 1024 * 1024]).unwrap();

    // Seed immutable p4:/mzd-boot/os/meta.toml + MZB1 v2 on boot1
    let meta = OsMeta {
        id: Some("greenlight".to_string()),
        name: "Greenlight".to_string(),
        version: Some("2.3.0".to_string()),
        rootfs_tar_sha256: Some("b".repeat(64)),
        mzd_boot_version: Some("2.0.0".to_string()),
    };
    save_os_meta_atomic(&data_root.join(OS_META_REL_PATH), &meta).unwrap();

    let mut store = Mzb1BootControlStore::new(&data_root, Some(boot1.clone()), None, true, false);
    assert!(!store.has_valid_mzb1());
    assert!(store.save_default_os(DefaultOsChoice::Stock).is_err());

    let mzb_init = Mzb1ControlBlock {
        seq: 1,
        trial_pending: false,
        default_os: DefaultOs::Custom,
        next_action: Mzb1NextAction::BootMenu,
        boot_attempts: 0,
        max_attempts: 3,
        stage2_part_num: 3,
        os_part_num: 4,
        p3_start_lba: 2_500_000,
        p3_sectors: 32_768,
        p4_start_lba: 2_532_768,
        p4_sectors: 4_000_000,
        ..Mzb1ControlBlock::default()
    };
    write_mzb1_atomic_to_boot1(&boot1, &mzb_init, true).expect("write initial MZB1 v2");
    assert!(store.has_valid_mzb1());

    // ★ toggle persists atomically to opposite boot1 sector!
    store
        .save_default_os(DefaultOsChoice::Stock)
        .expect("save ★ default Stock");
    let arb = store.read_mzb1().unwrap().unwrap();
    assert_eq!(arb.block.default_os, DefaultOs::Stock);
    assert_eq!(arb.block.seq, 2);
    assert_eq!(store.load().unwrap().unwrap().default_os, DefaultOs::Stock);

    // When both MZB1=BootMenu and p4/mzd-boot/next-action=confirm-install exist,
    // consume_next_action returns ConfirmInstall AND clears both!
    fs::create_dir_all(data_root.join("mzd-boot")).unwrap();
    fs::write(data_root.join(NEXT_ACTION_REL_PATH), "confirm-install\n").unwrap();
    assert_eq!(
        store.consume_next_action(),
        Some(Stage2BootIntent::ConfirmInstall)
    );
    assert!(!data_root.join(NEXT_ACTION_REL_PATH).exists());
    assert_eq!(
        store.read_mzb1().unwrap().unwrap().block.next_action,
        Mzb1NextAction::None
    );

    // next-action = apply-staged-update also takes priority over MZB1 BootMenu!
    store
        .set_mzb1_next_action(Mzb1NextAction::BootMenu)
        .unwrap();
    fs::write(
        data_root.join(NEXT_ACTION_REL_PATH),
        "apply-staged-update\n",
    )
    .unwrap();
    assert_eq!(
        store.consume_next_action(),
        Some(Stage2BootIntent::ApplyStagedUpdate)
    );
    assert!(!data_root.join(NEXT_ACTION_REL_PATH).exists());
    assert_eq!(
        store.read_mzb1().unwrap().unwrap().block.next_action,
        Mzb1NextAction::None
    );

    // prepare_stage1_boot_custom clears boot_attempts=0, preserves trial_pending, & sets BootCustomOnce
    let mzb_trial = Mzb1ControlBlock {
        trial_pending: true,
        boot_attempts: 2,
        max_attempts: 3,
        next_action: Mzb1NextAction::BootMenu,
        ..store.read_mzb1().unwrap().unwrap().block
    };
    write_mzb1_atomic_to_boot1(&boot1, &mzb_trial, true).expect("write unsettled trial MZB1 v2");
    let loaded_trial = store.load().unwrap().unwrap();
    assert!(loaded_trial.trial_pending);
    assert_eq!(loaded_trial.boot_attempts, 2);

    assert!(store.prepare_stage1_boot_custom().unwrap());
    let arb_keep_trial = store.read_mzb1().unwrap().unwrap();
    assert!(arb_keep_trial.block.trial_pending);
    assert_eq!(arb_keep_trial.block.boot_attempts, 0);
    assert_eq!(
        arb_keep_trial.block.next_action,
        Mzb1NextAction::BootCustomOnce
    );

    // prepare_stage1_boot_stock sets BootStock
    assert!(store.prepare_stage1_boot_stock().unwrap());
    assert_eq!(
        store.read_mzb1().unwrap().unwrap().block.next_action,
        Mzb1NextAction::BootStock
    );

    // parse_stage1_cmdline_rc detects strike exhaustion (rc=2) and OS load error (rc=3)
    assert_eq!(
        parse_stage1_cmdline_rc("console=ttymxc1,115200 mzd_boot.stage1_rc=2"),
        Some(2)
    );
    assert!(cmdline_indicates_stage1_recovery(
        "rdinit=/mzd-boot mzd_boot.stage1_ver=2.0.0 mzd_boot.stage1_rc=2"
    ));
    assert!(cmdline_indicates_stage1_recovery(
        "rdinit=/mzd-boot mzd_boot.stage1_ver=2.0.0 mzd_boot.stage1_rc=3"
    ));
    assert!(!cmdline_indicates_stage1_recovery(
        "rdinit=/mzd-boot mzd_boot.stage1_rc=0"
    ));
}

#[test]
fn stage2_menu_hydration_bone_stock_and_incomplete_recovery() {
    let tmp = TempDir::new("menu-hydration-stock");
    let data_root = tmp.path().join("p4");
    fs::create_dir_all(&data_root).unwrap();
    let boot1 = tmp.path().join("boot1.img");
    let ffx_stock = tmp.path().join("ffx00-stock.img");
    fs::write(&boot1, vec![0u8; 1024 * 1024]).unwrap();
    fs::write(&ffx_stock, synthetic_ffx00_stock_bytes()).unwrap();

    // 1. Bone-Stock across all regions -> first-time install, !allow_uninstall, ExitToCaller.
    let empty_store = Mzb1BootControlStore::new(&data_root, Some(boot1.clone()), None, true, false);
    for region in [RegionProfile::Na, RegionProfile::Adr4a, RegionProfile::Eu] {
        let st = build_initial_menu_state(
            &empty_store,
            &Stage2SessionConfig {
                detected_region: region,
                ..Stage2SessionConfig::default()
            },
        );
        assert!(st.is_first_time_install);
        assert!(!st.allow_uninstall);
        assert!(st.cancel_exits_to_stock);
        assert_eq!(st.confirm_return_to, ReturnScreen::ExitToCaller);
    }

    // 2. Power cut after writing `os/meta.toml` (~90%) before writing `MZB1` (92%) with
    //    Guard #3 `IncompleteRecovery`: MUST treat as first-time install (so retry runs
    //    execute_first_time_install instead of ERR_UPD_MZB1) AND keep RestoreFactory reachable!
    let installed = OsMeta {
        id: Some("greenlight".to_string()),
        name: "Greenlight".to_string(),
        version: Some("2.0.0".to_string()),
        rootfs_tar_sha256: Some(format!("fe329cde{}", "0".repeat(56))),
        mzd_boot_version: Some("2.0.0".to_string()),
    };
    save_os_meta_atomic(&data_root.join(OS_META_REL_PATH), &installed).unwrap();

    let incomplete_store =
        Mzb1BootControlStore::new(&data_root, Some(boot1), Some(ffx_stock), true, false);
    let incomplete_state = build_initial_menu_state_for_storage(
        &incomplete_store,
        &Stage2SessionConfig {
            initial_screen: Stage2InitialScreen::ConfirmInstall,
            cancel_exits_to_stock: true,
            ..Stage2SessionConfig::default()
        },
        &CmuStorageState::IncompleteRecovery {
            detail: "4-partition eMMC without finalized Stage 1 + MZB1 commit".to_string(),
        },
    );
    assert!(incomplete_state.is_first_time_install);
    assert!(incomplete_state.allow_uninstall);
    assert!(incomplete_state.cancel_exits_to_stock);
    assert_eq!(
        incomplete_state.confirm_return_to,
        ReturnScreen::MainWithUsb
    );
}

#[test]
fn stage2_menu_hydration_installed_post_up_and_recovery() {
    let tmp = TempDir::new("menu-hydration-installed");
    let data_root = tmp.path().join("p4");
    fs::create_dir_all(&data_root).unwrap();
    let boot1 = tmp.path().join("boot1.img");
    let ffx_stock = tmp.path().join("ffx00-stock.img");
    let ffx_stage1 = tmp.path().join("ffx00-stage1.img");
    fs::write(&boot1, vec![0u8; 1024 * 1024]).unwrap();
    fs::write(&ffx_stock, synthetic_ffx00_stock_bytes()).unwrap();
    fs::write(&ffx_stage1, synthetic_ffx00_stage1_bytes()).unwrap();

    let sha_old = format!("fe329cde{}", "0".repeat(56));
    let sha_new = format!("aab38211{}", "1".repeat(56));
    let installed = OsMeta {
        id: Some("greenlight".to_string()),
        name: "Greenlight".to_string(),
        version: Some("2.0.0".to_string()),
        rootfs_tar_sha256: Some(sha_old.clone()),
        mzd_boot_version: Some("2.0.0".to_string()),
    };
    save_os_meta_atomic(&data_root.join(OS_META_REL_PATH), &installed).unwrap();

    // Installed Two-Stage CMU (`MZB1` + `os/meta.toml` + Stage 1 `/dev/ffx00`): hydrates ID/SHA
    // and updates cleanly on `refresh_menu_state_from_store`.
    write_mzb1_atomic_to_boot1(
        &boot1,
        &Mzb1ControlBlock {
            seq: 1,
            default_os: DefaultOs::Stock,
            ..Mzb1ControlBlock::default()
        },
        true,
    )
    .unwrap();
    let installed_store = Mzb1BootControlStore::new(
        &data_root,
        Some(boot1.clone()),
        Some(ffx_stage1),
        true,
        false,
    );
    let mut state = build_initial_menu_state(&installed_store, &Stage2SessionConfig::default());
    assert!(!state.is_first_time_install);
    assert!(state.allow_uninstall);
    assert_eq!(state.default_os, DefaultOsChoice::Stock);
    assert_eq!(state.installed_id.as_deref(), Some("greenlight"));
    assert_eq!(
        state.installed_rootfs_sha256.as_deref(),
        Some(sha_old.as_str())
    );

    let upgraded = OsMeta {
        rootfs_tar_sha256: Some(sha_new.clone()),
        ..installed
    };
    save_os_meta_atomic(&data_root.join(OS_META_REL_PATH), &upgraded).unwrap();
    refresh_menu_state_from_store(&mut state, &installed_store);
    assert_eq!(
        state.installed_rootfs_sha256.as_deref(),
        Some(sha_new.as_str())
    );

    // Post-`.up` CMU (valid `MZB1` + `os/meta.toml` + live FactoryStock `/dev/ffx00`):
    // Back from ConfirmInstall MUST reach MainWithUsb so RestoreFactory is never hidden!
    let post_up_store = Mzb1BootControlStore::new(
        &data_root,
        Some(boot1.clone()),
        Some(ffx_stock),
        true,
        false,
    );
    let post_up_state = build_initial_menu_state(
        &post_up_store,
        &Stage2SessionConfig {
            initial_screen: Stage2InitialScreen::ConfirmInstall,
            cancel_exits_to_stock: true,
            ..Stage2SessionConfig::default()
        },
    );
    assert_eq!(post_up_state.confirm_return_to, ReturnScreen::MainWithUsb);
    assert!(post_up_state.cancel_exits_to_stock);

    // 3-strike trial exhaustion automatically hydrates `Screen::Recovery`.
    write_mzb1_atomic_to_boot1(
        &boot1,
        &Mzb1ControlBlock {
            seq: 2,
            trial_pending: true,
            boot_attempts: 3,
            max_attempts: 3,
            ..Mzb1ControlBlock::default()
        },
        true,
    )
    .unwrap();
    let rec_state = build_initial_menu_state(&installed_store, &Stage2SessionConfig::default());
    assert!(matches!(rec_state.screen, Screen::Recovery { .. }));
}

#[test]
fn stage2_resolve_os_update_progress_and_phase_labels() {
    let sha_old = format!("fe329cde{}", "0".repeat(56));
    let sha_new = format!("aab38211{}", "1".repeat(56));
    let installed = OsMeta {
        id: Some("greenlight".to_string()),
        name: "Greenlight".to_string(),
        version: Some("2.0.0".to_string()),
        rootfs_tar_sha256: Some(sha_old),
        mzd_boot_version: Some("2.0.0".to_string()),
    };

    let mut usb_dev = sample_usb_bundle("Greenlight", "2.0.0");
    usb_dev.id = Some("greenlight".to_string());
    usb_dev.initramfs_sha256 = Some(sha_new.clone());
    assert_eq!(
        resolve_os_update_progress(None, &usb_dev),
        (FbProgressKind::Installing, None)
    );
    assert_eq!(
        resolve_os_update_progress(Some(&installed), &usb_dev),
        (
            FbProgressKind::Upgrading,
            Some(("fe329cde".to_string(), "aab38211".to_string()))
        )
    );
    let mut usb_rel = usb_dev.clone();
    usb_rel.version = Some("2.1.0".to_string());
    assert_eq!(
        resolve_os_update_progress(Some(&installed), &usb_rel),
        (FbProgressKind::Upgrading, None)
    );
    let mut usb_other = sample_usb_bundle("OtherOS", "1.0.0");
    usb_other.id = Some("otheros".to_string());
    usb_other.initramfs_sha256 = Some(sha_new);
    assert_eq!(
        resolve_os_update_progress(Some(&installed), &usb_other),
        (FbProgressKind::Installing, None)
    );
    assert_eq!(
        update_phase_label(FbProgressKind::Upgrading, PathAProgressPhase::InstallingOs),
        "Upgrading"
    );
    assert_eq!(
        update_phase_label(FbProgressKind::Installing, PathAProgressPhase::InstallingOs),
        "Installing"
    );
    assert_eq!(
        update_phase_label(FbProgressKind::Upgrading, PathAProgressPhase::Verifying),
        "Verifying"
    );
}

#[test]
fn probe_cmu_storage_from_paths_classifies_real_files_bone_stock_two_stage_and_dirty_boot1() {
    use mzd_boot_layout::ShrinkPolicy;
    use mzd_boot_layout::two_stage_mbr::{patch_two_stage_mbr_sector, plan_two_stage_install};

    let tmp = TempDir::new("storage-probe");
    let emmc = tmp.path().join("emmc.img");
    let boot1 = tmp.path().join("boot1.img");
    let ffx00 = tmp.path().join("ffx00.img");

    let factory = FactoryMbrLayout::hardware_factory();
    let mbr = synthetic_factory_mbr();
    let ffx = synthetic_ffx00_stock_bytes();
    fs::write(&emmc, mbr).unwrap();
    fs::write(&boot1, vec![0u8; 1024 * 1024]).unwrap();
    fs::write(&ffx00, &ffx).unwrap();

    assert_eq!(
        probe_cmu_storage_from_paths(
            &emmc,
            HARDWARE_EMMC_TOTAL_SECTORS,
            Some(&boot1),
            &ffx00,
            true,
        ),
        CmuStorageState::BoneStockClean
    );

    // Out-of-range /dev/ffx00 geometry (e.g. 1 MiB = 2,048 sectors < 8 MiB floor) MUST
    // preserve exact CMU-FFX-02 (Ffx00Geometry) rather than masking as CMU-FFX-01!
    let tiny_ffx = tmp.path().join("ffx00-tiny.img");
    fs::write(&tiny_ffx, &ffx[..1024 * 1024]).unwrap();
    match probe_cmu_storage_from_paths(
        &emmc,
        HARDWARE_EMMC_TOTAL_SECTORS,
        Some(&boot1),
        &tiny_ffx,
        true,
    ) {
        CmuStorageState::UnsupportedStorage(r) => assert_eq!(r.code(), "CMU-FFX-02"),
        other => panic!("expected CMU-FFX-02 on 1 MiB ffx00, got {other:?}"),
    }

    // Dirty unknown byte on boot1 -> refused with CMU-B1-01
    let mut dirty_b1 = vec![0u8; 1024 * 1024];
    dirty_b1[0..4].copy_from_slice(&[0xDE, 0xAD, 0xBE, 0xEF]);
    fs::write(&boot1, &dirty_b1).unwrap();
    match probe_cmu_storage_from_paths(
        &emmc,
        HARDWARE_EMMC_TOTAL_SECTORS,
        Some(&boot1),
        &ffx00,
        true,
    ) {
        CmuStorageState::UnsupportedStorage(r) => assert_eq!(r.code(), "CMU-B1-01"),
        other => panic!("expected CMU-B1-01 on dirty boot1, got {other:?}"),
    }

    // TwoStageInstalled (4-part MBR + valid MZB1 + Stage 1 2-entry TOOB)
    let policy = ShrinkPolicy::default();
    let plan = plan_two_stage_install(
        &factory,
        RegionProfile::Na.typical_resources_used_bytes(),
        &policy,
    )
    .unwrap();
    let ts_mbr = patch_two_stage_mbr_sector(&mbr, &plan, &policy).unwrap();
    fs::write(&emmc, ts_mbr).unwrap();
    fs::write(&boot1, vec![0u8; 1024 * 1024]).unwrap();
    write_mzb1_atomic_to_boot1(
        &boot1,
        &Mzb1ControlBlock {
            seq: 1,
            p3_start_lba: plan.installed.p3.start_sector,
            p3_sectors: plan.installed.p3.sector_count,
            p4_start_lba: plan.installed.p4.start_sector,
            p4_sectors: plan.installed.p4.sector_count,
            ..Mzb1ControlBlock::default()
        },
        true,
    )
    .unwrap();
    fs::write(&ffx00, synthetic_ffx00_stage1_bytes()).unwrap();

    assert_eq!(
        probe_cmu_storage_from_paths(
            &emmc,
            HARDWARE_EMMC_TOTAL_SECTORS,
            Some(&boot1),
            &ffx00,
            true,
        ),
        CmuStorageState::TwoStageInstalled
    );
}

#[test]
fn boot_stock_transition_respects_live_ffx00_and_never_rearms_zombie_mzb1() {
    let tmp = TempDir::new("boot-stock-transition");
    let data_dir = tmp.path().join("p4");
    let p3_dir = tmp.path().join("p3");
    let boot1 = tmp.path().join("boot1.img");
    let ffx_stock = tmp.path().join("ffx00-stock.img");
    let ffx_stage1 = tmp.path().join("ffx00-stage1.img");
    let ffx_missing = tmp.path().join("ffx00-missing.img");
    fs::create_dir_all(&data_dir).unwrap();
    fs::create_dir_all(&p3_dir).unwrap();
    fs::write(&ffx_stock, synthetic_ffx00_stock_bytes()).unwrap();
    fs::write(&ffx_stage1, synthetic_ffx00_stage1_bytes()).unwrap();

    let zimg = p3_dir.join("stock-zimage");
    let initrd = p3_dir.join("stock-initrd");

    // 1. Live FactoryStock `/dev/ffx00` + valid MZB1 (`next_action = None`):
    //    MUST reboot directly with ZERO writes to `boot1` (no zombie `BootStock` armed!).
    fs::write(&boot1, vec![0u8; 512 * 1024]).unwrap();
    write_mzb1_atomic_to_boot1(
        &boot1,
        &Mzb1ControlBlock {
            seq: 1,
            min_stage1_abi: MZB1_STAGE1_ABI_V2,
            next_action: Mzb1NextAction::None,
            ..Mzb1ControlBlock::default()
        },
        true,
    )
    .unwrap();
    let boot1_before_sha = Sha256::hash_bytes(&fs::read(&boot1).unwrap());
    let mut store = Mzb1BootControlStore::new(
        &data_dir,
        Some(boot1.clone()),
        Some(ffx_stock.clone()),
        true,
        false,
    );
    assert_eq!(
        resolve_boot_stock_transition(&ffx_stock, &mut store, &zimg, &initrd, true).unwrap(),
        BootStockTransition::RebootToStock
    );
    assert_eq!(
        Sha256::hash_bytes(&fs::read(&boot1).unwrap()),
        boot1_before_sha,
        "FactoryStock /dev/ffx00 must NOT write Mzb1NextAction::BootStock to boot1"
    );
    assert_eq!(store.consume_next_action(), None);

    // 2. Pre-existing stale `Mzb1NextAction::BootStock` + live FactoryStock `/dev/ffx00`:
    //    `consume_next_action()` clears `BootStock` -> `resolve_boot_stock_transition` returns
    //    `RebootToStock` without re-arming -> next Stage 2 launch sees `None` (self-healed!).
    store
        .set_mzb1_next_action(Mzb1NextAction::BootStock)
        .unwrap();
    assert_eq!(
        store.consume_next_action(),
        Some(Stage2BootIntent::BootStock)
    );
    assert_eq!(
        resolve_boot_stock_transition(&ffx_stock, &mut store, &zimg, &initrd, true).unwrap(),
        BootStockTransition::RebootToStock
    );
    assert_eq!(
        store.read_mzb1().unwrap().unwrap().block.next_action,
        Mzb1NextAction::None,
        "FactoryStock path must self-heal stale BootStock without re-arming"
    );
    assert_eq!(store.consume_next_action(), None);

    // 3. Installed Stage 1 `/dev/ffx00` + valid MZB1 -> arms `BootStock` and returns RebootToStock.
    assert_eq!(
        resolve_boot_stock_transition(&ffx_stage1, &mut store, &zimg, &initrd, true).unwrap(),
        BootStockTransition::RebootToStock
    );
    assert_eq!(
        store.read_mzb1().unwrap().unwrap().block.next_action,
        Mzb1NextAction::BootStock
    );

    // 4. Installed Stage 1 `/dev/ffx00` + NO MZB1 + missing p3 images MUST fail closed EVEN when
    //    `has_p3_or_p4 == false` (never blindly reboot into non-FactoryStock `/dev/ffx00`!).
    let mut empty_store = Mzb1BootControlStore::new(&data_dir, None, None, true, false);
    let err_stage1 =
        resolve_boot_stock_transition(&ffx_stage1, &mut empty_store, &zimg, &initrd, false)
            .expect_err("proven non-FactoryStock /dev/ffx00 without MZB1 or p3 must fail closed");
    assert!(err_stage1.contains("Stage 2 factory Stock images missing"));
    assert!(!err_stage1.contains("probe failed"));

    // 5. Installed Stage 1 `/dev/ffx00` + NO MZB1 + p3 stock images present -> KexecP3Stock.
    fs::write(&zimg, b"zimg").unwrap();
    fs::write(&initrd, b"initrd").unwrap();
    assert_eq!(
        resolve_boot_stock_transition(&ffx_stage1, &mut empty_store, &zimg, &initrd, true).unwrap(),
        BootStockTransition::KexecP3Stock
    );
    fs::remove_file(&zimg).unwrap();
    fs::remove_file(&initrd).unwrap();

    // 6. `/dev/ffx00` probe error + NO MZB1 + missing p3 images:
    //    - `has_p3_or_p4 == false` -> Bone-Stock fallback `RebootToStock`
    //    - `has_p3_or_p4 == true`  -> fail closed propagating the `/dev/ffx00` probe error!
    assert_eq!(
        resolve_boot_stock_transition(&ffx_missing, &mut empty_store, &zimg, &initrd, false)
            .unwrap(),
        BootStockTransition::RebootToStock
    );
    let err_probe =
        resolve_boot_stock_transition(&ffx_missing, &mut empty_store, &zimg, &initrd, true)
            .expect_err(
                "ffx00 probe failure with p3/p4 present and missing images must fail closed",
            );
    assert!(err_probe.contains("Stage 2 factory Stock images missing"));
    assert!(
        err_probe.contains("probe failed:"),
        "expected /dev/ffx00 probe error propagated, got: {err_probe}"
    );
}

#[test]
fn prepare_installed_os_boot_transition_refuses_factory_stock_ffx00_with_zero_boot1_writes() {
    let tmp = TempDir::new("boot-os-transition");
    let data_dir = tmp.path().join("p4");
    let boot_dir = data_dir.join(mzd_boot_layout::os_meta::OS_BOOT_DIR_REL_PATH);
    let boot1 = tmp.path().join("boot1.img");
    let ffx_stock = tmp.path().join("ffx00-stock.img");
    let ffx_stage1 = tmp.path().join("ffx00-stage1.img");
    fs::create_dir_all(&boot_dir).unwrap();
    fs::write(boot_dir.join("zImage"), b"zimage").unwrap();
    fs::write(boot_dir.join("board.dtb"), b"dtb").unwrap();
    fs::write(&ffx_stock, synthetic_ffx00_stock_bytes()).unwrap();
    fs::write(&ffx_stage1, synthetic_ffx00_stage1_bytes()).unwrap();

    fs::write(&boot1, vec![0u8; 512 * 1024]).unwrap();
    write_mzb1_atomic_to_boot1(
        &boot1,
        &Mzb1ControlBlock {
            seq: 1,
            min_stage1_abi: MZB1_STAGE1_ABI_V2,
            next_action: Mzb1NextAction::None,
            ..Mzb1ControlBlock::default()
        },
        true,
    )
    .unwrap();
    let boot1_before_sha = Sha256::hash_bytes(&fs::read(&boot1).unwrap());
    let mut store = Mzb1BootControlStore::new(
        &data_dir,
        Some(boot1.clone()),
        Some(ffx_stock.clone()),
        true,
        false,
    );

    // Post-`.up` (FactoryStock /dev/ffx00): MUST fail closed with clear message & ZERO boot1 writes!
    let err = prepare_installed_os_boot_transition(&ffx_stock, &boot_dir, &mut store)
        .expect_err("FactoryStock /dev/ffx00 must refuse BootInstalled");
    assert!(err.contains("Mazda Connect replaced"));
    assert_eq!(
        Sha256::hash_bytes(&fs::read(&boot1).unwrap()),
        boot1_before_sha,
        "FactoryStock /dev/ffx00 must NOT write BootCustomOnce to boot1"
    );

    // Missing/unreadable `/dev/ffx00`: MUST fail closed immediately with ZERO boot1 writes!
    let ffx_missing = tmp.path().join("ffx00-missing.img");
    let err_missing = prepare_installed_os_boot_transition(&ffx_missing, &boot_dir, &mut store)
        .expect_err("unreadable /dev/ffx00 must fail closed before touching boot1");
    assert!(err_missing.contains("cannot verify Stage 1 bootloader in"));
    assert_eq!(
        Sha256::hash_bytes(&fs::read(&boot1).unwrap()),
        boot1_before_sha,
        "unreadable /dev/ffx00 must NOT write BootCustomOnce to boot1"
    );

    // Normal Stage 1 /dev/ffx00: arms BootCustomOnce cleanly!
    prepare_installed_os_boot_transition(&ffx_stage1, &boot_dir, &mut store)
        .expect("Stage 1 /dev/ffx00 must arm BootCustomOnce");
    assert_eq!(
        store.read_mzb1().unwrap().unwrap().block.next_action,
        Mzb1NextAction::BootCustomOnce
    );
}

#[test]
fn probe_cmu_storage_classifies_two_part_mbr_with_shrunk_relfs_p1_as_incomplete_recovery() {
    use relrs::format::{BlockSize, MasterBlock};

    let tmp = TempDir::new("storage-probe-shrunk-p1");
    let emmc = tmp.path().join("emmc.img");
    let p1 = tmp.path().join("p1.relfs");
    let boot1 = tmp.path().join("boot1.img");
    let ffx00 = tmp.path().join("ffx00.img");

    let factory = FactoryMbrLayout::hardware_factory();
    let factory_p1_bytes = factory.p1.size_bytes(512).unwrap();
    let factory_p1_blocks = (factory_p1_bytes / 4096) as u32;

    fs::write(&emmc, synthetic_factory_mbr()).unwrap();
    fs::write(&boot1, vec![0u8; 1024 * 1024]).unwrap();
    fs::write(&ffx00, synthetic_ffx00_stock_bytes()).unwrap();

    let make_mast = |total_blocks: u32| -> Vec<u8> {
        MasterBlock {
            block_size_log2: BlockSize::B4096.log2(),
            flags: 0,
            format_minor: 1,
            format_major: 2,
            block_size: BlockSize::B4096,
            total_blocks,
            created_unix_us: 1_700_000_000_000_000,
            build_id: "2175BA".to_string(),
            meta0_block: 2,
            meta1_block: 3,
            jmet0_block: 4,
            jmet1_block: 5,
            crc32: 0,
        }
        .encode(None)
        .unwrap()
    };

    // 1. Exact 1:1 unshrunk RelFS p1 -> BoneStockClean!
    fs::write(&p1, make_mast(factory_p1_blocks)).unwrap();
    assert_eq!(
        probe_cmu_storage_from_paths_with_p1(
            &emmc,
            HARDWARE_EMMC_TOTAL_SECTORS,
            Some(&p1),
            Some(&boot1),
            &ffx00,
            true,
        ),
        CmuStorageState::BoneStockClean
    );

    // 2. Power cut between Step 1 (`relrs` Block 0 shrink commit) and Step 2 (4-part MBR commit):
    //    2-part MBR + FactoryStock + shrunk RelFS p1 -> MUST classify as IncompleteRecovery!
    fs::write(&p1, make_mast(factory_p1_blocks - 4096)).unwrap();
    match probe_cmu_storage_from_paths_with_p1(
        &emmc,
        HARDWARE_EMMC_TOTAL_SECTORS,
        Some(&p1),
        Some(&boot1),
        &ffx00,
        true,
    ) {
        CmuStorageState::IncompleteRecovery { detail } => {
            assert!(detail.contains("shrunk RelFS p1"), "got: {detail}");
        }
        other => panic!("expected IncompleteRecovery for shrunk RelFS p1, got {other:?}"),
    }
}
