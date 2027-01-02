// SPDX-License-Identifier: GPL-3.0-or-later
//! End-to-end Path A lifecycle, power-cut resume, sync-barrier ordering, and upfront guard tests.

use super::{
    MockOpEvent, MockPathAOps, TestMzdBundleSpec, build_test_mzd_bundle, make_synthetic_boot_pair,
    make_synthetic_early_init_zst, make_synthetic_factory_mbr, make_synthetic_ffx00,
};
use crate::path_a::*;
use crate::scratch::ScratchMediaKind;
use crate::sha256::{Digest, Sha256};
use crate::tar_stream::{TreeHashReport, hash_dir_tree};
use crate::{
    FFX_ERASED_FILL_BYTE, FFX00_TOTAL_SECTORS, LINUX7_KERNEL_START_SECTOR,
    LINUX7_MAX_END_SECTOR_EXCL, OptionA2Error, STOCK_PROTECTED_FIRST_SECTOR,
    STOCK_PROTECTED_SECTOR_COUNT, write_atomic_regular_backup,
};
use mzd_boot_layout::mzb1_io::update_mzb1_atomic_on_boot1;
use mzd_boot_layout::os_meta::{
    DefaultOs, FACTORY_MBR_REL_PATH, FACTORY_SECTOR0_REL_PATH, OS_NEXT_DIR_REL_PATH,
    OS_PREV_DIR_REL_PATH,
};
use mzd_boot_layout::recovery::{
    RECOVERY_DIR_NAME, RECOVERY_JOURNAL_FILE, RecoveryStage, load_recovery_journal,
    save_recovery_journal_atomic,
};
use mzd_boot_layout::{FactoryMbrLayout, ShrinkPolicy, parse_factory_mbr_sector};
use std::fs;
use std::os::unix::fs::FileExt;
use std::path::Path;

fn assert_install_sync_barrier_order(ev: &[MockOpEvent]) {
    let pos_art = ev
        .iter()
        .position(|e| {
            matches!(
                e,
                MockOpEvent::SyncScratchMedia {
                    stage: Some(RecoveryStage::InstallBackupP1Started),
                    has_backup_artifacts: true,
                    ..
                }
            )
        })
        .expect("sync after writing install backup artifacts");
    let pos_ver = ev
        .iter()
        .position(|e| {
            matches!(
                e,
                MockOpEvent::SyncScratchMedia {
                    stage: Some(RecoveryStage::InstallBackupP1Verified),
                    has_backup_artifacts: true,
                    ..
                }
            )
        })
        .expect("sync after InstallBackupP1Verified");
    let pos_mbr = ev
        .iter()
        .position(|e| matches!(e, MockOpEvent::WriteMbr))
        .expect("install WriteMbr");
    let pos_mbr_sync = ev
        .iter()
        .position(|e| {
            matches!(
                e,
                MockOpEvent::SyncScratchMedia {
                    stage: Some(RecoveryStage::InstallMbrPatched),
                    ..
                }
            )
        })
        .expect("sync after InstallMbrPatched");
    let pos_fmt_p1 = ev
        .iter()
        .position(|e| matches!(e, MockOpEvent::FormatP1))
        .expect("install FormatP1");
    let pos_p3_sync = ev
        .iter()
        .position(|e| {
            matches!(
                e,
                MockOpEvent::SyncScratchMedia {
                    stage: Some(RecoveryStage::InstallP3Populated),
                    ..
                }
            )
        })
        .expect("sync after InstallP3Populated");
    let pos_flash = ev
        .iter()
        .position(|e| {
            matches!(
                e,
                MockOpEvent::Ffx00PathRequested {
                    stage: Some(RecoveryStage::InstallP3Populated)
                }
            )
        })
        .expect("install 3-step mzd-boot flash");
    let pos_done_sync = ev
        .iter()
        .position(|e| {
            matches!(
                e,
                MockOpEvent::SyncScratchMedia {
                    stage: Some(RecoveryStage::Completed),
                    rec_dir_exists: true,
                    ..
                }
            )
        })
        .expect("sync after Completed journal");
    let pos_clean_sync = ev
        .iter()
        .position(|e| {
            matches!(
                e,
                MockOpEvent::SyncScratchMedia {
                    stage: None,
                    rec_dir_exists: false,
                    ..
                }
            )
        })
        .expect("sync after MZD_RECOVERY cleanup");
    assert!(
        pos_art < pos_ver,
        "backup artifacts must sync before InstallBackupP1Verified"
    );
    assert!(
        pos_ver < pos_mbr,
        "InstallBackupP1Verified must sync strictly before WriteMbr"
    );
    assert!(pos_mbr < pos_mbr_sync && pos_mbr_sync < pos_fmt_p1);
    assert!(
        pos_p3_sync < pos_flash,
        "InstallP3Populated must sync strictly before /dev/ffx00 flash"
    );
    assert!(pos_flash < pos_done_sync && pos_done_sync < pos_clean_sync);
}

fn assert_uninstall_sync_barrier_order(ev: &[MockOpEvent]) {
    let pos_art = ev
        .iter()
        .position(|e| {
            matches!(
                e,
                MockOpEvent::SyncScratchMedia {
                    stage: Some(RecoveryStage::UninstallBackupP1Started),
                    has_backup_artifacts: true,
                    ..
                }
            )
        })
        .expect("sync after writing uninstall backup artifacts");
    let pos_ver = ev
        .iter()
        .position(|e| {
            matches!(
                e,
                MockOpEvent::SyncScratchMedia {
                    stage: Some(RecoveryStage::UninstallBackupP1Verified),
                    has_backup_artifacts: true,
                    ..
                }
            )
        })
        .expect("sync after UninstallBackupP1Verified");
    let pos_s0 = ev
        .iter()
        .position(|e| {
            matches!(
                e,
                MockOpEvent::Ffx00PathRequested {
                    stage: Some(RecoveryStage::UninstallBackupP1Verified)
                }
            )
        })
        .expect("uninstall Sector 0 restore");
    let pos_s0_sync = ev
        .iter()
        .position(|e| {
            matches!(
                e,
                MockOpEvent::SyncScratchMedia {
                    stage: Some(RecoveryStage::UninstallSector0Restored),
                    ..
                }
            )
        })
        .expect("sync after UninstallSector0Restored");
    let pos_tail = ev
        .iter()
        .position(|e| {
            matches!(
                e,
                MockOpEvent::Ffx00PathRequested {
                    stage: Some(RecoveryStage::UninstallSector0Restored)
                }
            )
        })
        .expect("uninstall tail clear");
    let pos_tail_sync = ev
        .iter()
        .position(|e| {
            matches!(
                e,
                MockOpEvent::SyncScratchMedia {
                    stage: Some(RecoveryStage::UninstallFfxTailCleared),
                    ..
                }
            )
        })
        .expect("sync after UninstallFfxTailCleared");
    let pos_mbr = ev
        .iter()
        .position(|e| matches!(e, MockOpEvent::WriteMbr))
        .expect("uninstall factory WriteMbr");
    let pos_mbr_sync = ev
        .iter()
        .position(|e| {
            matches!(
                e,
                MockOpEvent::SyncScratchMedia {
                    stage: Some(RecoveryStage::UninstallMbrRestored),
                    ..
                }
            )
        })
        .expect("sync after UninstallMbrRestored");
    let pos_fmt_p1 = ev
        .iter()
        .position(|e| matches!(e, MockOpEvent::FormatP1))
        .expect("uninstall FormatP1");
    let pos_clean_sync = ev
        .iter()
        .position(|e| {
            matches!(
                e,
                MockOpEvent::SyncScratchMedia {
                    stage: None,
                    rec_dir_exists: false,
                    ..
                }
            )
        })
        .expect("sync after uninstall MZD_RECOVERY cleanup");
    assert!(pos_art < pos_ver);
    assert!(
        pos_ver < pos_s0,
        "UninstallBackupP1Verified must sync before Sector 0 restore"
    );
    assert!(pos_s0 < pos_s0_sync && pos_s0_sync < pos_tail);
    assert!(pos_tail < pos_tail_sync && pos_tail_sync < pos_mbr);
    assert!(pos_mbr < pos_mbr_sync && pos_mbr_sync < pos_fmt_p1);
    assert!(pos_fmt_p1 < pos_clean_sync);
}

fn assert_factory_zero_diff(
    ops: &MockPathAOps,
    factory_mbr: &[u8; 512],
    factory_s0: &[u8; 512],
    stock_sha: Digest,
    orig_p1_hash: &TreeHashReport,
) {
    assert_eq!(read_prefix_512(&ops.mbr_file).unwrap(), *factory_mbr);
    assert_eq!(read_prefix_512(&ops.ffx00).unwrap(), *factory_s0);
    let ffx_file = fs::File::open(&ops.ffx00).unwrap();
    let mut stock_rb = vec![0u8; (STOCK_PROTECTED_SECTOR_COUNT as usize) * 512];
    ffx_file
        .read_exact_at(&mut stock_rb, (STOCK_PROTECTED_FIRST_SECTOR as u64) * 512)
        .unwrap();
    assert_eq!(Sha256::hash_bytes(&stock_rb), stock_sha);
    let tail_len = ((LINUX7_MAX_END_SECTOR_EXCL - LINUX7_KERNEL_START_SECTOR) as usize) * 512;
    let mut tail_rb = vec![0u8; tail_len];
    ffx_file
        .read_exact_at(&mut tail_rb, (LINUX7_KERNEL_START_SECTOR as u64) * 512)
        .unwrap();
    assert!(tail_rb.iter().all(|&b| b == FFX_ERASED_FILL_BYTE));
    assert_eq!(
        fs::metadata(&ops.ffx00).unwrap().len(),
        (FFX00_TOTAL_SECTORS as u64) * 512
    );
    let b1_rb = fs::read(&ops.boot1).unwrap();
    assert!(b1_rb.iter().all(|&b| b == 0x00));
    let final_p1 = hash_dir_tree(&ops.p1_dir, |_, _| {}).unwrap();
    assert_eq!(final_p1.tree_sha256, orig_p1_hash.tree_sha256);
    assert_eq!(final_p1.file_count, orig_p1_hash.file_count);
    assert_eq!(final_p1.total_bytes, orig_p1_hash.total_bytes);
}

fn verify_lifecycle_swaps_and_stage1_upgrade(
    ops: &MockPathAOps,
    p4_dir: &Path,
    bundle_swap1: &Path,
    bundle_swap2: &Path,
    stock_sha: Digest,
) {
    let p1_fmts_before_swap = ops.p1_format_calls;
    let mbr_before_swap = read_prefix_512(&ops.mbr_file).unwrap();
    // Flip default to Stock first to prove OS update ALWAYS resets default_os = Custom!
    update_mzb1_atomic_on_boot1(&ops.boot1, true, |cur| {
        let mut next = cur.clone();
        next.default_os = DefaultOs::Stock;
        Ok(next)
    })
    .unwrap();

    let swap1 = execute_single_slot_update(&SingleSlotUpdateOptions {
        p4_dir: p4_dir.to_path_buf(),
        p3_dir: ops.p3_dir.clone(),
        ffx00_path: ops.ffx00.clone(),
        boot1_path: ops.boot1.clone(),
        auth: ops.write_auth(),
        bundle_path: bundle_swap1.to_path_buf(),
        expected_stock_sha256: Some(stock_sha),
        allow_p3_overlay_refresh: true,
    })
    .unwrap();
    assert_eq!(swap1.os_meta.id.as_deref(), Some("myos"));
    assert_eq!(swap1.default_os, DefaultOs::Custom);
    assert!(swap1.mzd_boot_flash.as_ref().unwrap().skipped_identical);
    assert!(!p4_dir.join(OS_PREV_DIR_REL_PATH).exists());
    assert!(!p4_dir.join(OS_NEXT_DIR_REL_PATH).exists());
    assert_eq!(
        ops.p1_format_calls, p1_fmts_before_swap,
        "p1 MUST NOT be touched on OS update!"
    );
    assert_eq!(read_prefix_512(&ops.mbr_file).unwrap(), mbr_before_swap);

    // Arbitrary Stage 1 version upgrade (3-step Stock-first rule!)
    let swap2 = execute_single_slot_update(&SingleSlotUpdateOptions {
        p4_dir: p4_dir.to_path_buf(),
        p3_dir: ops.p3_dir.clone(),
        ffx00_path: ops.ffx00.clone(),
        boot1_path: ops.boot1.clone(),
        auth: ops.write_auth(),
        bundle_path: bundle_swap2.to_path_buf(),
        expected_stock_sha256: Some(stock_sha),
        allow_p3_overlay_refresh: true,
    })
    .unwrap();
    let fl = swap2.mzd_boot_flash.unwrap();
    assert!(!fl.skipped_identical);
    assert!(
        fl.step1_reverted_to_stock_first,
        "3-step Stock-first rule MUST revert Sector 0 to Stock BEFORE writing new Stage 1 tail!"
    );
}

fn make_lifecycle_cpio_bytes() -> (Vec<u8>, Vec<u8>) {
    let os_a = crate::cpio::build_newc_archive(&[crate::cpio::CpioEntry {
        name: "bin/init",
        mode: crate::cpio::CPIO_MODE_REG_EXEC,
        data: b"#!/bin/sh\necho Greenlight 0.4.0\n",
    }])
    .unwrap();
    let os_b = crate::cpio::build_newc_archive(&[crate::cpio::CpioEntry {
        name: "bin/init",
        mode: crate::cpio::CPIO_MODE_REG_EXEC,
        data: b"#!/bin/sh\necho MyOS 1.0\n",
    }])
    .unwrap();
    (os_a, os_b)
}

fn build_lifecycle_mzd_triplet(
    root: &Path,
) -> (std::path::PathBuf, std::path::PathBuf, std::path::PathBuf) {
    let (os_a_cpio, os_b_cpio) = make_lifecycle_cpio_bytes();
    let (s1_v1, ov_v1) = make_synthetic_boot_pair("e2e-v1", 0, 0x11);
    let (s1_v2, ov_v2) = make_synthetic_boot_pair("e2e-v2", 1, 0x55);
    let ei_v1 = make_synthetic_early_init_zst("e2e-v1");
    let ei_v2 = make_synthetic_early_init_zst("e2e-v2");
    let b_inst = build_test_mzd_bundle(
        &root.join("greenlight-0.4.0.mzd"),
        &TestMzdBundleSpec::two_stage(
            "greenlight",
            "Greenlight",
            "0.4.0",
            os_a_cpio.clone(),
            s1_v1.clone(),
            ov_v1.clone(),
            ei_v1.clone(),
        ),
    );
    let b_s1 = build_test_mzd_bundle(
        &root.join("myos-1.0.mzd"),
        &TestMzdBundleSpec::two_stage("myos", "MyOS", "1.0", os_b_cpio, s1_v1, ov_v1, ei_v1),
    );
    let b_s2 = build_test_mzd_bundle(
        &root.join("greenlight-0.5.0.mzd"),
        &TestMzdBundleSpec::two_stage(
            "greenlight",
            "Greenlight",
            "0.5.0",
            os_a_cpio,
            s1_v2,
            ov_v2,
            ei_v2,
        ),
    );
    (b_inst, b_s1, b_s2)
}

#[test]
fn full_path_a_lifecycle_shrink_ab_swap_three_step_overwrite_power_cut_resume_and_0byte_uninstall()
{
    let root = std::env::temp_dir().join(format!("mzd-path-a-e2e-{}", std::process::id()));
    let _ = fs::remove_dir_all(&root);
    fs::create_dir_all(&root).unwrap();

    let factory_layout = FactoryMbrLayout::hardware_factory();
    let factory_mbr = make_synthetic_factory_mbr(&factory_layout);
    let mbr_file = root.join("mmcblk0.mbr");
    fs::write(&mbr_file, factory_mbr).unwrap();
    let ffx00 = root.join("ffx00.img");
    let (factory_s0, stock_sha) = make_synthetic_ffx00(&ffx00);
    let boot1 = root.join("mmcblk0boot1.img");
    fs::write(&boot1, vec![0x00u8; 512 * 1024]).unwrap();

    let p1_dir = root.join("p1_resources");
    fs::create_dir_all(p1_dir.join("jci/fonts")).unwrap();
    fs::write(p1_dir.join("jci/fonts/mazda.ttf"), vec![0x42u8; 64 * 1024]).unwrap();
    fs::write(p1_dir.join("jci/version.txt"), b"74.00.324A-NA\n").unwrap();
    let orig_p1_hash = hash_dir_tree(&p1_dir, |_, _| {}).unwrap();

    let p3_dir = root.join("p3_stage2");
    let p4_dir = root.join("p4_os");
    let scratch_dir = root.join("usb_scratch");
    fs::create_dir_all(&p3_dir).unwrap();
    fs::create_dir_all(&p4_dir).unwrap();
    fs::create_dir_all(&scratch_dir).unwrap();

    let (bundle_install, bundle_swap1, bundle_swap2) = build_lifecycle_mzd_triplet(&root);

    let mut ops = MockPathAOps {
        disk: factory_layout.disk,
        scratch_dir: scratch_dir.clone(),
        mbr_file: mbr_file.clone(),
        p1_dir: p1_dir.clone(),
        p3_dir: p3_dir.clone(),
        p4_dir: Some(p4_dir.clone()),
        ffx00: ffx00.clone(),
        boot1: boot1.clone(),
        p1_format_calls: 0,
        p1_fsck_calls: 0,
        p3_format_calls: 0,
        p4_format_calls: 0,
        progress_events: Vec::new(),
        events: std::cell::RefCell::new(Vec::new()),
        fail_sync_on_stage: None,
    };

    // 1. First-time install with simulated power cut right after MBR patch, then automatic resume!
    let mut install_opts = PathAInstallOptions {
        scratch_dir: scratch_dir.clone(),
        scratch_kind: ScratchMediaKind::UsbDrive,
        min_scratch_free_bytes: 1024 * 1024,
        policy: ShrinkPolicy::default(),
        bundle_path: bundle_install,
        expected_stock_sha256: Some(stock_sha),
        stop_after_stage_for_test: Some(RecoveryStage::InstallMbrPatched),
    };
    let cut_rep = execute_path_a_install_or_resume(&mut ops, &install_opts).unwrap();
    assert_eq!(cut_rep.resumed_from, None);
    assert!(!cut_rep.recovery_cleaned);
    assert!(scratch_dir.join("MZD_RECOVERY/p1-backup.tar").is_file());
    fs::remove_dir_all(&p1_dir).unwrap();
    fs::create_dir_all(&p1_dir).unwrap();

    install_opts.stop_after_stage_for_test = None;
    let inst_rep = execute_path_a_install_or_resume(&mut ops, &install_opts).unwrap();
    assert_eq!(
        inst_rep.resumed_from,
        Some(RecoveryStage::InstallMbrPatched)
    );
    assert!(inst_rep.recovery_cleaned);
    assert!(!scratch_dir.join("MZD_RECOVERY").exists());
    assert_eq!(inst_rep.p1_tree_sha256, orig_p1_hash.tree_sha256);
    assert_eq!(ops.p1_fsck_calls, 1);
    assert_eq!(
        hash_dir_tree(&p1_dir, |_, _| {}).unwrap().tree_sha256,
        orig_p1_hash.tree_sha256
    );
    let installed_mbr = read_prefix_512(&mbr_file).unwrap();
    assert_eq!(&installed_mbr[462..478], &factory_mbr[462..478]);
    assert_ne!(installed_mbr, factory_mbr);
    assert_install_sync_barrier_order(&ops.events.borrow());
    ops.events.borrow_mut().clear();

    // 2. Thrash-free single-slot update & 3-step Stage 1 upgrade
    verify_lifecycle_swaps_and_stage1_upgrade(
        &ops,
        &p4_dir,
        &bundle_swap1,
        &bundle_swap2,
        stock_sha,
    );

    // 3. Option 2A uninstall with simulated power cut right after Sector 0 restored, then resume!
    let mut uninst_opts = PathAUninstallOptions {
        scratch_dir: scratch_dir.clone(),
        scratch_kind: ScratchMediaKind::SdCard,
        min_scratch_free_bytes: 1024 * 1024,
        os_name: "Greenlight 0.5.0".to_string(),
        expected_stock_sha256: Some(stock_sha),
        stock_toob_fallback: None,
        stop_after_stage_for_test: Some(RecoveryStage::UninstallSector0Restored),
    };
    let ucut = execute_path_a_uninstall_or_resume(&mut ops, &uninst_opts).unwrap();
    assert!(!ucut.recovery_cleaned);
    assert_eq!(read_prefix_512(&ffx00).unwrap(), factory_s0);

    uninst_opts.stop_after_stage_for_test = None;
    let urep = execute_path_a_uninstall_or_resume(&mut ops, &uninst_opts).unwrap();
    assert_eq!(
        urep.resumed_from,
        Some(RecoveryStage::UninstallSector0Restored)
    );
    assert!(urep.boot1_scrubbed);
    assert!(urep.recovery_cleaned);
    assert!(!scratch_dir.join("MZD_RECOVERY").exists());

    assert_factory_zero_diff(&ops, &factory_mbr, &factory_s0, stock_sha, &orig_p1_hash);
    assert_uninstall_sync_barrier_order(&ops.events.borrow());
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn resume_from_install_backup_p1_verified_with_already_patched_mbr_and_fail_closed_sync_barrier() {
    let root = std::env::temp_dir().join(format!("mzd-path-a-sync-{}", std::process::id()));
    let _ = fs::remove_dir_all(&root);
    fs::create_dir_all(&root).unwrap();

    let factory_layout = FactoryMbrLayout::hardware_factory();
    let factory_mbr = make_synthetic_factory_mbr(&factory_layout);
    let mbr_file = root.join("mmcblk0.mbr");
    fs::write(&mbr_file, factory_mbr).unwrap();
    let ffx00 = root.join("ffx00.img");
    let (_factory_s0, stock_sha) = make_synthetic_ffx00(&ffx00);
    let boot1 = root.join("mmcblk0boot1.img");
    fs::write(&boot1, vec![0x00u8; 512 * 1024]).unwrap();

    let p1_dir = root.join("p1_resources");
    fs::create_dir_all(p1_dir.join("jci/fonts")).unwrap();
    fs::write(p1_dir.join("jci/fonts/mazda.ttf"), vec![0x7Au8; 32 * 1024]).unwrap();
    let orig_p1_hash = hash_dir_tree(&p1_dir, |_, _| {}).unwrap();

    let p3_dir = root.join("p3_stage2");
    let p4_dir = root.join("p4_os");
    let scratch_dir = root.join("usb_scratch");
    fs::create_dir_all(&p3_dir).unwrap();
    fs::create_dir_all(&p4_dir).unwrap();
    fs::create_dir_all(&scratch_dir).unwrap();

    let os_cpio = crate::cpio::build_newc_archive(&[crate::cpio::CpioEntry {
        name: "bin/init",
        mode: crate::cpio::CPIO_MODE_REG_EXEC,
        data: b"#!/bin/sh\necho OS\n",
    }])
    .unwrap();
    let (s1_sync, ov_sync) = make_synthetic_boot_pair("sync", 0, 0x33);
    let ei_sync = make_synthetic_early_init_zst("sync");
    let sync_bundle = build_test_mzd_bundle(
        &root.join("sync.mzd"),
        &TestMzdBundleSpec::two_stage(
            "greenlight",
            "Greenlight",
            "0.5.0",
            os_cpio,
            s1_sync,
            ov_sync,
            ei_sync,
        ),
    );

    let mut install_opts = PathAInstallOptions {
        scratch_dir: scratch_dir.clone(),
        scratch_kind: ScratchMediaKind::UsbDrive,
        min_scratch_free_bytes: 1024 * 1024,
        policy: ShrinkPolicy::default(),
        bundle_path: sync_bundle,
        expected_stock_sha256: Some(stock_sha),
        stop_after_stage_for_test: None,
    };

    // 1. Fail-closed sync barrier: if `sync_scratch_media` fails at `InstallBackupP1Verified`,
    //    we MUST abort BEFORE `write_mbr_and_verify()` touches eMMC!
    let mut ops = MockPathAOps {
        disk: factory_layout.disk,
        scratch_dir: scratch_dir.clone(),
        mbr_file: mbr_file.clone(),
        p1_dir: p1_dir.clone(),
        p3_dir: p3_dir.clone(),
        p4_dir: Some(p4_dir.clone()),
        ffx00: ffx00.clone(),
        boot1: boot1.clone(),
        p1_format_calls: 0,
        p1_fsck_calls: 0,
        p3_format_calls: 0,
        p4_format_calls: 0,
        progress_events: Vec::new(),
        events: std::cell::RefCell::new(Vec::new()),
        fail_sync_on_stage: Some(RecoveryStage::InstallBackupP1Verified),
    };
    let sync_err = execute_path_a_install_or_resume(&mut ops, &install_opts)
        .expect_err("failed scratch sync MUST abort before eMMC MBR write");
    assert!(matches!(sync_err, OptionA2Error::Io(_)));
    assert!(
        !ops.events
            .borrow()
            .iter()
            .any(|e| matches!(e, MockOpEvent::WriteMbr))
    );
    assert_eq!(read_prefix_512(&mbr_file).unwrap(), factory_mbr);

    // 2. Power cut 1 ms AFTER `write_mbr_and_verify()` committed p3 while USB journal is at
    //    `InstallBackupP1Verified`: PatchMbrForP3 MUST succeed idempotently!
    let _ = fs::remove_dir_all(scratch_dir.join(RECOVERY_DIR_NAME));
    ops.fail_sync_on_stage = None;
    ops.events.borrow_mut().clear();
    install_opts.stop_after_stage_for_test = Some(RecoveryStage::InstallMbrPatched);
    execute_path_a_install_or_resume(&mut ops, &install_opts).unwrap();

    let patched_mbr = read_prefix_512(&mbr_file).unwrap();
    assert_ne!(patched_mbr, factory_mbr);
    assert!(parse_factory_mbr_sector(&patched_mbr, factory_layout.disk).is_err());
    let jpath = scratch_dir
        .join(RECOVERY_DIR_NAME)
        .join(RECOVERY_JOURNAL_FILE);
    let mut j = load_recovery_journal(&jpath).unwrap();
    assert_eq!(j.stage, RecoveryStage::InstallMbrPatched);
    j.stage = RecoveryStage::InstallBackupP1Verified;
    save_recovery_journal_atomic(&jpath, &j).unwrap();

    fs::remove_dir_all(&p1_dir).unwrap();
    fs::create_dir_all(&p1_dir).unwrap();
    install_opts.stop_after_stage_for_test = None;
    let resumed = execute_path_a_install_or_resume(&mut ops, &install_opts)
        .expect("resuming from InstallBackupP1Verified with already-patched MBR must succeed");
    assert_eq!(
        resumed.resumed_from,
        Some(RecoveryStage::InstallBackupP1Verified)
    );
    assert!(resumed.recovery_cleaned);
    assert_eq!(resumed.p1_tree_sha256, orig_p1_hash.tree_sha256);
    assert_eq!(
        hash_dir_tree(&p1_dir, |_, _| {}).unwrap().tree_sha256,
        orig_p1_hash.tree_sha256
    );
    let final_mbr = read_prefix_512(&mbr_file).unwrap();
    assert_eq!(final_mbr, patched_mbr);
    assert_eq!(&final_mbr[462..478], &factory_mbr[462..478]);

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn option_2a_uninstall_reverts_four_partition_two_stage_mbr_bit_exact_with_inv05_order() {
    use mzd_boot_layout::two_stage_mbr::{patch_two_stage_mbr_sector, plan_two_stage_install};

    let root = std::env::temp_dir().join(format!("mzd-path-a-4part-revert-{}", std::process::id()));
    let _ = fs::remove_dir_all(&root);
    fs::create_dir_all(&root).unwrap();

    let factory_layout = FactoryMbrLayout::hardware_factory();
    let factory_mbr = make_synthetic_factory_mbr(&factory_layout);
    let two_stage_plan = plan_two_stage_install(
        &factory_layout,
        mzd_boot_layout::RegionProfile::Na.typical_resources_used_bytes(),
        &ShrinkPolicy::default(),
    )
    .expect("4-partition two-stage plan");
    let patched_4part_mbr =
        patch_two_stage_mbr_sector(&factory_mbr, &two_stage_plan, &ShrinkPolicy::default())
            .expect("patch 4-partition MBR");
    assert!(patched_4part_mbr[494..510].iter().any(|&b| b != 0));

    let mbr_file = root.join("mmcblk0.mbr");
    fs::write(&mbr_file, patched_4part_mbr).unwrap();
    let ffx00 = root.join("ffx00.img");
    let (factory_s0, stock_sha) = make_synthetic_ffx00(&ffx00);
    let boot1 = root.join("mmcblk0boot1.img");
    fs::write(&boot1, vec![0x5Au8; 512 * 1024]).unwrap();

    let p1_dir = root.join("p1_resources");
    fs::create_dir_all(p1_dir.join("jci/fonts")).unwrap();
    fs::write(p1_dir.join("jci/fonts/mazda.ttf"), vec![0x42u8; 32 * 1024]).unwrap();
    let orig_p1_hash = hash_dir_tree(&p1_dir, |_, _| {}).unwrap();

    let p3_dir = root.join("p3_stage2");
    fs::create_dir_all(p3_dir.join("mzd-boot/factory")).unwrap();
    write_atomic_regular_backup(&p3_dir.join(FACTORY_MBR_REL_PATH), &factory_mbr).unwrap();
    write_atomic_regular_backup(&p3_dir.join(FACTORY_SECTOR0_REL_PATH), &factory_s0).unwrap();

    let scratch_dir = root.join("usb_scratch");
    fs::create_dir_all(&scratch_dir).unwrap();

    let mut ops = MockPathAOps {
        disk: factory_layout.disk,
        scratch_dir: scratch_dir.clone(),
        mbr_file: mbr_file.clone(),
        p1_dir: p1_dir.clone(),
        p3_dir: p3_dir.clone(),
        p4_dir: None,
        ffx00: ffx00.clone(),
        boot1: boot1.clone(),
        p1_format_calls: 0,
        p1_fsck_calls: 0,
        p3_format_calls: 0,
        p4_format_calls: 0,
        progress_events: Vec::new(),
        events: std::cell::RefCell::new(Vec::new()),
        fail_sync_on_stage: None,
    };

    let rep = execute_path_a_uninstall_or_resume(
        &mut ops,
        &PathAUninstallOptions {
            scratch_dir: scratch_dir.clone(),
            scratch_kind: ScratchMediaKind::UsbDrive,
            min_scratch_free_bytes: 1024 * 1024,
            os_name: "Greenlight".to_string(),
            expected_stock_sha256: Some(stock_sha),
            stock_toob_fallback: None,
            stop_after_stage_for_test: None,
        },
    )
    .expect("4-partition Option 2A uninstall must succeed");

    let final_mbr = read_prefix_512(&mbr_file).unwrap();
    assert_eq!(final_mbr, factory_mbr);
    assert!(final_mbr[478..510].iter().all(|&b| b == 0));
    assert_eq!(rep.restored_p1_tree_sha256, orig_p1_hash.tree_sha256);
    assert!(rep.boot1_scrubbed);
    assert!(rep.recovery_cleaned);
    assert!(!scratch_dir.join(RECOVERY_DIR_NAME).exists());

    let evs = ops.events.borrow();
    let first_ffx = evs
        .iter()
        .position(|e| matches!(e, MockOpEvent::Ffx00PathRequested { .. }))
        .expect("ffx00 Sector 0 restore event");
    let write_mbr = evs
        .iter()
        .position(|e| matches!(e, MockOpEvent::WriteMbr))
        .expect("MBR restore event");
    assert!(
        first_ffx < write_mbr,
        "INV-05 violated: /dev/ffx00 Sector 0 MUST be restored BEFORE writing factory MBR"
    );
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn upfront_preflight_refuses_dirty_boot1_and_bad_p1_with_zero_orphan_journal() {
    let root =
        std::env::temp_dir().join(format!("mzd-path-a-upfront-guards-{}", std::process::id()));
    let _ = fs::remove_dir_all(&root);
    let scratch_dir = root.join("usb_scratch");
    let p1_dir = root.join("p1");
    let p3_dir = root.join("p3");
    let p4_dir = root.join("p4");
    fs::create_dir_all(&scratch_dir).unwrap();
    fs::create_dir_all(&p1_dir).unwrap();
    fs::create_dir_all(&p3_dir).unwrap();
    fs::create_dir_all(&p4_dir).unwrap();
    fs::write(p1_dir.join("app.dat"), vec![0x11u8; 8192]).unwrap();

    let factory_layout = FactoryMbrLayout::hardware_factory();
    let factory_mbr = make_synthetic_factory_mbr(&factory_layout);
    let mbr_file = root.join("mmcblk0.mbr");
    fs::write(&mbr_file, factory_mbr).unwrap();
    let ffx00 = root.join("ffx00.img");
    let (factory_s0, stock_sha) = make_synthetic_ffx00(&ffx00);

    let boot1 = root.join("mmcblk0boot1.img");
    let mut dirty_boot1 = vec![0u8; 1024 * 1024];
    dirty_boot1[0..4].copy_from_slice(&[0xDE, 0xAD, 0xBE, 0xEF]);
    fs::write(&boot1, &dirty_boot1).unwrap();

    let (s1_up, ov_up) = make_synthetic_boot_pair("upfront", 0, 0x42);
    let ei_up = make_synthetic_early_init_zst("upfront");
    let os_cpio = crate::cpio::build_newc_archive(&[crate::cpio::CpioEntry {
        name: "init",
        mode: crate::cpio::CPIO_MODE_REG_EXEC,
        data: b"#!/bin/sh\n",
    }])
    .unwrap();
    let upfront_bundle = build_test_mzd_bundle(
        &root.join("upfront.mzd"),
        &TestMzdBundleSpec::two_stage(
            "greenlight",
            "Greenlight",
            "1.0.0",
            os_cpio,
            s1_up,
            ov_up,
            ei_up,
        ),
    );

    let mut ops = MockPathAOps {
        disk: factory_layout.disk,
        scratch_dir: scratch_dir.clone(),
        mbr_file: mbr_file.clone(),
        p1_dir: p1_dir.clone(),
        p3_dir: p3_dir.clone(),
        p4_dir: Some(p4_dir.clone()),
        ffx00: ffx00.clone(),
        boot1: boot1.clone(),
        p1_format_calls: 0,
        p1_fsck_calls: 0,
        p3_format_calls: 0,
        p4_format_calls: 0,
        progress_events: Vec::new(),
        events: std::cell::RefCell::new(Vec::new()),
        fail_sync_on_stage: None,
    };

    let opts = PathAInstallOptions {
        scratch_dir: scratch_dir.clone(),
        scratch_kind: ScratchMediaKind::UsbDrive,
        min_scratch_free_bytes: 1024 * 1024,
        policy: ShrinkPolicy::default(),
        bundle_path: upfront_bundle,
        expected_stock_sha256: Some(stock_sha),
        stop_after_stage_for_test: None,
    };

    // 1. Guard #1: Dirty non-zero boot1 refuses BEFORE creating MZD_RECOVERY/journal.toml!
    let err_b1 = execute_path_a_install_or_resume(&mut ops, &opts)
        .expect_err("dirty boot1 must be refused before journal creation");
    assert!(matches!(err_b1, OptionA2Error::SafetyInterlock(_)));
    assert!(!scratch_dir.join(RECOVERY_DIR_NAME).exists());
    assert_eq!(read_prefix_512(&mbr_file).unwrap(), factory_mbr);
    assert_eq!(read_prefix_512(&ffx00).unwrap(), factory_s0);

    // 2. Guard #4: Clean boot1 + bad p1 refuses BEFORE creating MZD_RECOVERY/journal.toml!
    fs::write(&boot1, vec![0u8; 1024 * 1024]).unwrap();
    ops.p1_dir = root.join("missing_p1");
    let err_p1 = execute_path_a_install_or_resume(&mut ops, &opts)
        .expect_err("unreadable p1 must be refused before journal creation");
    assert!(matches!(
        err_p1,
        OptionA2Error::Io(_) | OptionA2Error::InvalidInput(_) | OptionA2Error::SafetyInterlock(_)
    ));
    assert!(!scratch_dir.join(RECOVERY_DIR_NAME).exists());
    assert_eq!(read_prefix_512(&mbr_file).unwrap(), factory_mbr);
    assert_eq!(read_prefix_512(&ffx00).unwrap(), factory_s0);
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn upfront_preflight_refuses_corrupt_or_tampered_rootfs_source_with_zero_writes() {
    let root = std::env::temp_dir().join(format!(
        "mzd-path-a-upfront-rootfs-guard-{}",
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&root);
    let scratch_dir = root.join("usb_scratch");
    let p1_dir = root.join("p1");
    let p3_dir = root.join("p3");
    let p4_dir = root.join("p4");
    fs::create_dir_all(&scratch_dir).unwrap();
    fs::create_dir_all(&p1_dir).unwrap();
    fs::create_dir_all(&p3_dir).unwrap();
    fs::create_dir_all(&p4_dir).unwrap();
    fs::write(p1_dir.join("app.dat"), vec![0x11u8; 8192]).unwrap();

    let factory_layout = FactoryMbrLayout::hardware_factory();
    let factory_mbr = make_synthetic_factory_mbr(&factory_layout);
    let mbr_file = root.join("mmcblk0.mbr");
    fs::write(&mbr_file, factory_mbr).unwrap();
    let ffx00 = root.join("ffx00.img");
    let (factory_s0, stock_sha) = make_synthetic_ffx00(&ffx00);
    let boot1 = root.join("mmcblk0boot1.img");
    fs::write(&boot1, vec![0u8; 1024 * 1024]).unwrap();

    let (s1_rg, ov_rg) = make_synthetic_boot_pair("rootfs-guard", 0, 0x43);
    let ei_rg = make_synthetic_early_init_zst("rootfs-guard");
    let mut ops = MockPathAOps {
        disk: factory_layout.disk,
        scratch_dir: scratch_dir.clone(),
        mbr_file: mbr_file.clone(),
        p1_dir,
        p3_dir,
        p4_dir: Some(p4_dir),
        ffx00: ffx00.clone(),
        boot1: boot1.clone(),
        p1_format_calls: 0,
        p1_fsck_calls: 0,
        p3_format_calls: 0,
        p4_format_calls: 0,
        progress_events: Vec::new(),
        events: std::cell::RefCell::new(Vec::new()),
        fail_sync_on_stage: None,
    };

    let make_opts = |bundle_path: std::path::PathBuf| PathAInstallOptions {
        scratch_dir: scratch_dir.clone(),
        scratch_kind: ScratchMediaKind::UsbDrive,
        min_scratch_free_bytes: 1024 * 1024,
        policy: ShrinkPolicy::default(),
        bundle_path,
        expected_stock_sha256: Some(stock_sha),
        stop_after_stage_for_test: None,
    };

    // 1. Corrupt/gzip os/initramfs.cpio.gz fails BEFORE creating MZD_RECOVERY/journal.toml or mutating eMMC!
    let mut gz_spec = TestMzdBundleSpec::two_stage(
        "greenlight",
        "Greenlight",
        "2.0.0",
        b"\x1f\x8b\x08\x00NOT_ZSTD_CPIO".to_vec(),
        s1_rg.clone(),
        ov_rg.clone(),
        ei_rg.clone(),
    );
    gz_spec.initramfs_name = "os/initramfs.cpio.gz";
    let bad_gz_bundle = build_test_mzd_bundle(&root.join("live-only.mzd"), &gz_spec);
    let err_gz = execute_path_a_install_or_resume(&mut ops, &make_opts(bad_gz_bundle))
        .expect_err("gzip initramfs must fail in upfront preflight");
    assert!(matches!(
        err_gz,
        OptionA2Error::InvalidInput(_) | OptionA2Error::IntegrityMismatch(_)
    ));
    assert!(!scratch_dir.join(RECOVERY_DIR_NAME).exists());
    assert_eq!(ops.p1_format_calls, 0);
    assert_eq!(read_prefix_512(&mbr_file).unwrap(), factory_mbr);
    assert_eq!(read_prefix_512(&ffx00).unwrap(), factory_s0);

    // 2. Valid unified CPIO with tampered SHA-256 fails BEFORE creating MZD_RECOVERY/journal.toml!
    let raw_cpio = crate::cpio::build_newc_archive(&[crate::cpio::CpioEntry {
        name: "bin/init",
        mode: crate::cpio::CPIO_MODE_REG_EXEC,
        data: b"#!/bin/sh\n",
    }])
    .unwrap();
    let mut bad_sha_spec = TestMzdBundleSpec::two_stage(
        "greenlight",
        "Greenlight",
        "2.0.0",
        raw_cpio,
        s1_rg,
        ov_rg,
        ei_rg,
    );
    bad_sha_spec.initramfs_manifest_sha_override = Some(Digest([0xAA; 32]));
    let bad_sha_bundle = build_test_mzd_bundle(&root.join("bad-sha.mzd"), &bad_sha_spec);
    let err_sha = execute_path_a_install_or_resume(&mut ops, &make_opts(bad_sha_bundle))
        .expect_err("tampered initramfs SHA-256 must fail in upfront preflight");
    assert!(matches!(err_sha, OptionA2Error::IntegrityMismatch(_)));
    assert!(!scratch_dir.join(RECOVERY_DIR_NAME).exists());
    assert_eq!(ops.p1_format_calls, 0);
    assert_eq!(read_prefix_512(&mbr_file).unwrap(), factory_mbr);
    assert_eq!(read_prefix_512(&ffx00).unwrap(), factory_s0);
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn post_up_restore_factory_preserves_live_newer_stock_sector0_and_scrubs_orphaned_tail() {
    use crate::mzf1::ensure_mzf1_anchor;
    use mzd_boot_layout::two_stage_mbr::{patch_two_stage_mbr_sector, plan_two_stage_install};
    use std::io::{Read, Seek, SeekFrom};

    let root = std::env::temp_dir().join(format!(
        "mzd-path-a-post-up-restore-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let _ = fs::remove_dir_all(&root);
    fs::create_dir_all(&root).unwrap();

    let factory_layout = FactoryMbrLayout::hardware_factory();
    let factory_mbr = make_synthetic_factory_mbr(&factory_layout);
    let plan = plan_two_stage_install(
        &factory_layout,
        mzd_boot_layout::RegionProfile::Na.typical_resources_used_bytes(),
        &ShrinkPolicy::default(),
    )
    .unwrap();
    let mbr_file = root.join("mmcblk0.mbr");
    fs::write(
        &mbr_file,
        patch_two_stage_mbr_sector(&factory_mbr, &plan, &ShrinkPolicy::default()).unwrap(),
    )
    .unwrap();

    let (stale_s0, stale_stock_sha) = make_synthetic_ffx00(&root.join("stale_ffx00.img"));
    let boot1 = root.join("mmcblk0boot1.img");
    fs::write(&boot1, vec![0xffu8; 1024 * 1024]).unwrap();
    ensure_mzf1_anchor(&boot1, &stale_s0, stale_stock_sha, true, false).unwrap();

    let ffx00 = root.join("ffx00.img");
    let (newer_s0, newer_stock_sha, newer_layout) = super::make_synthetic_newer_post_up_ffx00(
        &ffx00,
        b"console=ttymxc1,115200\0\0",
        0x55,
        0xAB,
    );
    assert_ne!(newer_s0, stale_s0);
    assert_eq!(newer_layout.stock_protected_end_excl, 7_791);

    let p1_dir = root.join("p1");
    fs::create_dir_all(p1_dir.join("jci/fonts")).unwrap();
    fs::write(p1_dir.join("jci/fonts/new_up.ttf"), vec![0x61u8; 16 * 1024]).unwrap();
    let orig_p1_hash = hash_dir_tree(&p1_dir, |_, _| {}).unwrap();

    let p3_dir = root.join("p3");
    fs::create_dir_all(p3_dir.join("mzd-boot/factory")).unwrap();
    write_atomic_regular_backup(&p3_dir.join(FACTORY_MBR_REL_PATH), &factory_mbr).unwrap();
    write_atomic_regular_backup(&p3_dir.join(FACTORY_SECTOR0_REL_PATH), &stale_s0).unwrap();

    let scratch_dir = root.join("usb_scratch");
    fs::create_dir_all(&scratch_dir).unwrap();
    let mut ops = MockPathAOps {
        disk: factory_layout.disk,
        scratch_dir: scratch_dir.clone(),
        mbr_file: mbr_file.clone(),
        p1_dir,
        p3_dir,
        p4_dir: None,
        ffx00: ffx00.clone(),
        boot1: boot1.clone(),
        p1_format_calls: 0,
        p1_fsck_calls: 0,
        p3_format_calls: 0,
        p4_format_calls: 0,
        progress_events: Vec::new(),
        events: std::cell::RefCell::new(Vec::new()),
        fail_sync_on_stage: None,
    };

    let rep = execute_path_a_uninstall_or_resume(
        &mut ops,
        &PathAUninstallOptions {
            scratch_dir,
            scratch_kind: ScratchMediaKind::UsbDrive,
            min_scratch_free_bytes: 1024 * 1024,
            os_name: "Greenlight".to_string(),
            expected_stock_sha256: None,
            stock_toob_fallback: None,
            stop_after_stage_for_test: None,
        },
    )
    .expect("post-.up Restore Factory must preserve live newer Stock Sector 0");

    assert_eq!(read_prefix_512(&ffx00).unwrap(), newer_s0);
    let mut f = fs::File::open(&ffx00).unwrap();
    let mut stock_after = vec![0u8; ((newer_layout.stock_protected_end_excl - 1) as usize) * 512];
    f.seek(SeekFrom::Start(512)).unwrap();
    f.read_exact(&mut stock_after).unwrap();
    assert_eq!(Sha256::hash_bytes(&stock_after), newer_stock_sha);

    let mut tail_after = vec![
        0u8;
        ((newer_layout.max_end_sector_excl - newer_layout.stock_protected_end_excl)
            as usize)
            * 512
    ];
    f.seek(SeekFrom::Start(
        u64::from(newer_layout.stock_protected_end_excl) * 512,
    ))
    .unwrap();
    f.read_exact(&mut tail_after).unwrap();
    assert!(tail_after.iter().all(|&b| b == FFX_ERASED_FILL_BYTE));
    assert_eq!(read_prefix_512(&mbr_file).unwrap(), factory_mbr);
    assert_eq!(rep.restored_p1_tree_sha256, orig_p1_hash.tree_sha256);
    assert!(rep.boot1_scrubbed);
    assert!(fs::read(&boot1).unwrap().iter().all(|&b| b == 0xff));
    let _ = fs::remove_dir_all(&root);
}
