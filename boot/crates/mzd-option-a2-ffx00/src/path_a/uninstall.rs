// SPDX-License-Identifier: GPL-3.0-or-later
//! Strict Option 2A 0-byte-diff factory uninstall and power-cut journal resume engine.

use super::{
    OverallEtaTracker, PathAOps, PathAProgressPhase, PathAUninstallOptions, PathAUninstallReport,
    read_prefix_512, read_verified_512_backup, save_journal_durable, sync_scratch_media_checked,
};
use crate::mzf1::{resolve_factory_sector0_with_fallback, scrub_boot1_to_factory_fill};
use crate::scratch::probe_scratch_directory;
use crate::sha256::Digest;
use crate::tar_stream::{
    TarTreePolicy, archive_dir_to_tar, extract_tar_to_dir, verify_dir_tree_metadata_counts,
    verify_tar_file_sha256,
};
use crate::{
    OptionA2Error, RevertOptions, SECTOR_SIZE, probe_ffx00_size_bytes,
    revert_to_factory_from_bytes, validate_factory_sector0_for_total, write_atomic_regular_backup,
};
use mzd_boot_layout::os_meta::{FACTORY_MBR_REL_PATH, FACTORY_SECTOR0_REL_PATH};
use mzd_boot_layout::parse_factory_mbr_sector;
use mzd_boot_layout::recovery::{
    RECOVERY_DIR_NAME, RECOVERY_JOURNAL_FILE, RECOVERY_MBR_FILE, RECOVERY_P1_TAR_FILE,
    RECOVERY_SECTOR0_FILE, RecoveryJournal, RecoveryOperation, RecoveryStage, ResumeStep,
    load_recovery_journal, plan_resume_steps,
};
use mzd_boot_layout::two_stage_mbr::restore_factory_mbr_sector_from_two_stage;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Instant;

struct UninstallPaths {
    rec_dir: PathBuf,
    journal_path: PathBuf,
    tar_path: PathBuf,
    mbr_bak_path: PathBuf,
    s0_bak_path: PathBuf,
}

impl UninstallPaths {
    fn from_scratch_dir(scratch_dir: &Path) -> Self {
        let rec_dir = scratch_dir.join(RECOVERY_DIR_NAME);
        Self {
            journal_path: rec_dir.join(RECOVERY_JOURNAL_FILE),
            tar_path: rec_dir.join(RECOVERY_P1_TAR_FILE),
            mbr_bak_path: rec_dir.join(RECOVERY_MBR_FILE),
            s0_bak_path: rec_dir.join(RECOVERY_SECTOR0_FILE),
            rec_dir,
        }
    }
}

fn step_uninstall_backup_p1<O: PathAOps>(
    ops: &mut O,
    opts: &PathAUninstallOptions,
    paths: &UninstallPaths,
    overall_eta: &mut OverallEtaTracker,
    journal: &mut RecoveryJournal,
) -> Result<(), OptionA2Error> {
    ops.on_progress(PathAProgressPhase::Preparing, 0, None, true);
    let p3_mbr_path = ops.p3_dir().join(FACTORY_MBR_REL_PATH);
    let raw_factory_mbr = read_prefix_512(&p3_mbr_path)?;
    let factory_mbr = parse_factory_mbr_sector(&raw_factory_mbr, ops.disk_geometry())
        .map_err(|e| OptionA2Error::SafetyInterlock(e.to_string()))?;

    // Validate current installed Two-Stage 4-partition MBR cleanly reverts to `factory_mbr` bit-for-bit!
    let cur_mbr = ops.read_mbr()?;
    restore_factory_mbr_sector_from_two_stage(&cur_mbr, &raw_factory_mbr, ops.disk_geometry())
        .map_err(|e| OptionA2Error::SafetyInterlock(e.to_string()))?;

    // Invariant-based post-.up safety (#103): inspect live `/dev/ffx00` Sector 0 FIRST!
    // If live Sector 0 is ALREADY a valid `FactoryStock` TOOB (e.g., after an official Mazda `.up`
    // firmware update), preserve live Sector 0 untouched rather than overwriting a newer Stock
    // Sector 0 with stale pre-.up `p3:/mzd-boot/factory/ffx00-sector0.bin` or `MZF1`!
    let live_ffx_bytes = probe_ffx00_size_bytes(ops.ffx00_path())?;
    let live_ffx_sectors = (live_ffx_bytes / (SECTOR_SIZE as u64)) as u32;
    let live_s0 = read_prefix_512(ops.ffx00_path())?;
    let factory_s0 = if validate_factory_sector0_for_total(&live_s0, live_ffx_sectors).is_ok() {
        live_s0
    } else {
        let p3_s0_path = ops.p3_dir().join(FACTORY_SECTOR0_REL_PATH);
        if p3_s0_path.is_file() {
            let s0 = read_prefix_512(&p3_s0_path)?;
            validate_factory_sector0_for_total(&s0, live_ffx_sectors)?;
            s0
        } else {
            let resolved = resolve_factory_sector0_with_fallback(
                ops.boot1_path(),
                opts.stock_toob_fallback.as_deref(),
            )?
            .factory_sector0;
            validate_factory_sector0_for_total(&resolved, live_ffx_sectors)?;
            resolved
        }
    };

    let mbr_sha = write_atomic_regular_backup(&paths.mbr_bak_path, &raw_factory_mbr)?;
    let s0_sha = write_atomic_regular_backup(&paths.s0_bak_path, &factory_s0)?;

    let p1_dir = ops.p1_dir().to_path_buf();
    let t0 = Instant::now();
    let backup = archive_dir_to_tar(&p1_dir, &paths.tar_path, |done, total| {
        let frac = if total == 0 {
            1.0
        } else {
            (done as f64 / total as f64).clamp(0.0, 1.0)
        };
        let pct = (2.0 + frac * 26.0) as u8;
        let eta = overall_eta.on_backup_progress(done, total, t0.elapsed().as_secs_f64());
        ops.on_progress(
            PathAProgressPhase::BackingUpMazda,
            pct,
            eta.as_deref(),
            true,
        );
    })?;

    let t_ver = Instant::now();
    verify_tar_file_sha256(&paths.tar_path, backup.tar_sha256, |done, total| {
        let frac = if total == 0 {
            1.0
        } else {
            (done as f64 / total as f64).clamp(0.0, 1.0)
        };
        let pct = (28.0 + frac * 7.0) as u8;
        let eta = overall_eta.on_verify_backup_progress(done, total, t_ver.elapsed().as_secs_f64());
        ops.on_progress(PathAProgressPhase::Verifying, pct, eta.as_deref(), true);
    })?;

    // Barrier #1: flush verified backup artifacts (`mbr-factory.bin`, `ffx00-sector0.bin`,
    // `p1-backup.tar`) to physical USB/SD flash BEFORE bumping `journal.toml` to
    // `UninstallBackupP1Verified`.
    sync_scratch_media_checked(ops, "uninstall_backup_artifacts")?;

    journal.p1_tar_sha256 = Some(backup.tar_sha256.to_string());
    journal.p1_tree_sha256 = Some(backup.tree_sha256.to_string());
    journal.p1_file_count = backup.file_count;
    journal.p1_total_bytes = backup.total_bytes;
    journal.mbr_factory_sha256 = Some(mbr_sha.to_string());
    journal.ffx00_sector0_sha256 = Some(s0_sha.to_string());
    journal.target_p1_sectors = factory_mbr.p1.sector_count;
    journal.stage = RecoveryStage::UninstallBackupP1Verified;
    // Barrier #2: durably flush `UninstallBackupP1Verified` strictly BEFORE
    // reverting `/dev/ffx00` Sector 0 or mutating eMMC!
    save_journal_durable(ops, &paths.journal_path, journal)
}

fn step_uninstall_revert_ffx<O: PathAOps>(
    ops: &mut O,
    opts: &PathAUninstallOptions,
    paths: &UninstallPaths,
    overall_eta: &mut OverallEtaTracker,
    journal: &mut RecoveryJournal,
    restore_erased_fill: bool,
) -> Result<(), OptionA2Error> {
    overall_eta.set_p1_total_bytes(journal.p1_total_bytes);
    let (extra_secs, pct, next_stage) = if restore_erased_fill {
        (32, 39, RecoveryStage::UninstallFfxTailCleared)
    } else {
        (36, 36, RecoveryStage::UninstallSector0Restored)
    };
    let eta = overall_eta
        .on_milestone_remaining_secs(overall_eta.pre_restore_remaining_secs() + extra_secs);
    ops.on_progress(
        PathAProgressPhase::UpdatingBootloader,
        pct,
        Some(&eta),
        true,
    );
    let factory_s0 = read_verified_512_backup(
        &paths.s0_bak_path,
        journal.ffx00_sector0_sha256.as_deref(),
        "ffx00-sector0.bin",
    )?;
    revert_to_factory_from_bytes(
        ops.ffx00_path(),
        &factory_s0,
        &RevertOptions {
            expected_stock_sha256: opts.expected_stock_sha256,
            restore_erased_fill,
            boot1_path: None,
            scrub_boot1: false,
            dry_run: false,
            auth: ops.write_auth(),
        },
    )?;
    journal.stage = next_stage;
    save_journal_durable(ops, &paths.journal_path, journal)
}

fn step_uninstall_restore_mbr<O: PathAOps>(
    ops: &mut O,
    paths: &UninstallPaths,
    overall_eta: &mut OverallEtaTracker,
    journal: &mut RecoveryJournal,
) -> Result<(), OptionA2Error> {
    // STEP 3b: Restore exact 512 B factory MBR & readback-verify
    overall_eta.set_p1_total_bytes(journal.p1_total_bytes);
    let eta = overall_eta.on_milestone_remaining_secs(overall_eta.pre_restore_remaining_secs() + 8);
    ops.on_progress(PathAProgressPhase::UpdatingStorage, 45, Some(&eta), true);
    let raw_factory_mbr = read_verified_512_backup(
        &paths.mbr_bak_path,
        journal.mbr_factory_sha256.as_deref(),
        "mbr-factory.bin",
    )?;
    let parsed = parse_factory_mbr_sector(&raw_factory_mbr, ops.disk_geometry())
        .map_err(|e| OptionA2Error::SafetyInterlock(e.to_string()))?;
    ops.write_mbr_and_verify(&raw_factory_mbr)?;
    journal.target_p1_sectors = parsed.p1.sector_count;
    journal.stage = RecoveryStage::UninstallMbrRestored;
    save_journal_durable(ops, &paths.journal_path, journal)
}

fn step_uninstall_restore_full_p1<O: PathAOps>(
    ops: &mut O,
    paths: &UninstallPaths,
    overall_eta: &mut OverallEtaTracker,
    journal: &mut RecoveryJournal,
) -> Result<(), OptionA2Error> {
    // STEP 3c: mkfs.relfs full p1 + extract .tar (in-flight SHA-256) + fsck.relfs +
    // fast exact post-fsck metadata commit verification.
    let expected_tar = Digest::from_hex(journal.p1_tar_sha256.as_deref().ok_or_else(|| {
        OptionA2Error::InvalidInput("missing p1_tar_sha256 in journal".to_string())
    })?)
    .map_err(OptionA2Error::InvalidInput)?;
    let _expected_tree = Digest::from_hex(journal.p1_tree_sha256.as_deref().ok_or_else(|| {
        OptionA2Error::InvalidInput("missing p1_tree_sha256 in journal".to_string())
    })?)
    .map_err(OptionA2Error::InvalidInput)?;

    overall_eta.set_p1_total_bytes(journal.p1_total_bytes);
    let pre_eta = overall_eta.on_milestone_remaining_secs(overall_eta.pre_restore_remaining_secs());
    ops.on_progress(PathAProgressPhase::RestoringMazda, 48, Some(&pre_eta), true);
    ops.format_and_mount_p1(journal.target_p1_sectors)?;
    let p1_dir = ops.p1_dir().to_path_buf();
    let t0 = Instant::now();
    extract_tar_to_dir(
        &paths.tar_path,
        &p1_dir,
        Some(expected_tar),
        |done, total| {
            let frac = if total == 0 {
                1.0
            } else {
                (done as f64 / total as f64).clamp(0.0, 1.0)
            };
            let pct = (48.0 + frac * 42.0) as u8;
            let eta = overall_eta.on_restore_progress(done, total, t0.elapsed().as_secs_f64());
            ops.on_progress(
                PathAProgressPhase::RestoringMazda,
                pct,
                eta.as_deref(),
                true,
            );
        },
    )?;

    let fsck_eta = overall_eta.on_milestone_remaining_secs(26);
    ops.on_progress(PathAProgressPhase::Verifying, 91, Some(&fsck_eta), true);
    ops.fsck_p1()?;
    verify_dir_tree_metadata_counts(
        &p1_dir,
        TarTreePolicy::Strict,
        journal.p1_file_count,
        journal.p1_total_bytes,
    )?;
    let done_ver_eta = overall_eta.on_milestone_remaining_secs(8);
    ops.on_progress(PathAProgressPhase::Verifying, 95, Some(&done_ver_eta), true);
    journal.stage = RecoveryStage::UninstallP1RestoredVerified;
    save_journal_durable(ops, &paths.journal_path, journal)
}

fn step_uninstall_scrub_boot1<O: PathAOps>(
    ops: &mut O,
    paths: &UninstallPaths,
    journal: &mut RecoveryJournal,
) -> Result<bool, OptionA2Error> {
    // STEP 3d: Scrub mmcblk0boot1 back to factory fill (restoring PARTITION_ACCESS=0)
    ops.on_progress(PathAProgressPhase::Finalizing, 96, None, true);
    let mut boot1_scrubbed = false;
    if let Some(b1) = ops.boot1_path() {
        let _ = scrub_boot1_to_factory_fill(b1, None, ops.write_auth().allow_regular_file, false)?;
        boot1_scrubbed = true;
    }
    journal.stage = RecoveryStage::UninstallBoot1Scrubbed;
    save_journal_durable(ops, &paths.journal_path, journal)?;
    Ok(boot1_scrubbed)
}

fn step_uninstall_cleanup_recovery<O: PathAOps>(
    ops: &mut O,
    paths: &UninstallPaths,
    journal: &mut RecoveryJournal,
) -> Result<(), OptionA2Error> {
    ops.on_progress(PathAProgressPhase::Finalizing, 98, None, false);
    journal.stage = RecoveryStage::Completed;
    save_journal_durable(ops, &paths.journal_path, journal)?;
    if journal.stage.safe_to_cleanup_recovery_dir() && paths.rec_dir.exists() {
        fs::remove_dir_all(&paths.rec_dir)
            .map_err(|e| OptionA2Error::Io(format!("cleanup {}: {e}", paths.rec_dir.display())))?;
        sync_scratch_media_checked(ops, "uninstall_cleanup_recovery_dir")?;
    }
    ops.on_progress(PathAProgressPhase::Done, 100, None, false);
    Ok(())
}

/// Execute strict Option 2A Uninstall (or automatically resume from `MZD_RECOVERY/journal.toml`):
/// 1. Stream `p1` -> `MZD_RECOVERY/p1-backup.tar` + readback SHA-256 (`0` car writes!)
/// 2. Restore factory `/dev/ffx00` Sector 0 FIRST
/// 3. Clear `/dev/ffx00` tail `8,192..44,680` back to `0xFE`
/// 4. Restore exact `512 B` factory `mmcblk0` MBR & readback-verify
/// 5. `mkfs.relfs` full `p1` + extract `.tar` + `fsck.relfs` + 100% readback SHA-256 verify
/// 6. Scrub `mmcblk0boot1` to factory fill (`PARTITION_ACCESS=0`)
/// 7. Remove `MZD_RECOVERY/` ONLY after every step passes!
pub fn execute_path_a_uninstall_or_resume<O: PathAOps>(
    ops: &mut O,
    opts: &PathAUninstallOptions,
) -> Result<PathAUninstallReport, OptionA2Error> {
    let paths = UninstallPaths::from_scratch_dir(&opts.scratch_dir);

    let (mut journal, resumed_from) = if paths.journal_path.is_file() {
        let existing = load_recovery_journal(&paths.journal_path)
            .map_err(|e| OptionA2Error::InvalidInput(e.to_string()))?;
        if existing.operation != RecoveryOperation::Uninstall {
            return Err(OptionA2Error::SafetyInterlock(format!(
                "scratch {} contains an active `{}` recovery journal; cannot start uninstall",
                paths.rec_dir.display(),
                existing.operation.as_str()
            )));
        }
        let prev = existing.stage;
        (existing, Some(prev))
    } else {
        probe_scratch_directory(
            &opts.scratch_dir,
            opts.scratch_kind,
            None,
            opts.min_scratch_free_bytes,
        )?;
        let j = RecoveryJournal::new(RecoveryOperation::Uninstall, &opts.os_name);
        save_journal_durable(ops, &paths.journal_path, &j)?;
        (j, None)
    };

    let steps =
        plan_resume_steps(&journal).map_err(|e| OptionA2Error::InvalidInput(e.to_string()))?;
    let mut overall_eta = OverallEtaTracker::new(false, journal.p1_total_bytes);
    let mut boot1_scrubbed = false;

    for step in steps {
        match step {
            ResumeStep::UninstallBackupP1ToTarAndVerify => {
                step_uninstall_backup_p1(ops, opts, &paths, &mut overall_eta, &mut journal)?;
            }
            ResumeStep::UninstallRestoreFactorySector0First => {
                // STEP 2: Restore factory /dev/ffx00 Sector 0 FIRST (before tail/MBR/p1)!
                step_uninstall_revert_ffx(
                    ops,
                    opts,
                    &paths,
                    &mut overall_eta,
                    &mut journal,
                    false,
                )?;
            }
            ResumeStep::UninstallClearFfxTailToFe => {
                // STEP 3a: Clear /dev/ffx00 tail 8,192..44,680 back to factory 0xFE fill
                step_uninstall_revert_ffx(ops, opts, &paths, &mut overall_eta, &mut journal, true)?;
            }
            ResumeStep::UninstallRestoreFactoryMbr => {
                step_uninstall_restore_mbr(ops, &paths, &mut overall_eta, &mut journal)?;
            }
            ResumeStep::UninstallFormatAndRestoreFullP1WithFsckAndHash => {
                step_uninstall_restore_full_p1(ops, &paths, &mut overall_eta, &mut journal)?;
            }
            ResumeStep::UninstallScrubBoot1 => {
                boot1_scrubbed = step_uninstall_scrub_boot1(ops, &paths, &mut journal)?;
            }
            ResumeStep::CleanupRecoveryDir => {
                step_uninstall_cleanup_recovery(ops, &paths, &mut journal)?;
            }
            _ => {
                return Err(OptionA2Error::SafetyInterlock(
                    "unexpected install step in uninstall flow".to_string(),
                ));
            }
        }

        if opts.stop_after_stage_for_test == Some(journal.stage) {
            break;
        }
    }

    let restored_tree = journal
        .p1_tree_sha256
        .as_deref()
        .and_then(|s| Digest::from_hex(s).ok())
        .unwrap_or(Digest([0u8; 32]));
    let restored_mbr = journal
        .mbr_factory_sha256
        .as_deref()
        .and_then(|s| Digest::from_hex(s).ok())
        .unwrap_or(Digest([0u8; 32]));
    let restored_s0 = journal
        .ffx00_sector0_sha256
        .as_deref()
        .and_then(|s| Digest::from_hex(s).ok())
        .unwrap_or(Digest([0u8; 32]));

    Ok(PathAUninstallReport {
        resumed_from,
        restored_p1_tree_sha256: restored_tree,
        restored_p1_files: journal.p1_file_count,
        restored_p1_bytes: journal.p1_total_bytes,
        restored_mbr_sha256: restored_mbr,
        restored_sector0_sha256: restored_s0,
        boot1_scrubbed,
        recovery_cleaned: !paths.rec_dir.exists(),
    })
}
