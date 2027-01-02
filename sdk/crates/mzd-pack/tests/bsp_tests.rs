// SPDX-License-Identifier: GPL-3.0-or-later
//! Unit & CLI tests for `mzd-pack` BSP subcommands (`stage1`, `stage2-overlay`, `slot-initramfs`,
//! `base-bundle`, `layer`, `lock-info`), single-pass `.mzd` packing, and `verify --strict-consumer`.

use mzd_boot_layout::mzd1::MZD1_CAPS_DEFAULT;
use mzd_pack::{
    BOOTSTRAP_BIN_TAR_PATH, BaseBundleOptions, PackExtras, PackOptions, SlotInitramfsOptions,
    Stage1PackOptions, decode_initramfs_stream, extract_bootstrap_from_base, pack_base_bundle,
    pack_guest_with_extras, pack_layer_tarball, pack_slot_initramfs, pack_stage1_bin,
    pack_stage2_overlay, parse_all_newc_entries, verify_mzd_bundle_file_strict, verify_stage1_bin,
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

fn make_arm32_et_rel_elf(total_len: usize) -> Vec<u8> {
    let mut b = vec![0u8; total_len.max(64)];
    b[0..4].copy_from_slice(b"\x7fELF");
    b[4] = 1; // ELFCLASS32
    b[5] = 1; // ELFDATA2LSB
    b[6] = 1; // EV_CURRENT
    b[16..18].copy_from_slice(&1u16.to_le_bytes()); // ET_REL
    b[18..20].copy_from_slice(&40u16.to_le_bytes()); // EM_ARM
    b[20..24].copy_from_slice(&1u32.to_le_bytes());
    b[40..42].copy_from_slice(&52u16.to_le_bytes()); // e_ehsize
    b
}

fn make_cprxd_arm32_elf(with_dbus: bool, with_markers: bool) -> Vec<u8> {
    // Minimal ARM32 ET_DYN ELF with PT_LOAD (vaddr=0) + PT_DYNAMIC referencing dynstr.
    let dyn_off = 128u32;
    let str_off = 192u32;
    let mut strtab = vec![0u8];
    let lib_off = strtab.len() as u32;
    if with_dbus {
        strtab.extend_from_slice(b"libdbus-1.so.3\0");
    } else {
        strtab.extend_from_slice(b"libc.so.6\0");
    }
    let total_len = (str_off as usize) + strtab.len() + 128;
    let mut b = vec![0u8; total_len];
    b[0..4].copy_from_slice(b"\x7fELF");
    b[4] = 1; // ELFCLASS32
    b[5] = 1; // ELFDATA2LSB
    b[6] = 1; // EV_CURRENT
    b[16..18].copy_from_slice(&3u16.to_le_bytes()); // ET_DYN
    b[18..20].copy_from_slice(&40u16.to_le_bytes()); // EM_ARM
    b[20..24].copy_from_slice(&1u32.to_le_bytes());
    b[28..32].copy_from_slice(&52u32.to_le_bytes()); // e_phoff
    b[40..42].copy_from_slice(&52u16.to_le_bytes()); // e_ehsize
    b[42..44].copy_from_slice(&32u16.to_le_bytes()); // e_phentsize
    b[44..46].copy_from_slice(&2u16.to_le_bytes()); // e_phnum = 2

    // PHDR 0: PT_LOAD covering [0..total_len) at vaddr 0
    let p0 = 52;
    b[p0..p0 + 4].copy_from_slice(&1u32.to_le_bytes()); // PT_LOAD
    b[p0 + 16..p0 + 20].copy_from_slice(&(total_len as u32).to_le_bytes()); // p_filesz
    b[p0 + 20..p0 + 24].copy_from_slice(&(total_len as u32).to_le_bytes()); // p_memsz
    b[p0 + 24..p0 + 28].copy_from_slice(&5u32.to_le_bytes()); // PF_R | PF_X
    b[p0 + 28..p0 + 32].copy_from_slice(&0x1000u32.to_le_bytes());

    // PHDR 1: PT_DYNAMIC at dyn_off (4 entries * 8 bytes = 32 bytes)
    let p1 = 84;
    b[p1..p1 + 4].copy_from_slice(&2u32.to_le_bytes()); // PT_DYNAMIC
    b[p1 + 4..p1 + 8].copy_from_slice(&dyn_off.to_le_bytes()); // p_offset
    b[p1 + 8..p1 + 12].copy_from_slice(&dyn_off.to_le_bytes()); // p_vaddr
    b[p1 + 12..p1 + 16].copy_from_slice(&dyn_off.to_le_bytes()); // p_paddr
    b[p1 + 16..p1 + 20].copy_from_slice(&32u32.to_le_bytes()); // p_filesz
    b[p1 + 20..p1 + 24].copy_from_slice(&32u32.to_le_bytes()); // p_memsz
    b[p1 + 24..p1 + 28].copy_from_slice(&6u32.to_le_bytes()); // PF_R | PF_W
    b[p1 + 28..p1 + 32].copy_from_slice(&4u32.to_le_bytes());

    // Dynamic entries: DT_STRTAB (5), DT_STRSZ (10), DT_NEEDED (1), DT_NULL (0)
    let d = dyn_off as usize;
    b[d..d + 4].copy_from_slice(&5u32.to_le_bytes());
    b[d + 4..d + 8].copy_from_slice(&str_off.to_le_bytes());
    b[d + 8..d + 12].copy_from_slice(&10u32.to_le_bytes());
    b[d + 12..d + 16].copy_from_slice(&(strtab.len() as u32).to_le_bytes());
    b[d + 16..d + 20].copy_from_slice(&1u32.to_le_bytes());
    b[d + 20..d + 24].copy_from_slice(&lib_off.to_le_bytes());
    b[d + 24..d + 32].copy_from_slice(&0u64.to_le_bytes());

    let s = str_off as usize;
    b[s..s + strtab.len()].copy_from_slice(&strtab);
    if with_markers {
        b.extend_from_slice(b"ec884348-cd41-40a2-9727-575d50bf1fd3\0bluez_profiles_ready\0");
    }
    b
}

fn make_minimal_fdt(strings: &[u8]) -> Vec<u8> {
    let total = (56 + strings.len() + 3) & !3;
    let mut dtb = vec![0u8; total.max(64)];
    let dtb_len = dtb.len() as u32;
    dtb[0..4].copy_from_slice(&0xD00D_FEEDu32.to_be_bytes());
    dtb[4..8].copy_from_slice(&dtb_len.to_be_bytes());
    dtb[8..12].copy_from_slice(&40u32.to_be_bytes());
    dtb[12..16].copy_from_slice(&56u32.to_be_bytes());
    dtb[16..20].copy_from_slice(&40u32.to_be_bytes());
    dtb[20..24].copy_from_slice(&17u32.to_be_bytes());
    dtb[24..28].copy_from_slice(&16u32.to_be_bytes());
    dtb[32..36].copy_from_slice(&(strings.len() as u32).to_be_bytes());
    dtb[36..40].copy_from_slice(&16u32.to_be_bytes());
    dtb[40..44].copy_from_slice(&1u32.to_be_bytes());
    dtb[48..52].copy_from_slice(&2u32.to_be_bytes());
    dtb[52..56].copy_from_slice(&9u32.to_be_bytes());
    dtb[56..56 + strings.len()].copy_from_slice(strings);
    dtb
}

fn build_synthetic_two_stage_base_bundle(root: &Path) -> PathBuf {
    let stub = root.join("stub.bin");
    let uboot = root.join("u-boot.bin");
    let s1_out = root.join("mzd-stage1.bin");
    let mut stub_bytes = vec![0xEA; 512];
    stub_bytes[0x24..0x28].copy_from_slice(&0x016f_2818u32.to_le_bytes());
    fs::write(&stub, &stub_bytes).unwrap();
    fs::write(&uboot, vec![0x55; 4096]).unwrap();

    let s1_rep = pack_stage1_bin(&Stage1PackOptions {
        stub_path: &stub,
        uboot_path: &uboot,
        out_path: &s1_out,
        semver: "2.0.0",
        abi_ver: 2,
        caps: MZD1_CAPS_DEFAULT,
        max_bytes: 98_304,
        epoch_s: 1_735_689_600,
    })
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
    let mut ko_bytes = make_arm32_et_rel_elf(512);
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
    fs::write(fw_dir.join("ti-connectivity/wl128x-fw-5-sr.bin"), b"SRFW").unwrap();
    fs::write(fw_dir.join("vpu_fw_imx6q.bin"), b"VPUFW").unwrap();
    fs::write(fw_dir.join("regulatory.db"), b"REGDB").unwrap();
    fs::create_dir_all(fw_dir.join("rtw88")).unwrap();
    fs::write(fw_dir.join("rtw88/rtw8821a_fw.bin"), b"DONGLE").unwrap();
    std::os::unix::fs::symlink("rtw8821a_fw.bin", fw_dir.join("rtw88/alias.bin")).unwrap();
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
    let slot_entries =
        decode_initramfs_stream(&fs::read(&slot_lz4).unwrap(), 1 << 20, false).unwrap();
    assert!(
        slot_entries
            .iter()
            .any(|e| e.name == "lib/firmware/regulatory.db")
            && !slot_entries.iter().any(|e| e.name.contains("rtw88")),
        "slot-initramfs must keep early-probe firmware and leave out USB Wi-Fi dongle firmware"
    );

    let zimage = root.join("zImage");
    let dtb = root.join("imx6q-mazda-cmu-fastboot.dtb");
    let base_ir = root.join("initramfs-hw11-fastboot.cpio.zst");
    let mut zimage_bytes = vec![0xAA; 2048];
    zimage_bytes[0x24..0x28].copy_from_slice(&0x016f_2818u32.to_le_bytes());
    fs::write(&zimage, &zimage_bytes).unwrap();
    fs::write(&dtb, make_minimal_fdt(b"")).unwrap();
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

    let bootstrap_bin = root.join("mzd-bootstrap");
    fs::write(&bootstrap_bin, make_static_arm32_elf(768)).unwrap();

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
        bootstrap_bin: Some(bootstrap_bin),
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
    fs::write(
        layer_src.join("usr/bin/cprxd"),
        make_cprxd_arm32_elf(true, true),
    )
    .unwrap();
    let layer_tar = tmp.path().join("cprxd-0.4.9.tar.zst");
    pack_layer_tarball(&layer_src, "cprxd", Some("0.4.9"), &layer_tar).unwrap();

    let guest_dir = tmp.path().join("guest");
    let guest_rootfs = guest_dir.join("rootfs");
    fs::create_dir_all(guest_rootfs.join("etc/mzd/services.d")).unwrap();
    fs::write(
        guest_rootfs.join("etc/mzd/services.d/cprxd.toml"),
        "[service]\nname = \"cprxd\"\nexec = \"/usr/bin/cprxd\"\n\n[env]\nCPRX_HOMEKIT = \"/var/lib/greenlight/carplay/homekit.bin\"\nCPRX_NAME = \"{bt_alias}\"\n",
    )
    .unwrap();
    let guest_bin = guest_dir.join("demo-app");
    fs::write(&guest_bin, make_static_arm32_elf(512)).unwrap();
    let guest_toml = guest_dir.join("mzd-guest.toml");
    fs::write(
        &guest_toml,
        "schema = 1\nid = \"demo-app\"\nname = \"Demo\"\nentrypoint = \"/usr/bin/demo-app\"\nrootfs = \"rootfs\"\n\n[[layers]]\nid = \"cprxd\"\n",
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

    let mzd_out = tmp.path().join("demo.mzd");
    pack_guest_with_extras(
        &PackOptions {
            guest_dir: guest_dir.clone(),
            guest_manifest_path: guest_toml.clone(),
            lock_path: lock_path.clone(),
            binary_override: Some(guest_bin.clone()),
            base_bundle_override: Some(base_bundle.clone()),
            layer_overrides: BTreeMap::from([("cprxd".to_string(), layer_tar.clone())]),
            out_bundle: mzd_out.clone(),
            stage1_bin: None,
            stage2_overlay: None,
            slot_initramfs: None,
            allow_host_binary: false,
            allow_bench_cmdline: false,
            allow_live_only_no_rootfs: false,
        },
        &PackExtras {
            version_override: Some("v2.0.0-test".to_string()),
            fast: true,
            override_layer1_bins: BTreeMap::new(),
            override_init_dir: None,
            override_kernel: None,
            override_dtb: None,
        },
    )
    .unwrap();

    assert!(mzd_out.is_file() && fs::metadata(&mzd_out).unwrap().len() > 0);

    // Strict consumer verification MUST pass on clean `.mzd` bundle
    verify_mzd_bundle_file_strict(&mzd_out, false, true).unwrap();

    // Pre-compressed payloads inside `.mzd` must use Stored (no double-compression)
    let zip_f = fs::File::open(&mzd_out).unwrap();
    let mut za = zip::ZipArchive::new(zip_f).unwrap();
    for i in 0..za.len() {
        let entry = za.by_index(i).unwrap();
        if entry.name() == "os/zImage"
            || entry.name().ends_with(".zst")
            || entry.name().ends_with(".gz")
        {
            assert_eq!(entry.compression(), zip::CompressionMethod::Stored);
        } else if entry.name() == "manifest.toml" || entry.name() == "README.txt" {
            assert_eq!(entry.compression(), zip::CompressionMethod::Deflated);
        }
    }

    // Packing a DTB that contains mzd.bench=1 MUST fail strict consumer verification
    let bad_dtb = tmp.path().join("bench.dtb");
    fs::write(&bad_dtb, make_minimal_fdt(b"mzd.bench=1\0")).unwrap();
    let bad_mzd = tmp.path().join("demo-bench.mzd");
    pack_guest_with_extras(
        &PackOptions {
            guest_dir,
            guest_manifest_path: guest_toml,
            lock_path,
            binary_override: Some(guest_bin),
            base_bundle_override: Some(base_bundle),
            layer_overrides: BTreeMap::from([("cprxd".to_string(), layer_tar)]),
            out_bundle: bad_mzd.clone(),
            stage1_bin: None,
            stage2_overlay: None,
            slot_initramfs: None,
            allow_host_binary: false,
            allow_bench_cmdline: false,
            allow_live_only_no_rootfs: false,
        },
        &PackExtras {
            override_dtb: Some(bad_dtb),
            ..PackExtras::default()
        },
    )
    .unwrap();
    assert!(verify_mzd_bundle_file_strict(&bad_mzd, false, true).is_err());
}

#[test]
fn cpio_exact_walker_handles_embedded_trailer_and_rejects_trailing_garbage() {
    let mut fake_busybox = b"\x7fELFbusybox-rodata-".to_vec();
    fake_busybox.extend_from_slice(b"TRAILER!!!\0");
    fake_busybox.extend_from_slice(b"070701fake-header-inside-payload");

    let mut a1 = option_a2_ffx00::cpio::build_newc_archive(&[option_a2_ffx00::cpio::CpioEntry {
        name: "bin/busybox",
        mode: option_a2_ffx00::cpio::CPIO_MODE_REG_EXEC,
        data: &fake_busybox,
    }])
    .unwrap();
    a1.extend_from_slice(&[0u8; 8]); // NUL padding between concatenated archives
    let a2 = option_a2_ffx00::cpio::build_newc_archive(&[option_a2_ffx00::cpio::CpioEntry {
        name: "lib/firmware/regulatory.db",
        mode: 0o100_644,
        data: b"REGDB-SECOND-ARCHIVE",
    }])
    .unwrap();
    a1.extend_from_slice(&a2);

    let parsed = parse_all_newc_entries(&a1).unwrap();
    let regs: Vec<_> = parsed
        .iter()
        .filter(|e| (e.mode & 0o170_000) == 0o100_000)
        .collect();
    assert_eq!(regs.len(), 2);
    assert_eq!(regs[0].name, "bin/busybox");
    assert_eq!(regs[0].data, fake_busybox);
    assert_eq!(regs[1].name, "lib/firmware/regulatory.db");
    assert_eq!(regs[1].data, b"REGDB-SECOND-ARCHIVE");

    // Non-zero trailing garbage after TRAILER!!! must fail closed
    let mut bad = a1;
    bad.extend_from_slice(b"GARBAGE!");
    assert!(parse_all_newc_entries(&bad).is_err());
}

#[test]
fn strict_consumer_rejects_lobotomized_cprxd_and_zip_symlink_dest() {
    let tmp = TempDir::new("strict-neg");
    let base_bundle = build_synthetic_two_stage_base_bundle(tmp.path());

    let layer_src = tmp.path().join("layer-bad-cprxd");
    fs::create_dir_all(layer_src.join("usr/bin")).unwrap();
    fs::write(
        layer_src.join("usr/bin/cprxd"),
        make_cprxd_arm32_elf(false, true), // missing DT_NEEDED libdbus-1.so.3!
    )
    .unwrap();
    let layer_tar = tmp.path().join("cprxd-bad.tar.zst");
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

    let mzd_out = tmp.path().join("demo.mzd");
    pack_guest_with_extras(
        &PackOptions {
            guest_dir: guest_dir.clone(),
            guest_manifest_path: guest_toml,
            lock_path,
            binary_override: Some(guest_bin),
            base_bundle_override: Some(base_bundle),
            layer_overrides: BTreeMap::from([("cprxd".to_string(), layer_tar)]),
            out_bundle: mzd_out.clone(),
            stage1_bin: None,
            stage2_overlay: None,
            slot_initramfs: None,
            allow_host_binary: false,
            allow_bench_cmdline: false,
            allow_live_only_no_rootfs: false,
        },
        &PackExtras::default(),
    )
    .unwrap();

    let err = verify_mzd_bundle_file_strict(&mzd_out, false, true).unwrap_err();
    assert!(
        err.to_string().contains("libdbus-1.so.3"),
        "expected libdbus-1.so.3 failure, got: {err}"
    );

    #[cfg(unix)]
    {
        let target_f = tmp.path().join("target.mzd");
        fs::write(&target_f, b"existing").unwrap();
        let sym_dest = tmp.path().join("link.mzd");
        std::os::unix::fs::symlink(&target_f, &sym_dest).unwrap();
        assert!(
            mzd_pack::archive::write_entries_to_zip(&[("os/zImage", b"x")], &sym_dest).is_err()
        );
    }
}

#[test]
fn base_bundle_packs_and_extracts_verified_bootstrap_bin() {
    let tmp = TempDir::new("bootstrap-extract");
    let base_bundle = build_synthetic_two_stage_base_bundle(tmp.path());
    let expected_bs = fs::read(tmp.path().join("mzd-bootstrap")).unwrap();

    // Verify manifest.json records bootstrap_bin at bootstrap/mzd-bootstrap with mode 0755.
    let raw = fs::read(&base_bundle).unwrap();
    let files = mzd_pack::archive::parse_tarball_files_bytes(&raw).unwrap();
    assert_eq!(
        files["mzd-kit-base-0.4.9/bootstrap/mzd-bootstrap"].mode,
        0o755
    );
    let manifest_text =
        std::str::from_utf8(&files["mzd-kit-base-0.4.9/manifest.json"].data).unwrap();
    let manifest: serde_json::Value = serde_json::from_str(manifest_text).unwrap();
    assert_eq!(
        manifest["components"]["bootstrap_bin"]["path"],
        BOOTSTRAP_BIN_TAR_PATH
    );

    // CLI `mzd-pack extract-bootstrap --base <tar.zst> --out <path>` extracts + chmods 0755.
    let pack_bin = env!("CARGO_BIN_EXE_mzd-pack");
    let extracted = tmp.path().join("nested/out/mzd-bootstrap");
    let out = Command::new(pack_bin)
        .args([
            "extract-bootstrap",
            "--base",
            base_bundle.to_str().unwrap(),
            "--out",
            extracted.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "extract-bootstrap failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        String::from_utf8_lossy(&out.stdout).contains("MZD_BOOTSTRAP_EXTRACT_OK:"),
        "stdout: {}",
        String::from_utf8_lossy(&out.stdout)
    );
    assert_eq!(fs::read(&extracted).unwrap(), expected_bs);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let mode = fs::metadata(&extracted).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o755);
    }

    // Atomic overwrite of an existing regular file succeeds cleanly.
    fs::write(&extracted, b"stale").unwrap();
    let rep = extract_bootstrap_from_base(&base_bundle, &extracted).unwrap();
    assert_eq!(rep.bytes, expected_bs.len());
    assert_eq!(fs::read(&extracted).unwrap(), expected_bs);

    // pack_base_bundle rejects a dynamically linked ARM32 ELF as bootstrap_bin.
    let bad_dyn_bs = tmp.path().join("bad-dyn-bootstrap");
    fs::write(&bad_dyn_bs, make_cprxd_arm32_elf(false, false)).unwrap();
    let bad_bundle_err = pack_base_bundle(&BaseBundleOptions {
        kit_version: "0.4.9".to_string(),
        profile: "sd-only".to_string(),
        zimage: tmp.path().join("zImage"),
        dtb: tmp.path().join("imx6q-mazda-cmu-fastboot.dtb"),
        initramfs: tmp.path().join("initramfs-hw11-fastboot.cpio.zst"),
        kexec_ko: None,
        stage1_bin: None,
        stage2_overlay: None,
        slot_initramfs: None,
        bootstrap_bin: Some(bad_dyn_bs),
        proprietary_firmware_included: false,
        out_bundle: tmp.path().join("should-not-exist.tar.zst"),
    })
    .unwrap_err();
    assert!(
        bad_bundle_err.to_string().contains("DT_NEEDED"),
        "expected static ELF rejection, got: {bad_bundle_err}"
    );
    assert!(!tmp.path().join("should-not-exist.tar.zst").exists());

    // Base bundle without bootstrap/mzd-bootstrap fails closed.
    let no_bs_bundle = tmp.path().join("mzd-kit-base-0.5.2.tar.zst");
    pack_base_bundle(&BaseBundleOptions {
        kit_version: "0.5.2".to_string(),
        profile: "sd-only".to_string(),
        zimage: tmp.path().join("zImage"),
        dtb: tmp.path().join("imx6q-mazda-cmu-fastboot.dtb"),
        initramfs: tmp.path().join("initramfs-hw11-fastboot.cpio.zst"),
        kexec_ko: None,
        stage1_bin: None,
        stage2_overlay: None,
        slot_initramfs: None,
        bootstrap_bin: None,
        proprietary_firmware_included: false,
        out_bundle: no_bs_bundle.clone(),
    })
    .unwrap();
    let missing_out = tmp.path().join("missing-bs");
    assert!(extract_bootstrap_from_base(&no_bs_bundle, &missing_out).is_err());
    assert!(!missing_out.exists());
}

#[test]
fn extract_bootstrap_fails_closed_on_tampered_unlisted_dynamic_or_symlink() {
    let tmp = TempDir::new("bootstrap-neg");
    let base_bundle = build_synthetic_two_stage_base_bundle(tmp.path());
    let raw = fs::read(&base_bundle).unwrap();
    let entries = mzd_pack::archive::parse_base_tarball_bytes(&raw).unwrap();

    let write_custom_base = |name: &str, map: &BTreeMap<String, Vec<u8>>| -> PathBuf {
        let inputs: Vec<(String, u32, &[u8])> = map
            .iter()
            .map(|(k, v)| (k.clone(), 0o644u32, v.as_slice()))
            .collect();
        let tar = mzd_pack::archive::build_deterministic_tar(&inputs).unwrap();
        let zst = mzd_pack::archive::compress_zstd(&tar, 3, None).unwrap();
        let p = tmp.path().join(name);
        fs::write(&p, zst).unwrap();
        p
    };

    // 1. Tampered bootstrap/mzd-bootstrap fails SHA256SUMS verification.
    let mut tampered = entries.clone();
    tampered
        .get_mut("mzd-kit-base-0.4.9/bootstrap/mzd-bootstrap")
        .unwrap()[100] ^= 0xFF;
    let tampered_tar = write_custom_base("tampered.tar.zst", &tampered);
    let tampered_out = tmp.path().join("tampered-bs");
    let err = extract_bootstrap_from_base(&tampered_tar, &tampered_out).unwrap_err();
    assert!(err.to_string().contains("SHA-256 mismatch"), "got: {err}");
    assert!(!tampered_out.exists());

    // 2. bootstrap/mzd-bootstrap present in tar but omitted from SHA256SUMS fails closed.
    let mut unlisted = entries.clone();
    let sums_str = std::str::from_utf8(&unlisted["mzd-kit-base-0.4.9/SHA256SUMS"]).unwrap();
    let filtered_sums: String = sums_str
        .lines()
        .filter(|l| !l.ends_with("  bootstrap/mzd-bootstrap"))
        .map(|l| format!("{l}\n"))
        .collect();
    unlisted.insert(
        "mzd-kit-base-0.4.9/SHA256SUMS".to_string(),
        filtered_sums.into_bytes(),
    );
    let unlisted_tar = write_custom_base("unlisted.tar.zst", &unlisted);
    let unlisted_out = tmp.path().join("unlisted-bs");
    let err = extract_bootstrap_from_base(&unlisted_tar, &unlisted_out).unwrap_err();
    assert!(err.to_string().contains("SHA256SUMS"), "got: {err}");
    assert!(!unlisted_out.exists());

    // 2b. Any unlisted non-bootstrap entry in the base tarball also fails closed (1:1 SHA256SUMS).
    let mut extra_unlisted = entries.clone();
    extra_unlisted.insert(
        "mzd-kit-base-0.4.9/extra/unlisted.bin".to_string(),
        b"rogue".to_vec(),
    );
    let extra_tar = write_custom_base("extra-unlisted.tar.zst", &extra_unlisted);
    let extra_out = tmp.path().join("extra-unlisted-bs");
    let err = extract_bootstrap_from_base(&extra_tar, &extra_out).unwrap_err();
    assert!(
        err.to_string().contains("extra/unlisted.bin") && err.to_string().contains("SHA256SUMS"),
        "got: {err}"
    );
    assert!(!extra_out.exists());

    // 3. Valid SHA256SUMS for a dynamic ELF still fails goblin verify_static_arm32_elf.
    let mut dyn_map = entries;
    let dyn_elf = make_cprxd_arm32_elf(false, false);
    let dyn_sha = mzd_boot_kexec::sha256::Sha256::hash_bytes(&dyn_elf).to_hex();
    let sums_str = std::str::from_utf8(&dyn_map["mzd-kit-base-0.4.9/SHA256SUMS"]).unwrap();
    let replaced_sums: String = sums_str
        .lines()
        .map(|l| {
            if l.ends_with("  bootstrap/mzd-bootstrap") {
                format!("{dyn_sha}  bootstrap/mzd-bootstrap\n")
            } else {
                format!("{l}\n")
            }
        })
        .collect();
    dyn_map.insert(
        "mzd-kit-base-0.4.9/bootstrap/mzd-bootstrap".to_string(),
        dyn_elf,
    );
    dyn_map.insert(
        "mzd-kit-base-0.4.9/SHA256SUMS".to_string(),
        replaced_sums.into_bytes(),
    );
    let dyn_tar = write_custom_base("dyn-bs.tar.zst", &dyn_map);
    let dyn_out = tmp.path().join("dyn-bs");
    let err = extract_bootstrap_from_base(&dyn_tar, &dyn_out).unwrap_err();
    assert!(err.to_string().contains("DT_NEEDED"), "got: {err}");
    assert!(!dyn_out.exists());

    // 4. Symlink destination refuses write and leaves symlink target untouched.
    #[cfg(unix)]
    {
        let decoy = tmp.path().join("decoy-target");
        fs::write(&decoy, b"untouched").unwrap();
        let sym = tmp.path().join("sym-bs");
        std::os::unix::fs::symlink(&decoy, &sym).unwrap();
        assert!(extract_bootstrap_from_base(&base_bundle, &sym).is_err());
        assert_eq!(fs::read(&decoy).unwrap(), b"untouched");
    }
}
