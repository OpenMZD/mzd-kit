// SPDX-License-Identifier: GPL-3.0-or-later
//! First-time Two-Stage 4-partition Path A install via `relrs` in-place CoW RelFS shrink.
//!
//! Zero USB scratch space, zero `mkfs.relfs` / `fsck.relfs`, zero tar backup/restore — the USB
//! installer stick stays strictly read-only throughout the entire `~1 min` install and every step
//! is power-cut idempotent.

use super::payloads::{
    MAX_RECOVERY_OVERLAY_BYTES, RelFsInstallAction, ensure_persist_dirs, inspect_relfs_volume_ro,
    open_mzd_bundle, read_verified_mzd_entry, run_upfront_install_preflight,
    sync_os_partition_durable,
};
use super::staging::{
    StageProgressRange, stage_os_from_mzd_with_progress,
    stage_two_stage_p3_factory_files_with_progress,
};
use super::{
    MzdBootFlashReport, PathAInstallOptions, PathAInstallReport, PathAOps, PathAProgressPhase,
    lerp_pct, map_relrs_error, map_relrs_progress,
};
use crate::mzf1::{refresh_mzf1_anchor_from_live_stock, write_mzb1_guarded};
use crate::{
    DEFAULT_STAGE1_CMDLINE, OptionA2Error, Stage1InstallOptions, install_stage1_toob_bytes,
};
use mzd_boot_layout::mzb1::{
    MZB1_DEFAULT_MAX_ATTEMPTS, MZB1_DEFAULT_OS_PART, MZB1_DEFAULT_STAGE2_PART, MZB1_STAGE1_ABI_V2,
    Mzb1ControlBlock, Mzb1NextAction,
};
use mzd_boot_layout::mzd1::MZD1_MAX_BYTES;
use mzd_boot_layout::os_meta::{DefaultOs, OS_DIR_REL_PATH, OS_META_REL_PATH, load_os_meta};
use mzd_boot_layout::two_stage_mbr::patch_two_stage_mbr_sector;
use relrs::resize::{ResizeOptions, grow_volume_with_progress, shrink_volume_with_progress};
use std::path::Path;

const INSTALL_ETA_SHORT: Option<&str> = Some("Less than 1 min remaining");

/// Strictly verify `Volume::open(p1_dev)` sees exact `1:1` `backing_size_bytes == master.volume_bytes()
/// == target_p1_bytes` and `!has_corrupt_backup_slot` right after MBR commit (empirically required
/// by Datalight `fsck.relfs -V:3` on HW11!).
fn verify_post_mbr_p1_exact_geometry(
    p1_dev: &Path,
    target_p1_bytes: u64,
    expected_p1_sectors: u64,
) -> Result<u64, OptionA2Error> {
    let (vol, report, _used) = inspect_relfs_volume_ro(p1_dev)?;
    let block_size = u64::from(vol.master.block_size.bytes());
    let expected_sectors_from_mast = u64::from(vol.master.total_blocks)
        .checked_mul(block_size / 512)
        .ok_or_else(|| OptionA2Error::IntegrityMismatch("RelFS sector count overflow".into()))?;
    if vol.master.volume_bytes() != target_p1_bytes
        || vol.backing_size_bytes != vol.master.volume_bytes()
        || expected_sectors_from_mast != expected_p1_sectors
    {
        return Err(OptionA2Error::IntegrityMismatch(format!(
            "post-MBR RelFS 1:1 geometry check failed: backing={} B, MAST={} B ({} blocks -> {} sectors), target={} B ({} sectors)",
            vol.backing_size_bytes,
            vol.master.volume_bytes(),
            vol.master.total_blocks,
            expected_sectors_from_mast,
            target_p1_bytes,
            expected_p1_sectors
        )));
    }
    Ok(u64::from(report.live_data_blocks).saturating_add(u64::from(report.live_metadata_blocks)))
}

/// Execute first-time Two-Stage 4-partition install via `relrs` in-place CoW shrink:
/// 1. Read-only upfront preflight (`.mzd` verify, `boot1`, MBR, `relrs` `Volume::open` +
///    `inspect_report(false)` + `shrink_volume(..., dry_run: true, no_truncate: true)`, `/dev/ffx00`).
/// 2. Power-cut-idempotent `relrs` in-place CoW shrink (`no_truncate: true`) of `/dev/mmcblk0p1`.
/// 3. Commit 4-partition MBR (`p1 = new_blocks * 8` sectors, `p2` bit-exact immutable, `p3` 16 MiB
///    ext4, `p4` remaining eMMC ext4) + kernel partition sync.
/// 4. Strict `Volume::open("/dev/mmcblk0p1")` exact `1:1` `backing_size_bytes == master.volume_bytes()` check.
/// 5. `mkfs.ext4` `p3` + `p4`, populate `p3:/mzd-boot/factory/*` and `p4:/mzd-boot/os/*` directly
///    from the read-only `.mzd` bundle.
/// 6. Commit mirrored `MZB1 v2` + `MZF1` on `boot1` (`EXT_CSD[179] = 0` restored) and flip Stage 1
///    `/dev/ffx00` Sector 0 LAST.
pub fn execute_path_a_install<O: PathAOps>(
    ops: &mut O,
    opts: &PathAInstallOptions,
) -> Result<PathAInstallReport, OptionA2Error> {
    ops.on_progress(PathAProgressPhase::Preparing, 0, None);
    let pre = run_upfront_install_preflight(ops, opts)?;
    ops.on_progress(PathAProgressPhase::Verifying, 4, INSTALL_ETA_SHORT);

    let p1_dev = ops.p1_dev_path().to_path_buf();
    let installed = pre.installed_layout;
    let target_p1_bytes = pre.target_p1_bytes;

    // First internal storage mutation starts here.
    ops.mark_car_writes_started();

    // Step 1: Idempotent power-cut-safe `relrs` in-place CoW resize on `/dev/mmcblk0p1`.
    let relocated_blocks =
        run_relfs_install_resize(ops, &p1_dev, target_p1_bytes, pre.relfs_action)?;

    // Step 2: Commit exact 4-partition MBR shrinking p1 to `new_blocks * 8` 512-byte sectors
    // (`p2` bit-exact immutable, `p3` 16 MiB, `p4` remaining eMMC) + kernel partition sync.
    ops.on_progress(PathAProgressPhase::UpdatingStorage, 46, INSTALL_ETA_SHORT);
    if let Some(ref plan) = pre.mbr_plan {
        let patched_mbr = patch_two_stage_mbr_sector(&pre.raw_factory_mbr, plan, &opts.policy)
            .map_err(|e| OptionA2Error::SafetyInterlock(e.to_string()))?;
        ops.write_mbr_and_verify(&patched_mbr)?;
    }

    // Step 3: Strict post-MBR 1:1 check (`backing_size_bytes == master.volume_bytes()`).
    ops.on_progress(PathAProgressPhase::Verifying, 49, INSTALL_ETA_SHORT);
    let p1_live_blocks =
        verify_post_mbr_p1_exact_geometry(&p1_dev, target_p1_bytes, installed.p1.sector_count)?;

    // Step 4: Format & populate `p3` (`16 MiB` ext4 factory + Stage 2) and `p4` (Guest OS).
    let (stage1_bytes, s1_sha) = stage_p3_p4_and_load_stage1(ops, opts, &pre, installed)?;

    // Step 5: Commit mirrored MZB1 v2 on `boot1` (`EXT_CSD[179] = 0` restored) strictly BEFORE
    // flipping `/dev/ffx00` Sector 0 LAST!
    ops.on_progress(
        PathAProgressPhase::UpdatingBootloader,
        92,
        INSTALL_ETA_SHORT,
    );
    let boot1 = ops
        .boot1_path()
        .ok_or_else(|| {
            OptionA2Error::SafetyInterlock(
                "install requires /dev/mmcblk0boot1 for MZB1 v2".to_string(),
            )
        })?
        .to_path_buf();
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
        p3_start_lba: installed.p3.start_sector,
        p3_sectors: installed.p3.sector_count,
        p4_start_lba: installed.p4.start_sector,
        p4_sectors: installed.p4.sector_count,
        ..Mzb1ControlBlock::default()
    };
    write_mzb1_guarded(&boot1, &init_mzb1, ops.write_auth().allow_regular_file)?;

    if pre.mzf1_needs_refresh {
        let _ = refresh_mzf1_anchor_from_live_stock(
            &boot1,
            &pre.factory_s0,
            pre.live_stock_sha,
            ops.write_auth().allow_regular_file,
            false,
        )?;
    }

    // Flash ~80 KiB MZD1 v2 Stage 1 SPL + mirrored MZF1 anchor (`EXT_CSD[179] = 0` restored),
    // flipping `/dev/ffx00` Sector 0 last!
    let s1_rep = install_stage1_toob_bytes(
        ops.ffx00_path(),
        &stage1_bytes,
        &pre.factory_s0,
        &Stage1InstallOptions {
            cmdline: DEFAULT_STAGE1_CMDLINE.to_string(),
            expected_stock_sha256: opts.expected_stock_sha256,
            expected_stage1_sha256: Some(s1_sha),
            boot1_path: Some(boot1),
            require_clean_canvas: false,
            allow_upgrade_from_option_a2: true,
            dry_run: false,
            auth: ops.write_auth(),
        },
    )?;

    ops.on_progress(PathAProgressPhase::Finalizing, 98, None);
    ops.on_progress(PathAProgressPhase::Done, 100, None);

    Ok(PathAInstallReport {
        resumed_from_partial: pre.resumed_from_partial,
        p1_volume_bytes: target_p1_bytes,
        p1_live_blocks,
        p1_relocated_blocks: relocated_blocks,
        p1_shrunk_sectors: installed.p1.sector_count,
        p3_start_sector: installed.p3.start_sector,
        p3_sectors: installed.p3.sector_count,
        p4_start_sector: installed.p4.start_sector,
        p4_sectors: installed.p4.sector_count,
        mzd_boot_flash: MzdBootFlashReport {
            skipped_identical: false,
            step1_reverted_to_stock_first: s1_rep.stage0_reverted_stock,
            mzd_boot_sha256: s1_rep.stage1_sha256.to_string(),
        },
    })
}

fn run_relfs_install_resize<O: PathAOps>(
    ops: &mut O,
    p1_dev: &std::path::Path,
    target_p1_bytes: u64,
    action: RelFsInstallAction,
) -> Result<u32, OptionA2Error> {
    let exec_opts = ResizeOptions {
        dry_run: false,
        record_write_log: false,
        no_truncate: true,
    };
    let mut relocated_blocks = 0u32;
    ops.on_progress(PathAProgressPhase::ResizingMazda, 5, INSTALL_ETA_SHORT);
    match action {
        RelFsInstallAction::Shrink => {
            let outcome = shrink_volume_with_progress(p1_dev, target_p1_bytes, &exec_opts, |p| {
                let pct = map_relrs_progress(5, 45, p);
                ops.on_progress(PathAProgressPhase::ResizingMazda, pct, INSTALL_ETA_SHORT);
            })
            .map_err(|e| map_relrs_error("RelFS in-place shrink failed", e))?;
            relocated_blocks = outcome.summary.relocated_blocks;
        }
        RelFsInstallAction::GrowToTarget => {
            let _ = grow_volume_with_progress(p1_dev, target_p1_bytes, &exec_opts, |p| {
                let pct = map_relrs_progress(5, 45, p);
                ops.on_progress(PathAProgressPhase::ResizingMazda, pct, INSTALL_ETA_SHORT);
            })
            .map_err(|e| map_relrs_error("RelFS align-grow failed", e))?;
        }
        RelFsInstallAction::AlreadyAtTarget => {
            // Power cut right after Block 0 commit (or after MBR commit): verify volume cleanly
            // before proceeding straight to MBR / ext4 staging!
            let (vol, _rep, _used) = inspect_relfs_volume_ro(p1_dev)?;
            if vol.master.volume_bytes() != target_p1_bytes {
                return Err(OptionA2Error::IntegrityMismatch(format!(
                    "expected already-shrunk RelFS volume {target_p1_bytes} B, got {} B",
                    vol.master.volume_bytes()
                )));
            }
        }
    }
    ops.on_progress(PathAProgressPhase::ResizingMazda, 45, INSTALL_ETA_SHORT);
    Ok(relocated_blocks)
}

fn stage_p3_p4_and_load_stage1<O: PathAOps>(
    ops: &mut O,
    opts: &PathAInstallOptions,
    pre: &super::payloads::UpfrontInstallPreflight,
    installed: mzd_boot_layout::two_stage_mbr::TwoStageMbrLayout,
) -> Result<(Vec<u8>, crate::sha256::Digest), OptionA2Error> {
    ops.on_progress(PathAProgressPhase::InstallingOs, 50, INSTALL_ETA_SHORT);
    ops.format_and_mount_p3(installed.p3.sector_count)?;
    ops.format_and_mount_p4(installed.p4.sector_count)?;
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
        &pre.raw_factory_mbr,
        &pre.factory_s0,
        &ffx00_path,
        &ov_bytes,
        Some(ov_sha),
        |done, total| {
            let pct = lerp_pct(52, 58, done, total);
            ops.on_progress(PathAProgressPhase::InstallingOs, pct, INSTALL_ETA_SHORT);
        },
    )?;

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
        ops.on_progress(phase, pct, INSTALL_ETA_SHORT);
    };
    let _ = stage_os_from_mzd_with_progress(
        &mut reader,
        &p4,
        OS_DIR_REL_PATH,
        Some(&stage1_ver),
        StageProgressRange {
            extract_start: 58,
            extract_end: 82,
            verify_end: 85,
            boot_start: 85,
            boot_end: 90,
        },
        &mut emit_stage,
    )?;
    drop(reader);
    sync_os_partition_durable(&p4.join("mzd-boot"));

    // Verify p4:/mzd-boot/os/meta.toml is intact before flashing Bootloader!
    let _ = load_os_meta(&p4.join(OS_META_REL_PATH))
        .map_err(|e| OptionA2Error::InvalidInput(e.to_string()))?;

    Ok((stage1_bytes, s1_sha))
}
