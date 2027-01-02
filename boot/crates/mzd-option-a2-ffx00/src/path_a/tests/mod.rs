// SPDX-License-Identifier: GPL-3.0-or-later
//! Shared offline mock fixtures for Path A install, update, crash-recovery, and uninstall tests.

mod lifecycle;
mod progress;
mod updates;

use super::staging::{StageProgressRange, stage_os_from_mzd_with_progress};
use super::*;
use crate::sha256::{Digest, Sha256};
use crate::{
    ARM_ZIMAGE_MAGIC_LE, ARM_ZIMAGE_MAGIC_OFFSET, FDT_MAGIC_BE, FFX_ERASED_FILL_BYTE,
    FFX00_TOTAL_BYTES, STOCK_PROTECTED_SECTOR_COUNT, TOOB_ENTRIES_OFFSET, TOOB_ENTRY_SIZE,
    TOOB_MAGIC, TOOB_TYPE_CMDLINE, TOOB_TYPE_INITRD, TOOB_TYPE_KERNEL, write_atomic_regular_backup,
};
use mzd_boot_layout::FactoryMbrLayout;
use mzd_boot_layout::recovery::{
    RECOVERY_DIR_NAME, RECOVERY_JOURNAL_FILE, RECOVERY_MBR_FILE, RECOVERY_P1_TAR_FILE,
    RECOVERY_SECTOR0_FILE, RecoveryStage, load_recovery_journal,
};
use mzd_boot_layout::{MBR_SIG_OFFSET, MBR_SIGNATURE, MBR_TABLE_OFFSET};
use mzd_boot_menu::mzd_boot_kexec::kexec::{BUNDLE_README_TEXT, MzdBundleReader};
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

/// Write a standard Stored (`method = 0`) ZIP archive for offline `.mzd` unit tests.
pub(crate) fn write_stored_test_zip(out: &Path, entries: &[(&str, &[u8])]) {
    let mut zip = Vec::new();
    let mut cd = Vec::new();
    for (name, data) in entries {
        let off = zip.len() as u32;
        let crc = crc32fast::hash(data);
        let nb = name.as_bytes();
        let len = data.len() as u32;
        zip.extend_from_slice(&0x0403_4b50u32.to_le_bytes());
        zip.extend_from_slice(&20u16.to_le_bytes());
        zip.extend_from_slice(&0u16.to_le_bytes());
        zip.extend_from_slice(&0u16.to_le_bytes());
        zip.extend_from_slice(&0u16.to_le_bytes());
        zip.extend_from_slice(&0u16.to_le_bytes());
        zip.extend_from_slice(&crc.to_le_bytes());
        zip.extend_from_slice(&len.to_le_bytes());
        zip.extend_from_slice(&len.to_le_bytes());
        zip.extend_from_slice(&(nb.len() as u16).to_le_bytes());
        zip.extend_from_slice(&0u16.to_le_bytes());
        zip.extend_from_slice(nb);
        zip.extend_from_slice(data);

        cd.extend_from_slice(&0x0201_4b50u32.to_le_bytes());
        cd.extend_from_slice(&((3u16 << 8) | 20).to_le_bytes());
        cd.extend_from_slice(&20u16.to_le_bytes());
        cd.extend_from_slice(&0u16.to_le_bytes());
        cd.extend_from_slice(&0u16.to_le_bytes());
        cd.extend_from_slice(&0u16.to_le_bytes());
        cd.extend_from_slice(&0u16.to_le_bytes());
        cd.extend_from_slice(&crc.to_le_bytes());
        cd.extend_from_slice(&len.to_le_bytes());
        cd.extend_from_slice(&len.to_le_bytes());
        cd.extend_from_slice(&(nb.len() as u16).to_le_bytes());
        cd.extend_from_slice(&0u16.to_le_bytes());
        cd.extend_from_slice(&0u16.to_le_bytes());
        cd.extend_from_slice(&0u16.to_le_bytes());
        cd.extend_from_slice(&0u16.to_le_bytes());
        cd.extend_from_slice(&((0o100_644u32) << 16).to_le_bytes());
        cd.extend_from_slice(&off.to_le_bytes());
        cd.extend_from_slice(nb);
    }
    let cd_off = zip.len() as u32;
    let cd_len = cd.len() as u32;
    let n = entries.len() as u16;
    zip.extend_from_slice(&cd);
    zip.extend_from_slice(&0x0605_4b50u32.to_le_bytes());
    zip.extend_from_slice(&0u16.to_le_bytes());
    zip.extend_from_slice(&0u16.to_le_bytes());
    zip.extend_from_slice(&n.to_le_bytes());
    zip.extend_from_slice(&n.to_le_bytes());
    zip.extend_from_slice(&cd_len.to_le_bytes());
    zip.extend_from_slice(&cd_off.to_le_bytes());
    zip.extend_from_slice(&0u16.to_le_bytes());
    fs::write(out, &zip).unwrap();
}

pub(super) fn make_synthetic_factory_mbr(factory: &FactoryMbrLayout) -> [u8; 512] {
    let mut mbr = [0u8; 512];
    mbr[0..4].copy_from_slice(&[0xFA, 0x31, 0xC0, 0x8E]);
    mbr[440..444].copy_from_slice(&[0xCA, 0xFE, 0xBA, 0xBE]);
    let enc = |p: mzd_boot_layout::MbrPartition| -> [u8; 16] {
        let mut e = [0u8; 16];
        e[4] = p.partition_type;
        e[8..12].copy_from_slice(&(p.start_sector as u32).to_le_bytes());
        e[12..16].copy_from_slice(&(p.sector_count as u32).to_le_bytes());
        e
    };
    mbr[MBR_TABLE_OFFSET..MBR_TABLE_OFFSET + 16].copy_from_slice(&enc(factory.p1));
    mbr[MBR_TABLE_OFFSET + 16..MBR_TABLE_OFFSET + 32].copy_from_slice(&enc(factory.p2));
    mbr[MBR_SIG_OFFSET..512].copy_from_slice(&MBR_SIGNATURE);
    mbr
}

pub(super) fn make_synthetic_ffx00(path: &Path) -> ([u8; 512], Digest) {
    let mut f = fs::File::create(path).unwrap();
    let mut s0 = [0u8; 512];
    s0[0..4].copy_from_slice(&TOOB_MAGIC.to_le_bytes());
    s0[4..8].copy_from_slice(&3u32.to_le_bytes());
    // Stock kernel(type=0, s=1..4001), cmdline(type=2, s=4001..4002), initrd(type=1, s=4002..7784)
    let entries = [
        (TOOB_TYPE_KERNEL, 4000 * 512u32, 1u32, 4000u32),
        (TOOB_TYPE_CMDLINE, 64u32, 4001u32, 1u32),
        (TOOB_TYPE_INITRD, 3782 * 512u32, 4002u32, 3782u32),
    ];
    for (i, (k, sz, st, n)) in entries.iter().enumerate() {
        let o = TOOB_ENTRIES_OFFSET + i * 20;
        s0[o..o + 4].copy_from_slice(&k.to_le_bytes());
        s0[o + 4..o + 8].copy_from_slice(&TOOB_ENTRY_SIZE.to_le_bytes());
        s0[o + 8..o + 12].copy_from_slice(&sz.to_le_bytes());
        s0[o + 12..o + 16].copy_from_slice(&st.to_le_bytes());
        s0[o + 16..o + 20].copy_from_slice(&n.to_le_bytes());
    }
    f.write_all(&s0).unwrap();

    // Stock protected sectors 1..=7788
    let mut stock_buf = vec![0x33u8; (STOCK_PROTECTED_SECTOR_COUNT as usize) * 512];
    stock_buf[ARM_ZIMAGE_MAGIC_OFFSET..ARM_ZIMAGE_MAGIC_OFFSET + 4]
        .copy_from_slice(&ARM_ZIMAGE_MAGIC_LE);
    let cmd_off = 4000 * 512;
    stock_buf[cmd_off..cmd_off + 19].copy_from_slice(b"console=ttymxc1,115");
    stock_buf[cmd_off + 19] = 0;
    let stock_sha = Sha256::hash_bytes(&stock_buf);
    f.write_all(&stock_buf).unwrap();

    // Fill remainder to exact FFX00_TOTAL_BYTES with factory 0xFE
    let rem_bytes =
        (FFX00_TOTAL_BYTES as usize) - 512 - (STOCK_PROTECTED_SECTOR_COUNT as usize) * 512;
    let chunk = vec![FFX_ERASED_FILL_BYTE; 65536];
    let mut left = rem_bytes;
    while left > 0 {
        let n = left.min(chunk.len());
        f.write_all(&chunk[..n]).unwrap();
        left -= n;
    }
    f.sync_all().unwrap();
    assert_eq!(fs::metadata(path).unwrap().len(), FFX00_TOTAL_BYTES);
    (s0, stock_sha)
}

pub(super) fn make_synthetic_zimage_bytes(len: usize, salt: u8) -> Vec<u8> {
    let mut buf = vec![salt; len];
    buf[ARM_ZIMAGE_MAGIC_OFFSET..ARM_ZIMAGE_MAGIC_OFFSET + 4].copy_from_slice(&ARM_ZIMAGE_MAGIC_LE);
    buf[0x28..0x2c].copy_from_slice(&0u32.to_le_bytes());
    buf[0x2c..0x30].copy_from_slice(&(len as u32).to_le_bytes());
    buf
}

pub(super) fn make_synthetic_dtb_bytes() -> Vec<u8> {
    let mut dtb = vec![0u8; 4096];
    dtb[0..4].copy_from_slice(&FDT_MAGIC_BE);
    dtb[4..8].copy_from_slice(&(4096u32).to_be_bytes());
    dtb
}

pub(super) fn make_synthetic_boot_pair(tag: &str, ver_patch: u16, salt: u8) -> (Vec<u8>, Vec<u8>) {
    let s1 = mzd_boot_layout::mzd1::build_synthetic_mzd1_image(
        2,
        0,
        ver_patch,
        2,
        &vec![salt; 76 * 1024],
    );
    let mut ov = vec![0x1fu8, 0x8bu8, 0x08u8, 0x00u8];
    ov.extend_from_slice(format!("synthetic-stage2-overlay-{tag}").as_bytes());
    (s1, ov)
}

pub(super) fn make_synthetic_early_init_zst(tag: &str) -> Vec<u8> {
    let mut zst = vec![0x28u8, 0xb5u8, 0x2fu8, 0xfdu8];
    zst.extend_from_slice(format!("synthetic-zstd-slot-initramfs-{tag}").as_bytes());
    zst
}

pub(super) struct TestMzdBundleSpec<'a> {
    pub(super) id: Option<&'a str>,
    pub(super) name: &'a str,
    pub(super) version: Option<&'a str>,
    pub(super) cmdline: Option<&'a str>,
    pub(super) kernel: Vec<u8>,
    pub(super) dtb: Vec<u8>,
    pub(super) initramfs_name: &'a str,
    pub(super) initramfs: Vec<u8>,
    pub(super) initramfs_manifest_sha_override: Option<Digest>,
    pub(super) loader_bin: Option<Vec<u8>>,
    pub(super) recovery: Option<(&'a str, Vec<u8>)>,
    pub(super) early_init: Option<(&'a str, Vec<u8>)>,
}

impl<'a> TestMzdBundleSpec<'a> {
    pub(super) fn two_stage(
        id: &'a str,
        name: &'a str,
        version: &'a str,
        initramfs: Vec<u8>,
        loader_bin: Vec<u8>,
        recovery_gz: Vec<u8>,
        early_init_zst: Vec<u8>,
    ) -> Self {
        Self {
            id: Some(id),
            name,
            version: Some(version),
            cmdline: Some("console=ttymxc1,115200 quiet"),
            kernel: make_synthetic_zimage_bytes(16 * 1024, 0x11),
            dtb: make_synthetic_dtb_bytes(),
            initramfs_name: "os/initramfs.cpio",
            initramfs,
            initramfs_manifest_sha_override: None,
            loader_bin: Some(loader_bin),
            recovery: Some(("boot/recovery.cpio.gz", recovery_gz)),
            early_init: Some(("boot/early-init.cpio.zst", early_init_zst)),
        }
    }

    pub(super) fn os_only(
        id: &'a str,
        name: &'a str,
        version: &'a str,
        initramfs: Vec<u8>,
    ) -> Self {
        Self {
            id: Some(id),
            name,
            version: Some(version),
            cmdline: Some("console=ttymxc1,115200 quiet"),
            kernel: make_synthetic_zimage_bytes(16 * 1024, 0x22),
            dtb: make_synthetic_dtb_bytes(),
            initramfs_name: "os/initramfs.cpio",
            initramfs,
            initramfs_manifest_sha_override: None,
            loader_bin: None,
            recovery: None,
            early_init: None,
        }
    }
}

pub(super) fn build_test_mzd_bundle(out: &Path, spec: &TestMzdBundleSpec<'_>) -> PathBuf {
    let k_sha = Sha256::hash_bytes(&spec.kernel);
    let d_sha = Sha256::hash_bytes(&spec.dtb);
    let i_sha = spec
        .initramfs_manifest_sha_override
        .unwrap_or_else(|| Sha256::hash_bytes(&spec.initramfs));

    let mut manifest = String::from("schema = 2\n");
    if let Some(id) = spec.id {
        manifest.push_str(&format!("id = \"{id}\"\n"));
    }
    manifest.push_str(&format!("name = \"{}\"\n", spec.name));
    if let Some(ver) = spec.version {
        manifest.push_str(&format!("version = \"{ver}\"\n"));
    }
    manifest.push_str("board = \"mazda-gen1-imx6q\"\n");
    if let Some(cmd) = spec.cmdline {
        manifest.push_str(&format!("cmdline = \"{cmd}\"\n"));
    }
    manifest.push_str("[files]\n");
    manifest.push_str(&format!("\"os/zImage\" = \"{k_sha}\"\n"));
    manifest.push_str(&format!("\"os/board.dtb\" = \"{d_sha}\"\n"));
    manifest.push_str(&format!("\"{}\" = \"{i_sha}\"\n", spec.initramfs_name));

    let mut entries: Vec<(&str, &[u8])> = Vec::new();
    entries.push(("README.txt", BUNDLE_README_TEXT.as_bytes()));
    if let Some(ref loader) = spec.loader_bin {
        let s1_sha = Sha256::hash_bytes(loader);
        manifest.push_str(&format!("\"boot/loader.bin\" = \"{s1_sha}\"\n"));
    }
    if let Some((rec_name, ref rec_bytes)) = spec.recovery {
        let r_sha = Sha256::hash_bytes(rec_bytes);
        manifest.push_str(&format!("\"{rec_name}\" = \"{r_sha}\"\n"));
    }
    if let Some((ei_name, ref ei_bytes)) = spec.early_init {
        let e_sha = Sha256::hash_bytes(ei_bytes);
        manifest.push_str(&format!("\"{ei_name}\" = \"{e_sha}\"\n"));
    }
    let manifest_bytes = manifest.into_bytes();
    entries.push(("manifest.toml", &manifest_bytes));
    entries.push(("os/zImage", &spec.kernel));
    entries.push(("os/board.dtb", &spec.dtb));
    entries.push((spec.initramfs_name, &spec.initramfs));
    if let Some(ref loader) = spec.loader_bin {
        entries.push(("boot/loader.bin", loader));
    }
    if let Some((rec_name, ref rec_bytes)) = spec.recovery {
        entries.push((rec_name, rec_bytes));
    }
    if let Some((ei_name, ref ei_bytes)) = spec.early_init {
        entries.push((ei_name, ei_bytes));
    }
    write_stored_test_zip(out, &entries);
    out.to_path_buf()
}

pub(super) fn seed_staged_os_from_mzd(
    p4_dir: &Path,
    os_rel: &str,
    bundle_path: &Path,
    mzd_boot_version: Option<&str>,
) -> (OsMeta, Digest) {
    let mut reader = MzdBundleReader::open(bundle_path).unwrap();
    stage_os_from_mzd_with_progress(
        &mut reader,
        p4_dir,
        os_rel,
        mzd_boot_version,
        StageProgressRange {
            extract_start: 0,
            extract_end: 70,
            verify_end: 80,
            boot_start: 80,
            boot_end: 95,
        },
        &mut |_, _| {},
    )
    .unwrap()
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum MockOpEvent {
    SyncScratchMedia {
        stage: Option<RecoveryStage>,
        rec_dir_exists: bool,
        has_backup_artifacts: bool,
    },
    WriteMbr,
    FormatP1,
    FsckP1,
    FormatP3,
    Ffx00PathRequested {
        stage: Option<RecoveryStage>,
    },
}

pub(super) struct MockPathAOps {
    pub(super) disk: DiskGeometry,
    pub(super) scratch_dir: PathBuf,
    pub(super) mbr_file: PathBuf,
    pub(super) p1_dir: PathBuf,
    pub(super) p3_dir: PathBuf,
    pub(super) p4_dir: Option<PathBuf>,
    pub(super) ffx00: PathBuf,
    pub(super) boot1: PathBuf,
    pub(super) p1_format_calls: usize,
    pub(super) p1_fsck_calls: usize,
    pub(super) p3_format_calls: usize,
    pub(super) p4_format_calls: usize,
    pub(super) progress_events: Vec<(PathAProgressPhase, u8, bool)>,
    pub(super) events: std::cell::RefCell<Vec<MockOpEvent>>,
    pub(super) fail_sync_on_stage: Option<RecoveryStage>,
}

impl MockPathAOps {
    fn current_journal_stage(&self) -> Option<RecoveryStage> {
        let jpath = self
            .scratch_dir
            .join(RECOVERY_DIR_NAME)
            .join(RECOVERY_JOURNAL_FILE);
        if !jpath.is_file() {
            return None;
        }
        load_recovery_journal(&jpath).ok().map(|j| j.stage)
    }
}

impl PathAOps for MockPathAOps {
    fn disk_geometry(&self) -> DiskGeometry {
        self.disk
    }
    fn read_mbr(&self) -> Result<[u8; 512], OptionA2Error> {
        read_prefix_512(&self.mbr_file)
    }
    fn write_mbr_and_verify(&mut self, mbr: &[u8; 512]) -> Result<(), OptionA2Error> {
        self.events.borrow_mut().push(MockOpEvent::WriteMbr);
        write_atomic_regular_backup(&self.mbr_file, mbr)?;
        let rb = read_prefix_512(&self.mbr_file)?;
        assert_eq!(&rb, mbr);
        Ok(())
    }
    fn p1_dir(&self) -> &Path {
        &self.p1_dir
    }
    fn p3_dir(&self) -> &Path {
        &self.p3_dir
    }
    fn format_and_mount_p1(&mut self, _new_p1_sectors: u64) -> Result<(), OptionA2Error> {
        self.p1_format_calls += 1;
        self.events.borrow_mut().push(MockOpEvent::FormatP1);
        if self.p1_dir.exists() {
            fs::remove_dir_all(&self.p1_dir).unwrap();
        }
        fs::create_dir_all(&self.p1_dir).unwrap();
        Ok(())
    }
    fn fsck_p1(&mut self) -> Result<(), OptionA2Error> {
        self.p1_fsck_calls += 1;
        self.events.borrow_mut().push(MockOpEvent::FsckP1);
        Ok(())
    }
    fn format_and_mount_p3(&mut self, _p3_sectors: u64) -> Result<(), OptionA2Error> {
        self.p3_format_calls += 1;
        self.events.borrow_mut().push(MockOpEvent::FormatP3);
        if self.p3_dir.exists() {
            fs::remove_dir_all(&self.p3_dir).unwrap();
        }
        fs::create_dir_all(&self.p3_dir).unwrap();
        Ok(())
    }
    fn p4_dir(&self) -> Option<&Path> {
        self.p4_dir.as_deref()
    }
    fn format_and_mount_p4(&mut self, _p4_sectors: u64) -> Result<(), OptionA2Error> {
        self.p4_format_calls += 1;
        let p4 = self
            .p4_dir
            .as_ref()
            .ok_or_else(|| OptionA2Error::InvalidInput("mock missing p4_dir".into()))?;
        if p4.exists() {
            fs::remove_dir_all(p4).unwrap();
        }
        fs::create_dir_all(p4).unwrap();
        Ok(())
    }
    fn ffx00_path(&self) -> &Path {
        let stage = self.current_journal_stage();
        self.events
            .borrow_mut()
            .push(MockOpEvent::Ffx00PathRequested { stage });
        &self.ffx00
    }
    fn boot1_path(&self) -> Option<&Path> {
        Some(&self.boot1)
    }
    fn write_auth(&self) -> WriteSafetyAuth {
        WriteSafetyAuth {
            allow_regular_file: true,
            human_signoff_and_backup: false,
            confirmed_device_size: None,
        }
    }
    fn sync_scratch_media(&mut self) -> Result<(), String> {
        let rec_dir = self.scratch_dir.join(RECOVERY_DIR_NAME);
        let stage = self.current_journal_stage();
        let has_backup_artifacts = rec_dir.join(RECOVERY_MBR_FILE).is_file()
            && rec_dir.join(RECOVERY_SECTOR0_FILE).is_file()
            && rec_dir.join(RECOVERY_P1_TAR_FILE).is_file();
        self.events
            .borrow_mut()
            .push(MockOpEvent::SyncScratchMedia {
                stage,
                rec_dir_exists: rec_dir.exists(),
                has_backup_artifacts,
            });
        if self.fail_sync_on_stage.is_some() && self.fail_sync_on_stage == stage {
            return Err("injected EIO: USB scratch media disconnected".to_string());
        }
        Ok(())
    }
    fn on_progress(
        &mut self,
        phase: PathAProgressPhase,
        pct: u8,
        _eta: Option<&str>,
        multi_minute: bool,
    ) {
        self.progress_events.push((phase, pct, multi_minute));
    }
}

/// Build a synthetic post-`.up` `/dev/ffx00` image with a newer 4A ADR `74.00.333A`-sized
/// `FactoryStock` TOOB (`stock_entries_end_excl = 7,786`, protected `1..7,791`) plus dirty
/// non-`0xFE` orphaned Stage 1 bytes at sectors `8,192..8,260`.
pub(super) fn make_synthetic_newer_post_up_ffx00(
    path: &Path,
    cmdline: &[u8],
    fill_byte: u8,
    orphan_byte: u8,
) -> ([u8; 512], Digest, crate::Ffx00Layout) {
    let mut s0 = [0u8; 512];
    s0[0..4].copy_from_slice(&TOOB_MAGIC.to_le_bytes());
    s0[4..8].copy_from_slice(&3u32.to_le_bytes());
    for (i, (k, sz, st, n)) in [
        (TOOB_TYPE_KERNEL, 4_002 * 512u32, 1u32, 4_002u32),
        (TOOB_TYPE_CMDLINE, cmdline.len() as u32, 4_003u32, 1u32),
        (TOOB_TYPE_INITRD, 3_782 * 512u32, 4_004u32, 3_782u32),
    ]
    .iter()
    .enumerate()
    {
        let o = TOOB_ENTRIES_OFFSET + i * 20;
        s0[o..o + 4].copy_from_slice(&k.to_le_bytes());
        s0[o + 4..o + 8].copy_from_slice(&TOOB_ENTRY_SIZE.to_le_bytes());
        s0[o + 8..o + 12].copy_from_slice(&sz.to_le_bytes());
        s0[o + 12..o + 16].copy_from_slice(&st.to_le_bytes());
        s0[o + 16..o + 20].copy_from_slice(&n.to_le_bytes());
    }
    let (_, layout) = crate::Ffx00Layout::from_factory_toob(&s0, crate::FFX00_TOTAL_SECTORS)
        .expect("newer 7,791-sector FactoryStock layout");
    let mut img = vec![FFX_ERASED_FILL_BYTE; FFX00_TOTAL_BYTES as usize];
    img[0..512].copy_from_slice(&s0);
    let stock_slice = &mut img[512..(layout.stock_protected_end_excl as usize) * 512];
    stock_slice.fill(fill_byte);
    stock_slice[ARM_ZIMAGE_MAGIC_OFFSET..ARM_ZIMAGE_MAGIC_OFFSET + 4]
        .copy_from_slice(&ARM_ZIMAGE_MAGIC_LE);
    let cmd_off = 4_002 * 512;
    stock_slice[cmd_off..cmd_off + cmdline.len()].copy_from_slice(cmdline);
    let stock_sha = Sha256::hash_bytes(stock_slice);
    img[8_192 * 512..8_260 * 512].fill(orphan_byte);
    fs::write(path, &img).unwrap();
    (s0, stock_sha, layout)
}
