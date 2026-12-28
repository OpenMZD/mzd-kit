// SPDX-License-Identifier: GPL-3.0-or-later

#![forbid(unsafe_code)]

use super::*;
use crate::two_stage_mbr::{patch_two_stage_mbr_sector, plan_two_stage_install};
use crate::{FactoryMbrLayout, RegionProfile, ShrinkPolicy, HARDWARE_EMMC_TOTAL_SECTORS};

fn build_mbr_from_parts(parts: [Option<MbrPartition>; 4]) -> [u8; 512] {
    let mut mbr = [0u8; 512];
    for (idx, p_opt) in parts.iter().enumerate() {
        if let Some(p) = p_opt {
            let off = MBR_TABLE_OFFSET + idx * MBR_ENTRY_SIZE;
            mbr[off] = if p.bootable { 0x80 } else { 0x00 };
            mbr[off + 4] = p.partition_type;
            mbr[off + 8..off + 12].copy_from_slice(&(p.start_sector as u32).to_le_bytes());
            mbr[off + 12..off + 16].copy_from_slice(&(p.sector_count as u32).to_le_bytes());
        }
    }
    mbr[MBR_SIG_OFFSET..512].copy_from_slice(&MBR_SIGNATURE);
    mbr
}

fn make_factory_mbr() -> [u8; 512] {
    let f = FactoryMbrLayout::hardware_factory();
    build_mbr_from_parts([Some(f.p1), Some(f.p2), None, None])
}

fn make_toob(entries: &[(u32, u32, u32, u32)]) -> [u8; 512] {
    let mut s0 = [0u8; 512];
    s0[0..4].copy_from_slice(&TOOB_MAGIC.to_le_bytes());
    s0[4..8].copy_from_slice(&(entries.len() as u32).to_le_bytes());
    for (idx, &(kind, pbytes, start, nsec)) in entries.iter().enumerate() {
        let off = TOOB_ENTRIES_OFFSET + idx * (TOOB_ENTRY_SIZE as usize);
        s0[off..off + 4].copy_from_slice(&kind.to_le_bytes());
        s0[off + 4..off + 8].copy_from_slice(&TOOB_ENTRY_SIZE.to_le_bytes());
        s0[off + 8..off + 12].copy_from_slice(&pbytes.to_le_bytes());
        s0[off + 12..off + 16].copy_from_slice(&start.to_le_bytes());
        s0[off + 16..off + 20].copy_from_slice(&nsec.to_le_bytes());
    }
    s0
}

fn stock_toob_74() -> [u8; 512] {
    make_toob(&[
        (TOOB_TYPE_KERNEL, 2_404_776, 1, 4_697),
        (TOOB_TYPE_CMDLINE, 125, 4_698, 1),
        (TOOB_TYPE_INITRD, 1_579_277, 4_699, 3_085),
    ])
}

fn stage1_toob(cmdline_sector: u32) -> [u8; 512] {
    make_toob(&[
        (TOOB_TYPE_KERNEL, 78_548, cmdline_sector + 16, 154),
        (TOOB_TYPE_CMDLINE, 23, cmdline_sector, 1),
    ])
}

fn split_toob(cmdline_sector: u32) -> [u8; 512] {
    make_toob(&[
        (TOOB_TYPE_KERNEL, 5_000_000, cmdline_sector + 16, 9_766),
        (TOOB_TYPE_CMDLINE, 24, cmdline_sector, 1),
        (
            TOOB_TYPE_INITRD,
            4_500_000,
            cmdline_sector + 16 + 9_776,
            8_790,
        ),
    ])
}

fn bone_stock_snapshot() -> CmuStorageSnapshot {
    CmuStorageSnapshot {
        emmc_total_sectors: HARDWARE_EMMC_TOTAL_SECTORS,
        emmc_mbr: Some(make_factory_mbr()),
        boot1: Boot1ProbeState::Blank,
        ffx00_total_sectors: Some(44_744),
        ffx00_sector0: Some(stock_toob_74()),
        has_incomplete_recovery_journal: false,
    }
}

fn assert_unsupported_code(snap: &CmuStorageSnapshot, expected_code: &str) {
    match classify_cmu_storage(snap) {
        CmuStorageState::UnsupportedStorage(r) => assert_eq!(r.code(), expected_code),
        other => panic!("expected UnsupportedStorage({expected_code}), got {other:?}"),
    }
}

#[test]
fn classifies_bone_stock_two_stage_recovery_and_legacy_states() {
    let factory_mbr = make_factory_mbr();
    let factory = FactoryMbrLayout::hardware_factory();
    let policy = ShrinkPolicy::default();
    let na_used = RegionProfile::Na.typical_resources_used_bytes();
    let bone_stock = bone_stock_snapshot();

    // 1. BoneStockClean (including larger dynamic Stock firmware + non-44744 /dev/ffx00!)
    assert_eq!(
        classify_cmu_storage(&bone_stock),
        CmuStorageState::BoneStockClean
    );
    let bone_stock_dynamic = CmuStorageSnapshot {
        ffx00_total_sectors: Some(65_536),
        ffx00_sector0: Some(make_toob(&[
            (TOOB_TYPE_KERNEL, 3_000_000, 1, 5_860),
            (TOOB_TYPE_CMDLINE, 120, 5_861, 1),
            (TOOB_TYPE_INITRD, 2_000_000, 5_862, 3_907),
        ])),
        ..bone_stock.clone()
    };
    assert_eq!(
        classify_cmu_storage(&bone_stock_dynamic),
        CmuStorageState::BoneStockClean
    );

    // 2. TwoStageInstalled (both 8,192 and dynamic 9,728 Stage 1 placement!)
    let ts_plan = plan_two_stage_install(&factory, na_used, &policy).unwrap();
    let ts_mbr = patch_two_stage_mbr_sector(&factory_mbr, &ts_plan, &policy).unwrap();
    let two_stage = CmuStorageSnapshot {
        emmc_total_sectors: HARDWARE_EMMC_TOTAL_SECTORS,
        emmc_mbr: Some(ts_mbr),
        boot1: Boot1ProbeState::HasMzb1,
        ffx00_total_sectors: Some(44_744),
        ffx00_sector0: Some(stage1_toob(8_192)),
        has_incomplete_recovery_journal: false,
    };
    assert_eq!(
        classify_cmu_storage(&two_stage),
        CmuStorageState::TwoStageInstalled
    );
    let two_stage_dyn = CmuStorageSnapshot {
        ffx00_sector0: Some(stage1_toob(9_728)),
        ..two_stage
    };
    assert_eq!(
        classify_cmu_storage(&two_stage_dyn),
        CmuStorageState::TwoStageInstalled
    );

    // 3. IncompleteRecovery (mid-install power cut after MBR patch, or active journal)
    let mid_install = CmuStorageSnapshot {
        emmc_mbr: Some(ts_mbr),
        boot1: Boot1ProbeState::Blank,
        ffx00_sector0: Some(stock_toob_74()),
        ..bone_stock.clone()
    };
    assert!(matches!(
        classify_cmu_storage(&mid_install),
        CmuStorageState::IncompleteRecovery { .. }
    ));
    let active_journal = CmuStorageSnapshot {
        has_incomplete_recovery_journal: true,
        ..bone_stock
    };
    assert!(matches!(
        classify_cmu_storage(&active_journal),
        CmuStorageState::IncompleteRecovery { .. }
    ));

    // 4. LegacyThreePartInstalled (read-only recognition preserved for calm refusal!)
    let leg_p3 = MbrPartition {
        index: 3,
        start_sector: ts_plan.installed.p3.start_sector,
        sector_count: ts_plan.installed.p3.sector_count + ts_plan.installed.p4.sector_count,
        partition_type: MBR_TYPE_LINUX,
        bootable: false,
    };
    let leg_mbr = build_mbr_from_parts([
        Some(ts_plan.installed.p1),
        Some(ts_plan.installed.p2),
        Some(leg_p3),
        None,
    ]);
    let legacy = CmuStorageSnapshot {
        emmc_total_sectors: HARDWARE_EMMC_TOTAL_SECTORS,
        emmc_mbr: Some(leg_mbr),
        boot1: Boot1ProbeState::HasLegacyGreenlight,
        ffx00_total_sectors: Some(44_744),
        ffx00_sector0: Some(split_toob(8_192)),
        has_incomplete_recovery_journal: false,
    };
    assert_eq!(
        classify_cmu_storage(&legacy),
        CmuStorageState::LegacyThreePartInstalled
    );
}

#[test]
fn classifies_unsupported_storage_variants_fail_closed_with_stable_codes() {
    let factory_mbr = make_factory_mbr();
    let factory = FactoryMbrLayout::hardware_factory();
    let policy = ShrinkPolicy::default();
    let na_used = RegionProfile::Na.typical_resources_used_bytes();
    let bone_stock = bone_stock_snapshot();
    let ts_plan = plan_two_stage_install(&factory, na_used, &policy).unwrap();
    let ts_mbr = patch_two_stage_mbr_sector(&factory_mbr, &ts_plan, &policy).unwrap();
    let two_stage = CmuStorageSnapshot {
        emmc_total_sectors: HARDWARE_EMMC_TOTAL_SECTORS,
        emmc_mbr: Some(ts_mbr),
        boot1: Boot1ProbeState::HasMzb1,
        ffx00_total_sectors: Some(44_744),
        ffx00_sector0: Some(stage1_toob(8_192)),
        has_incomplete_recovery_journal: false,
    };

    assert_unsupported_code(
        &CmuStorageSnapshot {
            boot1: Boot1ProbeState::UnknownNonZero {
                first4: [0xDE, 0xAD, 0xBE, 0xEF],
            },
            ..bone_stock.clone()
        },
        "CMU-B1-01",
    );

    let gpt_mbr = build_mbr_from_parts([
        Some(MbrPartition {
            index: 1,
            start_sector: 1,
            sector_count: HARDWARE_EMMC_TOTAL_SECTORS - 1,
            partition_type: MBR_TYPE_GPT_PROTECTIVE,
            bootable: false,
        }),
        None,
        None,
        None,
    ]);
    assert_unsupported_code(
        &CmuStorageSnapshot {
            emmc_mbr: Some(gpt_mbr),
            ..bone_stock.clone()
        },
        "CMU-GPT-01",
    );

    let p4_only_mbr = build_mbr_from_parts([
        Some(factory.p1),
        Some(factory.p2),
        None,
        Some(MbrPartition {
            index: 4,
            start_sector: 2_000_000,
            sector_count: 100_000,
            partition_type: MBR_TYPE_LINUX,
            bootable: false,
        }),
    ]);
    assert!(matches!(
        classify_cmu_storage(&CmuStorageSnapshot {
            emmc_mbr: Some(p4_only_mbr),
            ..bone_stock.clone()
        }),
        CmuStorageState::UnsupportedStorage(UnsupportedReason::MbrPartitionBounds { .. })
    ));

    let bad_p3_type_mbr = build_mbr_from_parts([
        Some(ts_plan.installed.p1),
        Some(ts_plan.installed.p2),
        Some(MbrPartition {
            partition_type: 0x0C, // FAT32 instead of Linux 0x83
            ..ts_plan.installed.p3
        }),
        Some(ts_plan.installed.p4),
    ]);
    assert_unsupported_code(
        &CmuStorageSnapshot {
            emmc_mbr: Some(bad_p3_type_mbr),
            ..two_stage
        },
        "CMU-MBR-07",
    );

    assert_unsupported_code(
        &CmuStorageSnapshot {
            ffx00_sector0: Some([0xFF; 512]),
            ..bone_stock.clone()
        },
        "CMU-FFX-03",
    );

    let p4_only_non_overlapping_mbr = build_mbr_from_parts([
        Some(ts_plan.installed.p1),
        Some(ts_plan.installed.p2),
        None,
        Some(ts_plan.installed.p4),
    ]);
    assert_unsupported_code(
        &CmuStorageSnapshot {
            emmc_mbr: Some(p4_only_non_overlapping_mbr),
            ..bone_stock.clone()
        },
        "CMU-MBR-07",
    );

    assert_unsupported_code(
        &CmuStorageSnapshot {
            boot1: Boot1ProbeState::Unavailable,
            ..bone_stock.clone()
        },
        "CMU-B1-03",
    );

    assert_unsupported_code(
        &CmuStorageSnapshot {
            boot1: Boot1ProbeState::TooSmall { bytes: 65_536 },
            ..bone_stock
        },
        "CMU-B1-02",
    );
}
