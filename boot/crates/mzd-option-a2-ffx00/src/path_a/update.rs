// SPDX-License-Identifier: GPL-3.0-or-later
//! Power-cut-safe single-slot OS update (`p4:/mzd-boot/os.next -> os`), Stage 1 bootloader / `p3`
//! Stage 2 overlay refresh, and seamless in-place `MZB1 v1 -> v2` upgrades.

use super::payloads::{
    classify_stage2_overlay_filename, ensure_persist_dirs, p3_stage2_overlay_matches_sha256,
    recover_interrupted_os_swap, remove_dir_or_file_nofollow, sync_os_partition_durable,
};
use super::staging::{OsStageRequest, StageProgressRange, stage_os_into_dir_with_progress};
use super::{
    MzdBootFlashReport, PathAProgressPhase, SingleSlotUpdateOptions, SingleSlotUpdateReport,
    Stage1UpdateReport, read_prefix_512,
};
use crate::sha256::{Digest, Sha256};
use crate::{
    DEFAULT_STAGE1_CMDLINE, OptionA2Error, SECTOR_SIZE, Stage1InstallOptions, WriteSafetyAuth,
    inspect_installed_stage1_mzd1, install_stage1_toob, validate_factory_sector0,
    write_atomic_regular_backup,
};
use mzd_boot_layout::mzb1::{MZB1_STAGE1_ABI_V2, Mzb1ControlBlock, Mzb1NextAction};
use mzd_boot_layout::mzb1_io::{
    read_legacy_v1_mzb1_from_boot1, read_mzb1_from_boot1, update_mzb1_atomic_on_boot1,
    write_mzb1_atomic_to_boot1,
};
use mzd_boot_layout::os_meta::{
    DefaultOs, FACTORY_SECTOR0_REL_PATH, OS_DIR_REL_PATH, OS_NEXT_DIR_REL_PATH,
    OS_PREV_DIR_REL_PATH,
};
use std::fs;
use std::path::Path;

/// Optional `p3:/mzd-boot/factory/stage2-overlay.cpio[.gz]` refresh specification paired with
/// [`Stage1UpdateOptions`].
#[derive(Debug, Clone, Copy)]
pub struct Stage2OverlayRefresh<'a> {
    pub p3_rw_dir: &'a Path,
    pub overlay_path: &'a Path,
    pub expected_sha256: Option<Digest>,
}

/// Options for [`update_stage1_bootloader`].
#[derive(Debug, Clone, Copy)]
pub struct Stage1UpdateOptions<'a> {
    pub ffx00_target: &'a Path,
    pub factory_sector0: &'a [u8; SECTOR_SIZE],
    pub stage1_bin_path: &'a Path,
    pub expected_stage1_sha256: Option<Digest>,
    pub expected_stock_sha256: Option<Digest>,
    pub boot1_path: Option<&'a Path>,
    pub p3_rw_overlay: Option<Stage2OverlayRefresh<'a>>,
    pub auth: WriteSafetyAuth,
}

fn refresh_p3_stage2_overlay_if_changed(
    refresh: Stage2OverlayRefresh<'_>,
) -> Result<bool, OptionA2Error> {
    let ov_bytes = fs::read(refresh.overlay_path).map_err(|e| {
        OptionA2Error::Io(format!(
            "read stage2_overlay {}: {e}",
            refresh.overlay_path.display()
        ))
    })?;
    let target_name = classify_stage2_overlay_filename(&ov_bytes)?;
    let actual_ov_sha = Sha256::hash_bytes(&ov_bytes);
    if let Some(exp) = refresh.expected_sha256
        && actual_ov_sha != exp
    {
        return Err(OptionA2Error::IntegrityMismatch(format!(
            "stage2_overlay SHA-256 mismatch (expected {exp}, got {actual_ov_sha})"
        )));
    }
    if p3_stage2_overlay_matches_sha256(refresh.p3_rw_dir, actual_ov_sha) {
        return Ok(false);
    }
    let factory_dir = refresh.p3_rw_dir.join("mzd-boot/factory");
    fs::create_dir_all(&factory_dir)
        .map_err(|e| OptionA2Error::Io(format!("create {}: {e}", factory_dir.display())))?;
    let sibling = if target_name == "stage2-overlay.cpio.gz" {
        "stage2-overlay.cpio"
    } else {
        "stage2-overlay.cpio.gz"
    };
    let _ = fs::remove_file(factory_dir.join(sibling));
    write_atomic_regular_backup(&factory_dir.join(target_name), &ov_bytes)?;
    // Flush p3 ext4 journal + block cache durably BEFORE touching `/dev/ffx00` NAND!
    sync_os_partition_durable(&factory_dir);
    Ok(true)
}

/// Update Stage 1 `mzd-stage1.bin` in `/dev/ffx00` (~2 s via Stage-0 Stock-first 2-entry TOOB),
/// performing **zero NAND writes** when the live installed Stage 1 SHA-256 already matches!
/// Optionally refreshes `p3:/mzd-boot/factory/stage2-overlay.cpio[.gz]` when `p3_rw_overlay` is
/// provided and its SHA-256 changed.
pub fn update_stage1_bootloader(
    opts: &Stage1UpdateOptions<'_>,
) -> Result<Stage1UpdateReport, OptionA2Error> {
    validate_factory_sector0(opts.factory_sector0)?;
    let s1_bytes = fs::read(opts.stage1_bin_path).map_err(|e| {
        OptionA2Error::Io(format!(
            "read stage1_bin {}: {e}",
            opts.stage1_bin_path.display()
        ))
    })?;
    let s1_hdr = mzd_boot_layout::mzd1::parse_and_verify_mzd1(&s1_bytes)
        .map_err(|e| OptionA2Error::IntegrityMismatch(format!("MZD1 verify failed: {e}")))?;
    if u32::from(s1_hdr.abi_ver) < MZB1_STAGE1_ABI_V2 {
        return Err(OptionA2Error::InvalidInput(format!(
            "stage1_bin ABI v{} is too old for MZB1 v2 single-slot (requires abi_ver >= {MZB1_STAGE1_ABI_V2})",
            s1_hdr.abi_ver
        )));
    }
    let target_sha = Sha256::hash_bytes(&s1_bytes);
    if let Some(exp) = opts.expected_stage1_sha256
        && target_sha != exp
    {
        return Err(OptionA2Error::IntegrityMismatch(format!(
            "stage1_bin SHA-256 mismatch (expected {exp}, got {target_sha})"
        )));
    }

    let stage2_overlay_updated = match opts.p3_rw_overlay {
        Some(refresh) => refresh_p3_stage2_overlay_if_changed(refresh)?,
        None => false,
    };

    if let Some(installed) = inspect_installed_stage1_mzd1(opts.ffx00_target)?
        && installed.sha256 == target_sha
    {
        return Ok(Stage1UpdateReport {
            skipped_identical: true,
            stage0_reverted_stock: false,
            stage1_version: installed.header.semver_string(),
            stage1_sha256: target_sha.to_string(),
            stage2_overlay_updated,
        });
    }

    let rep = install_stage1_toob(
        opts.ffx00_target,
        opts.stage1_bin_path,
        opts.factory_sector0,
        &Stage1InstallOptions {
            cmdline: DEFAULT_STAGE1_CMDLINE.to_string(),
            expected_stock_sha256: opts.expected_stock_sha256,
            expected_stage1_sha256: Some(target_sha),
            boot1_path: opts.boot1_path.map(Path::to_path_buf),
            require_clean_canvas: false,
            allow_upgrade_from_option_a2: true,
            dry_run: false,
            auth: opts.auth,
        },
    )?;
    Ok(Stage1UpdateReport {
        skipped_identical: false,
        stage0_reverted_stock: rep.stage0_reverted_stock,
        stage1_version: s1_hdr.semver_string(),
        stage1_sha256: rep.stage1_sha256.to_string(),
        stage2_overlay_updated,
    })
}

fn resolve_mzb1_update_mode(
    opts: &SingleSlotUpdateOptions,
) -> Result<(bool, Option<Mzb1ControlBlock>), OptionA2Error> {
    let existing_v2 = read_mzb1_from_boot1(&opts.boot1_path, opts.auth.allow_regular_file)
        .map_err(OptionA2Error::Io)?;
    if existing_v2.is_some() {
        return Ok((false, None));
    }
    if let Some(v1_blk) =
        read_legacy_v1_mzb1_from_boot1(&opts.boot1_path, opts.auth.allow_regular_file)
            .map_err(OptionA2Error::Io)?
    {
        if opts.stage1_bin_path.is_none() {
            return Err(OptionA2Error::SafetyInterlock(
                "upgrading legacy MZB1 v1 car to single-slot MZB1 v2 requires a v2 stage1_bin_path"
                    .to_string(),
            ));
        }
        return Ok((true, Some(v1_blk)));
    }
    Err(OptionA2Error::SafetyInterlock(format!(
        "single-slot OS update requires a valid MZB1 v2 (or legacy v1) control block on {}",
        opts.boot1_path.display()
    )))
}

fn validate_optional_stage1_for_update(
    opts: &SingleSlotUpdateOptions,
) -> Result<Option<String>, OptionA2Error> {
    if let Some(ref s1_path) = opts.stage1_bin_path {
        let s1_bytes = fs::read(s1_path).map_err(|e| {
            OptionA2Error::Io(format!("read stage1_bin {}: {e}", s1_path.display()))
        })?;
        let s1_hdr = mzd_boot_layout::mzd1::parse_and_verify_mzd1(&s1_bytes)
            .map_err(|e| OptionA2Error::IntegrityMismatch(format!("MZD1 verify failed: {e}")))?;
        if u32::from(s1_hdr.abi_ver) < MZB1_STAGE1_ABI_V2 {
            return Err(OptionA2Error::InvalidInput(format!(
                "stage1_bin ABI v{} is too old for MZB1 v2 single-slot (requires abi_ver >= {MZB1_STAGE1_ABI_V2})",
                s1_hdr.abi_ver
            )));
        }
        if let Some(exp) = opts.expected_stage1_sha256 {
            let actual = Sha256::hash_bytes(&s1_bytes);
            if actual != exp {
                return Err(OptionA2Error::IntegrityMismatch(format!(
                    "stage1_bin SHA-256 mismatch (expected {exp}, got {actual})"
                )));
            }
        }
        return Ok(Some(s1_hdr.semver_string()));
    }
    if let Ok(Some(live_s1)) = inspect_installed_stage1_mzd1(&opts.ffx00_path) {
        return Ok(Some(live_s1.header.semver_string()));
    }
    Ok(None)
}

fn atomic_rotate_os_dirs(
    mzd_boot_dir: &Path,
    os_dir: &Path,
    os_next: &Path,
    os_prev: &Path,
) -> Result<(), OptionA2Error> {
    let had_prev_os = fs::symlink_metadata(os_dir).is_ok();
    if had_prev_os {
        remove_dir_or_file_nofollow(os_prev)?;
        fs::rename(os_dir, os_prev).map_err(|e| {
            OptionA2Error::Io(format!(
                "rotate {} -> {}: {e}",
                os_dir.display(),
                os_prev.display()
            ))
        })?;
    }
    if let Err(e) = fs::rename(os_next, os_dir) {
        // Restore previous OS immediately if the second rename fails!
        if had_prev_os && fs::symlink_metadata(os_prev).is_ok() {
            let _ = fs::rename(os_prev, os_dir);
        }
        return Err(OptionA2Error::Io(format!(
            "promote {} -> {}: {e}",
            os_next.display(),
            os_dir.display()
        )));
    }
    sync_os_partition_durable(mzd_boot_dir);
    Ok(())
}

fn commit_mzb1_v2_after_update(
    opts: &SingleSlotUpdateOptions,
    v1_template: Option<Mzb1ControlBlock>,
) -> Result<(), OptionA2Error> {
    if let Some(mut v2_from_v1) = v1_template {
        v2_from_v1.trial_pending = true;
        v2_from_v1.boot_attempts = 0;
        v2_from_v1.default_os = DefaultOs::Custom;
        v2_from_v1.next_action = Mzb1NextAction::InstallComplete;
        v2_from_v1.min_stage1_abi = MZB1_STAGE1_ABI_V2;
        v2_from_v1.last_stage1_rc = 0;
        write_mzb1_atomic_to_boot1(&opts.boot1_path, &v2_from_v1, opts.auth.allow_regular_file)
            .map_err(OptionA2Error::Io)?;
    } else {
        update_mzb1_atomic_on_boot1(&opts.boot1_path, opts.auth.allow_regular_file, |cur| {
            let mut next = cur.clone();
            next.trial_pending = true;
            next.boot_attempts = 0;
            next.default_os = DefaultOs::Custom;
            next.next_action = Mzb1NextAction::InstallComplete;
            next.min_stage1_abi = MZB1_STAGE1_ABI_V2;
            next.last_stage1_rc = 0;
            Ok(next)
        })
        .map_err(OptionA2Error::Io)?;
    }
    Ok(())
}

/// Power-cut-safe single-slot OS update on `mmcblk0p4:/mzd-boot/os/` (also supports seamless
/// in-place `MZB1 v1 -> MZB1 v2` upgrades from legacy A/B cars!):
/// 1. Validates `MZB1 v2` (or valid legacy `MZB1 v1` paired with a `v2` Stage 1 binary) upfront.
/// 2. Reconciles any interrupted prior swap (`recover_interrupted_os_swap`).
/// 3. Stages complete new OS into `p4:/mzd-boot/os.next/{boot,rootfs,meta.toml}` + readback verify + sync.
/// 4. Atomically rotates `os -> os.prev` (if present) and `os.next -> os` + dir `fsync` + sync.
/// 5. Optionally refreshes `p3:/mzd-boot/factory/stage2-overlay.*` and flashes `MZD1 v2` Stage 1
///    (`0` NAND writes when installed Stage 1 SHA-256 already matches!).
/// 6. Atomically commits `MZB1 v2` (`trial_pending = true`, `boot_attempts = 0`,
///    `default_os = Custom`, `next_action = InstallComplete`, `min_stage1_abi = 2`).
/// 7. Strictly AFTER `os/` + `MZD1 v2` + `MZB1 v2` are committed: removes `os.prev/` and any
///    retired legacy `p4:/mzd-boot/slots/` + `p4:/mzd-boot/boot-state.toml`.
pub fn execute_single_slot_update(
    opts: &SingleSlotUpdateOptions,
) -> Result<SingleSlotUpdateReport, OptionA2Error> {
    execute_single_slot_update_with_progress(opts, |_, _| {})
}

/// Progress-reporting variant of [`execute_single_slot_update`]: emits strictly monotonic
/// `(PathAProgressPhase, pct)` snapshots weighted to real-car `MMC04G` wall-clock durations from
/// `0%` (`Preparing`) through incremental writeback `rootfs.tar` extraction (`2%..72%`), readback
/// tree verification (`72%..80%`), incremental boot-file staging (`80%..91%`), durable flush &
/// atomic swap (`91%..94%`), optional Stage 1 update (`94%..97%`), `MZB1 v2` finalize (`97%`),
/// and `100%` (`Done`).
pub fn execute_single_slot_update_with_progress<F>(
    opts: &SingleSlotUpdateOptions,
    mut on_progress: F,
) -> Result<SingleSlotUpdateReport, OptionA2Error>
where
    F: FnMut(PathAProgressPhase, u8),
{
    on_progress(PathAProgressPhase::Preparing, 0);
    if opts.allow_p3_overlay_refresh
        && opts.stage2_overlay_path.is_some()
        && opts.stage1_bin_path.is_none()
    {
        return Err(OptionA2Error::InvalidInput(
            "stage2_overlay_path requires paired stage1_bin_path during single-slot OS update"
                .to_string(),
        ));
    }

    on_progress(PathAProgressPhase::Verifying, 1);
    let (upgraded_from_v1, v1_template) = resolve_mzb1_update_mode(opts)?;
    // Validate optional Stage 1 image (including ABI >= 2) UPFRONT BEFORE mutating p4!
    let staged_mzd_boot_ver = validate_optional_stage1_for_update(opts)?;

    on_progress(PathAProgressPhase::Preparing, 2);
    ensure_persist_dirs(&opts.p4_dir)?;
    let _ = recover_interrupted_os_swap(&opts.p4_dir)?;

    let (os_meta, rootfs_tree_sha) = stage_os_into_dir_with_progress(
        &OsStageRequest {
            p4_dir: &opts.p4_dir,
            os_rel: OS_NEXT_DIR_REL_PATH,
            spec: &opts.os_spec,
            kernel_path: &opts.slot_kernel_path,
            dtb_path: &opts.slot_dtb_path,
            initramfs_path: opts.slot_initramfs_path.as_deref(),
            cmdline: opts.slot_cmdline.as_deref(),
            mzd_boot_version: staged_mzd_boot_ver.as_deref(),
        },
        StageProgressRange {
            extract_start: 2,
            extract_end: 72,
            verify_end: 80,
            boot_start: 80,
            boot_end: 91,
        },
        &mut on_progress,
    )?;

    let mzd_boot_dir = opts.p4_dir.join("mzd-boot");
    let os_dir = opts.p4_dir.join(OS_DIR_REL_PATH);
    let os_next = opts.p4_dir.join(OS_NEXT_DIR_REL_PATH);
    let os_prev = opts.p4_dir.join(OS_PREV_DIR_REL_PATH);

    // Flush staged `os.next/` metadata durably BEFORE touching the live `os/` directory!
    // Because `rootfs.tar` extraction + boot files already drained data pages incrementally via
    // `sync_file_range`, this barrier only commits residual ext4 metadata (~0.5 s vs 14.35 s).
    on_progress(PathAProgressPhase::InstallingOs, 91);
    sync_os_partition_durable(&mzd_boot_dir);

    on_progress(PathAProgressPhase::InstallingOs, 93);
    atomic_rotate_os_dirs(&mzd_boot_dir, &os_dir, &os_next, &os_prev)?;

    let mut mzd_boot_flash = None;
    if let Some(ref s1_path) = opts.stage1_bin_path {
        on_progress(PathAProgressPhase::UpdatingBootloader, 94);
        let factory_s0 = read_prefix_512(&opts.p3_dir.join(FACTORY_SECTOR0_REL_PATH))?;
        let p3_rw_overlay = if opts.allow_p3_overlay_refresh {
            opts.stage2_overlay_path
                .as_deref()
                .map(|overlay_path| Stage2OverlayRefresh {
                    p3_rw_dir: opts.p3_dir.as_path(),
                    overlay_path,
                    expected_sha256: opts.expected_stage2_overlay_sha256,
                })
        } else {
            None
        };
        let upd = update_stage1_bootloader(&Stage1UpdateOptions {
            ffx00_target: &opts.ffx00_path,
            factory_sector0: &factory_s0,
            stage1_bin_path: s1_path,
            expected_stage1_sha256: opts.expected_stage1_sha256,
            expected_stock_sha256: opts.expected_stock_sha256,
            boot1_path: Some(&opts.boot1_path),
            p3_rw_overlay,
            auth: opts.auth,
        })?;
        mzd_boot_flash = Some(MzdBootFlashReport {
            skipped_identical: upd.skipped_identical,
            step1_reverted_to_stock_first: upd.stage0_reverted_stock,
            mzd_boot_sha256: upd.stage1_sha256,
        });
    }

    on_progress(PathAProgressPhase::Finalizing, 97);
    commit_mzb1_v2_after_update(opts, v1_template)?;

    // Strictly AFTER `os/` + `MZD1 v2` + `MZB1 v2` are durably committed: remove `os.prev/` and
    // reclaim retired legacy A/B `slots/` + `boot-state.toml` if present!
    let _ = remove_dir_or_file_nofollow(&os_prev)?;
    let mut cleaned_legacy_slots = false;
    cleaned_legacy_slots |= remove_dir_or_file_nofollow(&mzd_boot_dir.join("slots"))?;
    cleaned_legacy_slots |= remove_dir_or_file_nofollow(&mzd_boot_dir.join("boot-state.toml"))?;
    sync_os_partition_durable(&mzd_boot_dir);

    on_progress(PathAProgressPhase::Done, 100);
    Ok(SingleSlotUpdateReport {
        os_meta,
        rootfs_sha256: rootfs_tree_sha.to_string(),
        mzd_boot_flash,
        default_os: DefaultOs::Custom,
        upgraded_from_v1,
        cleaned_legacy_slots,
    })
}
