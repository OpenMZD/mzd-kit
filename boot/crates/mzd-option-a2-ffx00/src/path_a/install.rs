// SPDX-License-Identifier: GPL-3.0-or-later
//! First-time Two-Stage 4-partition Path A install and power-cut journal resume engine.

use super::payloads::{
    MAX_RECOVERY_OVERLAY_BYTES, UpfrontInstallPreflight, ensure_persist_dirs, open_mzd_bundle,
    read_verified_mzd_entry, run_upfront_install_preflight, sync_os_partition_durable,
};
use super::staging::{
    StageProgressRange, stage_os_from_mzd_with_progress,
    stage_two_stage_p3_factory_files_with_progress,
};
use super::{
    MzdBootFlashReport, OverallEtaTracker, PathAInstallOptions, PathAInstallReport, PathAOps,
    PathAProgressPhase, lerp_pct, read_verified_512_backup, save_journal_durable,
    sync_scratch_media_checked,
};
use crate::scratch::probe_scratch_directory;
use crate::sha256::Digest;
use crate::tar_stream::{
    TarTreePolicy, archive_dir_to_tar, extract_tar_to_dir, verify_dir_tree_metadata_counts,
    verify_tar_file_sha256,
};
use crate::{
    DEFAULT_STAGE1_CMDLINE, OptionA2Error, Stage1InstallOptions, install_stage1_toob_bytes,
    write_atomic_regular_backup,
};
use mzd_boot_layout::mzb1::{
    MZB1_DEFAULT_MAX_ATTEMPTS, MZB1_DEFAULT_OS_PART, MZB1_DEFAULT_STAGE2_PART, MZB1_STAGE1_ABI_V2,
    Mzb1ControlBlock, Mzb1NextAction,
};
use mzd_boot_layout::mzb1_io::write_mzb1_atomic_to_boot1;
use mzd_boot_layout::mzd1::MZD1_MAX_BYTES;
use mzd_boot_layout::os_meta::{DefaultOs, OS_DIR_REL_PATH, load_os_meta};
use mzd_boot_layout::parse_factory_mbr_sector;
use mzd_boot_layout::recovery::{
    RECOVERY_DIR_NAME, RECOVERY_JOURNAL_FILE, RECOVERY_MBR_FILE, RECOVERY_P1_TAR_FILE,
    RECOVERY_SECTOR0_FILE, RecoveryJournal, RecoveryOperation, RecoveryStage, ResumeStep,
    load_recovery_journal, plan_resume_steps,
};
use mzd_boot_layout::two_stage_mbr::{patch_two_stage_mbr_sector, plan_two_stage_install};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Instant;

struct RecoveryPaths {
    rec_dir: PathBuf,
    journal_path: PathBuf,
    tar_path: PathBuf,
    mbr_bak_path: PathBuf,
    s0_bak_path: PathBuf,
}

impl RecoveryPaths {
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

fn step_backup_p1_to_tar<O: PathAOps>(
    ops: &mut O,
    opts: &PathAInstallOptions,
    paths: &RecoveryPaths,
    upfront_preflight: &mut Option<UpfrontInstallPreflight>,
    overall_eta: &mut OverallEtaTracker,
    journal: &mut RecoveryJournal,
) -> Result<(), OptionA2Error> {
    ops.on_progress(PathAProgressPhase::Preparing, 0, None, true);
    let pre = match upfront_preflight.take() {
        Some(p) => p,
        None => run_upfront_install_preflight(ops, opts)?,
    };
    overall_eta.set_p1_total_bytes(pre.used_p1_bytes);
    let UpfrontInstallPreflight {
        raw_mbr,
        factory_s0,
        target_p1_sectors,
        target_p3_start,
        target_p3_sectors,
        ..
    } = pre;

    let mbr_sha = write_atomic_regular_backup(&paths.mbr_bak_path, &raw_mbr)?;
    let s0_sha = write_atomic_regular_backup(&paths.s0_bak_path, &factory_s0)?;

    // Stream p1 -> MZD_RECOVERY/p1-backup.tar with real overall % + single overall ETA
    let p1_dir = ops.p1_dir().to_path_buf();
    let t0 = Instant::now();
    let backup = archive_dir_to_tar(&p1_dir, &paths.tar_path, |done, total| {
        let frac = if total == 0 {
            1.0
        } else {
            (done as f64 / total as f64).clamp(0.0, 1.0)
        };
        let pct = (2.0 + frac * 24.0) as u8;
        let eta = overall_eta.on_backup_progress(done, total, t0.elapsed().as_secs_f64());
        ops.on_progress(
            PathAProgressPhase::BackingUpMazda,
            pct,
            eta.as_deref(),
            true,
        );
    })?;

    // Independent readback SHA-256 verification of tar BEFORE any car write!
    let t_ver = Instant::now();
    verify_tar_file_sha256(&paths.tar_path, backup.tar_sha256, |done, total| {
        let frac = if total == 0 {
            1.0
        } else {
            (done as f64 / total as f64).clamp(0.0, 1.0)
        };
        let pct = (26.0 + frac * 7.0) as u8;
        let eta = overall_eta.on_verify_backup_progress(done, total, t_ver.elapsed().as_secs_f64());
        ops.on_progress(PathAProgressPhase::Verifying, pct, eta.as_deref(), true);
    })?;

    // Barrier #1: flush verified backup artifacts (`mbr-factory.bin`, `ffx00-sector0.bin`,
    // `p1-backup.tar`) to physical USB/SD flash BEFORE bumping `journal.toml` to
    // `InstallBackupP1Verified` so a power cut can never leave a Verified journal referencing
    // unflushed FAT32 directory entries.
    sync_scratch_media_checked(ops, "install_backup_artifacts")?;

    journal.p1_tar_sha256 = Some(backup.tar_sha256.to_string());
    journal.p1_tree_sha256 = Some(backup.tree_sha256.to_string());
    journal.p1_file_count = backup.file_count;
    journal.p1_total_bytes = backup.total_bytes;
    journal.mbr_factory_sha256 = Some(mbr_sha.to_string());
    journal.ffx00_sector0_sha256 = Some(s0_sha.to_string());
    journal.target_p1_sectors = target_p1_sectors;
    journal.target_p3_start = target_p3_start;
    journal.target_p3_sectors = target_p3_sectors;
    journal.stage = RecoveryStage::InstallBackupP1Verified;
    // Barrier #2: durably flush `InstallBackupP1Verified` strictly BEFORE
    // `write_mbr_and_verify()` touches eMMC!
    save_journal_durable(ops, &paths.journal_path, journal)
}

fn step_patch_mbr_for_p3<O: PathAOps>(
    ops: &mut O,
    opts: &PathAInstallOptions,
    paths: &RecoveryPaths,
    overall_eta: &mut OverallEtaTracker,
    journal: &mut RecoveryJournal,
) -> Result<(), OptionA2Error> {
    overall_eta.set_p1_total_bytes(journal.p1_total_bytes);
    let eta = overall_eta.on_milestone_remaining_secs(overall_eta.pre_restore_remaining_secs() + 8);
    ops.on_progress(PathAProgressPhase::UpdatingStorage, 34, Some(&eta), true);
    let raw_factory_mbr = read_verified_512_backup(
        &paths.mbr_bak_path,
        journal.mbr_factory_sha256.as_deref(),
        "mbr-factory.bin",
    )?;
    let factory_mbr = parse_factory_mbr_sector(&raw_factory_mbr, ops.disk_geometry())
        .map_err(|e| OptionA2Error::SafetyInterlock(e.to_string()))?;
    let plan = plan_two_stage_install(&factory_mbr, journal.p1_total_bytes.max(4096), &opts.policy)
        .map_err(|e| OptionA2Error::SafetyInterlock(e.to_string()))?;
    let patched_mbr = patch_two_stage_mbr_sector(&raw_factory_mbr, &plan, &opts.policy)
        .map_err(|e| OptionA2Error::SafetyInterlock(e.to_string()))?;
    ops.write_mbr_and_verify(&patched_mbr)?;
    journal.target_p1_sectors = plan.installed.p1.sector_count;
    journal.target_p3_start = plan.installed.p3.start_sector;
    journal.target_p3_sectors = plan.installed.p3.sector_count;
    journal.stage = RecoveryStage::InstallMbrPatched;
    save_journal_durable(ops, &paths.journal_path, journal)
}

fn step_restore_shrunk_p1<O: PathAOps>(
    ops: &mut O,
    paths: &RecoveryPaths,
    overall_eta: &mut OverallEtaTracker,
    journal: &mut RecoveryJournal,
) -> Result<(), OptionA2Error> {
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
    ops.on_progress(PathAProgressPhase::RestoringMazda, 36, Some(&pre_eta), true);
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
            let pct = (36.0 + frac * 42.0) as u8;
            let eta = overall_eta.on_restore_progress(done, total, t0.elapsed().as_secs_f64());
            ops.on_progress(
                PathAProgressPhase::RestoringMazda,
                pct,
                eta.as_deref(),
                true,
            );
        },
    )?;

    // Pass #4: mandatory sync -> umount -> full /sbin/fsck.relfs -> remount ro,noatime,
    // followed by fast exact post-fsck metadata commit verification (< 0.2 s) proving
    // every file & exact byte length committed before MZD_RECOVERY/ can ever be cleaned.
    let fsck_eta = overall_eta.on_milestone_remaining_secs(82);
    ops.on_progress(PathAProgressPhase::Verifying, 79, Some(&fsck_eta), true);
    ops.fsck_p1()?;
    verify_dir_tree_metadata_counts(
        &p1_dir,
        TarTreePolicy::Strict,
        journal.p1_file_count,
        journal.p1_total_bytes,
    )?;
    let verified_eta = overall_eta.on_milestone_remaining_secs(64);
    ops.on_progress(PathAProgressPhase::Verifying, 83, Some(&verified_eta), true);

    journal.stage = RecoveryStage::InstallP1RestoredVerified;
    save_journal_durable(ops, &paths.journal_path, journal)
}

fn step_populate_p3_and_p4<O: PathAOps>(
    ops: &mut O,
    opts: &PathAInstallOptions,
    paths: &RecoveryPaths,
    overall_eta: &mut OverallEtaTracker,
    journal: &mut RecoveryJournal,
) -> Result<(), OptionA2Error> {
    let slot_eta = overall_eta.on_milestone_remaining_secs(64);
    ops.on_progress(PathAProgressPhase::InstallingOs, 84, Some(&slot_eta), true);
    let raw_mbr = read_verified_512_backup(
        &paths.mbr_bak_path,
        journal.mbr_factory_sha256.as_deref(),
        "mbr-factory.bin",
    )?;
    let raw_s0 = read_verified_512_backup(
        &paths.s0_bak_path,
        journal.ffx00_sector0_sha256.as_deref(),
        "ffx00-sector0.bin",
    )?;

    let factory_mbr = parse_factory_mbr_sector(&raw_mbr, ops.disk_geometry())
        .map_err(|e| OptionA2Error::SafetyInterlock(e.to_string()))?;
    let plan = plan_two_stage_install(&factory_mbr, journal.p1_total_bytes.max(4096), &opts.policy)
        .map_err(|e| OptionA2Error::SafetyInterlock(e.to_string()))?;

    ops.format_and_mount_p3(plan.installed.p3.sector_count)?;
    ops.format_and_mount_p4(plan.installed.p4.sector_count)?;
    let p3 = ops.p3_dir().to_path_buf();
    let p4 = ops
        .p4_dir()
        .ok_or_else(|| {
            OptionA2Error::InvalidInput("4-partition install missing ops.p4_dir()".to_string())
        })?
        .to_path_buf();

    let mut reader = open_mzd_bundle(&opts.bundle_path)?;
    let manifest = reader.manifest().clone();
    let (Some(s1_rel), Some(s1_sha), Some(ov_rel), Some(ov_sha)) = (
        manifest.stage1_bin.as_ref(),
        manifest.sha256.stage1_bin,
        manifest.stage2_overlay.as_ref(),
        manifest.sha256.stage2_overlay,
    ) else {
        return Err(OptionA2Error::InvalidInput(
            "OS bundle missing required Bootloader or Boot Menu / Recovery image".to_string(),
        ));
    };

    // Populate 16 MiB kernel-RO Boot Menu / Recovery + factory partition (`p3`) directly from
    // the `.mzd` bundle (zero temporary files).
    let ov_bytes = read_verified_mzd_entry(
        &mut reader,
        ov_rel.as_str(),
        ov_sha,
        MAX_RECOVERY_OVERLAY_BYTES,
        "Boot Menu / Recovery image",
    )?;
    let ffx00_path = ops.ffx00_path().to_path_buf();
    stage_two_stage_p3_factory_files_with_progress(
        &p3,
        &raw_mbr,
        &raw_s0,
        &ffx00_path,
        &ov_bytes,
        Some(ov_sha),
        |done, total| {
            let pct = lerp_pct(84, 86, done, total);
            let rem = (u64::from(96u8.saturating_sub(pct)) * 2).max(6);
            let eta = overall_eta.on_milestone_remaining_secs(rem);
            ops.on_progress(PathAProgressPhase::InstallingOs, pct, Some(&eta), true);
        },
    )?;

    // Populate ~1.97 GiB OS partition (`p4:/mzd-boot/os/{boot,rootfs,meta.toml}`) directly from
    // the open `.mzd` archive.
    ensure_persist_dirs(&p4)?;
    let stage1_bytes = read_verified_mzd_entry(
        &mut reader,
        s1_rel.as_str(),
        s1_sha,
        MZD1_MAX_BYTES as u64,
        "bootloader loader.bin",
    )?;
    let stage1_hdr = mzd_boot_layout::mzd1::parse_and_verify_mzd1(&stage1_bytes)
        .map_err(|e| OptionA2Error::IntegrityMismatch(format!("bootloader MZD1 verify: {e}")))?;
    let stage1_ver = stage1_hdr.semver_string();
    let mut emit_stage = |phase: PathAProgressPhase, pct: u8| {
        let rem = (u64::from(96u8.saturating_sub(pct)) * 2).max(6);
        let eta = overall_eta.on_milestone_remaining_secs(rem);
        ops.on_progress(phase, pct, Some(&eta), true);
    };
    let _ = stage_os_from_mzd_with_progress(
        &mut reader,
        &p4,
        OS_DIR_REL_PATH,
        Some(&stage1_ver),
        StageProgressRange {
            extract_start: 86,
            extract_end: 91,
            verify_end: 92,
            boot_start: 92,
            boot_end: 94,
        },
        &mut emit_stage,
    )?;
    drop(reader);
    sync_os_partition_durable(&p4.join("mzd-boot"));

    journal.stage = RecoveryStage::InstallP3Populated;
    save_journal_durable(ops, &paths.journal_path, journal)
}

fn step_flash_stage1_bootloader<O: PathAOps>(
    ops: &mut O,
    opts: &PathAInstallOptions,
    paths: &RecoveryPaths,
    overall_eta: &mut OverallEtaTracker,
    journal: &mut RecoveryJournal,
) -> Result<MzdBootFlashReport, OptionA2Error> {
    let flash_eta = overall_eta.on_milestone_remaining_secs(6);
    ops.on_progress(
        PathAProgressPhase::UpdatingBootloader,
        95,
        Some(&flash_eta),
        true,
    );
    let raw_s0 = read_verified_512_backup(
        &paths.s0_bak_path,
        journal.ffx00_sector0_sha256.as_deref(),
        "ffx00-sector0.bin",
    )?;

    ops.mount_existing_p4_rw()?;
    let raw_mbr = read_verified_512_backup(
        &paths.mbr_bak_path,
        journal.mbr_factory_sha256.as_deref(),
        "mbr-factory.bin",
    )?;
    let factory_mbr = parse_factory_mbr_sector(&raw_mbr, ops.disk_geometry())
        .map_err(|e| OptionA2Error::SafetyInterlock(e.to_string()))?;
    let plan = plan_two_stage_install(&factory_mbr, journal.p1_total_bytes.max(4096), &opts.policy)
        .map_err(|e| OptionA2Error::SafetyInterlock(e.to_string()))?;
    let boot1 = ops.boot1_path().ok_or_else(|| {
        OptionA2Error::SafetyInterlock("install requires /dev/mmcblk0boot1 for MZB1 v2".to_string())
    })?;
    let p4 = ops
        .p4_dir()
        .ok_or_else(|| OptionA2Error::InvalidInput("install missing ops.p4_dir()".to_string()))?
        .to_path_buf();
    // Verify p4:/mzd-boot/os/meta.toml is intact before flashing Bootloader!
    let _ = load_os_meta(&p4.join(mzd_boot_layout::os_meta::OS_META_REL_PATH))
        .map_err(|e| OptionA2Error::InvalidInput(e.to_string()))?;

    let (stage1_bytes, s1_sha) = {
        let mut reader = open_mzd_bundle(&opts.bundle_path)?;
        let manifest = reader.manifest().clone();
        let (Some(s1_rel), Some(s1_sha)) =
            (manifest.stage1_bin.as_ref(), manifest.sha256.stage1_bin)
        else {
            return Err(OptionA2Error::InvalidInput(
                "OS bundle missing required Bootloader image (boot/loader.bin)".to_string(),
            ));
        };
        let bytes = read_verified_mzd_entry(
            &mut reader,
            s1_rel.as_str(),
            s1_sha,
            MZD1_MAX_BYTES as u64,
            "bootloader loader.bin",
        )?;
        (bytes, s1_sha)
    };

    // Commit MZB1 v2 to boot1 sectors 1 & 5 STRICTLY BEFORE flipping /dev/ffx00 Sector 0.
    let init_mzb1 = Mzb1ControlBlock {
        seq: 1,
        trial_pending: true,
        default_os: DefaultOs::Custom,
        next_action: Mzb1NextAction::InstallComplete,
        boot_attempts: 0,
        max_attempts: MZB1_DEFAULT_MAX_ATTEMPTS,
        stage2_part_num: MZB1_DEFAULT_STAGE2_PART,
        os_part_num: MZB1_DEFAULT_OS_PART,
        min_stage1_abi: MZB1_STAGE1_ABI_V2,
        p3_start_lba: plan.installed.p3.start_sector,
        p3_sectors: plan.installed.p3.sector_count,
        p4_start_lba: plan.installed.p4.start_sector,
        p4_sectors: plan.installed.p4.sector_count,
        ..Mzb1ControlBlock::default()
    };
    write_mzb1_atomic_to_boot1(boot1, &init_mzb1, ops.write_auth().allow_regular_file)
        .map_err(OptionA2Error::Io)?;

    // Flash ~80 KiB MZD1 v2 Bootloader into /dev/ffx00 (2-entry TOOB + MZF1 anchor)!
    let s1_rep = install_stage1_toob_bytes(
        ops.ffx00_path(),
        &stage1_bytes,
        &raw_s0,
        &Stage1InstallOptions {
            cmdline: DEFAULT_STAGE1_CMDLINE.to_string(),
            expected_stock_sha256: opts.expected_stock_sha256,
            expected_stage1_sha256: Some(s1_sha),
            boot1_path: Some(boot1.to_path_buf()),
            require_clean_canvas: false,
            allow_upgrade_from_option_a2: true,
            dry_run: false,
            auth: ops.write_auth(),
        },
    )?;
    let flash_report = MzdBootFlashReport {
        skipped_identical: false,
        step1_reverted_to_stock_first: s1_rep.stage0_reverted_stock,
        mzd_boot_sha256: s1_rep.stage1_sha256.to_string(),
    };

    journal.stage = RecoveryStage::InstallMzdBootFlashed;
    save_journal_durable(ops, &paths.journal_path, journal)?;
    Ok(flash_report)
}

fn step_cleanup_install_recovery<O: PathAOps>(
    ops: &mut O,
    paths: &RecoveryPaths,
    journal: &mut RecoveryJournal,
) -> Result<(), OptionA2Error> {
    ops.on_progress(PathAProgressPhase::Finalizing, 98, None, false);
    journal.stage = RecoveryStage::Completed;
    save_journal_durable(ops, &paths.journal_path, journal)?;
    if journal.stage.safe_to_cleanup_recovery_dir() && paths.rec_dir.exists() {
        fs::remove_dir_all(&paths.rec_dir)
            .map_err(|e| OptionA2Error::Io(format!("cleanup {}: {e}", paths.rec_dir.display())))?;
        sync_scratch_media_checked(ops, "install_cleanup_recovery_dir")?;
    }
    ops.on_progress(PathAProgressPhase::Done, 100, None, false);
    Ok(())
}

/// Execute first-time Path A `mmcblk0p1` shrink + `mmcblk0p3` creation + OS Slot A install +
/// standalone `mzd-boot` 3-step flash, OR automatically resume from `MZD_RECOVERY/journal.toml`!
pub fn execute_path_a_install_or_resume<O: PathAOps>(
    ops: &mut O,
    opts: &PathAInstallOptions,
) -> Result<PathAInstallReport, OptionA2Error> {
    let paths = RecoveryPaths::from_scratch_dir(&opts.scratch_dir);

    let mut upfront_preflight: Option<UpfrontInstallPreflight> = None;
    let (mut journal, resumed_from) = if paths.journal_path.is_file() {
        let existing = load_recovery_journal(&paths.journal_path)
            .map_err(|e| OptionA2Error::InvalidInput(e.to_string()))?;
        if existing.operation != RecoveryOperation::Install {
            return Err(OptionA2Error::SafetyInterlock(format!(
                "scratch {} contains an active `{}` recovery journal; finish that operation first",
                paths.rec_dir.display(),
                existing.operation.as_str()
            )));
        }
        let prev = existing.stage;
        (existing, Some(prev))
    } else {
        // Fresh install: verify writable scratch AND all read-only storage guards (boot1 clean
        // canvas, MBR, RO p1 measure + shrink plan, live /dev/ffx00 TOOB) STRICTLY BEFORE creating
        // MZD_RECOVERY/journal.toml so any failure leaves zero orphan journal on the USB drive!
        probe_scratch_directory(
            &opts.scratch_dir,
            opts.scratch_kind,
            None,
            opts.min_scratch_free_bytes,
        )?;
        ops.on_progress(PathAProgressPhase::Preparing, 0, None, true);
        let pre = run_upfront_install_preflight(ops, opts)?;
        let j = RecoveryJournal::new(RecoveryOperation::Install, &pre.os_name);
        upfront_preflight = Some(pre);
        save_journal_durable(ops, &paths.journal_path, &j)?;
        (j, None)
    };

    let steps =
        plan_resume_steps(&journal).map_err(|e| OptionA2Error::InvalidInput(e.to_string()))?;
    let mut overall_eta = OverallEtaTracker::new(true, journal.p1_total_bytes);
    let mut mzd_boot_flash = MzdBootFlashReport {
        skipped_identical: true,
        step1_reverted_to_stock_first: false,
        mzd_boot_sha256: String::new(),
    };

    for step in steps {
        match step {
            ResumeStep::BackupP1ToTarAndVerify => step_backup_p1_to_tar(
                ops,
                opts,
                &paths,
                &mut upfront_preflight,
                &mut overall_eta,
                &mut journal,
            )?,
            ResumeStep::PatchMbrForP3 => {
                step_patch_mbr_for_p3(ops, opts, &paths, &mut overall_eta, &mut journal)?;
            }
            ResumeStep::FormatAndRestoreShrunkP1WithFsckAndHash => {
                step_restore_shrunk_p1(ops, &paths, &mut overall_eta, &mut journal)?;
            }
            ResumeStep::FormatAndPopulateP3SlotA => {
                step_populate_p3_and_p4(ops, opts, &paths, &mut overall_eta, &mut journal)?;
            }
            ResumeStep::FlashMzdBootThreeStep => {
                mzd_boot_flash = step_flash_stage1_bootloader(
                    ops,
                    opts,
                    &paths,
                    &mut overall_eta,
                    &mut journal,
                )?;
            }
            ResumeStep::CleanupRecoveryDir => {
                step_cleanup_install_recovery(ops, &paths, &mut journal)?;
            }
            _ => {
                return Err(OptionA2Error::SafetyInterlock(
                    "unexpected uninstall step in install flow".to_string(),
                ));
            }
        }

        if opts.stop_after_stage_for_test == Some(journal.stage) {
            let tree_sha = journal
                .p1_tree_sha256
                .as_deref()
                .and_then(|s| Digest::from_hex(s).ok())
                .unwrap_or(Digest([0u8; 32]));
            return Ok(PathAInstallReport {
                resumed_from,
                p1_tree_sha256: tree_sha,
                p1_file_count: journal.p1_file_count,
                p1_total_bytes: journal.p1_total_bytes,
                p1_shrunk_sectors: journal.target_p1_sectors,
                p3_start_sector: journal.target_p3_start,
                p3_sectors: journal.target_p3_sectors,
                mzd_boot_flash,
                recovery_cleaned: !paths.rec_dir.exists(),
            });
        }
    }

    let tree_sha = Digest::from_hex(journal.p1_tree_sha256.as_deref().unwrap_or(""))
        .map_err(OptionA2Error::InvalidInput)?;
    Ok(PathAInstallReport {
        resumed_from,
        p1_tree_sha256: tree_sha,
        p1_file_count: journal.p1_file_count,
        p1_total_bytes: journal.p1_total_bytes,
        p1_shrunk_sectors: journal.target_p1_sectors,
        p3_start_sector: journal.target_p3_start,
        p3_sectors: journal.target_p3_sectors,
        mzd_boot_flash,
        recovery_cleaned: !paths.rec_dir.exists(),
    })
}
