// SPDX-License-Identifier: GPL-3.0-or-later
//! Unit tests for `mzd-boot-layout` allowlist, RelFS CLI guards, slot budget, MBR validation, and
//! slot initramfs format classification.
#![forbid(unsafe_code)]

use super::*;

#[test]
fn allowlist_matches_verified_multi_region_bootloaders() {
    assert!(is_allowlisted_bootloader_sha256(
        BootloaderPartition::Mtd0Bootstrap,
        "0357368a245908440cdb509d4500bfaac4d3557a7df401ed35b0fbbe4a44304e"
    ));
    assert!(is_allowlisted_bootloader_sha256(
        BootloaderPartition::Mtd2Ibc1,
        "FF0BF2F3F58D23AFBD4607BBD40F805A0894D47F764AEA6CABDDDE45FFAF31FC"
    ));
    assert!(is_allowlisted_bootloader_sha256(
        BootloaderPartition::Mtd3Ibc2,
        "ff0bf2f3f58d23afbd4607bbd40f805a0894d47f764aea6cabddde45ffaf31fc"
    ));
    assert!(is_allowlisted_bootloader_sha256(
        BootloaderPartition::Mtd2Ibc1,
        "9E0E81DA300587EA151F7E445D6BC7F3B582BD8179FBE545C1FCFA44F9B61C22"
    ));
    assert!(is_allowlisted_bootloader_sha256(
        BootloaderPartition::Mtd3Ibc2,
        "9e0e81da300587ea151f7e445d6bc7f3b582bd8179fbe545c1fcfa44f9b61c22"
    ));
    // IBC digests must never pass on mtd0 (IBS), and IBS digest must never pass on mtd2/mtd3.
    assert!(!is_allowlisted_bootloader_sha256(
        BootloaderPartition::Mtd0Bootstrap,
        ALLOWLIST_MTD2_IBC_1_68_17_SHA256
    ));
    assert!(!is_allowlisted_bootloader_sha256(
        BootloaderPartition::Mtd0Bootstrap,
        ALLOWLIST_MTD2_IBC_1_68_21_SHA256
    ));
    assert!(!is_allowlisted_bootloader_sha256(
        BootloaderPartition::Mtd2Ibc1,
        ALLOWLIST_MTD0_IBS_1_68_10_SHA256
    ));
    assert!(!is_allowlisted_bootloader_sha256(
        BootloaderPartition::Mtd0Bootstrap,
        "0000000000000000000000000000000000000000000000000000000000000000"
    ));
}

#[test]
fn relfs_cli_builders_enforce_devname_first_and_reject_protected_targets() {
    let mkfs_args = build_mkfs_relfs_args("/dev/mmcblk0p1").expect("p1 allowed");
    assert_eq!(
        mkfs_args,
        vec!["/dev/mmcblk0p1", "-B:4096", "-V:3", "-NoConfirm"]
    );

    // Hard safety invariant: bulk-restore RelFS mount opts must NEVER contain ignoresync or trans=0.
    assert_eq!(RELFS_BULK_RESTORE_MOUNT_OPTS, "trans=5020");
    assert!(validate_relfs_mount_opts("").is_ok());
    assert!(validate_relfs_mount_opts("ro,noatime").is_ok());
    assert!(validate_relfs_mount_opts(RELFS_BULK_RESTORE_MOUNT_OPTS).is_ok());
    assert!(validate_relfs_mount_opts(&format!("noatime,{RELFS_BULK_RESTORE_MOUNT_OPTS}")).is_ok());
    for bad_opts in [
        "ignoresync",
        "noatime,ignoresync",
        "IGNORESYNC",
        "trans=5020,ignoresync",
        "trans=0",
        "trans=0000",
        "trans=0x0",
        "noatime,trans=0",
        "trans=4000",
        "trans=0020",
        "trans=1000",
        "trans=",
        "trans=xyz",
        "trans=5020\n",
        "trans=5020\x01",
        "trans=5020\x1b",
        "trans=5020\x7f",
    ] {
        assert!(
            matches!(
                validate_relfs_mount_opts(bad_opts),
                Err(LayoutError::InvariantViolation(_))
            ),
            "expected rejection for forbidden relfs mount opts `{bad_opts}`"
        );
    }

    let fsck_full = build_fsck_relfs_args("/dev/mmcblk0p1", false).expect("p1 fsck allowed");
    assert_eq!(fsck_full, vec!["/dev/mmcblk0p1", "-V:3"]);

    let fsck_quick = build_fsck_relfs_args("/tmp/loop0", true).expect("loopback allowed");
    assert_eq!(fsck_quick, vec!["/tmp/loop0", "-V:3", "-Quick"]);

    for forbidden in [
        "/dev/mmcblk0p2",
        "/dev/mmcblk0p3",
        "/dev/mmcblk0",
        "/dev/mtd0",
        "/dev/sda1",
        "mmcblk0p1",
        "/dev/loop",
        "/dev/loop0/../mmcblk0p2",
    ] {
        assert!(
            matches!(
                build_mkfs_relfs_args(forbidden),
                Err(LayoutError::InvariantViolation(_))
            ),
            "expected rejection for {forbidden}"
        );
        assert!(
            matches!(
                build_fsck_relfs_args(forbidden, false),
                Err(LayoutError::InvariantViolation(_))
            ),
            "expected fsck rejection for {forbidden}"
        );
    }
}

#[test]
fn compute_slot_budget_handles_u64_max_without_overflow() {
    let policy = ShrinkPolicy::default();
    let budget = compute_slot_budget(u64::MAX, &policy)
        .expect("u64::MAX p3_total_mib must not panic or overflow");
    assert_eq!(budget.p3_total_mib, u64::MAX);
    assert_eq!(budget.slot_a_mib, budget.slot_b_mib);
    assert_eq!(budget.persist_mib, policy.max_persist_mib);
    let sum = budget
        .ext4_overhead_mib
        .checked_add(budget.slot_a_mib)
        .and_then(|v| v.checked_add(budget.slot_b_mib))
        .and_then(|v| v.checked_add(budget.persist_mib))
        .and_then(|v| v.checked_add(budget.unallocated_slack_mib))
        .expect("checked sum must not overflow");
    assert_eq!(sum, u64::MAX);
}

#[test]
fn factory_validate_rejects_non_linux_mbr_partition_types() {
    let base = FactoryMbrLayout::hardware_factory();
    let policy = ShrinkPolicy::default();
    for bad_type in [0x00u8, 0x05, 0x0C, 0x0F, 0xEE] {
        let mut bad_p1 = base;
        bad_p1.p1.partition_type = bad_type;
        assert!(
            matches!(bad_p1.validate(), Err(LayoutError::InvalidFactoryLayout(_))),
            "p1 type 0x{bad_type:02x} must be rejected"
        );
        assert!(matches!(
            two_stage_mbr::plan_two_stage_install(&bad_p1, 878 * MIB, &policy),
            Err(LayoutError::InvalidFactoryLayout(_))
        ));

        let mut bad_p2 = base;
        bad_p2.p2.partition_type = bad_type;
        assert!(
            matches!(bad_p2.validate(), Err(LayoutError::InvalidFactoryLayout(_))),
            "p2 type 0x{bad_type:02x} must be rejected"
        );
    }
}

#[test]
fn slot_initramfs_format_single_source_magic_and_filenames() {
    let lz4 =
        SlotInitramfsFormat::classify_magic(&[0x02, 0x21, 0x4c, 0x18, 0x00]).expect("lz4-legacy");
    assert_eq!(lz4, SlotInitramfsFormat::Lz4Legacy);
    assert_eq!(lz4.usb_stick_filename(), "slot-initramfs.cpio.lz4");
    assert_eq!(lz4.os_boot_filename(), "initramfs.cpio.lz4");
    assert!(!lz4.is_stock_3_0_35_compatible());

    let zst = SlotInitramfsFormat::classify_magic(&[0x28, 0xb5, 0x2f, 0xfd, 0x20]).expect("zstd");
    assert_eq!(zst, SlotInitramfsFormat::Zstd);
    assert_eq!(zst.usb_stick_filename(), "slot-initramfs.cpio.zst");
    assert_eq!(zst.os_boot_filename(), "initramfs.cpio.zst");
    assert!(!zst.is_stock_3_0_35_compatible());

    let gz = SlotInitramfsFormat::classify_magic(&[0x1f, 0x8b, 0x08]).expect("gzip");
    assert_eq!(gz, SlotInitramfsFormat::Gzip);
    assert_eq!(gz.usb_stick_filename(), "slot-initramfs.cpio.gz");
    assert_eq!(gz.os_boot_filename(), "initramfs.cpio.gz");
    assert!(gz.is_stock_3_0_35_compatible());

    let cpio1 = SlotInitramfsFormat::classify_magic(b"070701000000").expect("newc");
    let cpio2 = SlotInitramfsFormat::classify_magic(b"070702000000").expect("crc");
    assert_eq!(cpio1, SlotInitramfsFormat::NewcCpio);
    assert_eq!(cpio2, SlotInitramfsFormat::NewcCpio);
    assert_eq!(cpio1.usb_stick_filename(), "slot-initramfs.cpio");
    assert_eq!(cpio1.os_boot_filename(), "initrd.cpio");
    assert!(cpio1.is_stock_3_0_35_compatible());

    // Reject standard LZ4 frame, xz, empty/short, and arbitrary garbage fail-closed.
    assert_eq!(
        SlotInitramfsFormat::classify_magic(&[0x04, 0x22, 0x4d, 0x18]),
        None
    );
    assert_eq!(
        SlotInitramfsFormat::classify_magic(&[0xfd, 0x37, 0x7a, 0x58, 0x5a, 0x00]),
        None
    );
    assert_eq!(SlotInitramfsFormat::classify_magic(b""), None);
    assert_eq!(SlotInitramfsFormat::classify_magic(b"07070"), None);

    for fmt in [lz4, zst, gz, cpio1] {
        assert!(
            SlotInitramfsFormat::ALL_OS_BOOT_FILENAMES.contains(&fmt.os_boot_filename()),
            "ALL_OS_BOOT_FILENAMES missing {}",
            fmt.os_boot_filename()
        );
    }
}

#[test]
fn regional_74x_p1_floor_flavor_parsing_and_install_duration_estimates() {
    // Exact 74.x region payload sizes and calibrated Confirm Install durations.
    assert_eq!(
        RegionProfile::Na.typical_resources_used_bytes(),
        919_593_532
    );
    assert_eq!(
        RegionProfile::Adr4a.typical_resources_used_bytes(),
        2_074_701_158
    );
    assert_eq!(
        RegionProfile::Eu.typical_resources_used_bytes(),
        2_529_973_599
    );
    assert_eq!(RegionProfile::Na.estimated_first_install_minutes(), 6);
    assert_eq!(RegionProfile::Adr4a.estimated_first_install_minutes(), 13);
    assert_eq!(RegionProfile::Eu.estimated_first_install_minutes(), 16);

    // Exact Stock /jci/version.ini JCI_SW_FLAVOR parsing (with conservative EU fallback).
    assert_eq!(
        RegionProfile::from_version_ini(
            "JCI_SW_VER=\"MAZ_CMU-150_74.00.324\"\nJCI_SW_FLAVOR=\"cmu150_NA\"\n"
        ),
        RegionProfile::Na
    );
    assert_eq!(
        RegionProfile::from_version_ini(
            "JCI_SW_VER=\"MAZ_CMU-150_74.00.333\"\nJCI_SW_FLAVOR=\"cmu150_ADR\"\n"
        ),
        RegionProfile::Adr4a
    );
    assert_eq!(
        RegionProfile::from_version_ini(
            "JCI_SW_VER=\"MAZ_CMU-150_74.00.324\"\nJCI_SW_FLAVOR=\"cmu150_EU\"\n"
        ),
        RegionProfile::Eu
    );
    assert_eq!(
        RegionProfile::from_version_ini("JCI_SW_FLAVOR=\"cmu150_JP\"\n"),
        RegionProfile::Eu
    );
    assert_eq!(
        RegionProfile::from_version_ini("JCI_SW_VER=\"74.00.324A\"\n"),
        RegionProfile::Eu
    );

    // Even when live p1 usage is tiny (e.g. older firmware), regional 74.x floor holds!
    let factory = FactoryMbrLayout::hardware_factory();
    for (region, min_mib) in [
        (RegionProfile::Na, REGION_MIN_P1_NA_MIB),
        (RegionProfile::Adr4a, REGION_MIN_P1_4A_MIB),
        (RegionProfile::Eu, REGION_MIN_P1_EU_MIB),
    ] {
        let policy = ShrinkPolicy::for_region(region);
        let plan = two_stage_mbr::plan_two_stage_install(&factory, 500 * MIB, &policy)
            .unwrap_or_else(|e| panic!("region {} floor plan failed: {e}", region.as_str()));
        let shrunk_p1_mib = plan.installed.p1.size_mib(SECTOR_SIZE).unwrap();
        assert!(
            shrunk_p1_mib >= min_mib,
            "region {} p1 shrunk to {shrunk_p1_mib} MiB (< floor {min_mib} MiB)",
            region.as_str()
        );
        assert!(plan.installed.p4.size_mib(SECTOR_SIZE).unwrap() >= policy.min_p3_mib);
        // Typical 74.x payload also fits cleanly with p4 >= 512 MiB!
        let typ_plan = two_stage_mbr::plan_two_stage_install(
            &factory,
            region.typical_resources_used_bytes(),
            &policy,
        )
        .unwrap_or_else(|e| panic!("region {} typical plan failed: {e}", region.as_str()));
        assert!(
            typ_plan.installed.p1.size_mib(SECTOR_SIZE).unwrap() >= min_mib,
            "region {} typical p1 below floor",
            region.as_str()
        );
        assert!(typ_plan.installed.p4.size_mib(SECTOR_SIZE).unwrap() >= policy.min_p3_mib);
    }
}
