// SPDX-License-Identifier: GPL-3.0-or-later
//! Real end-to-end `relrs` in-place CoW shrink -> 4-partition install -> power-cut idempotency ->
//! Zero-USB `relrs` in-place CoW grow Restore Factory integration tests on genuine RelFS v2.7.1
//! loopback images (zero fake RelFS mocks!).

use super::{
    LoopbackOpEvent, LoopbackPathAOps, TestMzdBundleSpec, build_real_relfs_p1_image,
    build_test_mzd_bundle, compact_test_factory_layout, compact_test_shrink_policy,
    make_synthetic_boot_pair, make_synthetic_early_init_zst, make_synthetic_factory_mbr,
    make_synthetic_ffx00,
};
use crate::path_a::*;
use crate::sha256::{Digest, Sha256};
use crate::{
    FFX_ERASED_FILL_BYTE, FFX00_TOTAL_SECTORS, LINUX7_KERNEL_START_SECTOR,
    LINUX7_MAX_END_SECTOR_EXCL, OptionA2Error, STOCK_PROTECTED_FIRST_SECTOR,
    STOCK_PROTECTED_SECTOR_COUNT, revert_to_factory_from_bytes, write_atomic_regular_backup,
};
use mzd_boot_layout::mzb1_io::{read_mzb1_from_boot1, update_mzb1_atomic_on_boot1};
use mzd_boot_layout::os_meta::{
    DefaultOs, FACTORY_MBR_REL_PATH, FACTORY_SECTOR0_REL_PATH, OS_NEXT_DIR_REL_PATH,
    OS_PREV_DIR_REL_PATH,
};
use mzd_boot_layout::two_stage_mbr::{patch_two_stage_mbr_sector, plan_two_stage_install};
use relrs::resize::{ResizeOptions, shrink_volume};
use relrs::volume::{FsEntry, Volume};
use std::fs;
use std::io::{Read, Seek, SeekFrom};
use std::os::unix::fs::FileExt;
use std::path::Path;

fn make_temp_test_root(tag: &str) -> std::path::PathBuf {
    let root = std::env::temp_dir().join(format!(
        "mzd-relrs-{tag}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let _ = fs::remove_dir_all(&root);
    fs::create_dir_all(&root).unwrap();
    root
}

fn assert_relfs_entries_identical(
    p1_img: &Path,
    expected_entries: &[FsEntry],
    expected_bytes: u64,
) {
    let mut vol = Volume::open(p1_img).expect("RelFS volume must open cleanly");
    assert!(
        !vol.has_corrupt_backup_slot,
        "backup Metaroot/JMET slot must remain clean"
    );
    assert_eq!(
        vol.backing_size_bytes,
        vol.master.volume_bytes(),
        "backing size MUST match MAST volume_bytes 1:1 (fsck.relfs -V:3 requirement)"
    );
    assert_eq!(vol.master.volume_bytes(), expected_bytes);
    let actual_entries = vol.entries().expect("walk RelFS entries");
    assert_eq!(
        actual_entries.len(),
        expected_entries.len(),
        "entry count must match"
    );
    for (act, exp) in actual_entries.iter().zip(expected_entries.iter()) {
        assert_eq!(act.path, exp.path);
        assert_eq!(act.entry_type, exp.entry_type);
        assert_eq!(act.mode_int, exp.mode_int);
        assert_eq!(act.size, exp.size);
        assert_eq!(
            act.sha256, exp.sha256,
            "file content SHA-256 mismatch for {}",
            act.path
        );
        assert_eq!(
            act.target, exp.target,
            "symlink target mismatch for {}",
            act.path
        );
    }
}

fn assert_factory_zero_diff(
    ops: &LoopbackPathAOps,
    factory_mbr: &[u8; 512],
    factory_s0: &[u8; 512],
    stock_sha: Digest,
    orig_entries: &[FsEntry],
    factory_p1_bytes: u64,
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
    assert_relfs_entries_identical(&ops.p1_img, orig_entries, factory_p1_bytes);
}

fn build_lifecycle_mzd_triplet(
    root: &Path,
) -> (std::path::PathBuf, std::path::PathBuf, std::path::PathBuf) {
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
            os_a.clone(),
            s1_v1.clone(),
            ov_v1.clone(),
            ei_v1.clone(),
        ),
    );
    let b_s1 = build_test_mzd_bundle(
        &root.join("myos-1.0.mzd"),
        &TestMzdBundleSpec::two_stage("myos", "MyOS", "1.0", os_b, s1_v1, ov_v1, ei_v1),
    );
    let b_s2 = build_test_mzd_bundle(
        &root.join("greenlight-0.5.0.mzd"),
        &TestMzdBundleSpec::two_stage(
            "greenlight",
            "Greenlight",
            "0.5.0",
            os_a,
            s1_v2,
            ov_v2,
            ei_v2,
        ),
    );
    (b_inst, b_s1, b_s2)
}

#[test]
fn real_relfs_end_to_end_shrink_install_swap_and_zero_usb_grow_restore() {
    let root = make_temp_test_root("e2e");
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
    fs::write(&boot1, vec![0x00u8; 512 * 1024]).unwrap();

    let p3_dir = root.join("p3_stage2");
    let p4_dir = root.join("p4_os");
    fs::create_dir_all(&p3_dir).unwrap();
    fs::create_dir_all(&p4_dir).unwrap();

    let (bundle_install, bundle_swap1, bundle_swap2) = build_lifecycle_mzd_triplet(&root);

    let mut ops = LoopbackPathAOps::new(
        factory_layout.disk,
        mbr_file.clone(),
        p1_img.clone(),
        p3_dir.clone(),
        Some(p4_dir.clone()),
        ffx00.clone(),
        boot1.clone(),
    );

    // 1. First-time Install: real `relrs` in-place CoW shrink (relocating tail extents!) ->
    //    4-part MBR commit -> strict 1:1 Volume::open verify -> p3 + p4 + MZB1 + MZF1 + Stage 1!
    let inst_rep = execute_path_a_install(
        &mut ops,
        &PathAInstallOptions {
            policy,
            bundle_path: bundle_install,
            expected_stock_sha256: Some(stock_sha),
        },
    )
    .expect("real relrs first-time install must succeed");

    assert!(!inst_rep.resumed_from_partial);
    assert!(
        inst_rep.p1_relocated_blocks >= 17,
        "tail file (16 blocks) + symlink (1 block) must genuinely CoW-relocate (got {})",
        inst_rep.p1_relocated_blocks
    );
    assert_eq!(inst_rep.p1_volume_bytes, inst_rep.p1_shrunk_sectors * 512);
    assert_eq!(inst_rep.p1_volume_bytes, 24 * 1024 * 1024);
    assert_relfs_entries_identical(&p1_img, &orig_entries, inst_rep.p1_volume_bytes);

    let installed_mbr = read_prefix_512(&mbr_file).unwrap();
    assert_eq!(
        &installed_mbr[462..478],
        &factory_mbr[462..478],
        "p2 must stay bit-exact immutable"
    );
    assert_ne!(installed_mbr, factory_mbr);

    assert_install_ordering(&ops.events);
    ops.events.clear();

    // 2. Thrash-free single-slot OS swap & 3-step Stage 1 upgrade never touch p1 or MBR!
    let p1_sha_before_swap = Sha256::hash_bytes(&fs::read(&p1_img).unwrap());
    update_mzb1_atomic_on_boot1(&boot1, true, |cur| {
        let mut next = cur.clone();
        next.default_os = DefaultOs::Stock;
        Ok(next)
    })
    .unwrap();
    let swap1 = execute_single_slot_update(&SingleSlotUpdateOptions {
        p4_dir: p4_dir.clone(),
        p3_dir: p3_dir.clone(),
        ffx00_path: ffx00.clone(),
        boot1_path: boot1.clone(),
        auth: ops.write_auth(),
        bundle_path: bundle_swap1,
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
        Sha256::hash_bytes(&fs::read(&p1_img).unwrap()),
        p1_sha_before_swap
    );
    assert_eq!(read_prefix_512(&mbr_file).unwrap(), installed_mbr);

    let swap2 = execute_single_slot_update(&SingleSlotUpdateOptions {
        p4_dir: p4_dir.clone(),
        p3_dir: p3_dir.clone(),
        ffx00_path: ffx00.clone(),
        boot1_path: boot1.clone(),
        auth: ops.write_auth(),
        bundle_path: bundle_swap2,
        expected_stock_sha256: Some(stock_sha),
        allow_p3_overlay_refresh: true,
    })
    .unwrap();
    assert!(swap2.mzd_boot_flash.unwrap().step1_reverted_to_stock_first);

    // 3. True Zero-USB Restore Factory (`INV-05`): /dev/ffx00 Sector 0 revert FIRST (< 5 ms) ->
    //    exact factory 2-part MBR -> relrs CoW grow -> strict 1:1 verify -> tail + boot1 scrub!
    let uninst_rep = execute_path_a_uninstall(
        &mut ops,
        &PathAUninstallOptions {
            expected_stock_sha256: Some(stock_sha),
            stock_toob_fallback: None,
        },
    )
    .expect("Zero-USB relrs grow Restore Factory must succeed");

    assert!(!uninst_rep.resumed_from_partial);
    assert_eq!(uninst_rep.p1_volume_bytes, factory_p1_bytes);
    assert!(uninst_rep.boot1_scrubbed);
    assert!(!uninst_rep.preserved_live_factory_sector0);
    assert!(read_mzb1_from_boot1(&boot1, true).unwrap().is_none());

    assert_uninstall_ordering(&ops.events, factory_p1_bytes);

    assert_factory_zero_diff(
        &ops,
        &factory_mbr,
        &factory_s0,
        stock_sha,
        &orig_entries,
        factory_p1_bytes,
    );
    let _ = fs::remove_dir_all(&root);
}

fn assert_install_ordering(events: &[LoopbackOpEvent]) {
    let pos_resize = events
        .iter()
        .position(|e| {
            matches!(
                e,
                LoopbackOpEvent::Progress(PathAProgressPhase::ResizingMazda, _)
            )
        })
        .expect("ResizingMazda progress");
    let pos_mbr = events
        .iter()
        .position(|e| matches!(e, LoopbackOpEvent::WriteMbr { .. }))
        .expect("install WriteMbr");
    let pos_p3 = events
        .iter()
        .position(|e| matches!(e, LoopbackOpEvent::FormatP3))
        .expect("FormatP3");
    assert!(pos_resize < pos_mbr && pos_mbr < pos_p3);
}

fn assert_uninstall_ordering(events: &[LoopbackOpEvent], factory_p1_bytes: u64) {
    let pos_umount = events
        .iter()
        .position(|e| matches!(e, LoopbackOpEvent::UnmountP3P4))
        .expect("UnmountP3P4");
    let pos_s0_revert = events
        .iter()
        .position(|e| {
            matches!(
                e,
                LoopbackOpEvent::Progress(PathAProgressPhase::UpdatingBootloader, _)
            )
        })
        .expect("UpdatingBootloader /dev/ffx00 Sector 0 revert first (INV-05)");
    let pos_mbr = events
        .iter()
        .position(|e| {
            matches!(
                e,
                LoopbackOpEvent::WriteMbr {
                    p1_bytes,
                    p3_sectors: 0,
                    p4_sectors: 0,
                    ffx00_is_factory_stock: true,
                } if *p1_bytes == factory_p1_bytes
            )
        })
        .expect("factory 2-part WriteMbr MUST observe /dev/ffx00 already reverted to FactoryStock");
    let pos_grow = events
        .iter()
        .position(|e| {
            matches!(
                e,
                LoopbackOpEvent::Progress(PathAProgressPhase::RestoringMazda, _)
            )
        })
        .expect("RestoringMazda grow progress");
    let pos_finalize = events
        .iter()
        .position(|e| {
            matches!(
                e,
                LoopbackOpEvent::Progress(PathAProgressPhase::Finalizing, _)
            )
        })
        .expect("Finalizing /dev/ffx00 tail + boot1 scrub");
    assert!(
        pos_umount < pos_s0_revert,
        "p3/p4 must unmount before Sector 0 revert"
    );
    assert!(
        pos_s0_revert < pos_mbr,
        "INV-05: /dev/ffx00 Sector 0 MUST revert to Stock BEFORE 2-part MBR deletes p3/p4"
    );
    assert!(
        pos_mbr < pos_grow,
        "factory MBR MUST commit BEFORE relrs grow"
    );
    assert!(
        pos_grow < pos_finalize,
        "p1 MUST be grown & verified BEFORE tail + boot1 scrub"
    );
}

fn simulate_step1_sector0_revert(
    ffx00: &Path,
    factory_s0: &[u8; 512],
    stock_sha: Digest,
    auth: WriteSafetyAuth,
) {
    revert_to_factory_from_bytes(
        ffx00,
        factory_s0,
        &crate::RevertOptions {
            expected_stock_sha256: Some(stock_sha),
            restore_erased_fill: false,
            boot1_path: None,
            scrub_boot1: false,
            dry_run: false,
            auth,
        },
    )
    .expect("simulate INV-05 Step 1 Sector 0 revert");
}

#[test]
fn power_cut_idempotency_after_relrs_block0_commit_and_after_mbr_commit_and_during_restore() {
    let root = make_temp_test_root("powercut");
    let factory_layout = compact_test_factory_layout();
    let policy = compact_test_shrink_policy();
    let factory_p1_bytes = factory_layout.p1.size_bytes(512).unwrap();
    let factory_mbr = make_synthetic_factory_mbr(&factory_layout);

    let mbr_file = root.join("mmcblk0.mbr");
    let p1_img = root.join("mmcblk0p1.relfs");
    let ffx00 = root.join("ffx00.img");
    let boot1 = root.join("mmcblk0boot1.img");
    let p3_dir = root.join("p3_stage2");
    let p4_dir = root.join("p4_os");
    fs::create_dir_all(&p3_dir).unwrap();
    fs::create_dir_all(&p4_dir).unwrap();

    let (bundle_install, _, _) = build_lifecycle_mzd_triplet(&root);

    // --- Case A: Power cut right AFTER `relrs` Block 0 shrink commit BEFORE 4-part MBR write! ---
    fs::write(&mbr_file, factory_mbr).unwrap();
    let orig_entries = build_real_relfs_p1_image(&p1_img, (factory_p1_bytes / 4096) as u32);
    let (factory_s0, stock_sha) = make_synthetic_ffx00(&ffx00);
    fs::write(&boot1, vec![0x00u8; 512 * 1024]).unwrap();

    let target_p1_bytes = 24 * 1024 * 1024u64;
    shrink_volume(
        &p1_img,
        target_p1_bytes,
        &ResizeOptions {
            dry_run: false,
            record_write_log: false,
            no_truncate: true,
        },
    )
    .expect("simulate pre-powercut relrs Block 0 commit");
    // Backing file is still 64 MiB (factory MBR untouched!), while MAST is already 24 MiB!
    assert_eq!(fs::metadata(&p1_img).unwrap().len(), factory_p1_bytes);
    assert_eq!(
        Volume::open(&p1_img).unwrap().master.volume_bytes(),
        target_p1_bytes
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
    let rep_a = execute_path_a_install(
        &mut ops,
        &PathAInstallOptions {
            policy,
            bundle_path: bundle_install.clone(),
            expected_stock_sha256: Some(stock_sha),
        },
    )
    .expect("idempotent install retry after Block 0 commit must succeed");
    assert!(rep_a.resumed_from_partial);
    assert_eq!(
        rep_a.p1_relocated_blocks, 0,
        "already-shrunk volume skips shrink"
    );
    assert_relfs_entries_identical(&p1_img, &orig_entries, target_p1_bytes);

    // --- Case B: Power cut right AFTER 4-part MBR commit BEFORE p3/p4/Stage 1 commit! ---
    // Reset ffx00 & boot1 to FactoryStock/blank, wipe p3/p4, keep shrunk p1 + 4-part MBR!
    let (_s0_b, stock_sha_b) = make_synthetic_ffx00(&ffx00);
    fs::write(&boot1, vec![0x00u8; 512 * 1024]).unwrap();
    fs::remove_dir_all(&p3_dir).unwrap();
    fs::remove_dir_all(&p4_dir).unwrap();
    fs::create_dir_all(&p3_dir).unwrap();
    fs::create_dir_all(&p4_dir).unwrap();
    ops.events.clear();

    let rep_b = execute_path_a_install(
        &mut ops,
        &PathAInstallOptions {
            policy,
            bundle_path: bundle_install,
            expected_stock_sha256: Some(stock_sha_b),
        },
    )
    .expect("idempotent install retry after 4-part MBR commit must succeed");
    assert!(rep_b.resumed_from_partial);
    assert!(
        !ops.events
            .iter()
            .any(|e| matches!(e, LoopbackOpEvent::WriteMbr { .. })),
        "already-committed 4-part MBR should not be rewritten"
    );
    assert_eq!(
        read_prefix_512(&p3_dir.join(FACTORY_MBR_REL_PATH)).unwrap(),
        factory_mbr,
        "reconstructed factory MBR written to p3 must be bit-exact"
    );
    assert_relfs_entries_identical(&p1_img, &orig_entries, target_p1_bytes);

    // --- Case C: Power cut AFTER INV-05 Step 1 (Sector 0 reverted to Stock) + Step 2
    //     (factory 2-part MBR restored) BEFORE relrs grow & tail/boot1 scrub! ---
    fs::remove_file(p3_dir.join(FACTORY_MBR_REL_PATH)).unwrap();
    simulate_step1_sector0_revert(&ffx00, &factory_s0, stock_sha_b, ops.write_auth());
    ops.write_mbr_and_verify(&factory_mbr).unwrap();
    assert_eq!(fs::metadata(&p1_img).unwrap().len(), factory_p1_bytes);
    assert_eq!(
        Volume::open(&p1_img).unwrap().master.volume_bytes(),
        target_p1_bytes
    );
    // Wipe p3 completely so Sector 0 is preserved from live Stock & boot1 fill from MZF1!
    fs::remove_dir_all(&p3_dir).unwrap();
    fs::create_dir_all(&p3_dir).unwrap();
    ops.events.clear();

    let rep_c = execute_path_a_uninstall(
        &mut ops,
        &PathAUninstallOptions {
            expected_stock_sha256: Some(stock_sha_b),
            stock_toob_fallback: None,
        },
    )
    .expect("idempotent Zero-USB Restore retry after Sector 0 + MBR restore must grow p1 & finish");
    assert!(rep_c.resumed_from_partial);
    assert!(rep_c.preserved_live_factory_sector0);
    assert!(rep_c.boot1_scrubbed);
    assert_factory_zero_diff(
        &ops,
        &factory_mbr,
        &factory_s0,
        stock_sha_b,
        &orig_entries,
        factory_p1_bytes,
    );
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn restore_factory_without_p3_mbr_file_reconstructs_exact_factory_mbr_matching_p2() {
    let root = make_temp_test_root("reconstruct-mbr");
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
    fs::write(&boot1, vec![0x00u8; 512 * 1024]).unwrap();
    let p3_dir = root.join("p3_stage2");
    let p4_dir = root.join("p4_os");
    fs::create_dir_all(&p3_dir).unwrap();
    fs::create_dir_all(&p4_dir).unwrap();
    let (bundle_install, _, _) = build_lifecycle_mzd_triplet(&root);

    let mut ops = LoopbackPathAOps::new(
        factory_layout.disk,
        mbr_file.clone(),
        p1_img.clone(),
        p3_dir.clone(),
        Some(p4_dir.clone()),
        ffx00.clone(),
        boot1.clone(),
    );
    execute_path_a_install(
        &mut ops,
        &PathAInstallOptions {
            policy,
            bundle_path: bundle_install,
            expected_stock_sha256: Some(stock_sha),
        },
    )
    .unwrap();

    // Remove p3's factory MBR & Sector 0 files (simulating unfinalized p3) ->
    // Restore Factory reconstructs MBR matching immutable p2 & resolves Sector 0 from MZF1!
    fs::remove_file(p3_dir.join(FACTORY_MBR_REL_PATH)).unwrap();
    fs::remove_file(p3_dir.join(FACTORY_SECTOR0_REL_PATH)).unwrap();

    let un_rep = execute_path_a_uninstall(
        &mut ops,
        &PathAUninstallOptions {
            expected_stock_sha256: Some(stock_sha),
            stock_toob_fallback: None,
        },
    )
    .expect("Restore Factory without p3 factory files must reconstruct MBR & use MZF1");
    assert!(!un_rep.resumed_from_partial);
    assert_factory_zero_diff(
        &ops,
        &factory_mbr,
        &factory_s0,
        stock_sha,
        &orig_entries,
        factory_p1_bytes,
    );
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn upfront_preflight_refuses_dirty_boot1_corrupt_relfs_backup_slot_and_bad_bundle_zero_writes() {
    let root = make_temp_test_root("upfront-guards");
    let factory_layout = compact_test_factory_layout();
    let policy = compact_test_shrink_policy();
    let factory_p1_bytes = factory_layout.p1.size_bytes(512).unwrap();
    let factory_mbr = make_synthetic_factory_mbr(&factory_layout);

    let mbr_file = root.join("mmcblk0.mbr");
    fs::write(&mbr_file, factory_mbr).unwrap();
    let p1_img = root.join("mmcblk0p1.relfs");
    let _orig_entries = build_real_relfs_p1_image(&p1_img, (factory_p1_bytes / 4096) as u32);
    let p1_orig_sha = Sha256::hash_bytes(&fs::read(&p1_img).unwrap());
    let ffx00 = root.join("ffx00.img");
    let (factory_s0, stock_sha) = make_synthetic_ffx00(&ffx00);
    let boot1 = root.join("mmcblk0boot1.img");
    let p3_dir = root.join("p3");
    let p4_dir = root.join("p4");
    fs::create_dir_all(&p3_dir).unwrap();
    fs::create_dir_all(&p4_dir).unwrap();

    let (s1_up, ov_up) = make_synthetic_boot_pair("upfront", 0, 0x42);
    let ei_up = make_synthetic_early_init_zst("upfront");
    let os_cpio = crate::cpio::build_newc_archive(&[crate::cpio::CpioEntry {
        name: "init",
        mode: crate::cpio::CPIO_MODE_REG_EXEC,
        data: b"#!/bin/sh\n",
    }])
    .unwrap();
    let good_bundle = build_test_mzd_bundle(
        &root.join("upfront.mzd"),
        &TestMzdBundleSpec::two_stage(
            "greenlight",
            "Greenlight",
            "1.0.0",
            os_cpio.clone(),
            s1_up.clone(),
            ov_up.clone(),
            ei_up.clone(),
        ),
    );

    // 1. Dirty non-zero boot1 fails closed with ZERO writes to any partition!
    let mut dirty_boot1 = vec![0u8; 512 * 1024];
    dirty_boot1[0..4].copy_from_slice(&[0xDE, 0xAD, 0xBE, 0xEF]);
    fs::write(&boot1, &dirty_boot1).unwrap();
    let mut ops = LoopbackPathAOps::new(
        factory_layout.disk,
        mbr_file.clone(),
        p1_img.clone(),
        p3_dir.clone(),
        Some(p4_dir.clone()),
        ffx00.clone(),
        boot1.clone(),
    );
    let err_b1 = execute_path_a_install(
        &mut ops,
        &PathAInstallOptions {
            policy,
            bundle_path: good_bundle.clone(),
            expected_stock_sha256: Some(stock_sha),
        },
    )
    .expect_err("dirty boot1 must be refused before any write");
    assert!(matches!(err_b1, OptionA2Error::SafetyInterlock(_)));
    assert!(!ops.writes_started);
    assert_eq!(Sha256::hash_bytes(&fs::read(&p1_img).unwrap()), p1_orig_sha);
    assert_eq!(read_prefix_512(&mbr_file).unwrap(), factory_mbr);
    assert_eq!(read_prefix_512(&ffx00).unwrap(), factory_s0);

    // 2. Clean boot1 + tampered initramfs SHA-256 fails closed with ZERO writes!
    fs::write(&boot1, vec![0u8; 512 * 1024]).unwrap();
    let mut bad_sha_spec = TestMzdBundleSpec::two_stage(
        "greenlight",
        "Greenlight",
        "2.0.0",
        os_cpio,
        s1_up,
        ov_up,
        ei_up,
    );
    bad_sha_spec.initramfs_manifest_sha_override = Some(Digest([0xAA; 32]));
    let bad_sha_bundle = build_test_mzd_bundle(&root.join("bad-sha.mzd"), &bad_sha_spec);
    let err_sha = execute_path_a_install(
        &mut ops,
        &PathAInstallOptions {
            policy,
            bundle_path: bad_sha_bundle,
            expected_stock_sha256: Some(stock_sha),
        },
    )
    .expect_err("tampered initramfs SHA-256 must fail in preflight");
    assert!(matches!(err_sha, OptionA2Error::IntegrityMismatch(_)));
    assert!(!ops.writes_started);
    assert_eq!(Sha256::hash_bytes(&fs::read(&p1_img).unwrap()), p1_orig_sha);

    // 3. Corrupt backup Metaroot slot (`vol.has_corrupt_backup_slot == true`) fails closed with ZERO writes!
    let meta1_block = Volume::open(&p1_img).unwrap().master.meta1_block;
    {
        let mut raw = fs::read(&p1_img).unwrap();
        raw[meta1_block as usize * 4096 + 64] ^= 0xff;
        fs::write(&p1_img, &raw).unwrap();
    }
    let corrupt_sha = Sha256::hash_bytes(&fs::read(&p1_img).unwrap());
    let err_slot = execute_path_a_install(
        &mut ops,
        &PathAInstallOptions {
            policy,
            bundle_path: good_bundle,
            expected_stock_sha256: Some(stock_sha),
        },
    )
    .expect_err("corrupt RelFS backup slot must fail closed before any write");
    assert!(matches!(err_slot, OptionA2Error::IntegrityMismatch(_)));
    assert!(!ops.writes_started);
    assert_eq!(Sha256::hash_bytes(&fs::read(&p1_img).unwrap()), corrupt_sha);
    assert_eq!(read_prefix_512(&mbr_file).unwrap(), factory_mbr);
    assert_eq!(read_prefix_512(&ffx00).unwrap(), factory_s0);
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn post_up_zero_usb_restore_factory_preserves_live_newer_stock_sector0_and_grows_p1() {
    use crate::mzf1::ensure_mzf1_anchor;

    let root = make_temp_test_root("post-up-restore");
    let factory_layout = compact_test_factory_layout();
    let policy = compact_test_shrink_policy();
    let factory_p1_bytes = factory_layout.p1.size_bytes(512).unwrap();
    let factory_mbr = make_synthetic_factory_mbr(&factory_layout);

    let plan = plan_two_stage_install(&factory_layout, 1024 * 1024, &policy).unwrap();
    let shrunk_p1_bytes = plan.installed.p1.size_bytes(512).unwrap();
    let patched_mbr = patch_two_stage_mbr_sector(&factory_mbr, &plan, &policy).unwrap();

    let mbr_file = root.join("mmcblk0.mbr");
    fs::write(&mbr_file, patched_mbr).unwrap();
    let p1_img = root.join("mmcblk0p1.relfs");
    let orig_entries = build_real_relfs_p1_image(&p1_img, (factory_p1_bytes / 4096) as u32);
    // Shrink p1 image & truncate to match installed 4-part MBR
    shrink_volume(
        &p1_img,
        shrunk_p1_bytes,
        &ResizeOptions {
            dry_run: false,
            record_write_log: false,
            no_truncate: false,
        },
    )
    .unwrap();
    assert_relfs_entries_identical(&p1_img, &orig_entries, shrunk_p1_bytes);

    let (stale_s0, stale_stock_sha) = make_synthetic_ffx00(&root.join("stale_ffx00.img"));
    let boot1 = root.join("mmcblk0boot1.img");
    fs::write(&boot1, vec![0xffu8; 512 * 1024]).unwrap();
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

    let p3_dir = root.join("p3");
    fs::create_dir_all(p3_dir.join("mzd-boot/factory")).unwrap();
    write_atomic_regular_backup(&p3_dir.join(FACTORY_MBR_REL_PATH), &factory_mbr).unwrap();
    write_atomic_regular_backup(&p3_dir.join(FACTORY_SECTOR0_REL_PATH), &stale_s0).unwrap();

    let mut ops = LoopbackPathAOps::new(
        factory_layout.disk,
        mbr_file.clone(),
        p1_img.clone(),
        p3_dir,
        None,
        ffx00.clone(),
        boot1.clone(),
    );

    let rep = execute_path_a_uninstall(
        &mut ops,
        &PathAUninstallOptions {
            expected_stock_sha256: None,
            stock_toob_fallback: None,
        },
    )
    .expect("post-.up Zero-USB Restore Factory must preserve live newer Stock Sector 0 & grow p1");

    assert!(rep.preserved_live_factory_sector0);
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
    assert_relfs_entries_identical(&p1_img, &orig_entries, factory_p1_bytes);
    assert!(rep.boot1_scrubbed);
    assert!(fs::read(&boot1).unwrap().iter().all(|&b| b == 0xff));
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn restore_factory_never_pairs_two_part_mbr_with_stage1_and_recovers_after_sector0_cut() {
    use mzd_boot_layout::classifier::{
        Boot1ProbeState, CmuStorageSnapshot, CmuStorageState, Ffx00ToobKind, classify_cmu_storage,
        classify_ffx00_toob,
    };

    let root = make_temp_test_root("inv05-no-stage1-2part");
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
    fs::write(&boot1, vec![0x00u8; 512 * 1024]).unwrap();
    let p3_dir = root.join("p3_stage2");
    let p4_dir = root.join("p4_os");
    fs::create_dir_all(&p3_dir).unwrap();
    fs::create_dir_all(&p4_dir).unwrap();
    let (bundle_install, _, _) = build_lifecycle_mzd_triplet(&root);

    let mut ops = LoopbackPathAOps::new(
        factory_layout.disk,
        mbr_file.clone(),
        p1_img.clone(),
        p3_dir.clone(),
        Some(p4_dir.clone()),
        ffx00.clone(),
        boot1.clone(),
    );
    execute_path_a_install(
        &mut ops,
        &PathAInstallOptions {
            policy,
            bundle_path: bundle_install,
            expected_stock_sha256: Some(stock_sha),
        },
    )
    .unwrap();

    // Simulate power cut immediately AFTER Step 1 (Sector 0 reverted to Stock, 4-part MBR intact):
    simulate_step1_sector0_revert(&ffx00, &factory_s0, stock_sha, ops.write_auth());
    let post_step1_class = classify_cmu_storage(&CmuStorageSnapshot {
        emmc_total_sectors: mzd_boot_layout::HARDWARE_EMMC_TOTAL_SECTORS,
        emmc_mbr: Some(read_prefix_512(&mbr_file).unwrap()),
        boot1: Boot1ProbeState::HasMzb1,
        ffx00_total_sectors: Some(FFX00_TOTAL_SECTORS),
        ffx00_sector0: Some(read_prefix_512(&ffx00).unwrap()),
    });
    assert!(matches!(
        post_step1_class,
        CmuStorageState::IncompleteRecovery { .. }
    ));
    assert_eq!(
        classify_ffx00_toob(&read_prefix_512(&ffx00).unwrap(), FFX00_TOTAL_SECTORS).unwrap(),
        Ffx00ToobKind::FactoryStock,
        "after Step 1, IBC already boots native Stock Mazda Connect!"
    );

    ops.events.clear();
    let rep = execute_path_a_uninstall(
        &mut ops,
        &PathAUninstallOptions {
            expected_stock_sha256: Some(stock_sha),
            stock_toob_fallback: None,
        },
    )
    .expect("Restore Factory retry after Step 1 Sector 0 cut must succeed");
    assert!(rep.preserved_live_factory_sector0);
    // Invariant: NEVER write a 2-part MBR while /dev/ffx00 is Stage1TwoEntry!
    for ev in &ops.events {
        if let LoopbackOpEvent::WriteMbr {
            p3_sectors: 0,
            p4_sectors: 0,
            ffx00_is_factory_stock,
            ..
        } = ev
        {
            assert!(
                *ffx00_is_factory_stock,
                "INV-05 violation: 2-part MBR written while /dev/ffx00 still pointed to Stage 1!"
            );
        }
    }
    assert_factory_zero_diff(
        &ops,
        &factory_mbr,
        &factory_s0,
        stock_sha,
        &orig_entries,
        factory_p1_bytes,
    );
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn preflight_partial_two_stage_rejects_mismatched_mzb1_zero_writes() {
    use crate::mzf1::write_mzb1_guarded;
    use mzd_boot_layout::mzb1::{MZB1_STAGE1_ABI_V2, Mzb1ControlBlock};

    let root = make_temp_test_root("preflight-mzb1-mismatch");
    let factory_layout = compact_test_factory_layout();
    let policy = compact_test_shrink_policy();
    let factory_p1_bytes = factory_layout.p1.size_bytes(512).unwrap();
    let factory_mbr = make_synthetic_factory_mbr(&factory_layout);
    let plan = plan_two_stage_install(&factory_layout, 1024 * 1024, &policy).unwrap();
    let shrunk_p1_bytes = plan.installed.p1.size_bytes(512).unwrap();
    let patched_mbr = patch_two_stage_mbr_sector(&factory_mbr, &plan, &policy).unwrap();
    let (bundle_install, _, _) = build_lifecycle_mzd_triplet(&root);

    let mbr_file = root.join("mmcblk0.mbr");
    let p1_img = root.join("mmcblk0p1.relfs");
    let ffx00 = root.join("ffx00.img");
    let boot1 = root.join("mmcblk0boot1.img");
    let p3_dir = root.join("p3");
    let p4_dir = root.join("p4");
    fs::create_dir_all(&p3_dir).unwrap();
    fs::create_dir_all(&p4_dir).unwrap();

    fs::write(&mbr_file, patched_mbr).unwrap();
    let _orig = build_real_relfs_p1_image(&p1_img, (factory_p1_bytes / 4096) as u32);
    shrink_volume(
        &p1_img,
        shrunk_p1_bytes,
        &ResizeOptions {
            dry_run: false,
            record_write_log: false,
            no_truncate: false,
        },
    )
    .unwrap();
    let p1_shrunk_sha = Sha256::hash_bytes(&fs::read(&p1_img).unwrap());
    let (_s0_a, stock_sha_a) = make_synthetic_ffx00(&ffx00);
    fs::write(&boot1, vec![0x00u8; 512 * 1024]).unwrap();
    let bad_mzb1 = Mzb1ControlBlock {
        seq: 1,
        min_stage1_abi: MZB1_STAGE1_ABI_V2,
        p3_start_lba: plan.installed.p3.start_sector + 8192, // deliberately wrong LBA!
        p3_sectors: plan.installed.p3.sector_count,
        p4_start_lba: plan.installed.p4.start_sector,
        p4_sectors: plan.installed.p4.sector_count,
        ..Mzb1ControlBlock::default()
    };
    write_mzb1_guarded(&boot1, &bad_mzb1, true).unwrap();

    let mut ops_a = LoopbackPathAOps::new(
        factory_layout.disk,
        mbr_file.clone(),
        p1_img.clone(),
        p3_dir,
        Some(p4_dir),
        ffx00,
        boot1,
    );
    let err_a = execute_path_a_install(
        &mut ops_a,
        &PathAInstallOptions {
            policy,
            bundle_path: bundle_install,
            expected_stock_sha256: Some(stock_sha_a),
        },
    )
    .expect_err("partial 4-part MBR with mismatched MZB1 geometry MUST fail closed");
    assert!(matches!(err_a, OptionA2Error::SafetyInterlock(_)));
    assert!(!ops_a.writes_started, "must fail before any write");
    assert_eq!(
        Sha256::hash_bytes(&fs::read(&p1_img).unwrap()),
        p1_shrunk_sha
    );
    assert_eq!(read_prefix_512(&mbr_file).unwrap(), patched_mbr);
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn preflight_factory_mbr_refreshes_stale_mzf1_and_rejects_disagreeing_slots() {
    use crate::mzf1::{Mzf1Anchor, ensure_mzf1_anchor, read_mzf1_anchor};

    let root = make_temp_test_root("preflight-mzf1-refresh");
    let factory_layout = compact_test_factory_layout();
    let policy = compact_test_shrink_policy();
    let factory_p1_bytes = factory_layout.p1.size_bytes(512).unwrap();
    let factory_mbr = make_synthetic_factory_mbr(&factory_layout);
    let plan = plan_two_stage_install(&factory_layout, 1024 * 1024, &policy).unwrap();
    let shrunk_p1_bytes = plan.installed.p1.size_bytes(512).unwrap();
    let (bundle_install, _, _) = build_lifecycle_mzd_triplet(&root);

    let mbr_file = root.join("mmcblk0.mbr");
    let p1_img = root.join("mmcblk0p1.relfs");
    let ffx00 = root.join("ffx00.img");
    let boot1 = root.join("mmcblk0boot1.img");
    let p3_dir = root.join("p3");
    let p4_dir = root.join("p4");
    fs::create_dir_all(&p3_dir).unwrap();
    fs::create_dir_all(&p4_dir).unwrap();

    // --- Subtest A: Factory 2-part MBR + stale pre-.up MZF1 (fill=0xFF) -> refreshes MZF1 cleanly! ---
    fs::write(&mbr_file, factory_mbr).unwrap();
    let orig_b = build_real_relfs_p1_image(&p1_img, (factory_p1_bytes / 4096) as u32);
    let (stale_s0, stale_stock_sha) = make_synthetic_ffx00(&root.join("stale_s0.img"));
    let (newer_s0, newer_stock_sha, _newer_layout) = super::make_synthetic_newer_post_up_ffx00(
        &ffx00,
        b"console=ttymxc1,115200\0\0",
        0x55,
        0xAB,
    );
    fs::write(&boot1, vec![0xffu8; 512 * 1024]).unwrap();
    ensure_mzf1_anchor(&boot1, &stale_s0, stale_stock_sha, true, false).unwrap();

    let mut ops_b = LoopbackPathAOps::new(
        factory_layout.disk,
        mbr_file.clone(),
        p1_img.clone(),
        p3_dir.clone(),
        Some(p4_dir.clone()),
        ffx00.clone(),
        boot1.clone(),
    );
    execute_path_a_install(
        &mut ops_b,
        &PathAInstallOptions {
            policy,
            bundle_path: bundle_install.clone(),
            expected_stock_sha256: Some(newer_stock_sha),
        },
    )
    .expect("factory MBR install with stale pre-.up MZF1 must refresh MZF1 preserving 0xFF fill");
    let refreshed = read_mzf1_anchor(&boot1).unwrap().expect("refreshed MZF1");
    assert_eq!(refreshed.anchor.factory_sector0, newer_s0);
    assert_eq!(refreshed.anchor.stock_protected_sha256, newer_stock_sha);
    assert_eq!(refreshed.anchor.boot1_factory_fill, 0xff);
    assert_relfs_entries_identical(&p1_img, &orig_b, shrunk_p1_bytes);

    // --- Subtest B: Factory 2-part MBR + disagreeing corrupt MZF1 slots MUST fail closed (0 writes) ---
    fs::write(&mbr_file, factory_mbr).unwrap();
    let _orig_c = build_real_relfs_p1_image(&p1_img, (factory_p1_bytes / 4096) as u32);
    let p1_c_sha = Sha256::hash_bytes(&fs::read(&p1_img).unwrap());
    let (_s0_c, stock_sha_c) = make_synthetic_ffx00(&ffx00);
    let mut b1_bad = vec![0x00u8; 512 * 1024];
    let anch_a = Mzf1Anchor::new(stale_s0, Digest([0x11; 32]), 0x00).unwrap();
    let anch_b = Mzf1Anchor::new(newer_s0, Digest([0x22; 32]), 0x00).unwrap();
    b1_bad[crate::mzf1::MZF1_SLOT_A_OFFSET as usize
        ..crate::mzf1::MZF1_SLOT_A_OFFSET as usize + crate::mzf1::MZF1_RECORD_LEN]
        .copy_from_slice(&anch_a.encode());
    b1_bad[crate::mzf1::MZF1_SLOT_B_OFFSET as usize
        ..crate::mzf1::MZF1_SLOT_B_OFFSET as usize + crate::mzf1::MZF1_RECORD_LEN]
        .copy_from_slice(&anch_b.encode());
    fs::write(&boot1, &b1_bad).unwrap();

    let mut ops_c = LoopbackPathAOps::new(
        factory_layout.disk,
        mbr_file.clone(),
        p1_img.clone(),
        p3_dir,
        Some(p4_dir),
        ffx00,
        boot1,
    );
    let err_c = execute_path_a_install(
        &mut ops_c,
        &PathAInstallOptions {
            policy,
            bundle_path: bundle_install,
            expected_stock_sha256: Some(stock_sha_c),
        },
    )
    .expect_err("disagreeing MZF1 slots must fail closed in preflight with zero writes");
    assert!(matches!(
        err_c,
        OptionA2Error::IntegrityMismatch(_) | OptionA2Error::SafetyInterlock(_)
    ));
    assert!(!ops_c.writes_started);
    assert_eq!(Sha256::hash_bytes(&fs::read(&p1_img).unwrap()), p1_c_sha);
    assert_eq!(read_prefix_512(&mbr_file).unwrap(), factory_mbr);
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn preflight_rejects_mzb1_with_corrupt_or_disagreeing_mzf1_zero_writes() {
    use crate::mzf1::{Mzf1Anchor, write_mzb1_guarded};
    use mzd_boot_layout::mzb1::{MZB1_STAGE1_ABI_V2, Mzb1ControlBlock};

    let root = make_temp_test_root("preflight-mzb1-bad-mzf1");
    let factory_layout = compact_test_factory_layout();
    let policy = compact_test_shrink_policy();
    let factory_p1_bytes = factory_layout.p1.size_bytes(512).unwrap();
    let factory_mbr = make_synthetic_factory_mbr(&factory_layout);
    let plan = plan_two_stage_install(&factory_layout, 1024 * 1024, &policy).unwrap();
    let shrunk_p1_bytes = plan.installed.p1.size_bytes(512).unwrap();
    let patched_mbr = patch_two_stage_mbr_sector(&factory_mbr, &plan, &policy).unwrap();
    let (bundle_install, _, _) = build_lifecycle_mzd_triplet(&root);

    let mbr_file = root.join("mmcblk0.mbr");
    let p1_img = root.join("mmcblk0p1.relfs");
    let ffx00 = root.join("ffx00.img");
    let boot1 = root.join("mmcblk0boot1.img");
    let p3_dir = root.join("p3");
    let p4_dir = root.join("p4");
    fs::create_dir_all(&p3_dir).unwrap();
    fs::create_dir_all(&p4_dir).unwrap();

    fs::write(&mbr_file, patched_mbr).unwrap();
    let _orig = build_real_relfs_p1_image(&p1_img, (factory_p1_bytes / 4096) as u32);
    shrink_volume(
        &p1_img,
        shrunk_p1_bytes,
        &ResizeOptions {
            dry_run: false,
            record_write_log: false,
            no_truncate: false,
        },
    )
    .unwrap();
    let p1_shrunk_sha = Sha256::hash_bytes(&fs::read(&p1_img).unwrap());
    let (live_s0, live_stock_sha) = make_synthetic_ffx00(&ffx00);

    let matching_mzb1 = Mzb1ControlBlock {
        seq: 1,
        min_stage1_abi: MZB1_STAGE1_ABI_V2,
        p3_start_lba: plan.installed.p3.start_sector,
        p3_sectors: plan.installed.p3.sector_count,
        p4_start_lba: plan.installed.p4.start_sector,
        p4_sectors: plan.installed.p4.sector_count,
        ..Mzb1ControlBlock::default()
    };

    // (a) Matching MZB1 + torn/corrupt non-blank bytes in MZF1 Slot A (0x00400) ->
    //     `ensure_mzf1_anchor(..., dry_run = true)` catches it upfront in preflight with 0 writes!
    fs::write(&boot1, vec![0x00u8; 512 * 1024]).unwrap();
    write_mzb1_guarded(&boot1, &matching_mzb1, true).unwrap();
    let mut b1_corrupt = fs::read(&boot1).unwrap();
    let slot_a = crate::mzf1::MZF1_SLOT_A_OFFSET as usize;
    b1_corrupt[slot_a..slot_a + 16].copy_from_slice(&[0xDE; 16]);
    fs::write(&boot1, &b1_corrupt).unwrap();

    let mut ops_a = LoopbackPathAOps::new(
        factory_layout.disk,
        mbr_file.clone(),
        p1_img.clone(),
        p3_dir.clone(),
        Some(p4_dir.clone()),
        ffx00.clone(),
        boot1.clone(),
    );
    let err_a = execute_path_a_install(
        &mut ops_a,
        &PathAInstallOptions {
            policy,
            bundle_path: bundle_install.clone(),
            expected_stock_sha256: Some(live_stock_sha),
        },
    )
    .expect_err("matching MZB1 + corrupt non-blank MZF1 Slot A must fail closed in preflight");
    assert!(matches!(err_a, OptionA2Error::SafetyInterlock(_)));
    assert!(!ops_a.writes_started, "must fail before any write");
    assert_eq!(
        Sha256::hash_bytes(&fs::read(&p1_img).unwrap()),
        p1_shrunk_sha
    );
    assert_eq!(read_prefix_512(&mbr_file).unwrap(), patched_mbr);

    // (b) Matching MZB1 + disagreeing MZF1 Slot A / Slot B (neither matching live Stock) ->
    //     passes clean-canvas via MZB1 and hits `preflight_check_mzf1_state`'s IntegrityMismatch!
    fs::write(&boot1, vec![0x00u8; 512 * 1024]).unwrap();
    write_mzb1_guarded(&boot1, &matching_mzb1, true).unwrap();
    let mut b1_disagree = fs::read(&boot1).unwrap();
    let anch_a = Mzf1Anchor::new(live_s0, Digest([0x11; 32]), 0x00).unwrap();
    let anch_b = Mzf1Anchor::new(live_s0, Digest([0x22; 32]), 0x00).unwrap();
    let slot_b = crate::mzf1::MZF1_SLOT_B_OFFSET as usize;
    b1_disagree[slot_a..slot_a + crate::mzf1::MZF1_RECORD_LEN].copy_from_slice(&anch_a.encode());
    b1_disagree[slot_b..slot_b + crate::mzf1::MZF1_RECORD_LEN].copy_from_slice(&anch_b.encode());
    fs::write(&boot1, &b1_disagree).unwrap();

    let mut ops_b = LoopbackPathAOps::new(
        factory_layout.disk,
        mbr_file.clone(),
        p1_img.clone(),
        p3_dir,
        Some(p4_dir),
        ffx00,
        boot1,
    );
    let err_b = execute_path_a_install(
        &mut ops_b,
        &PathAInstallOptions {
            policy,
            bundle_path: bundle_install,
            expected_stock_sha256: Some(live_stock_sha),
        },
    )
    .expect_err("matching MZB1 + disagreeing MZF1 slots must fail closed with IntegrityMismatch");
    assert!(
        matches!(err_b, OptionA2Error::IntegrityMismatch(_)),
        "expected IntegrityMismatch from preflight_check_mzf1_state, got {err_b:?}"
    );
    assert!(!ops_b.writes_started, "must fail before any write");
    assert_eq!(
        Sha256::hash_bytes(&fs::read(&p1_img).unwrap()),
        p1_shrunk_sha
    );
    assert_eq!(read_prefix_512(&mbr_file).unwrap(), patched_mbr);
    let _ = fs::remove_dir_all(&root);
}
