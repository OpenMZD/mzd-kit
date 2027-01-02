// SPDX-License-Identifier: GPL-3.0-or-later
//! `kexec_stock` pure layout, Stage 2 overlay, SP1H, and CLI contract tests (zero mocks).

use crate::common::{
    TempDir, build_synthetic_fdt_v17, synthetic_glk2_jump_module_bytes, synthetic_initramfs_bytes,
    synthetic_zimage_bytes, synthetic_zimage_with_end_header, write_stored_zip,
};
use mzd_carrier::sha256::Sha256;
use std::fs;
use std::path::Path;
use std::process::Command;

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

#[test]
fn kexec_stock_arm_shim_and_atags_contract() {
    use mzd_carrier::{
        ARM_SHIM_BYTES, ATAG_CMDLINE, ATAG_CORE, ATAG_INITRD2, ATAG_MEM, ATAG_NONE, ATAG_RAMDISK,
        ATAG_REVISION, ATAGS_PAGE_OFFSET, DEFAULT_STOCK_ATAG_REVISION, DEFAULT_STOCK_MACH_TYPE,
        DEFAULT_STOCK_MEM_SIZE_BYTES, KEXEC_PAGE_SIZE, PHYS_ATAGS_ADDR, PHYS_DRAM_BASE,
        PHYS_STOCK_INITRD, PHYS_STOCK_ZIMAGE, build_arm_kexec_shim, build_ibc_atags_page,
    };

    let shim = build_arm_kexec_shim(DEFAULT_STOCK_MACH_TYPE, PHYS_ATAGS_ADDR, PHYS_STOCK_ZIMAGE);
    assert_eq!(shim.len(), ARM_SHIM_BYTES);
    assert_eq!(shim.len(), 1128);
    let shim_words: Vec<u32> = shim
        .as_chunks::<4>()
        .0
        .iter()
        .map(|c| u32::from_le_bytes(*c))
        .collect();
    assert_eq!(shim_words[0], 0xf10c_00c0);
    assert_eq!(
        &shim_words[shim_words.len() - 3..],
        &[0x0000_0efd, 0x1000_0100, 0x1000_8000]
    );

    let page = build_ibc_atags_page(
        DEFAULT_STOCK_ATAG_REVISION,
        DEFAULT_STOCK_MEM_SIZE_BYTES,
        Some((PHYS_STOCK_INITRD, 1_579_277)),
        "console=ttymxc1,115200",
    )
    .unwrap();
    assert_eq!(page.len(), KEXEC_PAGE_SIZE);
    let rd = |off: usize| u32::from_le_bytes(page[off..off + 4].try_into().unwrap());
    let mut off = ATAGS_PAGE_OFFSET;
    assert_eq!((rd(off), rd(off + 4), rd(off + 12)), (5, ATAG_CORE, 4096));
    off += 20;
    assert_eq!(
        (rd(off), rd(off + 4), rd(off + 8)),
        (3, ATAG_REVISION, 0x0006_3000)
    );
    off += 12;
    assert_eq!(
        (rd(off), rd(off + 4), rd(off + 8), rd(off + 12)),
        (4, ATAG_MEM, DEFAULT_STOCK_MEM_SIZE_BYTES, PHYS_DRAM_BASE)
    );
    off += 16;
    assert_eq!(
        (rd(off), rd(off + 4), rd(off + 12)),
        (5, ATAG_RAMDISK, 4096)
    );
    off += 20;
    assert_eq!(
        (rd(off), rd(off + 4), rd(off + 8), rd(off + 12)),
        (4, ATAG_INITRD2, PHYS_STOCK_INITRD, 1_579_277)
    );
    off += 16;
    let cmd_words = rd(off) as usize;
    assert_eq!(rd(off + 4), ATAG_CMDLINE);
    off += cmd_words * 4;
    assert_eq!((rd(off), rd(off + 4)), (0, ATAG_NONE));
}

#[test]
fn kexec_stock_toob_emmc_switch_and_cli_dry_run() {
    use mzd_carrier::{
        DEFAULT_STOCK_ATAG_REVISION, DEFAULT_STOCK_MACH_TYPE, DEFAULT_STOCK_MEM_SIZE_BYTES,
        KEXEC_ARCH_ARM, KexecError, KexecSegmentSpec, PHYS_ATAGS_PAGE, PHYS_SHIM_PAGE,
        PHYS_STOCK_INITRD, PHYS_STOCK_ZIMAGE, StockKexecInputs, extract_stock_from_toob_bytes,
        plan_stock_kexec, switch_emmc_to_user_area, validate_kexec_segments,
    };

    // Synthetic TOOB extraction + planning + segment validation
    let stock_z = synthetic_zimage_with_end_header(8192, &[]);
    let stock_cmd = b"console=ttymxc1,115200 mem=768M\0";
    let stock_initrd = vec![0x1fu8, 0x8b, 0x08, 0x00, 0xaa, 0xbb, 0xcc, 0xdd];
    let toob_img = build_synthetic_toob_image(&stock_z, stock_cmd, &stock_initrd, 4, 0xfe);

    let extracted = extract_stock_from_toob_bytes(&toob_img).expect("extract TOOB stock");
    assert_eq!(extracted.zimage, stock_z);
    assert_eq!(extracted.initrd.as_deref(), Some(stock_initrd.as_slice()));
    assert_eq!(extracted.cmdline, "console=ttymxc1,115200 mem=768M");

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
    .unwrap();
    assert_eq!(plan.entry_phys, PHYS_SHIM_PAGE);
    assert_eq!(plan.arch_flags, KEXEC_ARCH_ARM);
    assert_eq!(plan.segments.len(), 4);
    assert_eq!(plan.segments[0].phys_addr, PHYS_ATAGS_PAGE);
    assert_eq!(plan.segments[1].phys_addr, PHYS_SHIM_PAGE);
    assert_eq!(plan.segments[2].phys_addr, PHYS_STOCK_ZIMAGE);
    assert_eq!(plan.segments[3].phys_addr, PHYS_STOCK_INITRD);

    assert!(matches!(
        plan_stock_kexec(StockKexecInputs {
            zimage: extracted.zimage,
            initrd: extracted.initrd,
            cmdline: extracted.cmdline,
            mach_type: DEFAULT_STOCK_MACH_TYPE,
            revision: DEFAULT_STOCK_ATAG_REVISION,
            mem_size_bytes: DEFAULT_STOCK_MEM_SIZE_BYTES,
            expected_zimage_sha256: Some(Sha256::hash_bytes(b"tampered")),
            expected_initrd_sha256: None,
        }),
        Err(KexecError::IntegrityMismatch(_))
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

    // 4. eMMC user-area switch contract
    let emmc_dir = TempDir::new("kexec-emmc-switch");
    assert!(!switch_emmc_to_user_area(&emmc_dir.path().join("absent")).unwrap());
    let emmc_ok = emmc_dir.path().join("mmcblk0");
    fs::write(&emmc_ok, vec![0x5au8; 4096]).unwrap();
    assert!(switch_emmc_to_user_area(&emmc_ok).unwrap());
    let emmc_short = emmc_dir.path().join("short");
    fs::write(&emmc_short, vec![0u8; 64]).unwrap();
    assert!(switch_emmc_to_user_area(&emmc_short).is_err());
    #[cfg(unix)]
    {
        let emmc_link = emmc_dir.path().join("link");
        std::os::unix::fs::symlink(&emmc_ok, &emmc_link).unwrap();
        assert!(switch_emmc_to_user_area(&emmc_link).is_err());
    }

    // 5. CLI E2E `--ffx00-image --dry-run` + Reverse deferral (exit 13)
    let work = TempDir::new("kexec-stock-cli");
    let img_path = work.path().join("ffx00-factory.bin");
    fs::write(&img_path, &toob_img).unwrap();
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
        .unwrap();
    assert!(dry.status.success());
    let dry_out = String::from_utf8_lossy(&dry.stdout);
    assert!(dry_out.contains("KEXEC_STOCK_DRY_RUN: entry=0x10003000 mach_type=0x0efd"));
    assert!(dry_out.contains("segments=4"));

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
        .unwrap();
    assert_eq!(rev_out.status.code(), Some(13));
}

#[test]
fn glkx_flag_stock_pid1_sp1h_layout_flags_and_cli() {
    use mzd_carrier::{
        ATAG_CORE, DEFAULT_STOCK_ATAG_REVISION, DEFAULT_STOCK_MACH_TYPE,
        DEFAULT_STOCK_MEM_SIZE_BYTES, GLK2_MAGIC, GLKX_FLAG_INPLACE_BOOT, GLKX_FLAG_STOCK_PID1,
        MAX_STOCK_PID1_PAYLOAD_BYTES, SP1H_ATAGS_OFF, SP1H_MAGIC, SP1H_ZIMAGE_OFF,
        StockKexecInputs, ZIMAGE_MAGIC, build_glk2_handoff_header, compute_glk2_header_check,
        compute_sp1h_header_check, plan_stock_kexec, prepare_stock_pid1_stage_payload,
        validate_glk2_flags,
    };

    assert!(validate_glk2_flags(GLKX_FLAG_STOCK_PID1, SP1H_ZIMAGE_OFF + 64).is_ok());
    assert!(validate_glk2_flags(GLKX_FLAG_STOCK_PID1, MAX_STOCK_PID1_PAYLOAD_BYTES).is_ok());
    assert!(validate_glk2_flags(GLKX_FLAG_STOCK_PID1, SP1H_ZIMAGE_OFF).is_err());
    assert!(validate_glk2_flags(GLKX_FLAG_STOCK_PID1, MAX_STOCK_PID1_PAYLOAD_BYTES + 32).is_err());
    assert!(validate_glk2_flags(GLKX_FLAG_STOCK_PID1 | GLKX_FLAG_INPLACE_BOOT, 8192).is_err());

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
    .unwrap();

    let (sp_plan, sp_prep) = prepare_stock_pid1_stage_payload(&plan).unwrap();
    assert!(sp_prep.stock_pid1);
    assert!(!sp_prep.in_place_boot);
    assert_eq!(sp_plan.payload_aligned_bytes % 32, 0);

    let raw = sp_prep.buffer.as_bytes();
    let w = |idx: usize| u32::from_le_bytes(raw[idx * 4..idx * 4 + 4].try_into().unwrap());
    let sp1h = [w(0), w(1), w(2), w(3), w(4), w(5), w(6)];
    assert_eq!(sp1h[0], SP1H_MAGIC);
    assert_eq!(sp1h[1], SP1H_ZIMAGE_OFF as u32);
    assert_eq!(sp1h[2], zimg.len() as u32);
    assert_eq!(sp1h[3], (SP1H_ZIMAGE_OFF + zimg.len()) as u32);
    assert_eq!(sp1h[4], ((initrd.len() + 31) & !31) as u32);
    assert_eq!(sp1h[6], DEFAULT_STOCK_MACH_TYPE);
    assert_eq!(w(7), compute_sp1h_header_check(sp1h));
    assert_eq!(w(SP1H_ATAGS_OFF / 4), 5);
    assert_eq!(w(SP1H_ATAGS_OFF / 4 + 1), ATAG_CORE);
    assert_eq!(w((SP1H_ZIMAGE_OFF + 0x24) / 4), ZIMAGE_MAGIC);
    assert_eq!(
        &raw[sp1h[3] as usize..sp1h[3] as usize + initrd.len()],
        &initrd
    );

    // Pure GLK2 descriptor with GLKX_FLAG_STOCK_PID1
    let (hdr, summary) = build_glk2_handoff_header(
        &sp_plan,
        sp_prep.fnv1a,
        0x1000_4000,
        GLKX_FLAG_STOCK_PID1,
        1234,
    )
    .unwrap();
    assert_eq!(summary.flags, GLKX_FLAG_STOCK_PID1);
    assert_eq!(hdr[0], GLK2_MAGIC);
    assert_eq!(hdr[5], GLKX_FLAG_STOCK_PID1);
    assert_eq!(
        hdr[7],
        compute_glk2_header_check([hdr[0], hdr[1], hdr[2], hdr[3], hdr[4], hdr[5], hdr[6]])
    );
}

#[test]
fn glkx_stock_pid1_via_kexec_module_cli_contract() {
    use mzd_carrier::{
        GLKX_STOCK_PID1_ABI_MARKER, GLKX_V2_ABI_MARKER, ZIMAGE_MAGIC, module_supports_stock_pid1,
    };

    let mut zimg = vec![0xaa_u8; 8192];
    let zlen = zimg.len() as u32;
    zimg[0x24..0x28].copy_from_slice(&ZIMAGE_MAGIC.to_le_bytes());
    zimg[0x28..0x2c].copy_from_slice(&0u32.to_le_bytes());
    zimg[0x2c..0x30].copy_from_slice(&zlen.to_le_bytes());
    let initrd = b"070701-stage2-stock-pid1-initrd-payload-bytes".to_vec();

    // CLI `--via-kexec-module` marker checks
    let mut legacy_ko = vec![0x7f, b'E', b'L', b'F', 1, 1, 1, 0];
    legacy_ko.extend_from_slice(GLKX_V2_ABI_MARKER);
    let mut new_ko = legacy_ko.clone();
    new_ko.extend_from_slice(GLKX_STOCK_PID1_ABI_MARKER);
    assert!(!module_supports_stock_pid1(&legacy_ko));
    assert!(module_supports_stock_pid1(&new_ko));

    let tmp = TempDir::new("cli-via-ko");
    let zpath = tmp.path().join("zImage");
    let ipath = tmp.path().join("initrd.cpio");
    let kopath = tmp.path().join("oc_kexec_jump.ko");
    let old_kopath = tmp.path().join("old_kexec.ko");
    fs::write(&zpath, &zimg).unwrap();
    fs::write(&ipath, &initrd).unwrap();
    fs::write(&kopath, &new_ko).unwrap();
    fs::write(&old_kopath, &legacy_ko).unwrap();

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
        .unwrap();
    assert!(out_ok.status.success());
    assert!(String::from_utf8_lossy(&out_ok.stdout).contains("via_kexec_module=glkx_stock_pid1"));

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
        .unwrap();
    assert!(!out_bad_ko.status.success());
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
        stdout
            .split_whitespace()
            .find_map(|tok| tok.strip_prefix("sp1h_fnv1a=").map(str::to_string))
            .unwrap_or_else(|| panic!("missing `sp1h_fnv1a=` token in stdout:\n{stdout}"))
    };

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
        .unwrap();
    assert!(empty_out.status.success());
    let bare_fnv1a = parse_sp1h_fnv1a(&String::from_utf8_lossy(&empty_out.stdout));

    let mut file_args = build_stage2_boot_stock_args(
        &stock_z,
        &stock_i,
        kexec_src,
        StockCmdlineSource::File(&stock_cmd),
    );
    file_args.push("--dry-run".to_string());
    let file_out = Command::new(bin).args(&file_args).output().unwrap();
    assert!(file_out.status.success());
    let file_fnv1a = parse_sp1h_fnv1a(&String::from_utf8_lossy(&file_out.stdout));
    assert_ne!(file_fnv1a, bare_fnv1a);

    let sanitized = sanitize_stock_cmdline_fallback(&format!(
        "{stock_cmdline_str} rdinit=/mzd-boot usbcore.authorized_default=1 mzd_boot.stock_pid1=1 mzd.bench=1"
    ))
    .unwrap();
    assert_eq!(sanitized, stock_cmdline_str);
    let mut inline_args = build_stage2_boot_stock_args(
        &stock_z,
        &stock_i,
        kexec_src,
        StockCmdlineSource::Inline(&sanitized),
    );
    inline_args.push("--dry-run".to_string());
    let inline_out = Command::new(bin).args(&inline_args).output().unwrap();
    assert!(inline_out.status.success());
    assert_eq!(
        parse_sp1h_fnv1a(&String::from_utf8_lossy(&inline_out.stdout)),
        file_fnv1a
    );
}

#[test]
fn stage2_carrier_cli_contract_accepted_by_real_mzd_carrier_binary() {
    use option_a2_ffx00::stage2_menu::build_stage2_try_usb_args;

    let bin = env!("CARGO_BIN_EXE_mzd-carrier");
    let src = TempDir::new("stage2-cli-src");
    let out = TempDir::new("stage2-cli-out");

    let kexec_src = src.path().join("oc_kexec_jump.ko");
    let mut new_ko = synthetic_glk2_jump_module_bytes(b"STAGE2_CLI");
    new_ko.extend_from_slice(b"\0glkx_stock_pid1=1\0");
    fs::write(&kexec_src, &new_ko).unwrap();
    let kernel_bytes = synthetic_zimage_with_end_header(8192, b"");
    let dtb_bytes = build_synthetic_fdt_v17(true, false, false);
    let initramfs_bytes = synthetic_initramfs_bytes(b"INIT");
    let manifest = format!(
        "schema = 2\nname = \"Stage2 TestOS\"\nboard = \"mazda-gen1-imx6q\"\n\
         [files]\n\"os/zImage\" = \"{}\"\n\"os/board.dtb\" = \"{}\"\n\
         \"os/initramfs.cpio.gz\" = \"{}\"\n\"boot/kexec.ko\" = \"{}\"\n",
        Sha256::hash_bytes(&kernel_bytes),
        Sha256::hash_bytes(&dtb_bytes),
        Sha256::hash_bytes(&initramfs_bytes),
        Sha256::hash_bytes(&new_ko),
    );
    let mzd_path = out.path().join("stage2-testos.mzd");
    write_stored_zip(
        &mzd_path,
        &[
            (
                "README.txt",
                mzd_boot_kexec::kexec::BUNDLE_README_TEXT.as_bytes(),
            ),
            ("manifest.toml", manifest.as_bytes()),
            ("os/zImage", &kernel_bytes),
            ("os/board.dtb", &dtb_bytes),
            ("os/initramfs.cpio.gz", &initramfs_bytes),
            ("boot/kexec.ko", &new_ko),
        ],
    );

    let rev_gpio = src.path().join("rev-gpio");
    fs::write(&rev_gpio, "1\n").unwrap();

    let mut args = build_stage2_try_usb_args(&mzd_path, None);
    assert_eq!(args[0], "boot");
    args[0] = "dry-run".to_string();
    args.push("--reverse-gpio".to_string());
    args.push(rev_gpio.to_str().unwrap().to_string());
    let res = Command::new(bin).args(&args).output().unwrap();
    assert!(
        res.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&res.stderr)
    );
    assert!(String::from_utf8_lossy(&res.stdout).contains("DRY_RUN: WOULD_CHAINLOAD"));

    assert_stage2_boot_stock_cli_contract(bin, src.path(), &kexec_src);
}

#[test]
fn kexec_stock_stage2_overlay_builds_direct_entry_and_rejects_invalid_inputs() {
    use mzd_carrier::flash_helper::{
        Stage2OverlayAction, Stage2OverlayBuildInputs, build_stage2_overlay_initrd,
        patch_cmdline_for_stage2_menu,
    };
    use mzd_carrier::{KexecError, extract_stock_from_toob_bytes};

    let stock_zimg = synthetic_zimage_bytes(b"STOCK-3.0.35-ZIMAGE-S2");
    let stock_cmd = b"console=ttymxc1,115200 usbcore.authorized_default=0 init=/old rdinit=/legacy";
    let mut stock_initrd = vec![0x1f, 0x8b, 0x08, 0x00];
    stock_initrd.extend((0..1021).map(|i| (i as u8).wrapping_mul(17)));
    let toob_img = build_synthetic_toob_image(&stock_zimg, stock_cmd, &stock_initrd, 0, 0);
    let extracted = extract_stock_from_toob_bytes(&toob_img).unwrap();

    assert_eq!(
        patch_cmdline_for_stage2_menu(&extracted.cmdline, false),
        "console=ttymxc1,115200 usbcore.authorized_default=1 rdinit=/mzd-boot"
    );
    assert_eq!(
        patch_cmdline_for_stage2_menu(&extracted.cmdline, true),
        "console=ttymxc1,115200 usbcore.authorized_default=1 rdinit=/mzd-boot mzd.bench=1"
    );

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
    .unwrap();
    assert!(res_gz.initrd.starts_with(b"070701"));
    assert!(res_gz.initrd.ends_with(&gz_overlay));

    let mut raw_overlay = b"070701".to_vec();
    raw_overlay.extend_from_slice(&[0x30; 128]);
    let res_raw = build_stage2_overlay_initrd(&Stage2OverlayBuildInputs {
        stock_initrd: &stock_initrd,
        factory_sector0: &extracted.factory_sector0,
        stage2_overlay: &raw_overlay,
        action: Stage2OverlayAction::Menu {
            initial_screen: "confirm-restore".to_string(),
            bench_stdin: true,
        },
        expected_stock_sha256: None,
    })
    .unwrap();
    assert!(res_raw.initrd.ends_with(&stock_initrd));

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
        Err(KexecError::InvalidInput(_))
    ));

    // 4A ADR 74.00.333A (7,786 entries / 7,791 protected sectors) passes dynamically.
    let mut adr4a_s0 = [0u8; 512];
    adr4a_s0[0..4].copy_from_slice(&0x424f_4f54u32.to_le_bytes());
    adr4a_s0[4..8].copy_from_slice(&2u32.to_le_bytes());
    adr4a_s0[0x40..0x44].copy_from_slice(&0u32.to_le_bytes());
    adr4a_s0[0x44..0x48].copy_from_slice(&20u32.to_le_bytes());
    adr4a_s0[0x48..0x4c].copy_from_slice(&(4699u32 * 512).to_le_bytes());
    adr4a_s0[0x4c..0x50].copy_from_slice(&1u32.to_le_bytes());
    adr4a_s0[0x50..0x54].copy_from_slice(&4699u32.to_le_bytes());
    adr4a_s0[0x54..0x58].copy_from_slice(&1u32.to_le_bytes());
    adr4a_s0[0x58..0x5c].copy_from_slice(&20u32.to_le_bytes());
    adr4a_s0[0x5c..0x60].copy_from_slice(&(3086u32 * 512).to_le_bytes());
    adr4a_s0[0x60..0x64].copy_from_slice(&4700u32.to_le_bytes());
    adr4a_s0[0x64..0x68].copy_from_slice(&3086u32.to_le_bytes());
    mzd_carrier::validate_factory_sector0_for_helper(&adr4a_s0).unwrap();
}

#[test]
fn pre_kexec_lvds_disarm_sequence_and_lvds_service_pid_discovery() {
    use mzd_carrier::kexec_stock::{
        LVDS_BACKLIGHT_BLANK_CMD, LVDS_DESER_HDCP_OFF_CMD, LVDS_PRE_KEXEC_FRAME_GAP_MS,
        LVDS_PRE_KEXEC_HDCP_OFF_PASSES, LVDS_SER_HDCP_OFF_CMD, STOCK_LVDS_SERVICE_COMM,
        discover_pids_by_comm, run_lvds_pre_kexec_disarm,
    };

    assert_eq!(LVDS_PRE_KEXEC_FRAME_GAP_MS, 15);
    assert_eq!(LVDS_PRE_KEXEC_HDCP_OFF_PASSES, 2);
    let mut frames: Vec<Vec<u8>> = Vec::new();
    let mut sleeps: Vec<u64> = Vec::new();
    assert!(run_lvds_pre_kexec_disarm(
        |f| {
            frames.push(f.to_vec());
            true
        },
        |ms| sleeps.push(ms),
    ));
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
    assert_eq!(
        discover_pids_by_comm(fake_proc, STOCK_LVDS_SERVICE_COMM, 42),
        vec![123, 456]
    );
}
