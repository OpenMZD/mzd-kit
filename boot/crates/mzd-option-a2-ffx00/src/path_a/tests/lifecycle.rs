// SPDX-License-Identifier: GPL-3.0-or-later
//! End-to-end Path A lifecycle, power-cut resume, sync-barrier ordering, and upfront guard tests.

use super::{
    MockOpEvent, MockPathAOps, make_synthetic_factory_mbr, make_synthetic_ffx00,
    make_synthetic_two_stage_payload,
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
    os_a_dir: &Path,
    os_b_dir: &Path,
    ts_v1: &TwoStagePayloadSpec,
    ts_v2: &TwoStagePayloadSpec,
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
        os_spec: OsInstallSpec {
            os_id: Some("myos".to_string()),
            os_name: "MyOS".to_string(),
            os_version: Some("1.0".to_string()),
            rootfs_source: RootfsSource::Directory(os_b_dir.to_path_buf()),
            cmdline: None,
        },
        slot_kernel_path: ts_v1.slot_kernel_path.clone(),
        slot_dtb_path: ts_v1.slot_dtb_path.clone(),
        slot_initramfs_path: ts_v1.slot_initramfs_path.clone(),
        slot_cmdline: ts_v1.slot_cmdline.clone(),
        stage1_bin_path: Some(ts_v1.stage1_bin_path.clone()),
        expected_stage1_sha256: ts_v1.expected_stage1_sha256,
        stage2_overlay_path: Some(ts_v1.stage2_overlay_path.clone()),
        expected_stage2_overlay_sha256: ts_v1.expected_stage2_overlay_sha256,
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
        os_spec: OsInstallSpec {
            os_id: Some("greenlight".to_string()),
            os_name: "Greenlight".to_string(),
            os_version: Some("0.5.0".to_string()),
            rootfs_source: RootfsSource::Directory(os_a_dir.to_path_buf()),
            cmdline: None,
        },
        slot_kernel_path: ts_v2.slot_kernel_path.clone(),
        slot_dtb_path: ts_v2.slot_dtb_path.clone(),
        slot_initramfs_path: ts_v2.slot_initramfs_path.clone(),
        slot_cmdline: ts_v2.slot_cmdline.clone(),
        stage1_bin_path: Some(ts_v2.stage1_bin_path.clone()),
        expected_stage1_sha256: ts_v2.expected_stage1_sha256,
        stage2_overlay_path: Some(ts_v2.stage2_overlay_path.clone()),
        expected_stage2_overlay_sha256: ts_v2.expected_stage2_overlay_sha256,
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

    let os_a_dir = root.join("os_a_src");
    fs::create_dir_all(os_a_dir.join("bin")).unwrap();
    fs::write(
        os_a_dir.join("bin/init"),
        b"#!/bin/sh\necho Greenlight 0.4.0\n",
    )
    .unwrap();
    let os_b_dir = root.join("os_b_src");
    fs::create_dir_all(os_b_dir.join("bin")).unwrap();
    fs::write(os_b_dir.join("bin/init"), b"#!/bin/sh\necho MyOS 1.0\n").unwrap();

    let ts_v1 = make_synthetic_two_stage_payload(&root, "e2e-v1", 0, 0x11, stock_sha);
    let ts_v2 = make_synthetic_two_stage_payload(&root, "e2e-v2", 1, 0x55, stock_sha);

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
        os_spec: OsInstallSpec {
            os_id: Some("greenlight".to_string()),
            os_name: "Greenlight".to_string(),
            os_version: Some("0.4.0".to_string()),
            rootfs_source: RootfsSource::Directory(os_a_dir.clone()),
            cmdline: None,
        },
        two_stage: ts_v1.clone(),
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
        &ops, &p4_dir, &os_a_dir, &os_b_dir, &ts_v1, &ts_v2, stock_sha,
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

    let os_dir = root.join("os_src");
    fs::create_dir_all(os_dir.join("bin")).unwrap();
    fs::write(os_dir.join("bin/init"), b"#!/bin/sh\necho OS\n").unwrap();
    let ts_sync = make_synthetic_two_stage_payload(&root, "sync", 0, 0x33, stock_sha);

    let mut install_opts = PathAInstallOptions {
        scratch_dir: scratch_dir.clone(),
        scratch_kind: ScratchMediaKind::UsbDrive,
        min_scratch_free_bytes: 1024 * 1024,
        policy: ShrinkPolicy::default(),
        os_spec: OsInstallSpec {
            os_id: Some("greenlight".to_string()),
            os_name: "Greenlight".to_string(),
            os_version: Some("0.5.0".to_string()),
            rootfs_source: RootfsSource::Directory(os_dir),
            cmdline: None,
        },
        two_stage: ts_sync,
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

    let ts_upfront = make_synthetic_two_stage_payload(&root, "upfront", 0, 0x42, stock_sha);
    let os_dir = root.join("os_rootfs");
    fs::create_dir_all(&os_dir).unwrap();
    fs::write(os_dir.join("init"), b"#!/bin/sh\n").unwrap();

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
        os_spec: OsInstallSpec {
            os_id: Some("greenlight".to_string()),
            os_name: "Greenlight".to_string(),
            os_version: Some("1.0.0".to_string()),
            rootfs_source: RootfsSource::Directory(os_dir),
            cmdline: None,
        },
        two_stage: ts_upfront,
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
