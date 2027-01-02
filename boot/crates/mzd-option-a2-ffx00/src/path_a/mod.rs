// SPDX-License-Identifier: GPL-3.0-or-later
//! Two-Stage Single-Slot (`mmcblk0p3` 16 MiB kernel-RO Stage 2, `mmcblk0p4` writable OS sandbox,
//! `~80 KiB` `MZD1` Stage 1 SPL in `/dev/ffx00`, `MZB1 v2` on `mmcblk0boot1`) orchestration
//! engine powered by `relrs` in-place Copy-on-Write RelFS shrink/grow.
//!
//! Covers:
//! 1. **First-time Install (`~1 min`, read-only USB, zero USB scratch):**
//!    Measures `mmcblk0p1` directly via `relrs::volume::Volume::open` + `inspect_report(false)` ->
//!    computes regional `74.x`-safe target size (`NA >= 920` / `4A >= 1,980` / `EU >= 2,415 MiB`) ->
//!    dry-run preflights `relrs::resize::shrink_volume` (`0` writes to any partition!) -> shrinks
//!    `mmcblk0p1` in place via CoW (`no_truncate: true`, idempotent across power cuts!) -> commits
//!    4-partition MBR (`p1 = new_blocks * 8` sectors, `p2` bit-exact immutable, `p3` 16 MiB ext4,
//!    `p4` remaining eMMC ext4) -> strictly verifies `Volume::open` exact `1:1`
//!    `backing_size_bytes == master.volume_bytes()` -> formats & populates `p3` + `p4` -> commits
//!    mirrored `MZB1 v2` + `MZF1` on `boot1` (`EXT_CSD[179] = 0` restored) -> flashes Stage 1
//!    Sector 0 last.
//! 2. **Power-Cut-Safe Single-Slot Atomic Update (`~5–15 s`):** Never touches `p1` or MBR; stages
//!    into `p4:/mzd-boot/os.next/` + SHA-256 verify + sync -> atomic `rename(os -> os.prev)` +
//!    `rename(os.next -> os)` + dir `fsync` -> optionally updates Stage 1 (`0` NAND writes when
//!    SHA-256 matches!) -> commits `MZB1 v2` (`trial_pending = true`, `default_os = custom`,
//!    `next_action = InstallComplete`) -> cleans `os.prev`.
//! 3. **Zero-USB Factory Restore (`~40 s`, zero USB required, `INV-05` power-cut safe):**
//!    Loads verified factory MBR (`p3:/mzd-boot/factory/mbr-factory.bin` or deterministic fallback
//!    reconstruction matching immutable `p2`) + verified factory `/dev/ffx00` Sector 0 (preserving
//!    live valid `FactoryStock` Sector 0 if post-`.up`) into RAM -> verifies `Volume::open(p1)`
//!    clean -> unmounts `p3`/`p4` ->
//!    (1) Atomically restores `/dev/ffx00` Sector 0 **ONLY** first (`< 5 ms`, no-op if already
//!    `FactoryStock`, so IBC immediately boots Stock Mazda Connect independent of `p3`/`p4`),
//!    (2) Restores exact factory 2-partition MBR + partition sync,
//!    (3) Grows `p1` in place via `relrs::resize::grow_volume_with_progress` and strictly verifies
//!    `Volume::open` exact `1:1` `backing_size_bytes == master.volume_bytes()`,
//!    (4) Scrubs `/dev/ffx00` tail past live `stock_protected_end_excl` and scrubs `mmcblk0boot1`
//!    to `boot1_factory_fill` (`EXT_CSD[179] = 0` restored).

mod install;
mod payloads;
mod progress;
mod staging;
mod uninstall;
mod update;

#[cfg(test)]
pub(crate) mod tests;

pub use install::execute_path_a_install;
pub use payloads::{
    p3_stage2_overlay_matches_sha256, recover_interrupted_os_swap, sanitize_two_stage_slot_cmdline,
};
pub use progress::{PathAProgressPhase, ProgressEmitKind, ProgressEmitThrottle};
pub use staging::stage_two_stage_p3_factory_files;
pub use uninstall::execute_path_a_uninstall;
pub use update::{
    Stage1UpdateOptions, Stage2OverlayRefresh, execute_single_slot_update,
    execute_single_slot_update_with_progress, update_stage1_bootloader,
};

use crate::sha256::Digest;
use crate::{OptionA2Error, SECTOR_SIZE, WriteSafetyAuth};
use mzd_boot_layout::os_meta::{DefaultOs, OsMeta};
use mzd_boot_layout::{DiskGeometry, ShrinkPolicy};
use relrs::resize::{ResizePhase, ResizeProgress};
use std::fs;
use std::path::{Path, PathBuf};

/// Low-level hardware / loopback / offline-test operations for Path A storage transitions.
pub trait PathAOps {
    fn disk_geometry(&self) -> DiskGeometry;
    fn read_mbr(&self) -> Result<[u8; 512], OptionA2Error>;
    fn write_mbr_and_verify(&mut self, mbr: &[u8; 512]) -> Result<(), OptionA2Error>;
    /// Block device path (`/dev/mmcblk0p1` on hardware) or loopback RelFS fixture image for `p1`.
    fn p1_dev_path(&self) -> &Path;
    /// Ensure `mmcblk0p1` is unmounted before direct block-device `relrs` CoW resize or MBR write.
    fn unmount_p1_if_mounted(&mut self) -> Result<(), OptionA2Error> {
        Ok(())
    }
    /// Ensure `mmcblk0p3` and `mmcblk0p4` are unmounted before factory MBR restoration.
    fn unmount_p3_and_p4(&mut self) -> Result<(), OptionA2Error> {
        Ok(())
    }
    fn p3_dir(&self) -> &Path;
    fn format_and_mount_p3(&mut self, p3_sectors: u64) -> Result<(), OptionA2Error>;
    /// Optional `mmcblk0p4` mountpoint for Two-Stage 4-partition installs (`p3` = 16 MiB Stage 2
    /// + factory backups; `p4` = remaining eMMC OS sandbox).
    fn p4_dir(&self) -> Option<&Path> {
        None
    }
    /// Format (`mkfs.ext4 -O ^huge_file -L MZD_OS`) and mount `mmcblk0p4` RW for Two-Stage installs.
    fn format_and_mount_p4(&mut self, _p4_sectors: u64) -> Result<(), OptionA2Error> {
        Err(OptionA2Error::InvalidInput(
            "two-stage p4 formatting is not supported by this PathAOps backend".to_string(),
        ))
    }
    fn ffx00_path(&self) -> &Path;
    fn boot1_path(&self) -> Option<&Path>;
    fn write_auth(&self) -> WriteSafetyAuth;
    /// Hook invoked right before the first mutating internal storage write (RelFS shrink/grow,
    /// MBR commit, `/dev/ffx00`, or `boot1`) so callers can accurately report pre-write vs
    /// mid-write failures without any USB journal.
    fn mark_car_writes_started(&mut self) {}
    fn on_progress(&mut self, _phase: PathAProgressPhase, _pct: u8, _eta: Option<&str>) {}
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
/// trial commit + optional Bootloader `MZD1 v2` & `p3` Boot Menu / Recovery refresh).
#[derive(Debug, Clone)]
pub struct SingleSlotUpdateOptions {
    pub p4_dir: PathBuf,
    pub p3_dir: PathBuf,
    pub ffx00_path: PathBuf,
    pub boot1_path: PathBuf,
    pub auth: WriteSafetyAuth,
    /// Single-file `.mzd` OS bundle archive (USB root or `p4:/mzd-boot/staged-update.mzd`).
    pub bundle_path: PathBuf,
    pub expected_stock_sha256: Option<Digest>,
    /// When `true` and the bundle's `boot/recovery.cpio.*` differs from
    /// `p3:/mzd-boot/factory/stage2-overlay.*`, writes the refreshed recovery image into `p3_dir`
    /// (caller must mount `p3_dir` RW only when updating).
    pub allow_p3_overlay_refresh: bool,
}

/// Report summarizing Bootloader `/dev/ffx00` flash results during install/update.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MzdBootFlashReport {
    pub skipped_identical: bool,
    pub step1_reverted_to_stock_first: bool,
    pub mzd_boot_sha256: String,
}

/// Summary report from first-time 4-partition install via `relrs` in-place CoW shrink.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PathAInstallReport {
    pub resumed_from_partial: bool,
    pub p1_volume_bytes: u64,
    pub p1_live_blocks: u64,
    pub p1_relocated_blocks: u32,
    pub p1_shrunk_sectors: u64,
    pub p3_start_sector: u64,
    pub p3_sectors: u64,
    pub p4_start_sector: u64,
    pub p4_sectors: u64,
    pub mzd_boot_flash: MzdBootFlashReport,
}

/// Options controlling first-time 4-partition install from a single read-only `.mzd` OS bundle.
#[derive(Debug, Clone)]
pub struct PathAInstallOptions {
    pub policy: ShrinkPolicy,
    /// Single-file `.mzd` OS bundle archive containing `os/{zImage,board.dtb,initramfs.cpio.*}`
    /// and `boot/{loader.bin,recovery.cpio.*}`.
    pub bundle_path: PathBuf,
    pub expected_stock_sha256: Option<Digest>,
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
}

/// Summary report from Zero-USB `relrs` in-place grow Restore Factory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PathAUninstallReport {
    pub resumed_from_partial: bool,
    pub p1_volume_bytes: u64,
    pub p1_live_blocks: u64,
    pub restored_mbr_sha256: Digest,
    pub restored_sector0_sha256: Digest,
    pub boot1_scrubbed: bool,
    pub preserved_live_factory_sector0: bool,
}

/// Options controlling Zero-USB `relrs` in-place grow Restore Factory.
#[derive(Debug, Clone)]
pub struct PathAUninstallOptions {
    pub expected_stock_sha256: Option<Digest>,
    pub stock_toob_fallback: Option<PathBuf>,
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

pub(super) fn map_relrs_error(ctx: &str, err: relrs::RelFsError) -> OptionA2Error {
    match err {
        relrs::RelFsError::Io(e) => OptionA2Error::Io(format!("{ctx}: {e}")),
        relrs::RelFsError::Corrupt(msg) => {
            OptionA2Error::IntegrityMismatch(format!("{ctx}: {msg}"))
        }
        relrs::RelFsError::InsufficientSpace(msg) => {
            OptionA2Error::SafetyInterlock(format!("{ctx}: {msg}"))
        }
        other => OptionA2Error::InvalidInput(format!("{ctx}: {other}")),
    }
}

pub(super) fn map_relrs_progress(start: u8, end: u8, prog: ResizeProgress) -> u8 {
    if end <= start {
        return start;
    }
    if prog.bytes_total > 0 {
        return lerp_pct(start, end, prog.bytes_done, prog.bytes_total);
    }
    let span = u64::from(end - start);
    let frac_num = match prog.phase {
        ResizePhase::Validating => 0u64,
        ResizePhase::RelocatingData => 25,
        ResizePhase::WritingMetadata => 75,
        ResizePhase::SyncingPreCommit => 90,
        ResizePhase::CommittingMaster | ResizePhase::Truncating => 95,
        ResizePhase::Complete => 100,
    };
    start
        .saturating_add(((span * frac_num) / 100) as u8)
        .min(end)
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
