// SPDX-License-Identifier: GPL-3.0-or-later
//! Single-slot atomic update, crash recovery, `MZB1 v1 -> v2` upgrade, TAR rootfs, Two-Stage
//! 4-partition update, LZ4 initramfs, and monotonic update progress tests.

use super::{
    LoopbackPathAOps, TestMzdBundleSpec, build_real_relfs_p1_image, build_test_mzd_bundle,
    compact_test_factory_layout, compact_test_shrink_policy, make_synthetic_boot_pair,
    make_synthetic_early_init_zst, make_synthetic_factory_mbr, make_synthetic_ffx00,
    make_synthetic_zimage_bytes, seed_staged_os_from_mzd,
};
use crate::cpio::{CPIO_MODE_DIR, CPIO_MODE_REG_EXEC, CpioEntry, build_newc_archive};
use crate::path_a::payloads::classify_slot_initramfs_filename;
use crate::path_a::*;
use crate::sha256::{Digest, Sha256};
use crate::{
    OptionA2Error, WriteSafetyAuth, inspect_installed_stage1_mzd1, write_atomic_regular_backup,
};
use mzd_boot_layout::FactoryMbrLayout;
use mzd_boot_layout::mzb1::{Mzb1ControlBlock, Mzb1NextAction};
use mzd_boot_layout::mzb1_io::{read_mzb1_from_boot1, write_mzb1_atomic_to_boot1};
use mzd_boot_layout::mzd1::build_synthetic_mzd1_image;
use mzd_boot_layout::os_meta::{
    DefaultOs, FACTORY_MBR_REL_PATH, FACTORY_SECTOR0_REL_PATH, OS_DIR_REL_PATH, OS_META_REL_PATH,
    OS_NEXT_DIR_REL_PATH, OS_PREV_DIR_REL_PATH, load_os_meta,
};
use mzd_boot_layout::two_stage_mbr::{
    STAGE2_STOCK_CMDLINE_REL, STAGE2_STOCK_INITRD_REL, STAGE2_STOCK_ZIMAGE_REL,
};
use relrs::volume::Volume;
use std::fs;
use std::path::{Path, PathBuf};

fn verify_os_swap_crash_recovery_matrix(p4_dir: &Path, bundle_v1: &Path, bundle_v2: &Path) {
    // (a) Stage v1 into `os` and corrupt `os.next` -> CleanedStaleTemp
    seed_staged_os_from_mzd(p4_dir, OS_DIR_REL_PATH, bundle_v1, Some("2.0.0"));
    fs::create_dir_all(p4_dir.join(OS_NEXT_DIR_REL_PATH)).unwrap();
    fs::write(p4_dir.join(OS_NEXT_DIR_REL_PATH).join("partial"), b"cut").unwrap();
    assert_eq!(
        recover_interrupted_os_swap(p4_dir).unwrap(),
        OsSwapRecovery::CleanedStaleTemp
    );
    assert!(!p4_dir.join(OS_NEXT_DIR_REL_PATH).exists());
    assert_eq!(
        load_os_meta(&p4_dir.join(OS_META_REL_PATH))
            .unwrap()
            .version
            .as_deref(),
        Some("1.0.0")
    );

    // (b) Power cut between `rename(os -> os.prev)` and `rename(os.next -> os)` -> CompletedForwardSwap
    seed_staged_os_from_mzd(p4_dir, OS_NEXT_DIR_REL_PATH, bundle_v2, Some("2.0.0"));
    fs::rename(
        p4_dir.join(OS_DIR_REL_PATH),
        p4_dir.join(OS_PREV_DIR_REL_PATH),
    )
    .unwrap();
    assert_eq!(
        recover_interrupted_os_swap(p4_dir).unwrap(),
        OsSwapRecovery::CompletedForwardSwap
    );
    assert!(!p4_dir.join(OS_NEXT_DIR_REL_PATH).exists());
    assert!(!p4_dir.join(OS_PREV_DIR_REL_PATH).exists());
    assert_eq!(
        load_os_meta(&p4_dir.join(OS_META_REL_PATH))
            .unwrap()
            .version
            .as_deref(),
        Some("2.0.0")
    );

    // (c) Missing `os/`, corrupt `os.next/`, intact `os.prev/` -> RolledBackToPrev
    fs::rename(
        p4_dir.join(OS_DIR_REL_PATH),
        p4_dir.join(OS_PREV_DIR_REL_PATH),
    )
    .unwrap();
    fs::create_dir_all(p4_dir.join(OS_NEXT_DIR_REL_PATH)).unwrap();
    assert_eq!(
        recover_interrupted_os_swap(p4_dir).unwrap(),
        OsSwapRecovery::RolledBackToPrev
    );
    assert!(!p4_dir.join(OS_NEXT_DIR_REL_PATH).exists());
    assert!(!p4_dir.join(OS_PREV_DIR_REL_PATH).exists());
    assert_eq!(
        load_os_meta(&p4_dir.join(OS_META_REL_PATH))
            .unwrap()
            .version
            .as_deref(),
        Some("2.0.0")
    );
}

fn make_update_opts(
    p4_dir: &Path,
    p3_dir: &Path,
    ffx00: &Path,
    boot1: &Path,
    bundle_path: PathBuf,
    stock_sha: Digest,
    allow_p3_overlay_refresh: bool,
) -> SingleSlotUpdateOptions {
    SingleSlotUpdateOptions {
        p4_dir: p4_dir.to_path_buf(),
        p3_dir: p3_dir.to_path_buf(),
        ffx00_path: ffx00.to_path_buf(),
        boot1_path: boot1.to_path_buf(),
        auth: WriteSafetyAuth {
            allow_regular_file: true,
            human_signoff_and_backup: true,
            confirmed_device_size: None,
        },
        bundle_path,
        expected_stock_sha256: Some(stock_sha),
        allow_p3_overlay_refresh,
    }
}

struct UpdateTestFixtures {
    bundle_v1: PathBuf,
    bundle_v2_full: PathBuf,
    bundle_abi1: PathBuf,
}

fn build_update_test_fixtures(root: &Path) -> UpdateTestFixtures {
    let (s1_v2, ov_v2) = make_synthetic_boot_pair("v2", 0, 0x77);
    let ei_v2 = make_synthetic_early_init_zst("v2");
    let os_v1_cpio = build_newc_archive(&[CpioEntry {
        name: "bin/ver",
        mode: CPIO_MODE_REG_EXEC,
        data: b"v1\n",
    }])
    .unwrap();
    let os_v2_cpio = build_newc_archive(&[CpioEntry {
        name: "bin/ver",
        mode: CPIO_MODE_REG_EXEC,
        data: b"v2\n",
    }])
    .unwrap();
    let old_s1 = build_synthetic_mzd1_image(1, 0, 0, 1, &vec![0x12u8; 76 * 1024]);
    UpdateTestFixtures {
        bundle_v1: build_test_mzd_bundle(
            &root.join("v1.mzd"),
            &TestMzdBundleSpec::two_stage(
                "greenlight",
                "Greenlight",
                "1.0.0",
                os_v1_cpio,
                s1_v2.clone(),
                ov_v2.clone(),
                ei_v2.clone(),
            ),
        ),
        bundle_v2_full: build_test_mzd_bundle(
            &root.join("v2-full.mzd"),
            &TestMzdBundleSpec::two_stage(
                "greenlight",
                "Greenlight",
                "2.0.0",
                os_v2_cpio.clone(),
                s1_v2,
                ov_v2.clone(),
                ei_v2.clone(),
            ),
        ),
        bundle_abi1: build_test_mzd_bundle(
            &root.join("v2-abi1.mzd"),
            &TestMzdBundleSpec::two_stage(
                "greenlight",
                "Greenlight",
                "2.0.0",
                os_v2_cpio,
                old_s1,
                ov_v2,
                ei_v2,
            ),
        ),
    }
}

#[test]
fn single_slot_atomic_update_crash_recovery_and_abi_guard() {
    let root =
        std::env::temp_dir().join(format!("mzd-path-a-single-slot-rec-{}", std::process::id()));
    let _ = fs::remove_dir_all(&root);
    let p3_dir = root.join("p3");
    let p4_dir = root.join("p4");
    fs::create_dir_all(p3_dir.join("mzd-boot/factory")).unwrap();
    fs::create_dir_all(&p4_dir).unwrap();

    let ffx00 = root.join("ffx00.img");
    let (factory_s0, stock_sha) = make_synthetic_ffx00(&ffx00);
    write_atomic_regular_backup(&p3_dir.join(FACTORY_SECTOR0_REL_PATH), &factory_s0).unwrap();
    let fx = build_update_test_fixtures(&root);

    // 1. Crash recovery matrix on p4:/mzd-boot/{os,os.next,os.prev}
    verify_os_swap_crash_recovery_matrix(&p4_dir, &fx.bundle_v1, &fx.bundle_v2_full);

    // 2. Updating without a valid MZB1 v2 control block MUST fail closed!
    let boot1 = root.join("boot1-v2.img");
    fs::write(&boot1, vec![0u8; 512 * 1024]).unwrap();
    let missing_mzb1 = execute_single_slot_update(&make_update_opts(
        &p4_dir,
        &p3_dir,
        &ffx00,
        &boot1,
        fx.bundle_v2_full.clone(),
        stock_sha,
        true,
    ))
    .expect_err("update without valid MZB1 v2 must fail closed");
    assert!(matches!(missing_mzb1, OptionA2Error::SafetyInterlock(_)));

    // Seed valid MZB1 v2 on boot1.
    write_mzb1_atomic_to_boot1(&boot1, &Mzb1ControlBlock::default(), true).unwrap();

    // 3. Updating with an old abi_ver=1 Stage 1 MUST fail closed!
    let bad_abi = execute_single_slot_update(&make_update_opts(
        &p4_dir,
        &p3_dir,
        &ffx00,
        &boot1,
        fx.bundle_abi1,
        stock_sha,
        true,
    ))
    .expect_err("abi_ver=1 Bootloader must fail closed for MZB1 v2");
    assert!(bad_abi.to_string().contains("ABI v1"));

    // 4. Valid abi_ver=2 update commits os/, MZD1 v2, and MZB1 v2 atomically!
    let upg = execute_single_slot_update(&make_update_opts(
        &p4_dir,
        &p3_dir,
        &ffx00,
        &boot1,
        fx.bundle_v2_full,
        stock_sha,
        true,
    ))
    .expect("valid v2 update must succeed");
    assert_eq!(upg.default_os, DefaultOs::Custom);
    assert!(p4_dir.join("mzd-boot/os/boot/zImage").is_file());
    assert_eq!(
        load_os_meta(&p4_dir.join(OS_META_REL_PATH))
            .unwrap()
            .version
            .as_deref(),
        Some("2.0.0")
    );
    let new_mzb = read_mzb1_from_boot1(&boot1, true).unwrap().unwrap();
    assert_eq!(new_mzb.block.schema_ver, 2);
    assert!(new_mzb.block.trial_pending);
    assert_eq!(new_mzb.block.default_os, DefaultOs::Custom);
    assert_eq!(new_mzb.block.next_action, Mzb1NextAction::InstallComplete);
    assert!(new_mzb.copy_a_valid && new_mzb.copy_b_valid);

    let _ = fs::remove_dir_all(&root);
}

fn build_symlink_swap_cpio_bytes() -> (Vec<u8>, Digest) {
    let raw = build_newc_archive(&[
        CpioEntry {
            name: "bin",
            mode: CPIO_MODE_DIR,
            data: b"",
        },
        CpioEntry {
            name: "lib",
            mode: CPIO_MODE_DIR,
            data: b"",
        },
        CpioEntry {
            name: "lib/arm-linux-gnueabihf",
            mode: CPIO_MODE_DIR,
            data: b"",
        },
        CpioEntry {
            name: "init",
            mode: CPIO_MODE_REG_EXEC,
            data: b"#!/bin/sh\nexec /bin/busybox sh\n",
        },
        CpioEntry {
            name: "bin/busybox",
            mode: CPIO_MODE_REG_EXEC,
            data: b"ELF-BB",
        },
        CpioEntry {
            name: "bin/sh",
            mode: 0o120_777,
            data: b"busybox",
        },
        CpioEntry {
            name: "lib/ld-linux-armhf.so.3",
            mode: 0o120_777,
            data: b"/lib/arm-linux-gnueabihf/ld-linux-armhf.so.3",
        },
    ])
    .unwrap();
    let sha = Sha256::hash_bytes(&raw);
    (raw, sha)
}

#[test]
fn path_a_unified_cpio_rootfs_swap_preserves_symlinks_and_verifies_sha256() {
    use std::os::unix::fs::PermissionsExt;

    let base = std::env::temp_dir().join(format!("mzd-patha-cpio-{}", std::process::id()));
    let _ = fs::remove_dir_all(&base);
    let p3_dir = base.join("p3");
    let p4_dir = base.join("p4");
    fs::create_dir_all(&p3_dir).unwrap();
    fs::create_dir_all(&p4_dir).unwrap();

    let (cpio_bytes, cpio_sha) = build_symlink_swap_cpio_bytes();

    let ffx00 = base.join("ffx00.img");
    let (_s0, _stock_sha) = make_synthetic_ffx00(&ffx00);
    // Installed Two-Stage CMU has Stage 1 2-entry TOOB in Sector 0 (not FactoryStock).
    let stage1_s0 = crate::build_option_a2_toob_sector(78_548, 154, 23).unwrap();
    {
        use std::io::{Seek, SeekFrom, Write};
        let mut f = fs::OpenOptions::new().write(true).open(&ffx00).unwrap();
        f.seek(SeekFrom::Start(0)).unwrap();
        f.write_all(&stage1_s0).unwrap();
    }
    let boot1 = base.join("boot1.img");
    fs::write(&boot1, vec![0u8; 512 * 1024]).unwrap();
    write_mzb1_atomic_to_boot1(&boot1, &Mzb1ControlBlock::default(), true).unwrap();

    let init_bundle = build_test_mzd_bundle(
        &base.join("initial.mzd"),
        &TestMzdBundleSpec::os_only("initial-os", "InitialOS", "0.1.0", cpio_bytes.clone()),
    );
    let (init_meta, init_tree_sha) =
        seed_staged_os_from_mzd(&p4_dir, OS_DIR_REL_PATH, &init_bundle, Some("2.0.0"));
    assert_eq!(init_meta.name, "InitialOS");

    let mut bad_spec =
        TestMzdBundleSpec::os_only("fat32-os", "Fat32OS", "1.0.0", cpio_bytes.clone());
    bad_spec.initramfs_manifest_sha_override = Some(Digest([0x55; 32]));
    let bad_bundle = build_test_mzd_bundle(&base.join("fat32-bad.mzd"), &bad_spec);

    let good_bundle = build_test_mzd_bundle(
        &base.join("fat32-good.mzd"),
        &TestMzdBundleSpec::os_only("fat32-os", "Fat32OS", "1.0.0", cpio_bytes),
    );

    let make_cpio_opts = |bundle_path: PathBuf| SingleSlotUpdateOptions {
        p4_dir: p4_dir.clone(),
        p3_dir: p3_dir.clone(),
        ffx00_path: ffx00.clone(),
        boot1_path: boot1.clone(),
        auth: WriteSafetyAuth {
            allow_regular_file: true,
            ..WriteSafetyAuth::default()
        },
        bundle_path,
        expected_stock_sha256: None,
        allow_p3_overlay_refresh: false,
    };

    // 1. Tampered manifest SHA-256 MUST fail closed without replacing live p4:/mzd-boot/os/!
    assert!(matches!(
        execute_single_slot_update(&make_cpio_opts(bad_bundle)),
        Err(OptionA2Error::IntegrityMismatch(_))
    ));
    assert_eq!(
        load_os_meta(&p4_dir.join(OS_META_REL_PATH)).unwrap().name,
        "InitialOS"
    );

    // 2. Matching SHA-256 succeeds and preserves POSIX permissions & symlinks!
    let swap = execute_single_slot_update(&make_cpio_opts(good_bundle))
        .expect("single-slot update from unified CPIO initramfs");
    assert_eq!(swap.rootfs_sha256, init_tree_sha.to_string());
    let meta_after = load_os_meta(&p4_dir.join(OS_META_REL_PATH)).unwrap();
    assert_eq!(meta_after.id.as_deref(), Some("fat32-os"));
    assert_eq!(
        meta_after.rootfs_tar_sha256.as_deref(),
        Some(cpio_sha.to_string().as_str())
    );
    let os_root = p4_dir.join("mzd-boot/os/rootfs");
    assert_eq!(
        fs::metadata(os_root.join("init"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o755
    );
    assert_eq!(
        fs::read_link(os_root.join("bin/sh")).unwrap(),
        PathBuf::from("busybox")
    );
    assert_eq!(
        fs::read_link(os_root.join("lib/ld-linux-armhf.so.3")).unwrap(),
        PathBuf::from("/lib/arm-linux-gnueabihf/ld-linux-armhf.so.3")
    );
    let _ = fs::remove_dir_all(&base);
}

fn assert_two_stage_post_install_layout(
    mbr_file: &Path,
    p3_dir: &Path,
    p4_dir: &Path,
    boot1: &Path,
    ffx00: &Path,
    s1_v1_sha: Digest,
) {
    let cur_mbr = read_prefix_512(mbr_file).unwrap();
    assert!(cur_mbr[494..510].iter().any(|&b| b != 0));
    assert!(p3_dir.join(FACTORY_MBR_REL_PATH).is_file());
    assert!(p3_dir.join(FACTORY_SECTOR0_REL_PATH).is_file());
    assert!(p3_dir.join(STAGE2_STOCK_ZIMAGE_REL).is_file());
    assert!(p3_dir.join(STAGE2_STOCK_INITRD_REL).is_file());
    assert!(p3_dir.join(STAGE2_STOCK_CMDLINE_REL).is_file());
    assert!(
        p3_dir
            .join("mzd-boot/factory/stage2-overlay.cpio.gz")
            .is_file()
    );

    assert!(p4_dir.join("mzd-boot/os/boot/zImage").is_file());
    assert!(p4_dir.join("mzd-boot/os/boot/board.dtb").is_file());
    assert!(p4_dir.join("mzd-boot/os/boot/initramfs.cpio.zst").is_file());
    let staged_cmd = fs::read_to_string(p4_dir.join("mzd-boot/os/boot/cmdline")).unwrap();
    assert_eq!(staged_cmd.trim(), "console=ttymxc1,115200 quiet");
    assert!(p4_dir.join("mzd-boot/persist/carplay").is_dir());
    assert!(p4_dir.join("mzd-boot/persist/shaders").is_dir());
    let inst_meta = load_os_meta(&p4_dir.join(OS_META_REL_PATH)).unwrap();
    assert_eq!(inst_meta.id.as_deref(), Some("greenlight"));
    assert_eq!(inst_meta.version.as_deref(), Some("1.0.0"));

    let mzb1 = read_mzb1_from_boot1(boot1, true)
        .unwrap()
        .expect("MZB1 v2 written");
    assert_eq!(mzb1.block.schema_ver, 2);
    assert_eq!(mzb1.block.stage2_part_num, 3);
    assert_eq!(mzb1.block.os_part_num, 4);
    assert!(mzb1.block.trial_pending);
    assert_eq!(mzb1.block.default_os, DefaultOs::Custom);
    assert_eq!(mzb1.block.next_action, Mzb1NextAction::InstallComplete);
    assert!(mzb1.block.p3_sectors > 0 && mzb1.block.p4_sectors > 0);

    let s1_live = inspect_installed_stage1_mzd1(ffx00)
        .unwrap()
        .expect("Stage 1 installed");
    assert_eq!(s1_live.header.semver_string(), "2.0.0");
    assert_eq!(s1_live.sha256, s1_v1_sha);
}

struct BootBlobs<'a> {
    loader: &'a [u8],
    recovery: &'a [u8],
    early_init: &'a [u8],
}

fn verify_two_stage_swaps_and_bootloader_upgrade(
    root: &Path,
    ops: &LoopbackPathAOps,
    p4_dir: &Path,
    boot_v1: BootBlobs<'_>,
    factory_s0: &[u8; 512],
    stock_sha: Digest,
) {
    let os_v2_cpio = build_newc_archive(&[
        CpioEntry {
            name: "init",
            mode: CPIO_MODE_REG_EXEC,
            data: b"#!/bin/sh\n",
        },
        CpioEntry {
            name: "bin/os-daemon",
            mode: CPIO_MODE_REG_EXEC,
            data: b"daemon-v2",
        },
    ])
    .unwrap();

    let bundle_same_s1 = build_test_mzd_bundle(
        &root.join("swap-1.1.0.mzd"),
        &TestMzdBundleSpec {
            cmdline: Some("console=ttymxc1,115200"),
            ..TestMzdBundleSpec::two_stage(
                "greenlight",
                "Greenlight",
                "1.1.0",
                os_v2_cpio.clone(),
                boot_v1.loader.to_vec(),
                boot_v1.recovery.to_vec(),
                boot_v1.early_init.to_vec(),
            )
        },
    );

    // Identical Stage 1 -> 0 NAND writes
    let swap1 = execute_single_slot_update(&SingleSlotUpdateOptions {
        p4_dir: p4_dir.to_path_buf(),
        p3_dir: ops.p3_dir.clone(),
        ffx00_path: ops.ffx00.clone(),
        boot1_path: ops.boot1.clone(),
        auth: ops.write_auth(),
        bundle_path: bundle_same_s1,
        expected_stock_sha256: Some(stock_sha),
        allow_p3_overlay_refresh: true,
    })
    .expect("single-slot update with identical Stage 1");
    assert!(swap1.mzd_boot_flash.as_ref().unwrap().skipped_identical);
    assert!(p4_dir.join("mzd-boot/os/boot/zImage").is_file());
    let mzb_swap = read_mzb1_from_boot1(&ops.boot1, true).unwrap().unwrap();
    assert!(mzb_swap.block.trial_pending);
    assert_eq!(mzb_swap.block.boot_attempts, 0);

    // Unpaired `boot/recovery.cpio.gz` without `boot/loader.bin` fails loudly at manifest parse!
    let mut unpaired_spec =
        TestMzdBundleSpec::os_only("greenlight", "Greenlight", "1.1.1", os_v2_cpio.clone());
    unpaired_spec.recovery = Some(("boot/recovery.cpio.gz", boot_v1.recovery.to_vec()));
    let unpaired_bundle = build_test_mzd_bundle(&root.join("unpaired.mzd"), &unpaired_spec);
    let unpaired_err = execute_single_slot_update(&SingleSlotUpdateOptions {
        p4_dir: p4_dir.to_path_buf(),
        p3_dir: ops.p3_dir.clone(),
        ffx00_path: ops.ffx00.clone(),
        boot1_path: ops.boot1.clone(),
        auth: ops.write_auth(),
        bundle_path: unpaired_bundle,
        expected_stock_sha256: Some(stock_sha),
        allow_p3_overlay_refresh: true,
    })
    .expect_err("unpaired boot/recovery.cpio.gz must fail loudly");
    assert!(
        unpaired_err.to_string().contains("boot/loader.bin")
            || unpaired_err.to_string().contains("boot/recovery.cpio"),
        "{unpaired_err}"
    );

    let bundle_os_only = build_test_mzd_bundle(
        &root.join("swap-1.1.2.mzd"),
        &TestMzdBundleSpec::os_only("greenlight", "Greenlight", "1.1.2", os_v2_cpio),
    );
    let swap_after = execute_single_slot_update(&SingleSlotUpdateOptions {
        p4_dir: p4_dir.to_path_buf(),
        p3_dir: ops.p3_dir.clone(),
        ffx00_path: ops.ffx00.clone(),
        boot1_path: ops.boot1.clone(),
        auth: ops.write_auth(),
        bundle_path: bundle_os_only,
        expected_stock_sha256: Some(stock_sha),
        allow_p3_overlay_refresh: false,
    })
    .expect("single-slot update without Bootloader refresh");
    assert_eq!(swap_after.os_meta.version.as_deref(), Some("1.1.2"));

    // Stage 1 Bootloader Update v2.0.0 -> v2.2.0 + refreshed raw CPIO Boot Menu / Recovery!
    let s1_v2 = build_synthetic_mzd1_image(2, 2, 0, 2, &vec![0xccu8; 78 * 1024]);
    let s1_v2_sha = Sha256::hash_bytes(&s1_v2);
    let ov_v2 = b"070701synthetic-stage2-overlay-v2-raw-cpio".to_vec();
    let ov_v2_sha = Sha256::hash_bytes(&ov_v2);

    let upd = update_stage1_bootloader(&Stage1UpdateOptions {
        ffx00_target: &ops.ffx00,
        factory_sector0: factory_s0,
        stage1_bytes: &s1_v2,
        expected_stage1_sha256: Some(s1_v2_sha),
        expected_stock_sha256: Some(stock_sha),
        boot1_path: Some(&ops.boot1),
        p3_rw_overlay: Some(Stage2OverlayRefresh {
            p3_rw_dir: &ops.p3_dir,
            overlay_bytes: &ov_v2,
            expected_sha256: Some(ov_v2_sha),
        }),
        auth: ops.write_auth(),
    })
    .expect("update Stage 1 to v2.2.0");
    assert!(!upd.skipped_identical);
    assert!(upd.stage0_reverted_stock);
    assert_eq!(upd.stage1_version, "2.2.0");
    assert!(upd.stage2_overlay_updated);
    assert!(
        ops.p3_dir
            .join("mzd-boot/factory/stage2-overlay.cpio")
            .is_file()
    );
    assert!(
        !ops.p3_dir
            .join("mzd-boot/factory/stage2-overlay.cpio.gz")
            .exists()
    );
}

#[test]
fn two_stage_four_partition_install_ab_swap_bootloader_update_and_zero_usb_uninstall() {
    let root = std::env::temp_dir().join(format!("mzd-two-stage-e2e-{}", std::process::id()));
    let _ = fs::remove_dir_all(&root);
    fs::create_dir_all(&root).unwrap();

    let factory_layout = compact_test_factory_layout();
    let policy = compact_test_shrink_policy();
    let factory_p1_bytes = factory_layout.p1.size_bytes(512).unwrap();
    let factory_mbr = make_synthetic_factory_mbr(&factory_layout);
    let mbr_file = root.join("mmcblk0.mbr");
    fs::write(&mbr_file, factory_mbr).unwrap();
    let p1_img = root.join("mmcblk0p1.relfs");
    let orig_entries = build_real_relfs_p1_image(&p1_img, (factory_p1_bytes / 4096) as u32);
    let ffx00 = root.join("ffx00.img");
    let (factory_s0, stock_sha) = make_synthetic_ffx00(&ffx00);
    let boot1 = root.join("mmcblk0boot1.img");
    fs::write(&boot1, vec![0u8; 512 * 1024]).unwrap();

    let p3_dir = root.join("p3_stage2");
    let p4_dir = root.join("p4_os");
    fs::create_dir_all(&p3_dir).unwrap();
    fs::create_dir_all(&p4_dir).unwrap();

    let (s1_v1, ov_v1) = make_synthetic_boot_pair("ts-v1", 0, 0xaa);
    let ei_v1 = make_synthetic_early_init_zst("ts-v1");
    let s1_v1_sha = Sha256::hash_bytes(&s1_v1);
    let os_v1_cpio = build_newc_archive(&[
        CpioEntry {
            name: "init",
            mode: CPIO_MODE_REG_EXEC,
            data: b"#!/bin/sh\n",
        },
        CpioEntry {
            name: "bin/os-daemon",
            mode: CPIO_MODE_REG_EXEC,
            data: b"daemon-v1",
        },
    ])
    .unwrap();
    let install_bundle = build_test_mzd_bundle(
        &root.join("ts-v1.mzd"),
        &TestMzdBundleSpec {
            cmdline: Some("console=ttymxc1,115200 mzd_boot.live_usb=1 quiet"),
            ..TestMzdBundleSpec::two_stage(
                "greenlight",
                "Greenlight",
                "1.0.0",
                os_v1_cpio,
                s1_v1.clone(),
                ov_v1.clone(),
                ei_v1.clone(),
            )
        },
    );

    let mut ops = LoopbackPathAOps::new(
        factory_layout.disk,
        mbr_file.clone(),
        p1_img.clone(),
        p3_dir.clone(),
        Some(p4_dir.clone()),
        ffx00.clone(),
        boot1.clone(),
    );

    let rep = execute_path_a_install(
        &mut ops,
        &PathAInstallOptions {
            policy,
            bundle_path: install_bundle,
            expected_stock_sha256: Some(stock_sha),
        },
    )
    .expect("two-stage relrs install");
    assert!(!rep.resumed_from_partial);
    assert_eq!(ops.p3_format_calls, 1);
    assert_eq!(ops.p4_format_calls, 1);

    assert_two_stage_post_install_layout(&mbr_file, &p3_dir, &p4_dir, &boot1, &ffx00, s1_v1_sha);
    verify_two_stage_swaps_and_bootloader_upgrade(
        &root,
        &ops,
        &p4_dir,
        BootBlobs {
            loader: &s1_v1,
            recovery: &ov_v1,
            early_init: &ei_v1,
        },
        &factory_s0,
        stock_sha,
    );

    // Zero-USB Factory Uninstall restores factory MBR, grows p1, reverts Sector 0, & scrubs boot1!
    let un_rep = execute_path_a_uninstall(
        &mut ops,
        &PathAUninstallOptions {
            expected_stock_sha256: Some(stock_sha),
            stock_toob_fallback: None,
        },
    )
    .expect("Zero-USB uninstall from Two-Stage 4-part layout");
    assert_eq!(read_prefix_512(&mbr_file).unwrap(), factory_mbr);
    assert_eq!(read_prefix_512(&ffx00).unwrap(), factory_s0);
    assert_eq!(un_rep.p1_volume_bytes, factory_p1_bytes);
    let mut final_vol = Volume::open(&p1_img).unwrap();
    assert_eq!(final_vol.backing_size_bytes, factory_p1_bytes);
    assert_eq!(final_vol.master.volume_bytes(), factory_p1_bytes);
    assert_eq!(final_vol.entries().unwrap(), orig_entries);
    assert!(read_mzb1_from_boot1(&boot1, true).unwrap().is_none());
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn slot_initramfs_lz4_legacy_classification_and_stale_cleanup() {
    let lz4_legacy = [0x02u8, 0x21, 0x4c, 0x18, 0x04, 0x00, 0x00, 0x00];
    let zstd = [0x28u8, 0xb5, 0x2f, 0xfd, 0x20, 0x00];
    let gzip = [0x1fu8, 0x8b, 0x08, 0x00];
    let newc = b"07070100000000";
    let lz4_standard = [0x04u8, 0x22, 0x4d, 0x18, 0x64, 0x40];

    assert_eq!(
        classify_slot_initramfs_filename(&lz4_legacy).unwrap(),
        "initramfs.cpio.lz4"
    );
    assert_eq!(
        classify_slot_initramfs_filename(&zstd).unwrap(),
        "initramfs.cpio.zst"
    );
    assert_eq!(
        classify_slot_initramfs_filename(&gzip).unwrap(),
        "initramfs.cpio.gz"
    );
    assert_eq!(
        classify_slot_initramfs_filename(newc).unwrap(),
        "initrd.cpio"
    );
    assert!(classify_slot_initramfs_filename(&lz4_standard).is_err());

    let root = std::env::temp_dir().join(format!("mzd-a2-lz4-slot-ir-{}", std::process::id()));
    let _ = fs::remove_dir_all(&root);
    let p4_dir = root.join("p4");
    let boot_dir = p4_dir.join("mzd-boot/os/boot");
    fs::create_dir_all(&boot_dir).unwrap();
    fs::write(boot_dir.join("initramfs.cpio.zst"), zstd).unwrap();

    let initramfs = build_newc_archive(&[CpioEntry {
        name: "bin/init",
        mode: CPIO_MODE_REG_EXEC,
        data: b"#!/bin/sh\n",
    }])
    .unwrap();
    let mut spec = TestMzdBundleSpec::os_only("greenlight", "Greenlight", "2.0.0", initramfs);
    spec.early_init = Some(("boot/early-init.cpio.lz4", lz4_legacy.to_vec()));
    let lz4_bundle = build_test_mzd_bundle(&root.join("lz4-early.mzd"), &spec);

    seed_staged_os_from_mzd(&p4_dir, OS_DIR_REL_PATH, &lz4_bundle, None);
    assert!(!boot_dir.join("initramfs.cpio.zst").exists());
    assert_eq!(
        fs::read(boot_dir.join("initramfs.cpio.lz4")).unwrap(),
        lz4_legacy
    );
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn single_slot_update_with_progress_emits_smooth_monotonic_zero_to_hundred() {
    let root = std::env::temp_dir().join(format!(
        "mzd-a2-update-progress-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let _ = fs::remove_dir_all(&root);
    let p4_dir = root.join("p4");
    let p3_dir = root.join("p3");
    fs::create_dir_all(&p4_dir).unwrap();
    fs::create_dir_all(&p3_dir).unwrap();
    let app_blob = vec![0x42u8; 160 * 1024];
    let data_blob = vec![0x7au8; 160 * 1024];
    let cpio_bytes = build_newc_archive(&[
        CpioEntry {
            name: "bin/app",
            mode: CPIO_MODE_REG_EXEC,
            data: &app_blob,
        },
        CpioEntry {
            name: "lib/data.bin",
            mode: CPIO_MODE_REG_EXEC,
            data: &data_blob,
        },
    ])
    .unwrap();

    let mut prog_spec = TestMzdBundleSpec::os_only("greenlight", "Greenlight", "2.2.0", cpio_bytes);
    prog_spec.kernel = make_synthetic_zimage_bytes(1536 * 1024, 0x5A);
    prog_spec.cmdline = None;
    let prog_bundle = build_test_mzd_bundle(&root.join("progress.mzd"), &prog_spec);

    let boot1_path = root.join("boot1.img");
    fs::write(&boot1_path, vec![0x00u8; 1024 * 1024]).unwrap();
    write_mzb1_atomic_to_boot1(&boot1_path, &Mzb1ControlBlock::default(), true).unwrap();

    let ffx_path = root.join("ffx00.img");
    let (_s0, _stock_sha) = make_synthetic_ffx00(&ffx_path);
    let stage1_s0 = crate::build_option_a2_toob_sector(78_548, 154, 23).unwrap();
    {
        use std::io::{Seek, SeekFrom, Write};
        let mut f = fs::OpenOptions::new().write(true).open(&ffx_path).unwrap();
        f.seek(SeekFrom::Start(0)).unwrap();
        f.write_all(&stage1_s0).unwrap();
    }

    let mut events: Vec<(PathAProgressPhase, u8)> = Vec::new();
    let rep = execute_single_slot_update_with_progress(
        &SingleSlotUpdateOptions {
            p4_dir,
            p3_dir,
            ffx00_path: ffx_path,
            boot1_path,
            auth: WriteSafetyAuth {
                allow_regular_file: true,
                ..WriteSafetyAuth::default()
            },
            bundle_path: prog_bundle,
            expected_stock_sha256: None,
            allow_p3_overlay_refresh: false,
        },
        |phase, pct| events.push((phase, pct)),
    )
    .expect("single-slot update with progress ok");

    assert_eq!(rep.os_meta.version.as_deref(), Some("2.2.0"));
    assert_eq!(events.first(), Some(&(PathAProgressPhase::Preparing, 0)));
    assert_eq!(events.last(), Some(&(PathAProgressPhase::Done, 100)));
    let mut prev = 0u8;
    let mut distinct_extract = std::collections::BTreeSet::new();
    let mut distinct_verify = std::collections::BTreeSet::new();
    let mut distinct_boot = std::collections::BTreeSet::new();
    for &(phase, pct) in &events {
        assert!(pct >= prev, "progress regressed: {pct} < {prev}");
        prev = pct;
        if phase == PathAProgressPhase::InstallingOs && pct > 2 && pct < 72 {
            distinct_extract.insert(pct);
        }
        if phase == PathAProgressPhase::Verifying && (72..=80).contains(&pct) {
            distinct_verify.insert(pct);
        }
        if phase == PathAProgressPhase::InstallingOs && pct > 80 && pct < 91 {
            distinct_boot.insert(pct);
        }
    }
    assert!(distinct_extract.len() >= 4);
    assert!(distinct_verify.len() >= 3);
    assert!(distinct_boot.len() >= 2);
    assert!(
        events
            .iter()
            .any(|(p, _)| *p == PathAProgressPhase::Finalizing)
    );
    let _ = fs::remove_dir_all(&root);
}

fn seed_stale_post_up_p3_and_boot1(
    root: &Path,
    p3_dir: &Path,
    boot1: &Path,
) -> ([u8; 512], [u8; 512]) {
    use crate::mzf1::ensure_mzf1_anchor;
    use mzd_boot_layout::os_meta::{FACTORY_MBR_REL_PATH, FACTORY_SECTOR0_REL_PATH};
    use mzd_boot_layout::two_stage_mbr::{
        STAGE2_STOCK_CMDLINE_REL, STAGE2_STOCK_INITRD_REL, STAGE2_STOCK_ZIMAGE_REL,
    };

    fs::create_dir_all(p3_dir.join("mzd-boot/factory")).unwrap();
    let (stale_s0, stale_stock_sha) = make_synthetic_ffx00(&root.join("stale_ffx00.img"));
    let factory_mbr = make_synthetic_factory_mbr(&FactoryMbrLayout::hardware_factory());
    write_atomic_regular_backup(&p3_dir.join(FACTORY_MBR_REL_PATH), &factory_mbr).unwrap();
    write_atomic_regular_backup(&p3_dir.join(FACTORY_SECTOR0_REL_PATH), &stale_s0).unwrap();
    write_atomic_regular_backup(&p3_dir.join(STAGE2_STOCK_ZIMAGE_REL), b"stale-zimage").unwrap();
    write_atomic_regular_backup(&p3_dir.join(STAGE2_STOCK_INITRD_REL), b"stale-initrd").unwrap();
    write_atomic_regular_backup(&p3_dir.join(STAGE2_STOCK_CMDLINE_REL), b"stale-cmdline\n")
        .unwrap();
    fs::write(boot1, vec![0xffu8; 1024 * 1024]).unwrap();
    ensure_mzf1_anchor(boot1, &stale_s0, stale_stock_sha, true, false).unwrap();
    write_mzb1_atomic_to_boot1(boot1, &Mzb1ControlBlock::default(), true).unwrap();
    (factory_mbr, stale_s0)
}

#[test]
fn post_up_single_slot_update_refreshes_p3_and_mzf1_preserving_boot1_fill_and_flashes_stage1() {
    use crate::mzf1::read_mzf1_anchor;
    use mzd_boot_layout::os_meta::{FACTORY_MBR_REL_PATH, FACTORY_SECTOR0_REL_PATH};
    use mzd_boot_layout::two_stage_mbr::{
        STAGE2_STOCK_CMDLINE_REL, STAGE2_STOCK_INITRD_REL, STAGE2_STOCK_ZIMAGE_REL,
    };

    let root = std::env::temp_dir().join(format!(
        "mzd-a2-post-up-update-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let _ = fs::remove_dir_all(&root);
    let p3_dir = root.join("p3");
    let p4_dir = root.join("p4");
    let boot1 = root.join("boot1.img");
    fs::create_dir_all(&p4_dir).unwrap();
    let (factory_mbr, stale_s0) = seed_stale_post_up_p3_and_boot1(&root, &p3_dir, &boot1);

    let ffx00 = root.join("ffx00.img");
    let (newer_s0, newer_stock_sha, _) = super::make_synthetic_newer_post_up_ffx00(
        &ffx00,
        b"console=ttymxc1,115200 up=1\0",
        0x66,
        0xCD,
    );
    let os_cpio = build_newc_archive(&[CpioEntry {
        name: "bin/init",
        mode: CPIO_MODE_REG_EXEC,
        data: b"#!/bin/sh\necho post-up\n",
    }])
    .unwrap();
    let base_opts = |bundle_path: PathBuf| SingleSlotUpdateOptions {
        p4_dir: p4_dir.clone(),
        p3_dir: p3_dir.clone(),
        ffx00_path: ffx00.clone(),
        boot1_path: boot1.clone(),
        auth: WriteSafetyAuth {
            allow_regular_file: true,
            ..WriteSafetyAuth::default()
        },
        bundle_path,
        expected_stock_sha256: None,
        allow_p3_overlay_refresh: true,
    };

    // 1. OS-only bundle without boot/loader.bin fails closed upfront with 0 writes.
    let os_only = build_test_mzd_bundle(
        &root.join("os-only.mzd"),
        &TestMzdBundleSpec::os_only("greenlight", "Greenlight", "2.5.0", os_cpio.clone()),
    );
    let err = execute_single_slot_update(&base_opts(os_only))
        .expect_err("post-.up OS-only bundle without loader.bin must fail closed");
    assert!(matches!(err, OptionA2Error::InvalidInput(_)));
    assert_eq!(
        read_prefix_512(&p3_dir.join(FACTORY_SECTOR0_REL_PATH)).unwrap(),
        stale_s0
    );

    // 2. Full bundle refreshes p3 + MZF1 (preserving boot1_factory_fill = 0xFF), flashes Stage 1
    //    over dirty orphaned tail, and updates p4.
    let (s1_new, ov_new) = make_synthetic_boot_pair("post-up", 3, 0x91);
    let s1_new_sha = Sha256::hash_bytes(&s1_new);
    let ei_new = make_synthetic_early_init_zst("post-up");
    let full = build_test_mzd_bundle(
        &root.join("full-post-up.mzd"),
        &TestMzdBundleSpec::two_stage(
            "greenlight",
            "Greenlight",
            "2.5.0",
            os_cpio,
            s1_new,
            ov_new,
            ei_new,
        ),
    );
    let rep = execute_single_slot_update(&base_opts(full)).expect("post-.up self-repair update");
    assert_eq!(rep.os_meta.version.as_deref(), Some("2.5.0"));
    assert_eq!(
        read_prefix_512(&p3_dir.join(FACTORY_MBR_REL_PATH)).unwrap(),
        factory_mbr
    );
    assert_eq!(
        read_prefix_512(&p3_dir.join(FACTORY_SECTOR0_REL_PATH)).unwrap(),
        newer_s0
    );
    assert_eq!(
        fs::read_to_string(p3_dir.join(STAGE2_STOCK_CMDLINE_REL)).unwrap(),
        "console=ttymxc1,115200 up=1\n"
    );
    assert_eq!(
        fs::metadata(p3_dir.join(STAGE2_STOCK_ZIMAGE_REL))
            .unwrap()
            .len(),
        4_002 * 512
    );
    assert_eq!(
        fs::metadata(p3_dir.join(STAGE2_STOCK_INITRD_REL))
            .unwrap()
            .len(),
        3_782 * 512
    );
    let mzf1 = read_mzf1_anchor(&boot1).unwrap().unwrap().anchor;
    assert_eq!(mzf1.factory_sector0, newer_s0);
    assert_eq!(mzf1.stock_protected_sha256, newer_stock_sha);
    assert_eq!(mzf1.boot1_factory_fill, 0xff);
    assert_eq!(
        inspect_installed_stage1_mzd1(&ffx00)
            .unwrap()
            .unwrap()
            .sha256,
        s1_new_sha
    );
    let mzb = read_mzb1_from_boot1(&boot1, true).unwrap().unwrap().block;
    assert!(mzb.trial_pending && mzb.default_os == DefaultOs::Custom);
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn stage2_overlay_sibling_coexistence_forces_refresh_and_cleans_stale_gz() {
    let root = std::env::temp_dir().join(format!(
        "mzd-a2-overlay-sibling-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let _ = fs::remove_dir_all(&root);
    let p3_dir = root.join("p3");
    let factory_dir = p3_dir.join("mzd-boot/factory");
    fs::create_dir_all(&factory_dir).unwrap();

    let ffx00 = root.join("ffx00.img");
    let (factory_s0, stock_sha) = make_synthetic_ffx00(&ffx00);
    let (s1_bytes, _) = make_synthetic_boot_pair("sibling", 2, 0x42);

    // Simulate power cut between writing+syncing new raw `.cpio` and unlinking stale `.cpio.gz`.
    let old_gz = [0x1f, 0x8b, 0x08, 0x00, 0xaa, 0xbb, 0xcc, 0xdd];
    let new_cpio = build_newc_archive(&[CpioEntry {
        name: "mzd-boot",
        mode: CPIO_MODE_REG_EXEC,
        data: b"new-raw-cpio-overlay",
    }])
    .unwrap();
    let new_sha = Sha256::hash_bytes(&new_cpio);
    fs::write(factory_dir.join("stage2-overlay.cpio.gz"), old_gz).unwrap();
    fs::write(factory_dir.join("stage2-overlay.cpio"), &new_cpio).unwrap();

    // Coexisting stale `.cpio.gz` + new `.cpio` MUST return `false` so retry cleans up the stale
    // sibling rather than skipping refresh while Stage 1 loads the stale `.cpio.gz`!
    assert!(
        !p3_stage2_overlay_matches_sha256(&p3_dir, new_sha),
        "coexisting .cpio.gz and .cpio siblings must force refresh"
    );

    let rep = update_stage1_bootloader(&Stage1UpdateOptions {
        ffx00_target: &ffx00,
        factory_sector0: &factory_s0,
        stage1_bytes: &s1_bytes,
        expected_stage1_sha256: None,
        expected_stock_sha256: Some(stock_sha),
        boot1_path: None,
        p3_rw_overlay: Some(Stage2OverlayRefresh {
            p3_rw_dir: &p3_dir,
            overlay_bytes: &new_cpio,
            expected_sha256: Some(new_sha),
        }),
        auth: WriteSafetyAuth {
            allow_regular_file: true,
            ..WriteSafetyAuth::default()
        },
    })
    .expect("retry refresh must clean up stale sibling");
    assert!(rep.stage2_overlay_updated);
    assert!(!factory_dir.join("stage2-overlay.cpio.gz").exists());
    assert_eq!(
        fs::read(factory_dir.join("stage2-overlay.cpio")).unwrap(),
        new_cpio
    );
    assert!(p3_stage2_overlay_matches_sha256(&p3_dir, new_sha));

    let _ = fs::remove_dir_all(&root);
}
