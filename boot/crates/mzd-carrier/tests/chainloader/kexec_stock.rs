// SPDX-License-Identifier: GPL-3.0-or-later
//! `kexec_stock` integration tests for `mzd-carrier`.

use crate::common::{
    TempDir, synthetic_glk2_jump_module_bytes, synthetic_initramfs_bytes, synthetic_zimage_bytes,
    synthetic_zimage_with_end_header,
};
use mzd_carrier::manifest::{KexecMode, SafetyPolicy};
use mzd_carrier::pack::{PackOptions, pack_boot_dir};
use mzd_carrier::platform::{MockPlatform, PlatformError, PlatformEvent};
use mzd_carrier::sha256::Sha256;
use mzd_carrier::verify::FDT_MAGIC;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

/// Build a synthetic Stock 3.0.35 TOOB image (sector 0 + zImage + cmdline + initrd).
fn build_synthetic_toob_image(
    stock_zimg: &[u8],
    stock_cmd: &[u8],
    stock_initrd: &[u8],
    extra_tail_sectors: usize,
    fill_byte: u8,
) -> Vec<u8> {
    let z_secs = stock_zimg.len().div_ceil(512);
    let c_start = 1 + z_secs;
    let i_start = c_start + 1;
    let i_secs = stock_initrd.len().div_ceil(512);
    let total_secs = i_start + i_secs + extra_tail_sectors;
    let mut toob_img = vec![fill_byte; total_secs * 512];
    toob_img[0..512].fill(0);
    toob_img[0..4].copy_from_slice(&0x424f_4f54u32.to_le_bytes());
    toob_img[4..8].copy_from_slice(&3u32.to_le_bytes());
    let mut put_entry = |idx: usize, kind: u32, pbytes: usize, start: usize, nsec: usize| {
        let off = 0x40 + idx * 20;
        toob_img[off..off + 4].copy_from_slice(&kind.to_le_bytes());
        toob_img[off + 4..off + 8].copy_from_slice(&20u32.to_le_bytes());
        toob_img[off + 8..off + 12].copy_from_slice(&(pbytes as u32).to_le_bytes());
        toob_img[off + 12..off + 16].copy_from_slice(&(start as u32).to_le_bytes());
        toob_img[off + 16..off + 20].copy_from_slice(&(nsec as u32).to_le_bytes());
    };
    put_entry(0, 0, stock_zimg.len(), 1, z_secs);
    put_entry(1, 2, stock_cmd.len(), c_start, 1);
    put_entry(2, 1, stock_initrd.len(), i_start, i_secs);
    toob_img[512..512 + stock_zimg.len()].copy_from_slice(stock_zimg);
    toob_img[c_start * 512..c_start * 512 + stock_cmd.len()].copy_from_slice(stock_cmd);
    toob_img[i_start * 512..i_start * 512 + stock_initrd.len()].copy_from_slice(stock_initrd);
    toob_img
}

/// Parse SVR4 newc CPIO entries up to `TRAILER!!!` and return `(entries, end_offset)`.
fn parse_newc(buf: &[u8]) -> (Vec<(String, u32, Vec<u8>)>, usize) {
    let mut out = Vec::new();
    let mut pos = 0usize;
    while pos + 110 <= buf.len() {
        assert_eq!(&buf[pos..pos + 6], b"070701", "bad newc magic at {pos}");
        let mode = u32::from_str_radix(std::str::from_utf8(&buf[pos + 14..pos + 22]).unwrap(), 16)
            .unwrap();
        let fsize =
            usize::from_str_radix(std::str::from_utf8(&buf[pos + 54..pos + 62]).unwrap(), 16)
                .unwrap();
        let nsize =
            usize::from_str_radix(std::str::from_utf8(&buf[pos + 94..pos + 102]).unwrap(), 16)
                .unwrap();
        let name = std::str::from_utf8(&buf[pos + 110..pos + 110 + nsize - 1])
            .unwrap()
            .to_string();
        let data_start = (pos + 110 + nsize + 3) & !3;
        let data = buf[data_start..data_start + fsize].to_vec();
        pos = (data_start + fsize + 3) & !3;
        if name == "TRAILER!!!" {
            return (out, pos);
        }
        out.push((name, mode, data));
    }
    panic!("missing TRAILER!!! in newc CPIO");
}

fn assert_arm_kexec_shim_contract() {
    use mzd_carrier::{
        ARM_SHIM_BYTES, DEFAULT_STOCK_MACH_TYPE, KEXEC_PAGE_SIZE, PHYS_ATAGS_ADDR,
        PHYS_STOCK_ZIMAGE, build_arm_kexec_shim,
    };

    let shim = build_arm_kexec_shim(DEFAULT_STOCK_MACH_TYPE, PHYS_ATAGS_ADDR, PHYS_STOCK_ZIMAGE);
    assert_eq!(shim.len(), ARM_SHIM_BYTES);
    assert_eq!(shim.len(), 1128);
    assert!(shim.len() <= KEXEC_PAGE_SIZE);
    let shim_words: Vec<u32> = shim
        .as_chunks::<4>()
        .0
        .iter()
        .map(|c| u32::from_le_bytes(*c))
        .collect();
    assert_eq!(shim_words[0], 0xf10c_00c0, "must start with cpsid if");
    assert_eq!(
        &shim_words[247..255],
        &[
            0xe3a0_0000, // mov r0, #0
            0xee07_0f15, // mcr p15, 0, r0, cr7, cr5, {0} (ICIALLU)
            0xee07_0fd5, // mcr p15, 0, r0, cr7, cr5, {6} (BPIALL)
            0xf57f_f04f, // dsb sy
            0xf57f_f06f, // isb sy
            0xe59f_1064, // ldr r1, [pc, #100] -> lit_mach
            0xe59f_2064, // ldr r2, [pc, #100] -> lit_atags
            0xe59f_f064, // ldr pc, [pc, #100] -> lit_entry
        ]
    );
    for expected_lit in [
        0x020a_4000u32, // GPIO3
        0x020a_8000,    // GPIO4
        0x020c_4000,    // CCM
        0x0218_4000,    // USB OTG/H1
        0x020c_8000,    // ANATOP
        0x020c_9000,    // USBPHY1
        0x020e_c000,    // SDMA
        0x0219_8000,    // uSDHC3
        0x020d_8000,    // SRC_SCR
        0x0000_1008,    // SW_IPU1_RST | SW_IPU2_RST
        0x020c_8140,    // ANATOP_REG_CORE
        0x020a_c000,    // GPIO5
        0x0202_0000,    // UART1
        0x020e_0000,    // IOMUXC
        0x00a0_1000,    // GIC_DIST
        0x00a0_0100,    // GIC_CPU
        0x020d_c000,    // GPC
        0x021e_8000,    // UART2
    ] {
        assert!(
            shim_words.contains(&expected_lit),
            "missing MMIO literal 0x{expected_lit:08x} in quiesce shim"
        );
    }
    assert_eq!(
        &shim_words[shim_words.len() - 3..],
        &[0x0000_0efd, 0x1000_0100, 0x1000_8000]
    );
    let custom_shim = build_arm_kexec_shim(0x1234, 0x2000_0100, 0x2000_8000);
    let custom_words: Vec<u32> = custom_shim
        .as_chunks::<4>()
        .0
        .iter()
        .map(|c| u32::from_le_bytes(*c))
        .collect();
    assert_eq!(
        &custom_words[custom_words.len() - 3..],
        &[0x1234, 0x2000_0100, 0x2000_8000]
    );
}

fn assert_ibc_atags_page_contract() {
    use mzd_carrier::{
        ATAG_CMDLINE, ATAG_CORE, ATAG_INITRD2, ATAG_MEM, ATAG_NONE, ATAG_RAMDISK, ATAG_REVISION,
        ATAGS_PAGE_OFFSET, DEFAULT_STOCK_ATAG_REVISION, DEFAULT_STOCK_MEM_SIZE_BYTES,
        KEXEC_PAGE_SIZE, PHYS_DRAM_BASE, PHYS_STOCK_INITRD, build_ibc_atags_page,
    };

    let page = build_ibc_atags_page(
        DEFAULT_STOCK_ATAG_REVISION,
        DEFAULT_STOCK_MEM_SIZE_BYTES,
        Some((PHYS_STOCK_INITRD, 1_579_277)),
        "console=ttymxc1,115200",
    )
    .expect("build ATAGS page");
    assert_eq!(page.len(), KEXEC_PAGE_SIZE);
    assert!(page[..ATAGS_PAGE_OFFSET].iter().all(|&b| b == 0));

    let rd = |off: usize| u32::from_le_bytes(page[off..off + 4].try_into().unwrap());
    let mut off = ATAGS_PAGE_OFFSET;
    assert_eq!((rd(off), rd(off + 4), rd(off + 12)), (5, ATAG_CORE, 4096));
    off += 5 * 4;
    assert_eq!(
        (rd(off), rd(off + 4), rd(off + 8)),
        (3, ATAG_REVISION, 0x0006_3000)
    );
    off += 3 * 4;
    assert_eq!(
        (rd(off), rd(off + 4), rd(off + 8), rd(off + 12)),
        (4, ATAG_MEM, DEFAULT_STOCK_MEM_SIZE_BYTES, PHYS_DRAM_BASE)
    );
    off += 4 * 4;
    assert_eq!(
        (rd(off), rd(off + 4), rd(off + 12)),
        (5, ATAG_RAMDISK, 4096)
    );
    off += 5 * 4;
    assert_eq!(
        (rd(off), rd(off + 4), rd(off + 8), rd(off + 12)),
        (4, ATAG_INITRD2, PHYS_STOCK_INITRD, 1_579_277)
    );
    off += 4 * 4;
    let cmd_words = rd(off) as usize;
    assert_eq!(rd(off + 4), ATAG_CMDLINE);
    let cmd_slice = &page[off + 8..off + cmd_words * 4];
    assert!(cmd_slice.starts_with(b"console=ttymxc1,115200\0"));
    off += cmd_words * 4;
    assert_eq!((rd(off), rd(off + 4)), (0, ATAG_NONE));
}

fn assert_kexec_stock_cli_dry_run_and_reverse(
    toob_img: &[u8],
    z_sha: mzd_carrier::Digest,
    i_sha: mzd_carrier::Digest,
) {
    let work = TempDir::new("kexec-stock-cli");
    let img_path = work.path().join("ffx00-factory.bin");
    fs::write(&img_path, toob_img).unwrap();
    let bin = env!("CARGO_BIN_EXE_mzd-carrier");
    let dry = Command::new(bin)
        .args([
            "kexec-stock",
            "--ffx00-image",
            img_path.to_str().unwrap(),
            "--zimage-sha256",
            &z_sha.to_string(),
            "--initrd-sha256",
            &i_sha.to_string(),
            "--dry-run",
        ])
        .output()
        .expect("run kexec-stock --dry-run");
    assert!(
        dry.status.success(),
        "kexec-stock dry-run failed: {}",
        String::from_utf8_lossy(&dry.stderr)
    );
    let dry_out = String::from_utf8_lossy(&dry.stdout);
    assert!(dry_out.contains("KEXEC_STOCK_DRY_RUN: entry=0x10003000 mach_type=0x0efd"));
    assert!(dry_out.contains("segments=4"));

    // Reverse engaged (raw active-high gpio43 = '1') -> exit 13!
    let rev_dir = work.path().join("gpio43");
    fs::create_dir_all(&rev_dir).unwrap();
    let rev_val = rev_dir.join("value");
    fs::write(&rev_val, "1\n").unwrap();
    let rev_out = Command::new(bin)
        .args([
            "kexec-stock",
            "--ffx00-image",
            img_path.to_str().unwrap(),
            "--reverse-gpio",
            rev_val.to_str().unwrap(),
            "--dry-run",
        ])
        .output()
        .expect("run kexec-stock with Reverse");
    assert_eq!(rev_out.status.code(), Some(13));
    assert!(String::from_utf8_lossy(&rev_out.stderr).contains("REVERSE_ENGAGED"));
}

#[test]
fn kexec_stock_arm_shim_atags_segments_toob_extract_and_transport() {
    use mzd_carrier::{
        DEFAULT_STOCK_ATAG_REVISION, DEFAULT_STOCK_MACH_TYPE, DEFAULT_STOCK_MEM_SIZE_BYTES,
        KEXEC_ARCH_ARM, KexecSegmentSpec, KexecStockError, MockKexecTransport, PHYS_ATAGS_PAGE,
        PHYS_SHIM_PAGE, PHYS_STOCK_INITRD, PHYS_STOCK_ZIMAGE, StockKexecInputs,
        execute_stock_kexec, extract_stock_from_toob_bytes, plan_stock_kexec,
        validate_kexec_segments,
    };

    // 1-2. ARMv7 quiesce shim + IBC 1.68.21 ATAGS page contracts.
    assert_arm_kexec_shim_contract();
    assert_ibc_atags_page_contract();

    // 3. Synthetic factory TOOB image (sector 0 + Stock zImage + cmdline + initrd)
    let stock_z = synthetic_zimage_with_end_header(8192, &[]);
    let stock_cmd = b"console=ttymxc1,115200 mem=768M\0";
    let stock_initrd = vec![0x1fu8, 0x8b, 0x08, 0x00, 0xaa, 0xbb, 0xcc, 0xdd];
    let toob_img = build_synthetic_toob_image(&stock_z, stock_cmd, &stock_initrd, 4, 0xfe);

    let extracted = extract_stock_from_toob_bytes(&toob_img).expect("extract TOOB stock");
    assert_eq!(extracted.zimage, stock_z);
    assert_eq!(extracted.initrd.as_deref(), Some(stock_initrd.as_slice()));
    assert_eq!(extracted.cmdline, "console=ttymxc1,115200 mem=768M");

    // 4. Plan + MockKexecTransport verification
    let z_sha = Sha256::hash_bytes(&stock_z);
    let i_sha = Sha256::hash_bytes(&stock_initrd);
    let plan = plan_stock_kexec(StockKexecInputs {
        zimage: extracted.zimage.clone(),
        initrd: extracted.initrd.clone(),
        cmdline: extracted.cmdline.clone(),
        mach_type: DEFAULT_STOCK_MACH_TYPE,
        revision: DEFAULT_STOCK_ATAG_REVISION,
        mem_size_bytes: DEFAULT_STOCK_MEM_SIZE_BYTES,
        expected_zimage_sha256: Some(z_sha),
        expected_initrd_sha256: Some(i_sha),
    })
    .expect("plan stock kexec");
    assert_eq!(plan.entry_phys, PHYS_SHIM_PAGE);
    assert_eq!(plan.arch_flags, KEXEC_ARCH_ARM);
    assert_eq!(plan.segments.len(), 4);
    assert_eq!(plan.segments[0].phys_addr, PHYS_ATAGS_PAGE);
    assert_eq!(plan.segments[1].phys_addr, PHYS_SHIM_PAGE);
    assert_eq!(plan.segments[2].phys_addr, PHYS_STOCK_ZIMAGE);
    assert_eq!(plan.segments[3].phys_addr, PHYS_STOCK_INITRD);

    let mut mock = MockKexecTransport::default();
    execute_stock_kexec(&plan, &mut mock, false).expect("execute kexec");
    assert_eq!(
        mock.calls,
        vec![
            "sync",
            "kexec_load",
            "sync",
            "prepare_emmc_user_area",
            "reboot_kexec"
        ]
    );
    assert_eq!(mock.last_entry, Some(PHYS_SHIM_PAGE));
    assert_eq!(mock.last_flags, Some(KEXEC_ARCH_ARM));

    let emmc_dir = TempDir::new("kexec-emmc-switch");
    assert!(!mzd_carrier::switch_emmc_to_user_area(&emmc_dir.path().join("absent")).unwrap());
    let emmc_mock = emmc_dir.path().join("mmcblk0");
    fs::write(&emmc_mock, vec![0x5au8; 4096]).unwrap();
    assert!(mzd_carrier::switch_emmc_to_user_area(&emmc_mock).unwrap());
    let emmc_short = emmc_dir.path().join("short");
    fs::write(&emmc_short, vec![0u8; 64]).unwrap();
    assert!(mzd_carrier::switch_emmc_to_user_area(&emmc_short).is_err());
    let emmc_link = emmc_dir.path().join("link");
    std::os::unix::fs::symlink(&emmc_mock, &emmc_link).unwrap();
    assert!(mzd_carrier::switch_emmc_to_user_area(&emmc_link).is_err());

    let mut mock_load_only = MockKexecTransport::default();
    execute_stock_kexec(&plan, &mut mock_load_only, true).expect("load only");
    assert_eq!(mock_load_only.calls, vec!["sync", "kexec_load"]);

    // 5. Reject bad SHA-256 and segment misalignment / overlap
    let wrong_sha = Sha256::hash_bytes(b"tampered");
    assert!(matches!(
        plan_stock_kexec(StockKexecInputs {
            zimage: extracted.zimage,
            initrd: extracted.initrd,
            cmdline: extracted.cmdline,
            mach_type: DEFAULT_STOCK_MACH_TYPE,
            revision: DEFAULT_STOCK_ATAG_REVISION,
            mem_size_bytes: DEFAULT_STOCK_MEM_SIZE_BYTES,
            expected_zimage_sha256: Some(wrong_sha),
            expected_initrd_sha256: None,
        }),
        Err(KexecStockError::IntegrityMismatch(_))
    ));
    assert!(
        validate_kexec_segments(&[KexecSegmentSpec {
            name: "unaligned",
            phys_addr: 0x1000_0100,
            mem_size: 4096,
            data: vec![0; 16],
        }])
        .is_err()
    );
    assert!(
        validate_kexec_segments(&[
            KexecSegmentSpec {
                name: "a",
                phys_addr: 0x1000_0000,
                mem_size: 8192,
                data: vec![0; 4096],
            },
            KexecSegmentSpec {
                name: "b",
                phys_addr: 0x1000_1000,
                mem_size: 4096,
                data: vec![0; 16],
            },
        ])
        .is_err()
    );

    // 6. CLI E2E: `--ffx00-image --dry-run` and FMVSS 111 Reverse deferral (exit 13)
    assert_kexec_stock_cli_dry_run_and_reverse(&toob_img, z_sha, i_sha);
}

#[test]
fn phase2b_kexec_stock_emmc_user_area_switch_and_missing_dev_fallback() {
    use mzd_carrier::{
        DEFAULT_STOCK_ATAG_REVISION, DEFAULT_STOCK_MACH_TYPE, DEFAULT_STOCK_MEM_SIZE_BYTES,
        KexecStockError, MockKexecTransport, StockKexecInputs, execute_stock_kexec,
        plan_stock_kexec, switch_emmc_to_user_area,
    };

    let work = TempDir::new("kexec-stock-emmc-switch");

    // 1. Missing eMMC device node (e.g., Phase 2A SD-only build) returns Ok(false).
    assert!(!switch_emmc_to_user_area(&work.path().join("nonexistent-mmcblk0")).unwrap());

    // 2. Present 512+ B mock eMMC returns Ok(true).
    let good_emmc = work.path().join("mock-mmcblk0");
    fs::write(&good_emmc, vec![0x5Au8; 4096]).unwrap();
    assert!(switch_emmc_to_user_area(&good_emmc).unwrap());

    // 3. Truncated < 512 B node fails closed.
    let short_emmc = work.path().join("short-mmcblk0");
    fs::write(&short_emmc, vec![0u8; 128]).unwrap();
    assert!(matches!(
        switch_emmc_to_user_area(&short_emmc),
        Err(KexecStockError::Io(_))
    ));

    // 4. Symlink fails closed.
    let sym_emmc = work.path().join("sym-mmcblk0");
    std::os::unix::fs::symlink(&good_emmc, &sym_emmc).unwrap();
    assert!(matches!(
        switch_emmc_to_user_area(&sym_emmc),
        Err(KexecStockError::InvalidInput(_))
    ));

    // 5. execute_stock_kexec invokes prepare_emmc_user_area right after final sync and before reboot!
    let zimg = synthetic_zimage_bytes(b"STOCK-EMMC-HANDOFF");
    let plan = plan_stock_kexec(StockKexecInputs {
        zimage: zimg,
        initrd: None,
        cmdline: "console=ttymxc1,115200".to_string(),
        mach_type: DEFAULT_STOCK_MACH_TYPE,
        revision: DEFAULT_STOCK_ATAG_REVISION,
        mem_size_bytes: DEFAULT_STOCK_MEM_SIZE_BYTES,
        expected_zimage_sha256: None,
        expected_initrd_sha256: None,
    })
    .unwrap();
    let mut mock = MockKexecTransport::default();
    execute_stock_kexec(&plan, &mut mock, false).unwrap();
    assert_eq!(
        mock.calls,
        vec![
            "sync",
            "kexec_load",
            "sync",
            "prepare_emmc_user_area",
            "reboot_kexec",
        ]
    );
}

fn assert_flash_helper_cli_dry_run_and_retired(toob_img: &[u8], fake_elf: &[u8]) {
    let work = TempDir::new("kexec-stock-fh-cli");
    let toob_path = work.path().join("ffx00-stock.bin");
    let a2_path = work.path().join("option-a2-ffx00");
    fs::write(&toob_path, toob_img).unwrap();
    fs::write(&a2_path, fake_elf).unwrap();

    let bin = env!("CARGO_BIN_EXE_mzd-carrier");
    let out_un = Command::new(bin)
        .args([
            "kexec-stock",
            "--ffx00-image",
            toob_path.to_str().unwrap(),
            "--flash-helper-action",
            "uninstall",
            "--restore-erased-fill",
            "--option-a2-bin",
            a2_path.to_str().unwrap(),
            "--dry-run",
        ])
        .output()
        .expect("run kexec-stock uninstall dry-run");
    assert!(
        out_un.status.success(),
        "uninstall dry-run failed: {}",
        String::from_utf8_lossy(&out_un.stderr)
    );
    let stdout_un = String::from_utf8_lossy(&out_un.stdout);
    assert!(stdout_un.contains("flash_helper_action=uninstall"));
    assert!(stdout_un.contains("segments=4"));

    // Fail-closed: retired Split-TOOB `update` and legacy `path-a-install` actions rejected with exit 1!
    for retired in ["update", "path-a-install"] {
        let bad_cli = Command::new(bin)
            .args([
                "kexec-stock",
                "--ffx00-image",
                toob_path.to_str().unwrap(),
                "--flash-helper-action",
                retired,
                "--dry-run",
            ])
            .output()
            .expect("run retired flash-helper CLI");
        assert_eq!(bad_cli.status.code(), Some(1));
        assert!(
            String::from_utf8_lossy(&bad_cli.stderr).contains("retired"),
            "expected retired error for {retired}"
        );
    }
}

#[test]
fn phase2b_clean_room_flash_helper_initrd_uninstall_update_and_cli_e2e() {
    use mzd_carrier::{
        FlashHelperAction, FlashHelperBuildInputs, KexecStockError, Sha256,
        build_flash_helper_initrd, extract_stock_from_toob_bytes, patch_cmdline_for_flash_helper,
        validate_factory_sector0_for_helper,
    };

    // Build synthetic Stock 3.0.35 TOOB image (sector 0 + zImage + cmdline + gzip-magic initrd).
    let stock_zimg = synthetic_zimage_bytes(b"STOCK-3.0.35-ZIMAGE-FH");
    let stock_cmd = b"console=ttymxc1,115200 lpj=8495104 ldb=sin0 init=/old rdinit=/legacy";
    let mut stock_initrd = vec![0x1f, 0x8b, 0x08, 0x00]; // gzip magic
    stock_initrd.extend((0..2048).map(|i| (i as u8).wrapping_mul(31)));
    let toob_img = build_synthetic_toob_image(&stock_zimg, stock_cmd, &stock_initrd, 0, 0);

    let extracted = extract_stock_from_toob_bytes(&toob_img).expect("extract TOOB");
    validate_factory_sector0_for_helper(&extracted.factory_sector0).expect("valid Stock s0");
    assert_eq!(extracted.initrd.as_deref(), Some(stock_initrd.as_slice()));

    let patched = patch_cmdline_for_flash_helper(&extracted.cmdline);
    assert_eq!(
        patched,
        "console=ttymxc1,115200 lpj=8495104 ldb=sin0 usbcore.authorized_default=1 rdinit=/gl-flash-helper"
    );
    assert_eq!(
        patch_cmdline_for_flash_helper("quiet usbcore.authorized_default=0"),
        "quiet console=ttymxc1,115200 usbcore.authorized_default=1 rdinit=/gl-flash-helper"
    );

    let mut fake_elf = vec![0x7f, b'E', b'L', b'F', 1, 1, 1, 0];
    fake_elf.resize(1024, 0xCC);
    let stock_sha = Sha256::hash_bytes(&toob_img[512..]);

    // 1. Uninstall flash-helper initrd: overlay_cpio || stock_initrd
    let un_res = build_flash_helper_initrd(&FlashHelperBuildInputs {
        stock_initrd: &stock_initrd,
        factory_sector0: &extracted.factory_sector0,
        option_a2_bin: &fake_elf,
        action: FlashHelperAction::Uninstall {
            restore_erased_fill: true,
            scrub_boot1: true,
            os_name: Some("Greenlight".to_string()),
        },
        expected_stock_sha256: Some(stock_sha),
    })
    .expect("build uninstall initrd");
    let (entries, end_off) = parse_newc(&un_res.initrd);
    assert_eq!(end_off, un_res.overlay_bytes);
    assert_eq!(
        &un_res.initrd[end_off..],
        stock_initrd.as_slice(),
        "Stock gzip initrd must follow overlay cleanly with zero trailing bytes"
    );
    let map: std::collections::HashMap<_, _> =
        entries.into_iter().map(|(k, m, d)| (k, (m, d))).collect();
    assert_eq!(map["gl-flash-helper"].0, 0o100_755);
    assert_eq!(map["gl-flash-helper"].1, fake_elf);
    assert_eq!(
        map["gl-fh/factory-sector0.bin"].1,
        extracted.factory_sector0
    );
    let env_txt = std::str::from_utf8(&map["gl-fh/action.env"].1).unwrap();
    assert!(env_txt.contains("GL_FH_ACTION=uninstall\n"));
    assert!(env_txt.contains("GL_FH_RESTORE_ERASED_FILL=1\n"));
    assert!(env_txt.contains(&format!("GL_FH_EXPECTED_STOCK_SHA256={stock_sha}\n")));

    // 2. Fail-closed rejections: non-ELF binary, bad sector 0
    assert!(matches!(
        build_flash_helper_initrd(&FlashHelperBuildInputs {
            stock_initrd: &stock_initrd,
            factory_sector0: &extracted.factory_sector0,
            option_a2_bin:
                b"not-an-elf-binary-at-all-pad-pad-pad-pad-pad-pad-pad-pad-pad-pad-pad-pad",
            action: FlashHelperAction::Uninstall {
                restore_erased_fill: false,
                scrub_boot1: false,
                os_name: None,
            },
            expected_stock_sha256: None,
        }),
        Err(KexecStockError::InvalidInput(_))
    ));
    let mut bad_s0 = extracted.factory_sector0;
    bad_s0[0x40 + 12..0x40 + 16].copy_from_slice(&8208u32.to_le_bytes()); // Option A2, not Stock!
    assert!(matches!(
        validate_factory_sector0_for_helper(&bad_s0),
        Err(KexecStockError::InvalidInput(_))
    ));

    // 3. CLI E2E `--dry-run` for locked Uninstall & fail-closed rejection of retired actions!
    assert_flash_helper_cli_dry_run_and_retired(&toob_img, &fake_elf);
}

#[test]
fn flash_helper_initrd_builds_path_a_uninstall_overlay_and_rejects_bad_scratch_dev() {
    use mzd_carrier::flash_helper::{
        FlashHelperAction, FlashHelperBuildInputs, build_flash_helper_initrd,
    };

    let mut s0 = [0u8; 512];
    s0[0..4].copy_from_slice(&0x424f_4f54u32.to_le_bytes()); // "TOOB"
    s0[4..8].copy_from_slice(&1u32.to_le_bytes());
    s0[0x40..0x44].copy_from_slice(&0u32.to_le_bytes()); // type=0 kernel
    s0[0x44..0x48].copy_from_slice(&20u32.to_le_bytes());
    s0[0x48..0x4c].copy_from_slice(&512u32.to_le_bytes());
    s0[0x4c..0x50].copy_from_slice(&1u32.to_le_bytes());
    s0[0x50..0x54].copy_from_slice(&1u32.to_le_bytes());

    let mut fake_elf = vec![0u8; 128];
    fake_elf[0..4].copy_from_slice(b"\x7fELF");
    let stock_initrd = vec![
        0x1fu8, 0x8b, 0x08, 0x00, 0x00, 0x00, 0x00, 0x00, 0, 0, 0, 0, 0, 0, 0, 0,
    ];

    // 1. PathAUninstall overlay
    let res_u = build_flash_helper_initrd(&FlashHelperBuildInputs {
        stock_initrd: &stock_initrd,
        factory_sector0: &s0,
        option_a2_bin: &fake_elf,
        action: FlashHelperAction::PathAUninstall {
            os_name: Some("Greenlight 0.5.0".to_string()),
            scratch_dev: Some("/dev/sdb1".to_string()),
        },
        expected_stock_sha256: None,
    })
    .expect("build PathAUninstall overlay");
    let txt_u = String::from_utf8_lossy(&res_u.initrd[..res_u.overlay_bytes]);
    assert!(txt_u.contains("GL_FH_ACTION=path-a-uninstall"));
    assert!(txt_u.contains("GL_FH_SCRATCH_DEV=/dev/sdb1"));

    // 2. Unsafe scratch_dev fails closed!
    assert!(
        build_flash_helper_initrd(&FlashHelperBuildInputs {
            stock_initrd: &stock_initrd,
            factory_sector0: &s0,
            option_a2_bin: &fake_elf,
            action: FlashHelperAction::PathAUninstall {
                os_name: None,
                scratch_dev: Some("/dev/mmcblk0p1".to_string()),
            },
            expected_stock_sha256: None,
        })
        .is_err()
    );
}

fn assert_sp1h_header_layout(
    sp_plan: &mzd_carrier::StagedPayloadPlan,
    sp_prep: &mzd_carrier::PreparedCachedPayload,
    zimg: &[u8],
    initrd: &[u8],
) {
    use mzd_carrier::{
        ATAG_CORE, DEFAULT_STOCK_MACH_TYPE, SP1H_ATAGS_OFF, SP1H_MAGIC, SP1H_ZIMAGE_OFF,
        ZIMAGE_MAGIC, compute_sp1h_header_check,
    };

    assert!(sp_prep.stock_pid1);
    assert!(!sp_prep.in_place_boot);
    assert_eq!(sp_plan.payload_aligned_bytes % 32, 0);
    assert_eq!(sp_plan.initrd_len, initrd.len());

    let raw = sp_prep.buffer.as_bytes();
    assert_eq!(raw.len(), sp_plan.payload_aligned_bytes);
    let w = |idx: usize| u32::from_le_bytes(raw[idx * 4..idx * 4 + 4].try_into().unwrap());
    let sp1h = [w(0), w(1), w(2), w(3), w(4), w(5), w(6)];
    assert_eq!(sp1h[0], SP1H_MAGIC);
    assert_eq!(sp1h[1], SP1H_ZIMAGE_OFF as u32);
    assert_eq!(sp1h[2], zimg.len() as u32);
    assert_eq!(sp1h[3], (SP1H_ZIMAGE_OFF + zimg.len()) as u32);
    assert_eq!(sp1h[4], ((initrd.len() + 31) & !31) as u32);
    assert!(sp1h[5] >= 8 && sp1h[5] <= 0x0f00 && sp1h[5] % 4 == 0);
    assert_eq!(sp1h[6], DEFAULT_STOCK_MACH_TYPE);
    assert_eq!(w(7), compute_sp1h_header_check(sp1h));

    assert_eq!(w(SP1H_ATAGS_OFF / 4), 5);
    assert_eq!(w(SP1H_ATAGS_OFF / 4 + 1), ATAG_CORE);
    let atag_end = (SP1H_ATAGS_OFF + sp1h[5] as usize) / 4;
    assert_eq!(w(atag_end - 2), 0);
    assert_eq!(w(atag_end - 1), 0);
    assert_eq!(w((SP1H_ZIMAGE_OFF + 0x24) / 4), ZIMAGE_MAGIC);
    let ioff = sp1h[3] as usize;
    assert_eq!(&raw[ioff..ioff + initrd.len()], initrd);
}

fn assert_sp1h_via_module_cli_e2e(zimg: &[u8], initrd: &[u8], new_ko: &[u8], legacy_ko: &[u8]) {
    let tmp = TempDir::new("cli-via-ko");
    let zpath = tmp.path().join("zImage");
    let ipath = tmp.path().join("initrd.cpio");
    let kopath = tmp.path().join("oc_kexec_jump.ko");
    let old_kopath = tmp.path().join("old_kexec.ko");
    fs::write(&zpath, zimg).unwrap();
    fs::write(&ipath, initrd).unwrap();
    fs::write(&kopath, new_ko).unwrap();
    fs::write(&old_kopath, legacy_ko).unwrap();

    let out_ok = Command::new(env!("CARGO_BIN_EXE_mzd-carrier"))
        .args([
            "kexec-stock",
            "--zimage",
            zpath.to_str().unwrap(),
            "--initrd",
            ipath.to_str().unwrap(),
            "--cmdline",
            "console=ttymxc1,115200 rdinit=/mzd-boot",
            "--via-kexec-module",
            kopath.to_str().unwrap(),
            "--dry-run",
        ])
        .output()
        .expect("run mzd-carrier kexec-stock --via-kexec-module --dry-run");
    assert!(
        out_ok.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out_ok.stderr)
    );
    let stdout = String::from_utf8_lossy(&out_ok.stdout);
    assert!(
        stdout.contains("via_kexec_module=glkx_stock_pid1"),
        "{stdout}"
    );
    assert!(stdout.contains("sp1h_payload_bytes="), "{stdout}");

    let out_bad_ko = Command::new(env!("CARGO_BIN_EXE_mzd-carrier"))
        .args([
            "kexec-stock",
            "--zimage",
            zpath.to_str().unwrap(),
            "--via-kexec-module",
            old_kopath.to_str().unwrap(),
            "--dry-run",
        ])
        .output()
        .expect("run with legacy .ko");
    assert!(!out_bad_ko.status.success());

    let out_conflict = Command::new(env!("CARGO_BIN_EXE_mzd-carrier"))
        .args([
            "kexec-stock",
            "--zimage",
            zpath.to_str().unwrap(),
            "--via-kexec-module",
            kopath.to_str().unwrap(),
            "--load-only",
        ])
        .output()
        .expect("run --via-kexec-module --load-only");
    assert!(!out_conflict.status.success());
}

fn assert_sp1h_via_module_mock_handoff_and_rollback(
    plan: &mzd_carrier::KexecStockPlan,
    sp_plan: &mzd_carrier::StagedPayloadPlan,
    sp_prep: &mzd_carrier::PreparedCachedPayload,
    legacy_ko: &[u8],
    new_ko: &[u8],
) {
    use mzd_carrier::{
        GLK2_MAGIC, GLKX_FLAG_STOCK_PID1, ZIMAGE_MAGIC, compute_glk2_header_check,
        execute_stock_pid1_via_module, module_supports_stock_pid1,
    };

    assert!(!module_supports_stock_pid1(legacy_ko));
    let mut mock_old = MockPlatform::default();
    let ko_path = Path::new("oc_kexec_jump.ko");
    assert!(execute_stock_pid1_via_module(plan, ko_path, legacy_ko, &mut mock_old).is_err());
    assert!(
        mock_old.events.is_empty(),
        "old .ko must fail closed BEFORE quiescing storage or touching GLK2 header"
    );

    assert!(module_supports_stock_pid1(new_ko));
    let mut mock_ok = MockPlatform::default();
    let summary = execute_stock_pid1_via_module(plan, ko_path, new_ko, &mut mock_ok)
        .expect("execute_stock_pid1_via_module");
    assert_eq!(summary.flags, GLKX_FLAG_STOCK_PID1);
    assert!(!summary.in_place_boot);
    let hdr = mock_ok.mock_ddr3.as_ref().expect("GLK2 hdr").header_v2();
    assert_eq!(hdr[0], GLK2_MAGIC);
    assert_eq!(hdr[1], sp_plan.payload_aligned_bytes as u32);
    assert_eq!(hdr[2], sp_prep.fnv1a);
    assert_eq!(hdr[3], ZIMAGE_MAGIC);
    assert_eq!(hdr[5], GLKX_FLAG_STOCK_PID1);
    assert_eq!(
        hdr[7],
        compute_glk2_header_check([hdr[0], hdr[1], hdr[2], hdr[3], hdr[4], hdr[5], hdr[6]])
    );
    assert!(mock_ok.events.contains(&PlatformEvent::QuiesceStorage));
    assert!(mock_ok.events.contains(&PlatformEvent::KexecLoadModule {
        module_len: new_ko.len(),
        module_sha256: Sha256::hash_bytes(new_ko),
    }));

    let mut mock_fail = MockPlatform {
        kexec_result: Err(PlatformError::KexecFailed("simulated EINVAL".to_string())),
        ..MockPlatform::default()
    };
    assert!(execute_stock_pid1_via_module(plan, ko_path, new_ko, &mut mock_fail).is_err());
    assert!(mock_fail.events.contains(&PlatformEvent::ClearStagedKernel));
    assert!(mock_fail.events.contains(&PlatformEvent::RestoreStorage));
}

#[test]
fn glkx_flag_stock_pid1_sp1h_layout_flags_and_via_kexec_module_handoff() {
    use mzd_carrier::{
        DEFAULT_STOCK_ATAG_REVISION, DEFAULT_STOCK_MACH_TYPE, DEFAULT_STOCK_MEM_SIZE_BYTES,
        GLKX_FLAG_IBC_COLD_GPIO, GLKX_FLAG_IBC_EMU, GLKX_FLAG_INPLACE_BOOT, GLKX_FLAG_STOCK_PID1,
        GLKX_STOCK_PID1_ABI_MARKER, GLKX_V2_ABI_MARKER, MAX_STOCK_PID1_PAYLOAD_BYTES,
        SP1H_ZIMAGE_OFF, StockKexecInputs, ZIMAGE_MAGIC, plan_stock_kexec,
        prepare_stock_pid1_stage_payload, validate_glk2_flags,
    };

    // 1. Flag mutual exclusion & size bounds match oc_kexec_jump.c fail-closed rules.
    assert!(validate_glk2_flags(GLKX_FLAG_STOCK_PID1, SP1H_ZIMAGE_OFF + 64).is_ok());
    assert!(validate_glk2_flags(GLKX_FLAG_STOCK_PID1, MAX_STOCK_PID1_PAYLOAD_BYTES).is_ok());
    assert!(validate_glk2_flags(GLKX_FLAG_STOCK_PID1, SP1H_ZIMAGE_OFF).is_err());
    assert!(validate_glk2_flags(GLKX_FLAG_STOCK_PID1, MAX_STOCK_PID1_PAYLOAD_BYTES + 32).is_err());
    assert!(
        validate_glk2_flags(GLKX_FLAG_STOCK_PID1 | GLKX_FLAG_INPLACE_BOOT, 8192).is_err(),
        "STOCK_PID1 + INPLACE_BOOT must be rejected"
    );
    assert!(
        validate_glk2_flags(GLKX_FLAG_STOCK_PID1 | GLKX_FLAG_IBC_EMU, 8192).is_err(),
        "STOCK_PID1 + IBC_EMU must be rejected"
    );
    assert!(
        validate_glk2_flags(
            GLKX_FLAG_STOCK_PID1 | GLKX_FLAG_IBC_EMU | GLKX_FLAG_IBC_COLD_GPIO,
            8192
        )
        .is_err()
    );

    // 2. Build a realistic Stock 3.0.35 zImage + Stage 2 initrd plan and assemble SP1H buffer.
    let mut zimg = vec![0xaa_u8; 8192];
    let zlen = zimg.len() as u32;
    zimg[0x24..0x28].copy_from_slice(&ZIMAGE_MAGIC.to_le_bytes());
    zimg[0x28..0x2c].copy_from_slice(&0u32.to_le_bytes());
    zimg[0x2c..0x30].copy_from_slice(&zlen.to_le_bytes());
    let initrd = b"070701-stage2-stock-pid1-initrd-payload-bytes".to_vec();

    let plan = plan_stock_kexec(StockKexecInputs {
        zimage: zimg.clone(),
        initrd: Some(initrd.clone()),
        cmdline: "console=ttymxc1,115200 rdinit=/mzd-boot".to_string(),
        mach_type: DEFAULT_STOCK_MACH_TYPE,
        revision: DEFAULT_STOCK_ATAG_REVISION,
        mem_size_bytes: DEFAULT_STOCK_MEM_SIZE_BYTES,
        expected_zimage_sha256: Some(Sha256::hash_bytes(&zimg)),
        expected_initrd_sha256: Some(Sha256::hash_bytes(&initrd)),
    })
    .expect("plan_stock_kexec");

    let (sp_plan, sp_prep) =
        prepare_stock_pid1_stage_payload(&plan).expect("prepare_stock_pid1_stage_payload");
    assert_sp1h_header_layout(&sp_plan, &sp_prep, &zimg, &initrd);

    // 3. Also verify solo (no initrd) SP1H sets initrd_off=0, initrd_len=0 cleanly.
    let solo_plan = plan_stock_kexec(StockKexecInputs {
        zimage: zimg.clone(),
        initrd: None,
        cmdline: "console=ttymxc1,115200".to_string(),
        mach_type: DEFAULT_STOCK_MACH_TYPE,
        revision: DEFAULT_STOCK_ATAG_REVISION,
        mem_size_bytes: DEFAULT_STOCK_MEM_SIZE_BYTES,
        expected_zimage_sha256: None,
        expected_initrd_sha256: None,
    })
    .expect("solo plan");
    let (_solo_sp, solo_prep) =
        prepare_stock_pid1_stage_payload(&solo_plan).expect("solo SP1H payload");
    let sraw = solo_prep.buffer.as_bytes();
    assert_eq!(u32::from_le_bytes(sraw[12..16].try_into().unwrap()), 0);
    assert_eq!(u32::from_le_bytes(sraw[16..20].try_into().unwrap()), 0);

    // 4-6. Module capability gate, GLK2 flags=0x8 handoff, and failure rollback.
    let mut legacy_ko = Vec::new();
    legacy_ko.extend_from_slice(&[0x7f, b'E', b'L', b'F', 1, 1, 1, 0]);
    legacy_ko.extend_from_slice(GLKX_V2_ABI_MARKER);
    let mut new_ko = legacy_ko.clone();
    new_ko.extend_from_slice(GLKX_STOCK_PID1_ABI_MARKER);
    assert_sp1h_via_module_mock_handoff_and_rollback(
        &plan, &sp_plan, &sp_prep, &legacy_ko, &new_ko,
    );

    // 7. CLI `mzd-carrier kexec-stock --via-kexec-module <ko> --dry-run`
    assert_sp1h_via_module_cli_e2e(&zimg, &initrd, &new_ko, &legacy_ko);
}

fn assert_stage2_boot_stock_cli_contract(bin: &str, src: &Path, kexec_src: &Path) {
    use option_a2_ffx00::stage2_menu::{
        StockCmdlineSource, build_stage2_boot_stock_args, sanitize_stock_cmdline_fallback,
    };

    let stock_z = src.join("stock-zimage");
    let stock_i = src.join("stock-initrd");
    let stock_cmd = src.join("stock-cmdline");
    let stock_cmdline_str =
        "console=ttymxc1,115200 video=mxcfb0:dev=ldb,LDB-WVGA,if=RGB24 gpumem=128M dmfc=3";
    fs::write(&stock_z, synthetic_zimage_with_end_header(16_384, b"")).unwrap();
    fs::write(&stock_i, b"070701SYNTHETIC_STOCK_INITRD").unwrap();
    fs::write(&stock_cmd, format!("{stock_cmdline_str}\n")).unwrap();

    let parse_sp1h_fnv1a = |stdout: &str| -> String {
        for tok in stdout.split_whitespace() {
            if let Some(v) = tok.strip_prefix("sp1h_fnv1a=") {
                return v.to_string();
            }
        }
        panic!("missing `sp1h_fnv1a=` token in stdout:\n{stdout}");
    };

    // Baseline empty cmdline SP1H hash to prove non-empty ATAG_CMDLINE is populated!
    let empty_out = Command::new(bin)
        .args([
            "kexec-stock",
            "--zimage",
            stock_z.to_str().unwrap(),
            "--initrd",
            stock_i.to_str().unwrap(),
            "--via-kexec-module",
            kexec_src.to_str().unwrap(),
            "--dry-run",
        ])
        .output()
        .expect("baseline empty-cmdline kexec-stock dry-run");
    assert!(empty_out.status.success());
    let bare_fnv1a = parse_sp1h_fnv1a(&String::from_utf8_lossy(&empty_out.stdout));

    let mut file_args = build_stage2_boot_stock_args(
        &stock_z,
        &stock_i,
        kexec_src,
        StockCmdlineSource::File(&stock_cmd),
    );
    file_args.push("--dry-run".to_string());
    let file_out = Command::new(bin)
        .args(&file_args)
        .output()
        .expect("run mzd-carrier with build_stage2_boot_stock_args(File)");
    assert!(
        file_out.status.success(),
        "file_args={file_args:?} stderr={}",
        String::from_utf8_lossy(&file_out.stderr)
    );
    let file_stdout = String::from_utf8_lossy(&file_out.stdout);
    assert!(file_stdout.contains("via_kexec_module=glkx_stock_pid1"));
    let file_fnv1a = parse_sp1h_fnv1a(&file_stdout);
    assert_ne!(
        file_fnv1a, bare_fnv1a,
        "expected non-empty ATAG_CMDLINE in --cmdline-file SP1H payload"
    );

    let sanitized = sanitize_stock_cmdline_fallback(&format!(
        "{stock_cmdline_str} rdinit=/mzd-boot usbcore.authorized_default=1 mzd_boot.stock_pid1=1 mzd.bench=1"
    ))
    .expect("sanitized fallback");
    assert_eq!(sanitized, stock_cmdline_str);
    let mut inline_args = build_stage2_boot_stock_args(
        &stock_z,
        &stock_i,
        kexec_src,
        StockCmdlineSource::Inline(&sanitized),
    );
    inline_args.push("--dry-run".to_string());
    let inline_out = Command::new(bin)
        .args(&inline_args)
        .output()
        .expect("run mzd-carrier with build_stage2_boot_stock_args(Inline)");
    assert!(
        inline_out.status.success(),
        "inline_args={inline_args:?} stderr={}",
        String::from_utf8_lossy(&inline_out.stderr)
    );
    let inline_stdout = String::from_utf8_lossy(&inline_out.stdout);
    assert!(inline_stdout.contains("via_kexec_module=glkx_stock_pid1"));
    assert_eq!(
        parse_sp1h_fnv1a(&inline_stdout),
        file_fnv1a,
        "expected bit-exact SP1H payload between --cmdline-file and sanitized --cmdline"
    );
}

#[test]
fn stage2_carrier_cli_contract_accepted_by_real_mzd_carrier_binary() {
    use option_a2_ffx00::stage2_menu::{
        build_stage2_boot_installed_args, build_stage2_try_usb_args,
    };

    let bin = env!("CARGO_BIN_EXE_mzd-carrier");
    let src = TempDir::new("stage2-cli-src");
    let out = TempDir::new("stage2-cli-out");

    // 1. Pack a valid GLK2 staged OS bundle (both Try <OS> and Boot <OS> paths)
    let kexec_src = src.path().join("oc_kexec_jump.ko");
    let kernel_src = src.path().join("zImage-7.3.7");
    let dtb_src = src.path().join("imx6q-mazda-cmu.dtb");
    let initramfs_src = src.path().join("initramfs.cpio.gz");
    let mut new_ko = synthetic_glk2_jump_module_bytes(b"STAGE2_CLI");
    new_ko.extend_from_slice(b"\0glkx_stock_pid1=1\0");
    fs::write(&kexec_src, &new_ko).unwrap();
    fs::write(&kernel_src, synthetic_zimage_with_end_header(8192, b"")).unwrap();
    let mut dtb_bytes = FDT_MAGIC.to_vec();
    dtb_bytes.extend_from_slice(&[0x5au8; 512]);
    fs::write(&dtb_src, &dtb_bytes).unwrap();
    fs::write(&initramfs_src, synthetic_initramfs_bytes(b"INIT")).unwrap();

    pack_boot_dir(&PackOptions {
        out_dir: out.path().to_path_buf(),
        name: "Stage2 TestOS".to_string(),
        board: "mazda-gen1-imx6q".to_string(),
        cmdline: None,
        kexec_mode: Some(KexecMode::Staged),
        safety: SafetyPolicy::default(),
        kexec_module_src: kexec_src.clone(),
        kernel_src,
        dtb_src,
        initramfs_src: PathBuf::new(),
        boot_subdir: "boot".to_string(),
        in_place: false,
    })
    .expect("pack stage2 CLI bundle");

    let _ = fs::remove_file(out.path().join("cmu-boot.state"));
    let rev_gpio = src.path().join("rev-gpio");
    fs::write(&rev_gpio, "1\n").unwrap(); // active-low disengaged

    // 2-3. Verify build_stage2_try_usb_args() & build_stage2_boot_installed_args()
    for (label, mut args) in [
        ("try_usb", build_stage2_try_usb_args(out.path(), None)),
        (
            "boot_installed",
            build_stage2_boot_installed_args(out.path(), None),
        ),
    ] {
        assert_eq!(args[0], "boot");
        args[0] = "dry-run".to_string();
        args.push("--reverse-gpio".to_string());
        args.push(rev_gpio.to_str().unwrap().to_string());
        let res = Command::new(bin)
            .args(&args)
            .output()
            .unwrap_or_else(|e| panic!("run mzd-carrier {label}: {e}"));
        assert!(
            res.status.success(),
            "{label} args={args:?} stderr={}",
            String::from_utf8_lossy(&res.stderr)
        );
        assert!(
            String::from_utf8_lossy(&res.stdout).contains("DRY_RUN: WOULD_CHAINLOAD"),
            "{}",
            String::from_utf8_lossy(&res.stdout)
        );
        assert!(!out.path().join("cmu-boot.state").exists());
    }

    // 4. Verify build_stage2_boot_stock_args() (BOTH --cmdline-file AND sanitized --cmdline)
    assert_stage2_boot_stock_cli_contract(bin, src.path(), &kexec_src);
}

fn assert_stage2_overlay_cli_e2e(toob_img: &[u8], gz_overlay: &[u8]) {
    let tmp = TempDir::new("stage2-overlay-cli");
    let toob_path = tmp.path().join("stock-ffx00.bin");
    let ov_path = tmp.path().join("stage2-overlay.cpio.gz");
    let ko_path = tmp.path().join("oc_kexec_jump.ko");
    fs::write(&toob_path, toob_img).unwrap();
    fs::write(&ov_path, gz_overlay).unwrap();
    let mut ko_bytes = vec![0x7f, b'E', b'L', b'F', 1, 1, 1, 0];
    ko_bytes.extend_from_slice(b"glkx_abi=v2_cached\0glkx_stock_pid1=1\0");
    ko_bytes.resize(1024, 0);
    fs::write(&ko_path, &ko_bytes).unwrap();
    let ov_sha = Sha256::hash_bytes(gz_overlay).to_hex();

    let bin = env!("CARGO_BIN_EXE_mzd-carrier");
    let ok_out = Command::new(bin)
        .args([
            "kexec-stock",
            "--ffx00-image",
            toob_path.to_str().unwrap(),
            "--via-kexec-module",
            ko_path.to_str().unwrap(),
            "--stage2-overlay",
            ov_path.to_str().unwrap(),
            "--expected-stage2-overlay-sha256",
            &ov_sha,
            "--initial-screen",
            "confirm-install",
            "--dry-run",
        ])
        .output()
        .expect("run mzd-carrier kexec-stock --stage2-overlay --dry-run");
    assert!(
        ok_out.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&ok_out.stderr)
    );
    let ok_stdout = String::from_utf8_lossy(&ok_out.stdout);
    assert!(ok_stdout.contains("KEXEC_STOCK_DRY_RUN:"), "{ok_stdout}");
    assert!(
        ok_stdout.contains("stage2_action=stage2-menu"),
        "{ok_stdout}"
    );
    assert!(
        ok_stdout.contains("via_kexec_module=glkx_stock_pid1"),
        "{ok_stdout}"
    );

    // SHA-256 mismatch must fail closed with exit 11
    let bad_sha = Command::new(bin)
        .args([
            "kexec-stock",
            "--ffx00-image",
            toob_path.to_str().unwrap(),
            "--stage2-overlay",
            ov_path.to_str().unwrap(),
            "--expected-stage2-overlay-sha256",
            &"0".repeat(64),
            "--dry-run",
        ])
        .output()
        .expect("bad sha run");
    assert_eq!(bad_sha.status.code(), Some(11));

    // Mutually exclusive --stage2-overlay + --flash-helper-action must fail closed
    let conflict = Command::new(bin)
        .args([
            "kexec-stock",
            "--ffx00-image",
            toob_path.to_str().unwrap(),
            "--stage2-overlay",
            ov_path.to_str().unwrap(),
            "--flash-helper-action",
            "uninstall",
            "--dry-run",
        ])
        .output()
        .expect("conflict run");
    assert_eq!(conflict.status.code(), Some(1));
}

#[test]
fn kexec_stock_stage2_overlay_builds_direct_entry_and_rejects_invalid_inputs() {
    use mzd_carrier::flash_helper::{
        Stage2OverlayAction, Stage2OverlayBuildInputs, build_stage2_overlay_initrd,
        patch_cmdline_for_stage2_menu,
    };
    use mzd_carrier::{KexecStockError, extract_stock_from_toob_bytes};

    // 1. Build synthetic Stock 3.0.35 TOOB image (sector 0 + zImage + cmdline + gzip initrd)
    let stock_zimg = synthetic_zimage_bytes(b"STOCK-3.0.35-ZIMAGE-S2");
    let stock_cmd = b"console=ttymxc1,115200 usbcore.authorized_default=0 init=/old rdinit=/legacy";
    let mut stock_initrd = vec![0x1f, 0x8b, 0x08, 0x00];
    stock_initrd.extend((0..1021).map(|i| (i as u8).wrapping_mul(17))); // intentionally non-4B aligned
    let toob_img = build_synthetic_toob_image(&stock_zimg, stock_cmd, &stock_initrd, 0, 0);

    let extracted = extract_stock_from_toob_bytes(&toob_img).expect("extract Stock TOOB");

    // 2. Cmdline patching
    assert_eq!(
        patch_cmdline_for_stage2_menu(&extracted.cmdline, false),
        "console=ttymxc1,115200 usbcore.authorized_default=1 rdinit=/mzd-boot"
    );
    assert_eq!(
        patch_cmdline_for_stage2_menu(&extracted.cmdline, true),
        "console=ttymxc1,115200 usbcore.authorized_default=1 rdinit=/mzd-boot mzd.bench=1"
    );

    // 3. Gzip stage2-overlay: action_overlay || pad4 || stock_initrd || pad4 || stage2_overlay
    let mut gz_overlay = vec![0x1f, 0x8b, 0x08, 0x00];
    gz_overlay.extend_from_slice(&[0x55; 256]);
    let res_gz = build_stage2_overlay_initrd(&Stage2OverlayBuildInputs {
        stock_initrd: &stock_initrd,
        factory_sector0: &extracted.factory_sector0,
        stage2_overlay: &gz_overlay,
        action: Stage2OverlayAction::Menu {
            initial_screen: "confirm-install".to_string(),
            bench_stdin: false,
        },
        expected_stock_sha256: None,
    })
    .expect("build gzip stage2 overlay initrd");
    assert!(res_gz.initrd.starts_with(b"070701"));
    assert!(res_gz.initrd.ends_with(&gz_overlay));
    let env_text = String::from_utf8_lossy(&res_gz.initrd[..res_gz.action_overlay_bytes]);
    assert!(env_text.contains("GL_FH_ACTION=stage2-menu\n"));
    assert!(env_text.contains("GL_FH_INITIAL_SCREEN=confirm-install\n"));
    assert!(!env_text.contains("GL_FH_BENCH_STDIN"));

    // 4. Uncompressed newc stage2-overlay: action_overlay || pad4 || stage2_overlay || pad4 || stock_initrd
    let mut raw_overlay = b"070701".to_vec();
    raw_overlay.extend_from_slice(&[0x30; 128]);
    let res_raw = build_stage2_overlay_initrd(&Stage2OverlayBuildInputs {
        stock_initrd: &stock_initrd,
        factory_sector0: &extracted.factory_sector0,
        stage2_overlay: &raw_overlay,
        action: Stage2OverlayAction::PathAUninstall {
            os_name: Some("Greenlight".to_string()),
            scratch_dev: Some("/dev/sdb1".to_string()),
        },
        expected_stock_sha256: None,
    })
    .expect("build newc stage2 overlay initrd");
    assert!(res_raw.initrd.ends_with(&stock_initrd));
    let raw_env = String::from_utf8_lossy(&res_raw.initrd[..res_raw.action_overlay_bytes]);
    assert!(raw_env.contains("GL_FH_ACTION=path-a-uninstall\n"));
    assert!(raw_env.contains("GL_FH_OS_NAME=Greenlight\n"));
    assert!(raw_env.contains("GL_FH_SCRATCH_DEV=/dev/sdb1\n"));

    // 5. Fail-closed rejections: invalid overlay magic & invalid initial screen
    assert!(matches!(
        build_stage2_overlay_initrd(&Stage2OverlayBuildInputs {
            stock_initrd: &stock_initrd,
            factory_sector0: &extracted.factory_sector0,
            stage2_overlay: b"NOT_A_VALID_ARCHIVE_BYTES",
            action: Stage2OverlayAction::Menu {
                initial_screen: "menu".to_string(),
                bench_stdin: false,
            },
            expected_stock_sha256: None,
        }),
        Err(KexecStockError::InvalidInput(_))
    ));
    assert!(matches!(
        build_stage2_overlay_initrd(&Stage2OverlayBuildInputs {
            stock_initrd: &stock_initrd,
            factory_sector0: &extracted.factory_sector0,
            stage2_overlay: &gz_overlay,
            action: Stage2OverlayAction::Menu {
                initial_screen: "bogus-screen".to_string(),
                bench_stdin: false,
            },
            expected_stock_sha256: None,
        }),
        Err(KexecStockError::InvalidInput(_))
    ));

    // 6. Real CLI E2E
    assert_stage2_overlay_cli_e2e(&toob_img, &gz_overlay);
}

#[test]
fn pre_kexec_lvds_disarm_sequence_and_lvds_service_pause_guard() {
    use mzd_carrier::kexec_stock::{
        LVDS_BACKLIGHT_BLANK_CMD, LVDS_DESER_HDCP_OFF_CMD, LVDS_PRE_KEXEC_FRAME_GAP_MS,
        LVDS_PRE_KEXEC_HDCP_OFF_PASSES, LVDS_SER_HDCP_OFF_CMD, LvdsServicePauseGuard,
        STOCK_LVDS_SERVICE_COMM, discover_pids_by_comm, run_lvds_pre_kexec_disarm,
    };
    use mzd_carrier::platform::ProcessQuiesceOps;
    use std::cell::RefCell;
    use std::rc::Rc;

    // 1. Exact silicon-proven pre-kexec disarm bytes & 15 ms inter-frame timing (75 ms total):
    //    PWM=0 -> (SER_HDCP_OFF -> DESER_HDCP_OFF) x 2
    assert_eq!(LVDS_PRE_KEXEC_FRAME_GAP_MS, 15);
    assert_eq!(LVDS_PRE_KEXEC_HDCP_OFF_PASSES, 2);
    let mut frames: Vec<Vec<u8>> = Vec::new();
    let mut sleeps: Vec<u64> = Vec::new();
    let ok = run_lvds_pre_kexec_disarm(
        |f| {
            frames.push(f.to_vec());
            true
        },
        |ms| sleeps.push(ms),
    );
    assert!(ok);
    assert_eq!(
        frames,
        vec![
            LVDS_BACKLIGHT_BLANK_CMD.to_vec(),
            LVDS_SER_HDCP_OFF_CMD.to_vec(),
            LVDS_DESER_HDCP_OFF_CMD.to_vec(),
            LVDS_SER_HDCP_OFF_CMD.to_vec(),
            LVDS_DESER_HDCP_OFF_CMD.to_vec(),
        ]
    );
    assert_eq!(sleeps, vec![15, 15, 15, 15, 15]);

    // Fail-fast on UART write error
    let mut err_frames = 0usize;
    assert!(!run_lvds_pre_kexec_disarm(
        |_| {
            err_frames += 1;
            err_frames < 2
        },
        |_| {}
    ));
    assert_eq!(err_frames, 2);

    // 2. Fake /proc discovery & RAII SIGSTOP/SIGCONT guard (skips PID 1, self PID, other comms,
    //    symlinks, and guards against PID reuse on Drop).
    let tmp = TempDir::new("lvds-service-pause");
    let fake_proc = tmp.path();
    for (pid, comm, stat) in [
        ("1", "lvds_service\n", "1 (lvds_service) S 0 0 0"),
        ("42", "lvds_service\n", "42 (lvds_service) S 1 1 1"),
        ("123", "lvds_service\n", "123 (lvds_service) T 1 1 1"),
        ("456", "lvds_service\n", "456 (lvds_service) T 1 1 1"),
        ("789", "opera\n", "789 (opera) S 1 1 1"),
    ] {
        let p = fake_proc.join(pid);
        fs::create_dir_all(&p).unwrap();
        fs::write(p.join("comm"), comm).unwrap();
        fs::write(p.join("stat"), stat).unwrap();
    }
    // Symlinked /proc/999/comm must be ignored fail-closed
    #[cfg(unix)]
    {
        let p = fake_proc.join("999");
        fs::create_dir_all(&p).unwrap();
        std::os::unix::fs::symlink(fake_proc.join("123/comm"), p.join("comm")).unwrap();
    }

    assert_eq!(
        discover_pids_by_comm(fake_proc, STOCK_LVDS_SERVICE_COMM, 42),
        vec![123, 456]
    );

    #[derive(Clone, Default)]
    struct MockOps {
        stops: Rc<RefCell<Vec<u32>>>,
        conts: Rc<RefCell<Vec<u32>>>,
    }
    impl ProcessQuiesceOps for MockOps {
        fn sigstop(&mut self, pid: u32) -> Result<bool, std::io::Error> {
            self.stops.borrow_mut().push(pid);
            Ok(true)
        }
        fn sigcont(&mut self, pid: u32) {
            self.conts.borrow_mut().push(pid);
        }
        fn sleep_ms(&mut self, _ms: u64) {}
    }

    let ops = MockOps::default();
    let stops = Rc::clone(&ops.stops);
    let conts = Rc::clone(&ops.conts);
    {
        let guard =
            LvdsServicePauseGuard::pause_matching(fake_proc, STOCK_LVDS_SERVICE_COMM, 42, ops);
        assert_eq!(guard.stopped_pids(), &[123, 456]);
        assert_eq!(*stops.borrow(), vec![123, 456]);
        assert!(conts.borrow().is_empty());

        // Simulate PID 456 exiting & being reused by another process before Drop!
        fs::write(fake_proc.join("456/comm"), "unrelated_proc\n").unwrap();
    }
    // Drop MUST resume only PID 123 (still lvds_service) and NEVER signal reused PID 456!
    assert_eq!(*conts.borrow(), vec![123]);
}
