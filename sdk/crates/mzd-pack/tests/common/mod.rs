// SPDX-License-Identifier: GPL-3.0-or-later
//! Shared test fixtures for `mzd-pack` integration tests.

#![allow(dead_code)]

use mzd_boot_kexec::kexec::MzdBundleReader;
use mzd_boot_kexec::sha256::Sha256;
use mzd_pack::PackOptions;
use mzd_pack::archive::{build_deterministic_tar, compress_zstd};
use option_a2_ffx00::cpio::{CPIO_MODE_REG_RO, CpioEntry, build_newc_archive};
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

static NEXT_ID: AtomicU64 = AtomicU64::new(1);

pub struct TempDir(PathBuf);

impl TempDir {
    pub fn new(tag: &str) -> Self {
        let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
        let p =
            std::env::temp_dir().join(format!("mzd-pack-test-{tag}-{}-{id}", std::process::id()));
        let _ = fs::remove_dir_all(&p);
        fs::create_dir_all(&p).unwrap();
        Self(p)
    }

    pub fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

pub fn make_static_arm32_elf(total_len: usize) -> Vec<u8> {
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
    b[52..56].copy_from_slice(&1u32.to_le_bytes()); // PT_LOAD
    b
}

pub fn make_minimal_fdt(strings: &[u8]) -> Vec<u8> {
    let total = (56 + strings.len() + 3) & !3;
    let mut dtb = vec![0u8; total.max(64)];
    let dtb_len = dtb.len() as u32;
    dtb[0..4].copy_from_slice(&0xD00D_FEEDu32.to_be_bytes());
    dtb[4..8].copy_from_slice(&dtb_len.to_be_bytes());
    dtb[8..12].copy_from_slice(&40u32.to_be_bytes()); // off_dt_struct
    dtb[12..16].copy_from_slice(&56u32.to_be_bytes()); // off_dt_strings
    dtb[16..20].copy_from_slice(&40u32.to_be_bytes()); // off_mem_rsvmap
    dtb[20..24].copy_from_slice(&17u32.to_be_bytes()); // version = 17
    dtb[24..28].copy_from_slice(&16u32.to_be_bytes()); // last_comp_version = 16
    dtb[32..36].copy_from_slice(&(strings.len() as u32).to_be_bytes());
    dtb[36..40].copy_from_slice(&16u32.to_be_bytes()); // size_dt_struct
    dtb[40..44].copy_from_slice(&1u32.to_be_bytes()); // FDT_BEGIN_NODE ""
    dtb[48..52].copy_from_slice(&2u32.to_be_bytes()); // FDT_END_NODE
    dtb[52..56].copy_from_slice(&9u32.to_be_bytes()); // FDT_END
    dtb[56..56 + strings.len()].copy_from_slice(strings);
    dtb
}

pub fn build_tar_with_modes(entries: &[(&str, u32, &[u8])]) -> Vec<u8> {
    let owned: Vec<(String, u32, &[u8])> = entries
        .iter()
        .map(|(p, m, d)| ((*p).to_string(), *m, *d))
        .collect();
    build_deterministic_tar(&owned).unwrap()
}

pub fn build_tar(entries: &[(&str, &[u8])]) -> Vec<u8> {
    let with_modes: Vec<(&str, u32, &[u8])> =
        entries.iter().map(|(n, d)| (*n, 0o644, *d)).collect();
    build_tar_with_modes(&with_modes)
}

pub fn write_layer_tar_zst(entries: &[(&str, u32, &[u8])], out_path: &Path) {
    let tar = build_tar_with_modes(entries);
    let zst = compress_zstd(&tar, 3, None).unwrap();
    fs::write(out_path, zst).unwrap();
}

pub fn make_mock_base_tar(dir: &Path, initramfs_payload_bytes: usize) -> PathBuf {
    let mut zimage = vec![0xA5u8; 4096];
    zimage[36..40].copy_from_slice(&0x016F_2818u32.to_le_bytes());
    let dtb = make_minimal_fdt(b"");
    let base_blob = vec![0x5Au8; initramfs_payload_bytes];
    let base_cpio = build_newc_archive(&[CpioEntry {
        name: "etc/mzd/base-marker",
        mode: CPIO_MODE_REG_RO,
        data: &base_blob,
    }])
    .unwrap();

    let z_sha = Sha256::hash_bytes(&zimage).to_hex();
    let d_sha = Sha256::hash_bytes(&dtb).to_hex();
    let i_sha = Sha256::hash_bytes(&base_cpio).to_hex();
    let sums = format!(
        "{d_sha}  dtb/imx6q-mazda-cmu-fastboot.dtb\n{i_sha}  initramfs/base.cpio\n{z_sha}  zImage\n"
    );
    let tar_bytes = build_tar(&[
        ("mzd-kit-base-0.2.0/SHA256SUMS", sums.as_bytes()),
        ("mzd-kit-base-0.2.0/dtb/imx6q-mazda-cmu-fastboot.dtb", &dtb),
        ("mzd-kit-base-0.2.0/initramfs/base.cpio", &base_cpio),
        ("mzd-kit-base-0.2.0/zImage", &zimage),
    ]);
    let bundle_path = dir.join("mzd-kit-base-0.2.0.tar");
    fs::write(&bundle_path, tar_bytes).unwrap();
    bundle_path
}

pub fn read_mzd_initramfs(mzd_path: &Path) -> Vec<u8> {
    let mut reader = MzdBundleReader::open(mzd_path).unwrap();
    let ir_path = reader.manifest().initramfs.clone().unwrap();
    let ir_sha = reader.manifest().sha256.initramfs.unwrap();
    let bytes = reader
        .read_entry_bounded(
            ir_path.as_str(),
            64 * 1024 * 1024,
            &std::sync::atomic::AtomicBool::new(false),
        )
        .unwrap();
    assert_eq!(Sha256::hash_bytes(&bytes), ir_sha);
    bytes
}

pub fn default_pack_opts(
    guest_dir: PathBuf,
    guest_manifest_path: PathBuf,
    lock_path: PathBuf,
    base_tar: PathBuf,
    out_bundle: PathBuf,
) -> PackOptions {
    PackOptions {
        guest_dir,
        guest_manifest_path,
        lock_path,
        binary_override: None,
        base_bundle_override: Some(base_tar),
        layer_overrides: BTreeMap::new(),
        out_bundle,
        stage1_bin: None,
        stage2_overlay: None,
        slot_initramfs: None,
        allow_host_binary: false,
        allow_bench_cmdline: false,
        allow_live_only_no_rootfs: false,
    }
}
