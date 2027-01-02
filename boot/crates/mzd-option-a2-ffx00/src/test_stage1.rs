// SPDX-License-Identifier: GPL-3.0-or-later
//! Unit tests for Stage 1 `TOOB` installation, dynamic `/dev/ffx00` layouts, and durable atomic
//! backup file writes.

use super::*;
use crate::sha256::Sha256;
use mzd_boot_layout::mzd1::build_synthetic_mzd1_image;
use std::fs;
use std::path::Path;

fn encode_toob_sector0(entries: &[(u32, u32, u32, u32)]) -> [u8; SECTOR_SIZE] {
    let mut sec0 = [0u8; SECTOR_SIZE];
    sec0[0..4].copy_from_slice(&TOOB_MAGIC.to_le_bytes());
    sec0[4..8].copy_from_slice(&(entries.len() as u32).to_le_bytes());
    for (idx, (kind, payload_bytes, start_sector, num_sectors)) in entries.iter().enumerate() {
        let off = TOOB_ENTRIES_OFFSET + idx * (TOOB_ENTRY_SIZE as usize);
        sec0[off..off + 4].copy_from_slice(&kind.to_le_bytes());
        sec0[off + 4..off + 8].copy_from_slice(&TOOB_ENTRY_SIZE.to_le_bytes());
        sec0[off + 8..off + 12].copy_from_slice(&payload_bytes.to_le_bytes());
        sec0[off + 12..off + 16].copy_from_slice(&start_sector.to_le_bytes());
        sec0[off + 16..off + 20].copy_from_slice(&num_sectors.to_le_bytes());
    }
    sec0
}

fn make_synthetic_factory_ffx00(path: &Path) -> [u8; SECTOR_SIZE] {
    let mut img = vec![0xfeu8; FFX00_TOTAL_BYTES as usize];
    // Synthetic Stock kernel (sectors 1..=32), initrd (33..=40), cmdline (41..=41)
    let mut k = vec![0x11u8; 16 * 1024];
    let k_len = k.len() as u32;
    k[0x24..0x28].copy_from_slice(&ARM_ZIMAGE_MAGIC_LE);
    k[0x28..0x2c].copy_from_slice(&0u32.to_le_bytes());
    k[0x2c..0x30].copy_from_slice(&k_len.to_le_bytes());
    let initrd = b"070701synthetic-stock-initrd-bytes".to_vec();
    let cmd = b"console=ttymxc1,115200 video=mxcfb0:dev=ldb\0";

    let sec0 = encode_toob_sector0(&[
        (
            TOOB_TYPE_KERNEL,
            k.len() as u32,
            1,
            (k.len() / SECTOR_SIZE) as u32,
        ),
        (TOOB_TYPE_INITRD, initrd.len() as u32, 33, 1),
        (TOOB_TYPE_CMDLINE, cmd.len() as u32, 41, 1),
    ]);
    img[0..SECTOR_SIZE].copy_from_slice(&sec0);
    img[SECTOR_SIZE..SECTOR_SIZE + k.len()].copy_from_slice(&k);
    img[33 * SECTOR_SIZE..33 * SECTOR_SIZE + initrd.len()].copy_from_slice(&initrd);
    img[41 * SECTOR_SIZE..41 * SECTOR_SIZE + cmd.len()].copy_from_slice(cmd);
    fs::write(path, &img).unwrap();
    sec0
}

fn build_larger_stock_fixture_image(total_sectors: u32) -> (Vec<u8>, [u8; SECTOR_SIZE]) {
    let total_bytes = (total_sectors as usize) * SECTOR_SIZE;
    let mut img = vec![0xfeu8; total_bytes];
    // Stock kernel: sectors 1..=5,700 (5,700 sectors), cmdline: 5,701 (1), initrd: 5,702..=9,499 (3,798) -> end = 9,500
    let sec0 = encode_toob_sector0(&[
        (TOOB_TYPE_KERNEL, 5_700 * 512 - 17, 1, 5_700),
        (TOOB_TYPE_CMDLINE, 128, 5_701, 1),
        (TOOB_TYPE_INITRD, 3_798 * 512 - 33, 5_702, 3_798),
    ]);
    img[0..SECTOR_SIZE].copy_from_slice(&sec0);
    // Seed deterministic Stock bytes across sectors 1..9,505 (including the 5-sector guard band!)
    for sec in 1..9_505usize {
        img[sec * SECTOR_SIZE..(sec + 1) * SECTOR_SIZE].fill(((sec * 37 + 13) & 0xff) as u8);
    }
    // Stamp valid ARM32 zImage header + NUL cmdline + CPIO/gzip initrd header so
    // `extract_stock_components_from_ffx00` validates Stock components cleanly.
    let k_bytes = 5_700u32 * 512 - 17;
    img[SECTOR_SIZE + 0x24..SECTOR_SIZE + 0x28].copy_from_slice(&ARM_ZIMAGE_MAGIC_LE);
    img[SECTOR_SIZE + 0x28..SECTOR_SIZE + 0x2c].copy_from_slice(&0u32.to_le_bytes());
    img[SECTOR_SIZE + 0x2c..SECTOR_SIZE + 0x30].copy_from_slice(&k_bytes.to_le_bytes());
    let cmd_off = 5_701 * SECTOR_SIZE;
    img[cmd_off..cmd_off + SECTOR_SIZE].fill(0);
    let cmd_bytes = b"console=ttymxc1,115200 video=mxcfb0:dev=ldb\0";
    img[cmd_off..cmd_off + cmd_bytes.len()].copy_from_slice(cmd_bytes);
    let ir_off = 5_702 * SECTOR_SIZE;
    img[ir_off..ir_off + 6].copy_from_slice(b"070701");
    (img, sec0)
}

fn verify_dynamic_larger_stock_roundtrip(total_sectors: u32) {
    let dir = std::env::temp_dir().join(format!(
        "mzd-dyn-ffx-{total_sectors}-{}",
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();

    let (img, factory_sec0) = build_larger_stock_fixture_image(total_sectors);
    let (_parsed_factory, layout) =
        Ffx00Layout::from_factory_toob(&factory_sec0, total_sectors).unwrap();
    assert_eq!(layout.stock_entries_end_excl, 9_500);
    assert_eq!(layout.stock_protected_end_excl, 9_505);
    assert_eq!(layout.cmdline_sector, 9_728);
    assert_eq!(layout.payload_start_sector, 9_744);
    assert_eq!(layout.max_end_sector_excl, total_sectors - 64);

    let orig_stock_bytes = img[SECTOR_SIZE..9_505 * SECTOR_SIZE].to_vec();
    let orig_stock_sha = Sha256::hash_bytes(&orig_stock_bytes);

    let ffx = dir.join("ffx00.img");
    fs::write(&ffx, &img).unwrap();
    let boot1 = dir.join("boot1.img");
    fs::write(&boot1, vec![0u8; 1024 * 1024]).unwrap();

    let s1 = build_synthetic_mzd1_image(1, 0, 0, 1, &vec![0x9au8; 80 * 1024]);
    let s1_path = dir.join("mzd-stage1.bin");
    fs::write(&s1_path, &s1).unwrap();
    let s1_sha = Sha256::hash_bytes(&s1);

    let rep = install_stage1_toob(
        &ffx,
        &s1_path,
        &factory_sec0,
        &Stage1InstallOptions {
            cmdline: DEFAULT_STAGE1_CMDLINE.to_string(),
            expected_stock_sha256: Some(orig_stock_sha),
            expected_stage1_sha256: Some(s1_sha),
            boot1_path: Some(boot1.clone()),
            require_clean_canvas: true,
            allow_upgrade_from_option_a2: false,
            dry_run: false,
            auth: WriteSafetyAuth {
                allow_regular_file: true,
                human_signoff_and_backup: false,
                confirmed_device_size: None,
            },
        },
    )
    .expect("install Stage 1 onto dynamic larger Stock /dev/ffx00");
    assert_eq!(rep.stock_protected_sha256, orig_stock_sha);

    // Verify Stage 1 placed at dynamic sector 9,744 (NOT hardcoded 8,208!) and Stock 1..9,505 untouched!
    let post_img = fs::read(&ffx).unwrap();
    assert_eq!(
        &post_img[SECTOR_SIZE..9_505 * SECTOR_SIZE],
        orig_stock_bytes.as_slice()
    );
    let live_toob =
        parse_toob_sector_for_total(post_img[0..SECTOR_SIZE].try_into().unwrap(), total_sectors)
            .unwrap();
    assert_eq!(
        live_toob
            .entries
            .iter()
            .find(|e| e.kind == TOOB_TYPE_CMDLINE)
            .unwrap()
            .start_sector,
        9_728
    );
    assert_eq!(
        live_toob
            .entries
            .iter()
            .find(|e| e.kind == TOOB_TYPE_KERNEL)
            .unwrap()
            .start_sector,
        9_744
    );

    // Live inspect + Stock extraction + full revert all work dynamically!
    let live_s1 = inspect_installed_stage1_mzd1(&ffx)
        .unwrap()
        .expect("Stage 1 detected at dynamic offset");
    assert_eq!(live_s1.sha256, s1_sha);

    let extracted = extract_stock_components_from_ffx00(&ffx, &factory_sec0).unwrap();
    assert_eq!(extracted.stock_zimage.len(), 5_700 * 512 - 17);
    assert_eq!(extracted.stock_initrd.len(), 3_798 * 512 - 33);

    revert_to_factory_from_bytes(
        &ffx,
        &factory_sec0,
        &RevertOptions {
            expected_stock_sha256: Some(orig_stock_sha),
            restore_erased_fill: true,
            boot1_path: Some(boot1),
            scrub_boot1: true,
            dry_run: false,
            auth: WriteSafetyAuth {
                allow_regular_file: true,
                human_signoff_and_backup: false,
                confirmed_device_size: None,
            },
        },
    )
    .expect("revert dynamic ffx00 back to exact factory bytes");
    assert_eq!(fs::read(&ffx).unwrap(), img);
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn stage1_toob_install_upgrade_inspect_and_stock_extract_roundtrip() {
    let dir = std::env::temp_dir().join(format!("mzd-stage1-toob-test-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();

    let ffx = dir.join("ffx00.img");
    let boot1 = dir.join("boot1.img");
    fs::write(&boot1, vec![0u8; 4 * 1024 * 1024]).unwrap();
    let factory_sec0 = make_synthetic_factory_ffx00(&ffx);

    // 1. Extract Stock components directly from live ffx00 (zero redistribution!)
    let stock =
        extract_stock_components_from_ffx00(&ffx, &factory_sec0).expect("extract stock components");
    assert_eq!(stock.stock_zimage.len(), 16 * 1024);
    assert!(stock.stock_initrd.starts_with(b"070701"));
    assert_eq!(
        stock.stock_cmdline,
        "console=ttymxc1,115200 video=mxcfb0:dev=ldb"
    );
    assert!(inspect_installed_stage1_mzd1(&ffx).unwrap().is_none());

    // 2. Install Stage 1 v1.0.0 into ffx00
    let s1_v1 = build_synthetic_mzd1_image(1, 0, 0, 1, &vec![0xaau8; 76 * 1024]);
    let s1_v1_path = dir.join("mzd-stage1-v1.bin");
    fs::write(&s1_v1_path, &s1_v1).unwrap();
    let s1_v1_sha = Sha256::hash_bytes(&s1_v1);

    let rep1 = install_stage1_toob(
        &ffx,
        &s1_v1_path,
        &factory_sec0,
        &Stage1InstallOptions {
            cmdline: DEFAULT_STAGE1_CMDLINE.to_string(),
            expected_stock_sha256: None,
            expected_stage1_sha256: Some(s1_v1_sha),
            boot1_path: Some(boot1.clone()),
            require_clean_canvas: true,
            allow_upgrade_from_option_a2: false,
            dry_run: false,
            auth: WriteSafetyAuth {
                allow_regular_file: true,
                human_signoff_and_backup: false,
                confirmed_device_size: None,
            },
        },
    )
    .expect("install Stage 1 v1.0.0");
    assert!(rep1.sector0_flipped);
    assert!(!rep1.stage0_reverted_stock);
    assert_eq!(rep1.stage1_header.semver_string(), "1.0.0");
    assert!(rep1.tail_margin_sectors >= 64);

    // Live inspect reads MZD1 v1.0.0 + exact SHA-256!
    let info1 = inspect_installed_stage1_mzd1(&ffx)
        .unwrap()
        .expect("Stage 1 detected");
    assert_eq!(info1.header.semver_string(), "1.0.0");
    assert_eq!(info1.sha256, s1_v1_sha);

    // Protected Stock 1..=7,788 can STILL be extracted via factory_sec0 even after Stage 1 flash!
    let stock_after = extract_stock_components_from_ffx00(&ffx, &factory_sec0)
        .expect("extract stock after Stage 1 install");
    assert_eq!(stock_after.stock_zimage, stock.stock_zimage);
    assert_eq!(stock_after.stock_initrd, stock.stock_initrd);

    // 3. Upgrade to Stage 1 v1.1.0 triggers Stage-0 Stock-first revert!
    let s1_v2 = build_synthetic_mzd1_image(1, 1, 0, 1, &vec![0xbbu8; 79 * 1024]);
    let s1_v2_path = dir.join("mzd-stage1-v2.bin");
    fs::write(&s1_v2_path, &s1_v2).unwrap();
    let s1_v2_sha = Sha256::hash_bytes(&s1_v2);

    let rep2 = install_stage1_toob(
        &ffx,
        &s1_v2_path,
        &factory_sec0,
        &Stage1InstallOptions {
            cmdline: DEFAULT_STAGE1_CMDLINE.to_string(),
            expected_stock_sha256: Some(rep1.stock_protected_sha256),
            expected_stage1_sha256: Some(s1_v2_sha),
            boot1_path: Some(boot1.clone()),
            require_clean_canvas: true,
            allow_upgrade_from_option_a2: true,
            dry_run: false,
            auth: WriteSafetyAuth {
                allow_regular_file: true,
                human_signoff_and_backup: false,
                confirmed_device_size: None,
            },
        },
    )
    .expect("upgrade Stage 1 v1.1.0");
    assert!(rep2.stage0_reverted_stock);
    assert_eq!(rep2.stage1_header.semver_string(), "1.1.0");
    let info2 = inspect_installed_stage1_mzd1(&ffx)
        .unwrap()
        .expect("Stage 1 v1.1.0 detected");
    assert_eq!(info2.header.semver_string(), "1.1.0");
    assert_eq!(info2.sha256, s1_v2_sha);

    // 4. Tampered MZD1 CRC fails closed BEFORE touching Sector 0!
    let mut bad_s1 = s1_v2;
    bad_s1[0x90] ^= 0x55;
    let bad_path = dir.join("mzd-stage1-bad.bin");
    fs::write(&bad_path, &bad_s1).unwrap();
    assert!(
        install_stage1_toob(
            &ffx,
            &bad_path,
            &factory_sec0,
            &Stage1InstallOptions {
                cmdline: DEFAULT_STAGE1_CMDLINE.to_string(),
                expected_stock_sha256: None,
                expected_stage1_sha256: None,
                boot1_path: Some(boot1),
                require_clean_canvas: true,
                allow_upgrade_from_option_a2: true,
                dry_run: false,
                auth: WriteSafetyAuth {
                    allow_regular_file: true,
                    human_signoff_and_backup: false,
                    confirmed_device_size: None,
                },
            },
        )
        .is_err()
    );
    // Live ffx00 remains untouched on v1.1.0!
    assert_eq!(
        inspect_installed_stage1_mzd1(&ffx).unwrap().unwrap().sha256,
        s1_v2_sha
    );
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn dynamic_ffx00_layout_parity_74_and_larger_stock_and_varied_ffx_sizes() {
    // 1. Exact 74.00.324A parity check
    let ref_layout = Ffx00Layout::reference_74();
    assert_eq!(ref_layout.total_sectors, FFX00_TOTAL_SECTORS);
    assert_eq!(ref_layout.stock_entries_end_excl, 7_784);
    assert_eq!(
        ref_layout.stock_protected_end_excl,
        STOCK_PROTECTED_LAST_SECTOR_INCL + 1
    );
    assert_eq!(ref_layout.cmdline_sector, LINUX7_CMDLINE_SECTOR);
    assert_eq!(ref_layout.payload_start_sector, LINUX7_KERNEL_START_SECTOR);
    assert_eq!(ref_layout.max_end_sector_excl, LINUX7_MAX_END_SECTOR_EXCL);

    // 2. Synthetic larger Stock firmware (entries_end = 9,500 -> protected = 9,505 ->
    //    cmdline = 9,728 -> payload = 9,744) on BOTH smaller (32,768 sectors = 16 MiB) and
    //    larger (65,536 sectors = 32 MiB) /dev/ffx00 images!
    for total_sectors in [32_768u32, FFX00_TOTAL_SECTORS, 65_536u32] {
        verify_dynamic_larger_stock_roundtrip(total_sectors);
    }

    // 3. Overflow / insufficient headroom fails closed!
    let tight_s0 = encode_toob_sector0(&[
        (TOOB_TYPE_KERNEL, 10_000 * 512, 1, 10_000),
        (TOOB_TYPE_INITRD, 6_300 * 512, 10_001, 6_300),
    ]);
    assert!(Ffx00Layout::from_factory_toob(&tight_s0, 16_384).is_err());

    // 4. Shifted custom TOOB with type=0 starting at >= 512 (e.g. sector 1000, not a valid
    //    Option A2 aligned table) MUST be rejected by Ffx00Layout::from_factory_toob()!
    let shifted_s0 = encode_toob_sector0(&[
        (TOOB_TYPE_KERNEL, 2_000 * 512, 1_000, 2_000),
        (TOOB_TYPE_INITRD, 1_000 * 512, 3_000, 1_000),
    ]);
    assert!(Ffx00Layout::from_factory_toob(&shifted_s0, FFX00_TOTAL_SECTORS).is_err());
    assert!(validate_factory_sector0_for_total(&shifted_s0, FFX00_TOTAL_SECTORS).is_err());
    assert!(validate_factory_sector0(&shifted_s0).is_err());
}

#[test]
fn write_atomic_regular_backup_syncs_parent_dir_overwrites_cleanly_and_rejects_symlinks() {
    let dir = std::env::temp_dir().join(format!(
        "mzd-atomic-bak-durability-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos()
    ));
    fs::create_dir_all(&dir).unwrap();

    // 1. Fresh atomic write commits via rename + fsync(parent_dir) with zero leftover `.tmp-a2`.
    let dst = dir.join("stage2-overlay.cpio.gz");
    let tmp = dst.with_extension("tmp-a2");
    let v1 = b"stage2-overlay-v1-payload".to_vec();
    let d1 = write_atomic_regular_backup(&dst, &v1).expect("fresh atomic write");
    assert_eq!(d1, Sha256::hash_bytes(&v1));
    assert_eq!(fs::read(&dst).unwrap(), v1);
    assert!(!tmp.exists(), "no orphaned .tmp-a2 after fresh write");

    // 2. Clean atomic overwrite replaces bytes durably and leaves zero `.tmp-a2`.
    let v2 = b"stage2-overlay-v2-updated-payload-bytes".to_vec();
    let d2 = write_atomic_regular_backup(&dst, &v2).expect("atomic overwrite");
    assert_eq!(d2, Sha256::hash_bytes(&v2));
    assert_eq!(fs::read(&dst).unwrap(), v2);
    assert!(!tmp.exists(), "no orphaned .tmp-a2 after overwrite");
    let entries: Vec<String> = fs::read_dir(&dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    assert_eq!(entries, vec!["stage2-overlay.cpio.gz"]);

    // 3. `sync_parent_dir_durable` enforces O_DIRECTORY (passes on dir, fails on non-dir/missing).
    assert!(sync_parent_dir_durable(&dst).is_ok());
    assert!(sync_parent_dir_durable(&dst.join("child")).is_err());
    assert!(sync_parent_dir_durable(&dir.join("missing-parent/file.bin")).is_err());

    // 4. Symlink destination and symlink `.tmp-a2` are rejected fail-closed.
    let decoy = dir.join("decoy.bin");
    fs::write(&decoy, b"untouched").unwrap();
    let sym_dst = dir.join("sym-out.bin");
    std::os::unix::fs::symlink(&decoy, &sym_dst).unwrap();
    assert!(matches!(
        write_atomic_regular_backup(&sym_dst, b"overwrite"),
        Err(OptionA2Error::ForbiddenTarget(_))
    ));
    assert_eq!(fs::read(&decoy).unwrap(), b"untouched");

    let dst_with_sym_tmp = dir.join("sym-tmp-target.bin");
    std::os::unix::fs::symlink(&decoy, dst_with_sym_tmp.with_extension("tmp-a2")).unwrap();
    assert!(matches!(
        write_atomic_regular_backup(&dst_with_sym_tmp, b"overwrite"),
        Err(OptionA2Error::ForbiddenTarget(_))
    ));
    assert_eq!(fs::read(&decoy).unwrap(), b"untouched");

    // 5. Multi-chunk (> 1 MiB) `write_atomic_regular_backup_with_progress` emits strictly
    //    monotonic incremental writeback progress points and verifies exact SHA-256!
    let big_dst = dir.join("zImage");
    let big_payload: Vec<u8> = (0..(1_600 * 1024usize)).map(|i| (i % 251) as u8).collect();
    let mut pts = Vec::new();
    let big_sha =
        write_atomic_regular_backup_with_progress(&big_dst, &big_payload, |done, total| {
            pts.push((done, total))
        })
        .expect("chunked atomic write");
    assert_eq!(big_sha, Sha256::hash_bytes(&big_payload));
    assert_eq!(fs::read(&big_dst).unwrap(), big_payload);
    assert!(!big_dst.with_extension("tmp-a2").exists());
    assert_eq!(pts.first(), Some(&(0, big_payload.len() as u64)));
    assert_eq!(
        pts.last(),
        Some(&(big_payload.len() as u64, big_payload.len() as u64))
    );
    assert!(
        pts.len() >= 4,
        "expected multi-chunk incremental progress ticks, got {pts:?}"
    );
    for w in pts.windows(2) {
        assert!(w[1].0 >= w[0].0 && w[1].1 == w[0].1);
    }

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn four_a_adr_7791_sector_stock_toob_inspect_install_and_revert() {
    let dir = std::env::temp_dir().join(format!(
        "mzd-a2-4a-adr-7791-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos()
    ));
    fs::create_dir_all(&dir).unwrap();
    let ffx = dir.join("ffx00_4a_adr.img");

    // 4A ADR 74.00.333A Stock TOOB spans sectors 1..=7,785 (stock_entries_end_excl = 7,786,
    // stock_protected_end_excl = 7,791), exceeding the legacy hardcoded 7,784 / 7,789 bounds!
    let adr_s0 = encode_toob_sector0(&[
        (TOOB_TYPE_KERNEL, 4_002 * 512, 1, 4_002),
        (TOOB_TYPE_CMDLINE, 64, 4_003, 1),
        (TOOB_TYPE_INITRD, 3_782 * 512, 4_004, 3_782),
    ]);
    let (_, layout) = Ffx00Layout::from_factory_toob(&adr_s0, FFX00_TOTAL_SECTORS)
        .expect("4A ADR 7,791-sector layout must be accepted");
    assert_eq!(layout.stock_protected_end_excl, 7_791);
    assert_eq!(layout.cmdline_sector, 8_192);
    assert_eq!(layout.payload_start_sector, 8_208);

    let mut img = vec![FFX_ERASED_FILL_BYTE; FFX00_TOTAL_BYTES as usize];
    img[0..512].copy_from_slice(&adr_s0);
    // Mark Stock sectors 1..7,791 with distinct pattern including sectors 7,789 and 7,790!
    img[512..7_791 * 512].fill(0x4A);
    img[512 + ARM_ZIMAGE_MAGIC_OFFSET..512 + ARM_ZIMAGE_MAGIC_OFFSET + 4]
        .copy_from_slice(&ARM_ZIMAGE_MAGIC_LE);
    let expected_stock_sha = Sha256::hash_bytes(&img[512..7_791 * 512]);
    fs::write(&ffx, &img).unwrap();

    // 1. FactoryStock inspect_target reports dynamic 7,791 protected end!
    let rep_stock = inspect_target(&ffx).expect("inspect 4A ADR FactoryStock");
    assert_eq!(rep_stock.stock_protected_end_excl, 7_791);
    assert_eq!(rep_stock.stock_protected_sha256, expected_stock_sha);
    assert!(rep_stock.toob_error.is_none());
    assert!(rep_stock.tail_is_erased_fe);

    // 2. Install Stage 1 cleanly without touching sectors 1..7,791!
    let stage1 =
        mzd_boot_layout::mzd1::build_synthetic_mzd1_image(2, 0, 0, 2, &vec![0x77u8; 76 * 1024]);
    let s1_sha = Sha256::hash_bytes(&stage1);
    let inst = install_stage1_toob_bytes(
        &ffx,
        &stage1,
        &adr_s0,
        &Stage1InstallOptions {
            cmdline: DEFAULT_STAGE1_CMDLINE.to_string(),
            expected_stock_sha256: Some(expected_stock_sha),
            expected_stage1_sha256: Some(s1_sha),
            boot1_path: None,
            require_clean_canvas: true,
            allow_upgrade_from_option_a2: false,
            dry_run: false,
            auth: WriteSafetyAuth {
                allow_regular_file: true,
                ..WriteSafetyAuth::default()
            },
        },
    )
    .expect("Stage 1 install on 4A ADR 7,791-sector ffx00 must succeed");
    assert_eq!(inst.stage1_sha256, s1_sha);

    // 3. Stage-1-installed inspect_target uses dynamic stage1_start (8,192), never truncated 7,789!
    let rep_s1 = inspect_target(&ffx).expect("inspect 4A ADR Stage 1 installed");
    assert_eq!(rep_s1.stock_protected_end_excl, 8_192);
    assert!(rep_s1.toob_error.is_none());

    // 4. Revert restores exact 4A ADR Sector 0 and scrubs strictly [7,791..max_end) leaving
    //    sectors 7,789..7,791 inside the Stock protected window untouched!
    let rev = revert_to_factory_from_bytes(
        &ffx,
        &adr_s0,
        &RevertOptions {
            expected_stock_sha256: Some(expected_stock_sha),
            restore_erased_fill: true,
            boot1_path: None,
            scrub_boot1: false,
            dry_run: false,
            auth: WriteSafetyAuth {
                allow_regular_file: true,
                ..WriteSafetyAuth::default()
            },
        },
    )
    .expect("revert 4A ADR ffx00");
    assert_eq!(rev.stock_protected_sha256, expected_stock_sha);
    let final_bytes = fs::read(&ffx).unwrap();
    assert_eq!(
        final_bytes, img,
        "4A ADR revert must be bit-for-bit identical"
    );

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn torn_post_up_mzf1_refresh_recovers_on_retry_and_preserves_boot1_fill_on_scrub() {
    use crate::mzf1::{
        MZF1_SLOT_A_OFFSET, MZF1_SLOT_B_OFFSET, Mzf1Anchor, Mzf1AnchorOutcome, ensure_mzf1_anchor,
        read_mzf1_anchor, refresh_mzf1_anchor_from_live_stock, scrub_boot1_to_factory_fill,
    };
    use crate::sha256::Digest;

    let dir = std::env::temp_dir().join(format!(
        "mzd-a2-torn-mzf1-refresh-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos()
    ));
    fs::create_dir_all(&dir).unwrap();
    let boot1 = dir.join("boot1.img");

    let stale_s0 = encode_toob_sector0(&[
        (TOOB_TYPE_KERNEL, 4_000 * 512, 1, 4_000),
        (TOOB_TYPE_CMDLINE, 64, 4_001, 1),
        (TOOB_TYPE_INITRD, 3_782 * 512, 4_002, 3_782),
    ]);
    let newer_s0 = encode_toob_sector0(&[
        (TOOB_TYPE_KERNEL, 4_002 * 512, 1, 4_002),
        (TOOB_TYPE_CMDLINE, 64, 4_003, 1),
        (TOOB_TYPE_INITRD, 3_782 * 512, 4_004, 3_782),
    ]);
    let stale_sha = Digest([0x11; 32]);
    let newer_sha = Digest([0x22; 32]);

    let write_torn_boot1 = || {
        let mut raw = vec![0xffu8; 1024 * 1024];
        let a_new = Mzf1Anchor::new(newer_s0, newer_sha, 0xff).unwrap().encode();
        let b_old = Mzf1Anchor::new(stale_s0, stale_sha, 0xff).unwrap().encode();
        raw[MZF1_SLOT_A_OFFSET as usize..MZF1_SLOT_A_OFFSET as usize + a_new.len()]
            .copy_from_slice(&a_new);
        raw[MZF1_SLOT_B_OFFSET as usize..MZF1_SLOT_B_OFFSET as usize + b_old.len()]
            .copy_from_slice(&b_old);
        fs::write(&boot1, &raw).unwrap();
    };

    // 1. Power-cut torn state: Slot A = newer post-.up (0xFF), Slot B = stale pre-.up (0xFF).
    //    Strict read/ensure MUST still fail closed with IntegrityMismatch!
    write_torn_boot1();
    assert!(matches!(
        read_mzf1_anchor(&boot1),
        Err(OptionA2Error::IntegrityMismatch(_))
    ));
    assert!(matches!(
        ensure_mzf1_anchor(&boot1, &newer_s0, newer_sha, true, false),
        Err(OptionA2Error::IntegrityMismatch(_))
    ));

    // 2. Retrying post-.up refresh recognizes the torn refresh, preserves boot1_factory_fill=0xFF,
    //    and writes both slots cleanly!
    let outcome = refresh_mzf1_anchor_from_live_stock(&boot1, &newer_s0, newer_sha, true, false)
        .expect("torn post-.up refresh retry must recover cleanly");
    assert_eq!(
        outcome,
        Mzf1AnchorOutcome::Refreshed {
            boot1_factory_fill: 0xff
        }
    );
    let loaded = read_mzf1_anchor(&boot1)
        .expect("both slots valid after recovery")
        .expect("anchor present");
    assert!(loaded.slot_a_valid && loaded.slot_b_valid);
    assert_eq!(loaded.anchor.factory_sector0, newer_s0);
    assert_eq!(loaded.anchor.stock_protected_sha256, newer_sha);
    assert_eq!(loaded.anchor.boot1_factory_fill, 0xff);

    // 3. Scrubbing directly from the torn state recovers boot1_factory_fill=0xFF (NOT 0x00!)
    //    and restores every byte of boot1 to 0xFF!
    write_torn_boot1();
    let scrub = scrub_boot1_to_factory_fill(&boot1, None, true, false)
        .expect("scrub from torn refresh must recover boot1_factory_fill=0xFF");
    assert_eq!(scrub.fill_byte, 0xff);
    assert!(fs::read(&boot1).unwrap().iter().all(|&b| b == 0xff));

    // 4. `probe_live_factory_stock_sector0` fails loudly on missing/truncated `/dev/ffx00`!
    assert!(probe_live_factory_stock_sector0(&dir.join("missing.img")).is_err());
    let tiny = dir.join("tiny-ffx.img");
    fs::write(&tiny, vec![0xfeu8; 4096]).unwrap();
    assert!(probe_live_factory_stock_sector0(&tiny).is_err());

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn boot1_atomic_sentinel_scrub_retry_and_torn_mzf1_slot_a_recovery() {
    use crate::mzf1::{
        MZF1_SLOT_A_OFFSET, MZF1_SLOT_B_OFFSET, Mzf1Anchor, Mzf1AnchorOutcome, ensure_mzf1_anchor,
        read_mzf1_anchor, scrub_boot1_to_factory_fill, write_mzb1_guarded,
    };
    use crate::sha256::Digest;
    use crate::stage2_menu::probe_boot1_state;
    use mzd_boot_layout::classifier::Boot1ProbeState;
    use mzd_boot_layout::mzb1::{MZB1_OFFSET_A, MZB1_STAGE1_ABI_V2, Mzb1ControlBlock};

    let dir = std::env::temp_dir().join(format!(
        "mzd-a2-boot1-atomic-scrub-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos()
    ));
    fs::create_dir_all(&dir).unwrap();
    let boot1 = dir.join("boot1.img");

    let s0 = encode_toob_sector0(&[
        (TOOB_TYPE_KERNEL, 4_000 * 512, 1, 4_000),
        (TOOB_TYPE_CMDLINE, 64, 4_001, 1),
        (TOOB_TYPE_INITRD, 3_782 * 512, 4_002, 3_782),
    ]);
    let stock_sha = Digest([0x33; 32]);
    let mzb1 = Mzb1ControlBlock {
        seq: 1,
        min_stage1_abi: MZB1_STAGE1_ABI_V2,
        ..Mzb1ControlBlock::default()
    };

    // 1. Simulated power cut right BEFORE the final atomic Sector 5 (`MZB1 B`) scrub write on an
    //    `0xFF`-fill `boot1`: sectors `8..end`, `0`, `4`, `MZF1 A/B`, and `MZB1 A` are already
    //    wiped to `0xFF`, leaving ONLY Sector 5 (`MZB1 B`) intact!
    fs::write(&boot1, vec![0xffu8; 512 * 1024]).unwrap();
    write_mzb1_guarded(&boot1, &mzb1, true).unwrap();
    ensure_mzf1_anchor(&boot1, &s0, stock_sha, true, false).unwrap();

    let mut cut_before_s5 = fs::read(&boot1).unwrap();
    cut_before_s5[MZF1_SLOT_A_OFFSET as usize..MZF1_SLOT_A_OFFSET as usize + 1024].fill(0xff);
    cut_before_s5[MZF1_SLOT_B_OFFSET as usize..MZF1_SLOT_B_OFFSET as usize + 1024].fill(0xff);
    cut_before_s5[MZB1_OFFSET_A as usize..MZB1_OFFSET_A as usize + 512].fill(0xff);
    fs::write(&boot1, &cut_before_s5).unwrap();

    // Must remain `HasMzb1` (NEVER `UnknownNonZero` / `CMU-B1-01`!), and retry scrub infers `0xFF`
    // from sectors `8..end` even though both `MZF1` slots are already cleared!
    assert_eq!(
        probe_boot1_state(Some(&boot1), true),
        Boot1ProbeState::HasMzb1
    );
    let scrub = scrub_boot1_to_factory_fill(&boot1, None, true, false)
        .expect("retry scrub after pre-sector-5 cut must succeed");
    assert_eq!(scrub.fill_byte, 0xff);
    assert!(fs::read(&boot1).unwrap().iter().all(|&b| b == 0xff));
    assert_eq!(
        probe_boot1_state(Some(&boot1), true),
        Boot1ProbeState::Blank
    );

    // 2. Torn `MZF1` Slot A (power cut after first 512 B of `MZF1` Slot A written with
    //    `MZF1_MAGIC` while `MZB1` is valid and `slot_b` / `0` / `4` / `8..end` are uniform 0xFF):
    //    Install retry MUST detect `0xFF` and heal both slots cleanly!
    fs::write(&boot1, vec![0xffu8; 512 * 1024]).unwrap();
    write_mzb1_guarded(&boot1, &mzb1, true).unwrap();
    let encoded_mzf1 = Mzf1Anchor::new(s0, stock_sha, 0xff).unwrap().encode();
    let mut torn_slot_a = fs::read(&boot1).unwrap();
    torn_slot_a[MZF1_SLOT_A_OFFSET as usize..MZF1_SLOT_A_OFFSET as usize + 512]
        .copy_from_slice(&encoded_mzf1[..512]);
    fs::write(&boot1, &torn_slot_a).unwrap();

    assert_eq!(
        ensure_mzf1_anchor(&boot1, &s0, stock_sha, true, false)
            .expect("torn MZF1_MAGIC-prefixed Slot A with valid MZB1 must recover cleanly"),
        Mzf1AnchorOutcome::WrittenFresh {
            boot1_factory_fill: 0xff
        }
    );
    let loaded = read_mzf1_anchor(&boot1).unwrap().unwrap();
    assert!(loaded.slot_a_valid && loaded.slot_b_valid);
    assert_eq!(loaded.anchor.boot1_factory_fill, 0xff);
    assert_eq!(loaded.anchor.factory_sector0, s0);

    // 3. Non-`MZF1_MAGIC` garbage in Slot A MUST still fail closed with SafetyInterlock!
    fs::write(&boot1, vec![0xffu8; 512 * 1024]).unwrap();
    write_mzb1_guarded(&boot1, &mzb1, true).unwrap();
    let mut bogus = fs::read(&boot1).unwrap();
    bogus[MZF1_SLOT_A_OFFSET as usize..MZF1_SLOT_A_OFFSET as usize + 16].fill(0xde);
    fs::write(&boot1, &bogus).unwrap();
    assert!(matches!(
        ensure_mzf1_anchor(&boot1, &s0, stock_sha, true, false),
        Err(OptionA2Error::SafetyInterlock(_))
    ));

    let _ = fs::remove_dir_all(&dir);
}
