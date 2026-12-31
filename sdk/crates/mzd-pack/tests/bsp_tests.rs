// SPDX-License-Identifier: GPL-3.0-or-later
//! Unit & CLI tests for `mzd-pack` BSP subcommands (`stage1`, `stage2-overlay`, `slot-initramfs`,
//! `base-bundle`, `layer`, `lock-info`), single-pass `--out-zip`/`--diag`/`--fast`/`--override-*`,
//! and `verify --strict-consumer`.

use mzd_boot_layout::mzd1::MZD1_CAPS_DEFAULT;
use mzd_pack::{
    BaseBundleOptions, OutputFormat, PackExtras, PackOptions, SlotInitramfsOptions,
    pack_base_bundle, pack_guest_with_extras, pack_layer_tarball, pack_slot_initramfs,
    pack_stage1_bin, pack_stage2_overlay, verify_live_usb_dir_strict, verify_stage1_bin,
    write_lock_for_bundle_and_layers,
};
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};

static NEXT_ID: AtomicU64 = AtomicU64::new(1);

struct TempDir(PathBuf);
impl TempDir {
    fn new(tag: &str) -> Self {
        let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
        let p = std::env::temp_dir().join(format!(
            "mzd-pack-bsp-test-{tag}-{}-{id}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&p);
        fs::create_dir_all(&p).unwrap();
        Self(p)
    }
    fn path(&self) -> &Path {
        &self.0
    }
}
impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn make_static_arm32_elf(total_len: usize) -> Vec<u8> {
    let mut b = vec![0u8; total_len.max(128)];
    b[0..4].copy_from_slice(b"\x7fELF");
    b[4] = 1; // ELFCLASS32
    b[5] = 1; // ELFDATA2LSB
    b[6] = 1; // EV_CURRENT
    b[16..18].copy_from_slice(&2u16.to_le_bytes()); // ET_EXEC
    b[18..20].copy_from_slice(&40u16.to_le_bytes()); // EM_ARM
    b[20..24].copy_from_slice(&1u32.to_le_bytes());
    b[28..32].copy_from_slice(&52u32.to_le_bytes()); // e_phoff
    b[36..40].copy_from_slice(&0x0500_0400u32.to_le_bytes());
    b[40..42].copy_from_slice(&52u16.to_le_bytes()); // e_ehsize
    b[42..44].copy_from_slice(&32u16.to_le_bytes()); // e_phentsize
    b[44..46].copy_from_slice(&1u16.to_le_bytes()); // e_phnum = 1 (PT_LOAD)
    // PT_LOAD at offset 52
    b[52..56].copy_from_slice(&1u32.to_le_bytes());
    b
}

fn build_synthetic_two_stage_base_bundle(root: &Path) -> PathBuf {
    let stub = root.join("stub.bin");
    let uboot = root.join("u-boot.bin");
    let s1_out = root.join("mzd-stage1.bin");
    let mut stub_bytes = vec![0xEA; 512];
    stub_bytes[0x24..0x28].copy_from_slice(&0x016f_2818u32.to_le_bytes());
    fs::write(&stub, &stub_bytes).unwrap();
    fs::write(&uboot, vec![0x55; 4096]).unwrap();

    let s1_rep = pack_stage1_bin(
        &stub,
        &uboot,
        &s1_out,
        "2.0.0",
        2,
        MZD1_CAPS_DEFAULT,
        98_304,
        1_735_689_600,
    )
    .unwrap();
    let s1_ver = verify_stage1_bin(&s1_out, 98_304).unwrap();
    assert_eq!(s1_rep.sha256, s1_ver.sha256);
    assert_eq!(s1_ver.header.semver_string(), "2.0.0");

    let a2_bin = root.join("option-a2-ffx00");
    let carrier_bin = root.join("mzd-carrier");
    let kexec_ko = root.join("oc_kexec_jump.ko");
    let ov_out = root.join("stage2-overlay.cpio.gz");
    fs::write(&a2_bin, make_static_arm32_elf(512)).unwrap();
    fs::write(&carrier_bin, make_static_arm32_elf(512)).unwrap();
    let mut ko_bytes = make_static_arm32_elf(512);
    ko_bytes.extend_from_slice(b"vermagic=3.0.35\0glkx_abi=v2_cached\0glkx_stock_pid1=1\0");
    fs::write(&kexec_ko, ko_bytes).unwrap();
    let ov_rep = pack_stage2_overlay(&a2_bin, &carrier_bin, &kexec_ko, &ov_out).unwrap();
    assert!(ov_rep.bytes > 0 && ov_rep.raw_bytes.unwrap() > 0);

    let fw_dir = root.join("fw");
    fs::create_dir_all(fw_dir.join("ti-connectivity")).unwrap();
    fs::write(
        fw_dir.join("ti-connectivity/wl128x-nvs.bin"),
        vec![0x11; 1113],
    )
    .unwrap();
    fs::write(fw_dir.join("ti-connectivity/TI128x_INIT.bts"), b"BTS").unwrap();
    fs::write(fw_dir.join("ti-connectivity/wl128x-fw-5-mr.bin"), b"MRFW").unwrap();
    fs::write(fw_dir.join("vpu_fw_imx6q.bin"), b"VPUFW").unwrap();
    fs::write(fw_dir.join("regulatory.db"), b"REGDB").unwrap();
    let slot_elf = root.join("slot-init.elf");
    fs::write(&slot_elf, make_static_arm32_elf(512)).unwrap();
    let slot_lz4 = root.join("slot-initramfs.cpio.lz4");
    let slot_rep = pack_slot_initramfs(&SlotInitramfsOptions {
        base_initramfs: None,
        busybox_bin: None,
        firmware_dir: Some(fw_dir),
        slot_init: slot_elf,
        out_path: slot_lz4.clone(),
    })
    .unwrap();
    assert!(slot_rep.bytes > 0);
    assert_eq!(
        &fs::read(&slot_lz4).unwrap()[0..4],
        &[0x02, 0x21, 0x4C, 0x18]
    );

    let zimage = root.join("zImage");
    let dtb = root.join("imx6q-mazda-cmu-fastboot.dtb");
    let base_ir = root.join("initramfs-hw11-fastboot.cpio.zst");
    fs::write(&zimage, vec![0xAA; 2048]).unwrap();
    fs::write(&dtb, b"\xd0\x0d\xfe\xedclean-dtb").unwrap();
    let base_cpio =
        option_a2_ffx00::cpio::build_newc_archive(&[option_a2_ffx00::cpio::CpioEntry {
            name: "init",
            mode: option_a2_ffx00::cpio::CPIO_MODE_REG_EXEC,
            data: b"#!/bin/sh\n",
        }])
        .unwrap();
    fs::write(
        &base_ir,
        mzd_pack::archive::compress_zstd_wlog21(&base_cpio).unwrap(),
    )
    .unwrap();

    let base_bundle = root.join("mzd-kit-base-0.4.9.tar.zst");
    pack_base_bundle(&BaseBundleOptions {
        kit_version: "0.4.9".to_string(),
        profile: "fastboot-emmc-boot1".to_string(),
        zimage,
        dtb,
        initramfs: base_ir,
        kexec_ko: Some(kexec_ko),
        stage1_bin: Some(s1_out),
        stage2_overlay: Some(ov_out),
        slot_initramfs: Some(slot_lz4),
        proprietary_firmware_included: true,
        out_bundle: base_bundle.clone(),
    })
    .unwrap();
    base_bundle
}

#[test]
fn bsp_stage1_stage2_slot_base_bundle_and_guest_zip_strict_verify() {
    let tmp = TempDir::new("e2e");
    let base_bundle = build_synthetic_two_stage_base_bundle(tmp.path());

    let layer_src = tmp.path().join("layer-cprxd");
    fs::create_dir_all(layer_src.join("usr/bin")).unwrap();
    fs::write(layer_src.join("usr/bin/cprxd"), make_static_arm32_elf(256)).unwrap();
    let layer_tar = tmp.path().join("cprxd-0.4.9.tar.zst");
    pack_layer_tarball(&layer_src, "cprxd", Some("0.4.9"), &layer_tar).unwrap();

    let guest_dir = tmp.path().join("guest");
    fs::create_dir_all(&guest_dir).unwrap();
    let guest_bin = guest_dir.join("demo-app");
    fs::write(&guest_bin, make_static_arm32_elf(512)).unwrap();
    let guest_toml = guest_dir.join("mzd-guest.toml");
    fs::write(
        &guest_toml,
        "schema = 1\nid = \"demo-app\"\nname = \"Demo\"\nentrypoint = \"/usr/bin/demo-app\"\n\n[[layers]]\nid = \"cprxd\"\n",
    )
    .unwrap();
    let lock_path = guest_dir.join("mzd-kit.lock");
    write_lock_for_bundle_and_layers(
        &base_bundle,
        "0.4.9",
        "fastboot-emmc-boot1",
        &[("cprxd".to_string(), layer_tar.clone())],
        &lock_path,
    )
    .unwrap();

    // Test CLI `mzd-pack lock-info --field`
    let pack_bin = env!("CARGO_BIN_EXE_mzd-pack");
    let info_out = Command::new(pack_bin)
        .args([
            "lock-info",
            "--lock",
            lock_path.to_str().unwrap(),
            "--field",
            "kit_version",
        ])
        .output()
        .unwrap();
    assert!(info_out.status.success());
    assert_eq!(String::from_utf8_lossy(&info_out.stdout).trim(), "0.4.9");

    let usb_out = tmp.path().join("usb");
    let zip_out = tmp.path().join("usb.zip");
    let tar_out = tmp.path().join("usb.tar.zst");
    pack_guest_with_extras(
        &PackOptions {
            guest_dir: guest_dir.clone(),
            guest_manifest_path: guest_toml,
            lock_path,
            binary_override: Some(guest_bin),
            base_bundle_override: Some(base_bundle),
            layer_overrides: BTreeMap::from([("cprxd".to_string(), layer_tar)]),
            out_dir: usb_out.clone(),
            format: OutputFormat::LiveUsb,
            rootfs_dir: None,
            rootfs_tar: None,
            stage1_bin: None,
            stage2_overlay: None,
            slot_initramfs: None,
            allow_host_binary: false,
            allow_bench_cmdline: false,
            allow_live_only_no_rootfs: false,
        },
        &PackExtras {
            version_override: Some("v2.0.0-test".to_string()),
            diag: true,
            fast: true,
            out_zip: Some(zip_out.clone()),
            out_tar_zst: Some(tar_out.clone()),
            override_layer1_bins: BTreeMap::new(),
            override_init_dir: None,
            override_kernel: None,
            override_dtb: None,
        },
    )
    .unwrap();

    assert!(usb_out.join("MZD_DRIVE_DIAG").is_file());
    assert!(zip_out.is_file() && fs::metadata(&zip_out).unwrap().len() > 0);
    assert!(tar_out.is_file() && fs::metadata(&tar_out).unwrap().len() > 0);

    // Strict consumer verification MUST pass on clean stick
    verify_live_usb_dir_strict(&usb_out, false, true).unwrap();

    // Tampering with DTB to inject mzd.bench=1 MUST fail strict consumer verification
    let dtb_file = usb_out.join("imx6q-mazda-cmu-fastboot.dtb");
    fs::write(&dtb_file, b"\xd0\x0d\xfe\xedmzd.bench=1").unwrap();
    assert!(verify_live_usb_dir_strict(&usb_out, false, true).is_err());
}
