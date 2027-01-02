// SPDX-License-Identifier: GPL-3.0-or-later

#![forbid(unsafe_code)]

use super::*;

fn golden_v2_block() -> Mzb1ControlBlock {
    Mzb1ControlBlock {
        schema_ver: MZB1_SCHEMA_VER,
        flags: MZB1_FLAG_VERBOSE_UART,
        seq: 0x0102_0304_0506_0708,
        trial_pending: true,
        default_os: DefaultOs::Stock,
        boot_attempts: 2,
        max_attempts: 3,
        next_action: Mzb1NextAction::BootCustomOnce,
        stage2_part_num: 3,
        os_part_num: 4,
        last_stage1_rc: MZB1_RC_OS_LOAD_ERR,
        min_stage1_abi: MZB1_STAGE1_ABI_V2,
        p3_start_lba: 0x0000_0000_0012_3400,
        p3_sectors: 0x0000_0000_0008_0000,
        p4_start_lba: 0x0000_0000_001A_3400,
        p4_sectors: 0x0000_0000_0030_0000,
    }
}

fn recrc_sector(mut buf: [u8; MZB1_SIZE]) -> [u8; MZB1_SIZE] {
    let c = crc32_ieee(&buf[..MZB1_CRC_OFFSET]);
    buf[MZB1_CRC_OFFSET..MZB1_SIZE].copy_from_slice(&c.to_le_bytes());
    buf
}

#[test]
fn crc32_ieee_matches_standard_check_vector() {
    assert_eq!(crc32_ieee(b"123456789"), 0xCBF4_3926);
    assert_eq!(crc32_ieee(b""), 0x0000_0000);
}

#[test]
fn golden_v2_crc_matches_c11_header() {
    let block = golden_v2_block();
    let raw = block.encode().expect("encode golden v2 block");
    assert_eq!(&raw[0x000..0x004], b"MZB1");
    assert_eq!(u16::from_le_bytes([raw[0x004], raw[0x005]]), 2);
    assert_eq!(u16::from_le_bytes([raw[0x006], raw[0x007]]), 0x0001);
    assert_eq!(
        u64::from_le_bytes(raw[0x008..0x010].try_into().unwrap()),
        0x0102_0304_0506_0708
    );
    assert_eq!(raw[0x010], 1); // trial_pending = 1
    assert_eq!(raw[0x011], 0); // reserved0 = 0
    assert_eq!(raw[0x012], 1); // default_os = Stock
    assert_eq!(raw[0x013], 2); // boot_attempts
    assert_eq!(raw[0x014], 3); // max_attempts
    assert_eq!(raw[0x015], 3); // next_action = BootCustomOnce
    assert_eq!(raw[0x016], 3); // stage2_part_num
    assert_eq!(raw[0x017], 4); // os_part_num
    assert_eq!(
        u32::from_le_bytes(raw[0x018..0x01C].try_into().unwrap()),
        MZB1_RC_OS_LOAD_ERR
    );
    assert_eq!(
        u32::from_le_bytes(raw[0x01C..0x020].try_into().unwrap()),
        MZB1_STAGE1_ABI_V2
    );
    assert!(raw[0x040..MZB1_CRC_OFFSET].iter().all(|&b| b == 0));

    // Exact cross-language golden CRC-32 verified against C11 boot/stage1/tests/mzb1_v2_test.c:
    let crc = u32::from_le_bytes(raw[MZB1_CRC_OFFSET..MZB1_SIZE].try_into().unwrap());
    assert_eq!(crc, MZB1_GOLDEN_V2_CRC32);
    assert_eq!(Mzb1ControlBlock::decode(&raw).expect("decode v2"), block);
}

#[test]
fn validation_matrix_rejects_corrupt_header_and_out_of_range_fields() {
    let raw = golden_v2_block().encode().expect("encode golden v2 block");

    let mut bad = raw;
    bad[MZB1_CRC_OFFSET] ^= 0x01;
    assert!(matches!(
        Mzb1ControlBlock::decode(&bad),
        Err(Mzb1Error::BadCrc { .. })
    ));

    let mut bad = raw;
    bad[0..4].copy_from_slice(b"GLC1");
    assert!(matches!(
        Mzb1ControlBlock::decode(&recrc_sector(bad)),
        Err(Mzb1Error::BadMagic(_))
    ));

    for bad_ver in [0u16, 1, 3] {
        let mut bad = raw;
        bad[0x004..0x006].copy_from_slice(&bad_ver.to_le_bytes());
        assert_eq!(
            Mzb1ControlBlock::decode(&recrc_sector(bad)),
            Err(Mzb1Error::UnsupportedSchema(bad_ver))
        );
    }

    let mut bad = raw;
    bad[0x010] = 2;
    assert_eq!(
        Mzb1ControlBlock::decode(&recrc_sector(bad)),
        Err(Mzb1Error::InvalidTrialPending(2))
    );

    // reserved0 != 0 rejected (prevents v1 pending_slot=0xFF aliasing!).
    for r0 in [1u8, 0xFF] {
        let mut bad = raw;
        bad[0x011] = r0;
        assert_eq!(
            Mzb1ControlBlock::decode(&recrc_sector(bad)),
            Err(Mzb1Error::NonZeroReserved0(r0))
        );
    }

    let mut bad = raw;
    bad[0x012] = 2;
    assert_eq!(
        Mzb1ControlBlock::decode(&recrc_sector(bad)),
        Err(Mzb1Error::InvalidDefaultOs(2))
    );
    for att in [0u8, 11] {
        let mut bad = raw;
        bad[0x014] = att;
        assert_eq!(
            Mzb1ControlBlock::decode(&recrc_sector(bad)),
            Err(Mzb1Error::InvalidMaxAttempts(att))
        );
    }
    let mut bad = raw;
    bad[0x015] = 5;
    assert_eq!(
        Mzb1ControlBlock::decode(&recrc_sector(bad)),
        Err(Mzb1Error::InvalidNextAction(5))
    );
    for p in [2u8, 5] {
        let mut bad = raw;
        bad[0x016] = p;
        assert_eq!(
            Mzb1ControlBlock::decode(&recrc_sector(bad)),
            Err(Mzb1Error::InvalidPartitionNum {
                field: "stage2_part_num",
                value: p
            })
        );
        let mut bad = raw;
        bad[0x017] = p;
        assert_eq!(
            Mzb1ControlBlock::decode(&recrc_sector(bad)),
            Err(Mzb1Error::InvalidPartitionNum {
                field: "os_part_num",
                value: p
            })
        );
    }
}

#[test]
fn dual_sector_arbitration_picks_highest_seq_and_recovers_torn_writes() {
    let b1 = Mzb1ControlBlock {
        seq: 10,
        trial_pending: true,
        boot_attempts: 1,
        ..Mzb1ControlBlock::default()
    };
    let b2 = Mzb1ControlBlock {
        seq: 11,
        trial_pending: false,
        boot_attempts: 0,
        ..Mzb1ControlBlock::default()
    };
    let s1 = b1.encode().unwrap();
    let s5 = b2.encode().unwrap();

    let arb = Mzb1ControlBlock::arbitrate(&s1, &s5).unwrap();
    assert_eq!(arb.block.seq, 11);
    assert!(!arb.block.trial_pending);
    assert_eq!(arb.active_sector, MZB1_SECTOR_B);
    assert_eq!(arb.next_write_sector, MZB1_SECTOR_A);
    assert!(!arb.has_torn_sibling());

    let (target_lba, s1_next) = arb.prepare_next_write(arb.block.clone()).unwrap();
    assert_eq!(target_lba, MZB1_SECTOR_A);
    let arb2 = Mzb1ControlBlock::arbitrate(&s1_next, &s5).unwrap();
    assert_eq!(arb2.block.seq, 12);
    assert_eq!(arb2.active_sector, MZB1_SECTOR_A);
    assert_eq!(arb2.next_write_sector, MZB1_SECTOR_B);

    // Torn Copy A falls back cleanly to Copy B.
    let mut torn = s1_next;
    torn[0x010] ^= 0xFF;
    let recovered = Mzb1ControlBlock::arbitrate(&torn, &s5).unwrap();
    assert_eq!(recovered.block.seq, 11);
    assert_eq!(recovered.active_sector, MZB1_SECTOR_B);
    assert_eq!(recovered.next_write_sector, MZB1_SECTOR_A);
    assert!(recovered.has_torn_sibling());

    let zeros = [0u8; MZB1_SIZE];
    assert_eq!(
        Mzb1ControlBlock::arbitrate(&zeros, &zeros),
        Err(Mzb1Error::NoValidCopy)
    );
}

#[test]
fn settle_clears_trial_attempts_and_last_stage1_rc() {
    let active = Mzb1ControlBlock {
        trial_pending: true,
        boot_attempts: 2,
        last_stage1_rc: MZB1_RC_OS_LOAD_ERR,
        ..Mzb1ControlBlock::default()
    };
    assert!(!active.is_settled());
    let settled = active.mark_boot_settled().unwrap();
    assert!(settled.is_settled());
    assert!(!settled.trial_pending);
    assert_eq!(settled.boot_attempts, 0);
    assert_eq!(settled.last_stage1_rc, MZB1_RC_OK);
}

#[test]
fn c_header_mzb1_h_matches_rust_offsets_and_constants() {
    let header_path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../stage1/board/mazda/cmu_gen1/mzb1.h");
    let src = std::fs::read_to_string(&header_path)
        .expect("boot/stage1/board/mazda/cmu_gen1/mzb1.h must exist");

    for required in [
        "#define MZB1_MAGIC_LE",
        "#define MZB1_SCHEMA_VER\t\t\t2U",
        "#define MZB1_SECTOR_A\t\t\t1U",
        "#define MZB1_SECTOR_B\t\t\t5U",
        "#define MZB1_STAGE1_ABI_V2\t\t2U",
        "#define MZB1_RC_OS_LOAD_ERR\t\t3U",
        "#define MZB1_DEFAULT_STAGE2_PART\t3U",
        "#define MZB1_DEFAULT_OS_PART\t\t4U",
        "_Static_assert(sizeof(struct mzb1_block) == 512",
        "_Static_assert(offsetof(struct mzb1_block, seq) == 0x008",
        "_Static_assert(offsetof(struct mzb1_block, trial_pending) == 0x010",
        "_Static_assert(offsetof(struct mzb1_block, reserved0) == 0x011",
        "_Static_assert(offsetof(struct mzb1_block, next_action) == 0x015",
        "_Static_assert(offsetof(struct mzb1_block, stage2_part_num) == 0x016",
        "_Static_assert(offsetof(struct mzb1_block, os_part_num) == 0x017",
        "_Static_assert(offsetof(struct mzb1_block, p3_start_lba) == 0x020",
        "_Static_assert(offsetof(struct mzb1_block, p4_start_lba) == 0x030",
        "_Static_assert(offsetof(struct mzb1_block, crc32) == 0x1FC",
    ] {
        assert!(
            src.contains(required),
            "mzb1.h missing required ABI invariant `{required}`"
        );
    }

    let def = Mzb1ControlBlock::default();
    assert_eq!(def.stage2_part_num, 3);
    assert_eq!(def.os_part_num, 4);
    assert_eq!(def.min_stage1_abi, MZB1_STAGE1_ABI_V2);
    assert_eq!(
        Mzb1ControlBlock::decode(&def.encode().unwrap()).unwrap(),
        def
    );
}
