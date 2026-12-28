// SPDX-License-Identifier: GPL-3.0-or-later
//! Two-Stage Single-Slot (`mmcblk0p3` 16 MiB kernel-RO Stage 2, `mmcblk0p4` writable OS sandbox,
//! `~80 KiB` `MZD1` Stage 1 SPL in `/dev/ffx00`, `MZB1 v2` on `mmcblk0boot1`, and Option 2A USB/SD
//! scratch Uninstall) orchestration engine.
//!
//! Covers:
//! 1. **First-time Install & Power-Cut Resume:** Streams `p1` to FAT32-safe
//!    `MZD_RECOVERY/p1-backup.tar` + SHA-256 verify (`0` car writes) -> patches 4-part MBR ->
//!    `mkfs.relfs` shrunk `p1` -> extracts `.tar` (with full in-flight SHA-256 verify) +
//!    `fsck.relfs` + post-`fsck` exact metadata commit verification -> formats `p3` + `p4` `ext4`
//!    -> archives factory backups on `p3` & populates `p4:/mzd-boot/os/{boot,rootfs,meta.toml}` ->
//!    commits `MZB1 v2` (`trial_pending = true`) -> flashes `MZD1 v2` Stage 1 via 3-step Stock-first
//!    rule -> deletes `MZD_RECOVERY/` ONLY after `Completed`.
//! 2. **Power-Cut-Safe Single-Slot Atomic Update (`~5–15 s`):** Never touches `p1` or MBR; stages
//!    into `p4:/mzd-boot/os.next/` + SHA-256 verify + sync -> atomic `rename(os -> os.prev)` +
//!    `rename(os.next -> os)` + dir `fsync` -> optionally updates Stage 1 (`0` NAND writes when
//!    SHA-256 matches!) -> commits `MZB1 v2` (`trial_pending = true`, `default_os = custom`,
//!    `next_action = InstallComplete`) -> cleans `os.prev` (and any retired legacy `slots/` +
//!    `boot-state.toml` on `v1 -> v2` in-place upgrade).
//! 3. **Strict Option 2A Uninstall & Power-Cut Resume:**
//!    (1) Stream `p1` -> `MZD_RECOVERY/p1-backup.tar` + SHA-256 verify (`0` car writes),
//!    (2) Restore factory `/dev/ffx00` Sector 0 FIRST,
//!    (3) Clear `/dev/ffx00` tail `8,192..44,680` to `0xFE`,
//!    (4) Restore exact `512 B` factory MBR & verify,
//!    (5) `mkfs.relfs` full `p1` + extract `.tar` (in-flight SHA-256) + `fsck.relfs` +
//!    post-`fsck` exact metadata commit verification,
//!    (6) Scrub `mmcblk0boot1` to factory fill (`PARTITION_ACCESS=0`),
//!    (7) Remove `MZD_RECOVERY/` ONLY after every step passes!

mod install;
mod payloads;
mod progress;
mod staging;
mod uninstall;
mod update;

#[cfg(test)]
mod tests;

pub use install::execute_path_a_install_or_resume;
pub use payloads::{
    p3_stage2_overlay_matches_sha256, recover_interrupted_os_swap, sanitize_two_stage_slot_cmdline,
};
pub use progress::{
    EtaSmoother, OverallEtaTracker, PathAProgressPhase, ProgressEmitKind, ProgressEmitThrottle,
    format_dynamic_eta,
};
pub use staging::stage_two_stage_p3_factory_files;
pub use uninstall::execute_path_a_uninstall_or_resume;
pub use update::{
    Stage1UpdateOptions, Stage2OverlayRefresh, execute_single_slot_update,
    execute_single_slot_update_with_progress, update_stage1_bootloader,
};

use crate::scratch::ScratchMediaKind;
use crate::sha256::{Digest, Sha256};
use crate::{OptionA2Error, SECTOR_SIZE, WriteSafetyAuth};
use mzd_boot_layout::os_meta::{DefaultOs, OsMeta};
use mzd_boot_layout::recovery::{RecoveryJournal, RecoveryStage, save_recovery_journal_atomic};
use mzd_boot_layout::{DiskGeometry, ShrinkPolicy};
use std::fs;
use std::path::{Path, PathBuf};

/// Low-level hardware / loopback / offline-test operations for Path A storage transitions.
pub trait PathAOps {
    fn disk_geometry(&self) -> DiskGeometry;
    fn read_mbr(&self) -> Result<[u8; 512], OptionA2Error>;
    fn write_mbr_and_verify(&mut self, mbr: &[u8; 512]) -> Result<(), OptionA2Error>;
    fn p1_dir(&self) -> &Path;
    fn p3_dir(&self) -> &Path;
    fn format_and_mount_p1(&mut self, new_p1_sectors: u64) -> Result<(), OptionA2Error>;
    fn fsck_p1(&mut self) -> Result<(), OptionA2Error>;
    fn format_and_mount_p3(&mut self, p3_sectors: u64) -> Result<(), OptionA2Error>;
    /// Optional `mmcblk0p4` mountpoint for Two-Stage 4-partition installs (`p3` = 16 MiB Stage 2
    /// + factory backups; `p4` = ~1.97 GiB OS sandbox).
    fn p4_dir(&self) -> Option<&Path> {
        None
    }
    /// Format (`mkfs.ext4 -O ^huge_file -L MZD_OS`) and mount `mmcblk0p4` RW for Two-Stage installs.
    fn format_and_mount_p4(&mut self, _p4_sectors: u64) -> Result<(), OptionA2Error> {
        Err(OptionA2Error::InvalidInput(
            "two-stage p4 formatting is not supported by this PathAOps backend".to_string(),
        ))
    }
    /// Mount an already-formatted `mmcblk0p4` RW when resuming a Two-Stage install after `InstallP3Populated`.
    fn mount_existing_p4_rw(&mut self) -> Result<(), OptionA2Error> {
        Ok(())
    }
    fn ffx00_path(&self) -> &Path;
    fn boot1_path(&self) -> Option<&Path>;
    fn write_auth(&self) -> WriteSafetyAuth;
    /// Synchronously flush removable scratch media (kernel VFS/FAT32 tables, renamed directory
    /// entries, and block-device write cache) to physical flash before mutating eMMC MBR or
    /// `/dev/ffx00`. Mandatory on Stock Linux `3.0.35` `vfat` where `fsync(dir_fd)` alone does
    /// not flush FAT32 directory renames or USB SCSI write caches within the 30 s dirty window.
    fn sync_scratch_media(&mut self) -> Result<(), String>;
    fn on_progress(
        &mut self,
        _phase: PathAProgressPhase,
        _pct: u8,
        _eta: Option<&str>,
        _multi_minute_p1_copy: bool,
    ) {
    }
}

/// Verified `#37 + #38` Two-Stage 4-partition install payload (`p3` 16 MiB Stage 2 + factory
/// backups, `p4` ~1.97 GiB writable OS sandbox, `MZB1` on `boot1`, and `~77 KiB` `MZD1` Stage 1
/// SPL in `/dev/ffx00`).
#[derive(Debug, Clone)]
pub struct TwoStagePayloadSpec {
    pub stage1_bin_path: PathBuf,
    pub expected_stage1_sha256: Option<Digest>,
    pub stage2_overlay_path: PathBuf,
    pub expected_stage2_overlay_sha256: Option<Digest>,
    pub slot_kernel_path: PathBuf,
    pub slot_dtb_path: PathBuf,
    pub slot_initramfs_path: Option<PathBuf>,
    pub slot_cmdline: Option<String>,
    pub expected_stock_sha256: Option<Digest>,
}

/// Summary report returned by [`update_stage1_bootloader`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Stage1UpdateReport {
    pub skipped_identical: bool,
    pub stage0_reverted_stock: bool,
    pub stage1_version: String,
    pub stage1_sha256: String,
    pub stage2_overlay_updated: bool,
}

/// Options for power-cut-safe single-slot OS update (`p4:/mzd-boot/os.next -> os` + `MZB1 v2`
/// trial commit + optional Stage 1 `MZD1 v2` & `p3` Stage 2 overlay refresh + `v1 -> v2` upgrade).
#[derive(Debug, Clone)]
pub struct SingleSlotUpdateOptions {
    pub p4_dir: PathBuf,
    pub p3_dir: PathBuf,
    pub ffx00_path: PathBuf,
    pub boot1_path: PathBuf,
    pub auth: WriteSafetyAuth,
    pub os_spec: OsInstallSpec,
    pub slot_kernel_path: PathBuf,
    pub slot_dtb_path: PathBuf,
    pub slot_initramfs_path: Option<PathBuf>,
    pub slot_cmdline: Option<String>,
    pub stage1_bin_path: Option<PathBuf>,
    pub expected_stage1_sha256: Option<Digest>,
    pub stage2_overlay_path: Option<PathBuf>,
    pub expected_stage2_overlay_sha256: Option<Digest>,
    pub expected_stock_sha256: Option<Digest>,
    /// When `true` and `stage2_overlay_path` differs from `p3:/mzd-boot/factory/stage2-overlay.*`,
    /// writes the refreshed overlay into `p3_dir` (caller must mount `p3_dir` RW only when updating).
    pub allow_p3_overlay_refresh: bool,
}

/// Source of the OS rootfs payload staged into `mmcblk0p4:/mzd-boot/os/rootfs`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RootfsSource {
    /// Directory tree (e.g. host staging directory or ext4 USB partition).
    Directory(PathBuf),
    /// Single plain POSIX USTAR `.tar` archive (100% FAT32-safe: preserves POSIX permissions,
    /// executable bits, and internal symlinks directly on a plain FAT32 USB stick!).
    TarFile {
        path: PathBuf,
        expected_sha256: Option<Digest>,
    },
}

/// OS payload to install into `mmcblk0p4:/mzd-boot/os/`.
#[derive(Debug, Clone)]
pub struct OsInstallSpec {
    pub os_id: Option<String>,
    pub os_name: String,
    pub os_version: Option<String>,
    /// Directory tree OR FAT32-safe POSIX USTAR `.tar` archive staged into `mzd-boot/os/rootfs`.
    pub rootfs_source: RootfsSource,
    pub cmdline: Option<String>,
}

/// Report summarizing Stage 1 `/dev/ffx00` flash results during install/update.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MzdBootFlashReport {
    pub skipped_identical: bool,
    pub step1_reverted_to_stock_first: bool,
    pub mzd_boot_sha256: String,
}

/// Summary report from first-time Two-Stage Path A install (or resumed install).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PathAInstallReport {
    pub resumed_from: Option<RecoveryStage>,
    pub p1_tree_sha256: Digest,
    pub p1_file_count: u64,
    pub p1_total_bytes: u64,
    pub p1_shrunk_sectors: u64,
    pub p3_start_sector: u64,
    pub p3_sectors: u64,
    pub mzd_boot_flash: MzdBootFlashReport,
    pub recovery_cleaned: bool,
}

/// Options controlling first-time Two-Stage 4-partition install (or power-cut resume).
#[derive(Debug, Clone)]
pub struct PathAInstallOptions {
    pub scratch_dir: PathBuf,
    pub scratch_kind: ScratchMediaKind,
    pub min_scratch_free_bytes: u64,
    pub policy: ShrinkPolicy,
    pub os_spec: OsInstallSpec,
    /// Mandatory `#37 + #38` Two-Stage 4-partition bootloader & OS payloads (`p3` 16 MiB
    /// kernel-RO Stage 2 + factory backups, `p4` ~1.97 GiB OS sandbox, `MZB1 v2` on `boot1`, and
    /// `MZD1 v2` Stage 1 SPL in `/dev/ffx00`).
    pub two_stage: TwoStagePayloadSpec,
    /// Optional fault-injection hook for offline power-cut tests: stops cleanly right AFTER
    /// committing the specified journal stage (leaving `MZD_RECOVERY/` intact for resume proof!).
    pub stop_after_stage_for_test: Option<RecoveryStage>,
}

/// Outcome of [`recover_interrupted_os_swap`] inspecting `p4:/mzd-boot/{os,os.next,os.prev}`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OsSwapRecovery {
    /// No leftover `os.next` / `os.prev` directories were present.
    NoOp,
    /// `os/` was already complete; removed leftover `os.next` / `os.prev` staging directories.
    CleanedStaleTemp,
    /// Power cut occurred between `rename(os -> os.prev)` and `rename(os.next -> os)`:
    /// completed forward swap `os.next -> os` and cleaned `os.prev`.
    CompletedForwardSwap,
    /// `os/` was missing and `os.next/` was incomplete; restored previous OS `os.prev -> os`.
    RolledBackToPrev,
}

/// Summary report from a power-cut-safe single-slot OS update on `mmcblk0p4:/mzd-boot/os/`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SingleSlotUpdateReport {
    pub os_meta: OsMeta,
    pub rootfs_sha256: String,
    pub mzd_boot_flash: Option<MzdBootFlashReport>,
    pub default_os: DefaultOs,
    pub upgraded_from_v1: bool,
    pub cleaned_legacy_slots: bool,
}

/// Summary report from Option 2A full Uninstall (or resumed Uninstall).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PathAUninstallReport {
    pub resumed_from: Option<RecoveryStage>,
    pub restored_p1_tree_sha256: Digest,
    pub restored_p1_files: u64,
    pub restored_p1_bytes: u64,
    pub restored_mbr_sha256: Digest,
    pub restored_sector0_sha256: Digest,
    pub boot1_scrubbed: bool,
    pub recovery_cleaned: bool,
}

/// Options controlling Option 2A Uninstall (or power-cut resume).
#[derive(Debug, Clone)]
pub struct PathAUninstallOptions {
    pub scratch_dir: PathBuf,
    pub scratch_kind: ScratchMediaKind,
    pub min_scratch_free_bytes: u64,
    pub os_name: String,
    pub expected_stock_sha256: Option<Digest>,
    pub stock_toob_fallback: Option<PathBuf>,
    pub stop_after_stage_for_test: Option<RecoveryStage>,
}

/// Execute `ops.sync_scratch_media()` and map failures loudly into [`OptionA2Error::Io`].
pub(super) fn sync_scratch_media_checked<O: PathAOps>(
    ops: &mut O,
    ctx: &str,
) -> Result<(), OptionA2Error> {
    ops.sync_scratch_media()
        .map_err(|e| OptionA2Error::Io(format!("sync scratch media ({ctx}): {e}")))
}

/// Atomically write `MZD_RECOVERY/journal.toml` AND synchronously flush scratch media (VFS +
/// FAT32 metadata + USB/SD block device cache) so a hard power cut milliseconds later can never
/// roll the journal backward past an already-committed eMMC MBR or `/dev/ffx00` transition.
pub(super) fn save_journal_durable<O: PathAOps>(
    ops: &mut O,
    journal_path: &Path,
    journal: &RecoveryJournal,
) -> Result<(), OptionA2Error> {
    save_recovery_journal_atomic(journal_path, journal)
        .map_err(|e| OptionA2Error::Io(e.to_string()))?;
    sync_scratch_media_checked(ops, journal.stage.as_str())
}

pub(super) fn read_prefix_512(path: &Path) -> Result<[u8; SECTOR_SIZE], OptionA2Error> {
    use std::io::Read;
    let mut f = fs::File::open(path)
        .map_err(|e| OptionA2Error::Io(format!("open {}: {e}", path.display())))?;
    let mut buf = [0u8; SECTOR_SIZE];
    f.read_exact(&mut buf)
        .map_err(|e| OptionA2Error::Io(format!("read 512 B from {}: {e}", path.display())))?;
    Ok(buf)
}

pub(super) fn read_verified_512_backup(
    path: &Path,
    expected_sha: Option<&str>,
    label: &str,
) -> Result<[u8; SECTOR_SIZE], OptionA2Error> {
    let bytes = read_prefix_512(path)?;
    if let Some(exp_hex) = expected_sha {
        let exp = Digest::from_hex(exp_hex).map_err(OptionA2Error::InvalidInput)?;
        let actual = Sha256::hash_bytes(&bytes);
        if actual != exp {
            return Err(OptionA2Error::IntegrityMismatch(format!(
                "{label} SHA-256 mismatch (expected {exp}, got {actual})"
            )));
        }
    }
    Ok(bytes)
}

pub(super) fn lerp_pct(start: u8, end: u8, done: u64, total: u64) -> u8 {
    if end <= start {
        return start;
    }
    let frac = if total == 0 {
        1.0
    } else {
        (done as f64 / total as f64).clamp(0.0, 1.0)
    };
    let span = f64::from(end - start);
    (f64::from(start) + frac * span).round() as u8
}
