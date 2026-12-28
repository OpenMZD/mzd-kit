// SPDX-License-Identifier: GPL-3.0-or-later
//! Shared offline mock fixtures for Path A install, update, crash-recovery, and uninstall tests.

mod lifecycle;
mod progress;
mod updates;

use super::staging::{OsStageRequest, stage_os_into_dir};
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
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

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
    // Put valid ARM zImage magic in Stock kernel & valid gzip/text cmdline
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

pub(super) fn make_synthetic_zimage_dtb(path: &Path, salt: u8) {
    let mut buf = vec![salt; 16 * 1024];
    buf[ARM_ZIMAGE_MAGIC_OFFSET..ARM_ZIMAGE_MAGIC_OFFSET + 4].copy_from_slice(&ARM_ZIMAGE_MAGIC_LE);
    // Append minimal valid FDT blob at offset 12 KiB
    let fdt_off = 12 * 1024;
    buf[fdt_off..fdt_off + 4].copy_from_slice(&FDT_MAGIC_BE);
    let fdt_size: u32 = 4096;
    buf[fdt_off + 4..fdt_off + 8].copy_from_slice(&fdt_size.to_be_bytes());
    buf[0x28..0x2c].copy_from_slice(&0u32.to_le_bytes());
    buf[0x2c..0x30].copy_from_slice(&(fdt_off as u32).to_le_bytes());
    fs::write(path, &buf).unwrap();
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

pub(super) fn make_synthetic_two_stage_payload(
    root: &Path,
    tag: &str,
    ver_patch: u16,
    salt: u8,
    stock_sha: Digest,
) -> TwoStagePayloadSpec {
    let s1 = mzd_boot_layout::mzd1::build_synthetic_mzd1_image(
        2,
        0,
        ver_patch,
        2,
        &vec![salt; 76 * 1024],
    );
    let s1_path = root.join(format!("mzd-stage1-{tag}.bin"));
    fs::write(&s1_path, &s1).unwrap();
    let s1_sha = Sha256::hash_bytes(&s1);

    let mut ov = vec![0x1fu8, 0x8bu8, 0x08u8, 0x00u8];
    ov.extend_from_slice(format!("synthetic-stage2-overlay-{tag}").as_bytes());
    let ov_path = root.join(format!("stage2-overlay-{tag}.cpio.gz"));
    fs::write(&ov_path, &ov).unwrap();
    let ov_sha = Sha256::hash_bytes(&ov);

    let slot_k = root.join(format!("zImage-slot-{tag}"));
    make_synthetic_zimage_dtb(&slot_k, salt);
    let slot_dtb = root.join(format!("board-{tag}.dtb"));
    let mut dtb_bytes = vec![0u8; 4096];
    dtb_bytes[0..4].copy_from_slice(&FDT_MAGIC_BE);
    dtb_bytes[4..8].copy_from_slice(&(4096u32).to_be_bytes());
    fs::write(&slot_dtb, &dtb_bytes).unwrap();
    let slot_ir = root.join(format!("slot-initramfs-{tag}.cpio.zst"));
    let mut zst_ir = vec![0x28u8, 0xb5u8, 0x2fu8, 0xfdu8];
    zst_ir.extend_from_slice(format!("synthetic-zstd-slot-initramfs-{tag}").as_bytes());
    fs::write(&slot_ir, &zst_ir).unwrap();

    TwoStagePayloadSpec {
        stage1_bin_path: s1_path,
        expected_stage1_sha256: Some(s1_sha),
        stage2_overlay_path: ov_path,
        expected_stage2_overlay_sha256: Some(ov_sha),
        slot_kernel_path: slot_k,
        slot_dtb_path: slot_dtb,
        slot_initramfs_path: Some(slot_ir),
        slot_cmdline: Some("console=ttymxc1,115200 quiet".to_string()),
        expected_stock_sha256: Some(stock_sha),
    }
}

pub(super) fn seed_staged_os(
    p4_dir: &Path,
    os_rel: &str,
    spec: &OsInstallSpec,
    ts: &TwoStagePayloadSpec,
    mzd_boot_version: Option<&str>,
) -> (OsMeta, Digest) {
    stage_os_into_dir(&OsStageRequest {
        p4_dir,
        os_rel,
        spec,
        kernel_path: &ts.slot_kernel_path,
        dtb_path: &ts.slot_dtb_path,
        initramfs_path: ts.slot_initramfs_path.as_deref(),
        cmdline: ts.slot_cmdline.as_deref(),
        mzd_boot_version,
    })
    .unwrap()
}
