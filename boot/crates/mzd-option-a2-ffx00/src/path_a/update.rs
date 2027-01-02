// SPDX-License-Identifier: GPL-3.0-or-later
//! Power-cut-safe single-slot OS update (`p4:/mzd-boot/os.next -> os`) directly from a single-file
//! `.mzd` OS bundle, plus Bootloader / `p3` Boot Menu / Recovery refresh.

use super::payloads::{
    MAX_RECOVERY_OVERLAY_BYTES, classify_stage2_overlay_filename, ensure_persist_dirs,
    open_mzd_bundle, p3_stage2_overlay_matches_sha256, read_verified_mzd_entry,
    recover_interrupted_os_swap, remove_dir_or_file_nofollow, sync_os_partition_durable,
};
use super::staging::{
    StageProgressRange, refresh_p3_stock_factory_files_from_live_ffx00,
    stage_os_from_mzd_with_progress,
};
use super::{
    MzdBootFlashReport, PathAProgressPhase, SingleSlotUpdateOptions, SingleSlotUpdateReport,
    Stage1UpdateReport, read_prefix_512,
};
use crate::mzf1::{refresh_mzf1_anchor_from_live_stock, restore_emmc_user_area_if_linux};
use crate::sha256::{Digest, Sha256};
use crate::{
    DEFAULT_STAGE1_CMDLINE, OptionA2Error, SECTOR_SIZE, Stage1InstallOptions, WriteSafetyAuth,
    extract_stock_components_from_ffx00, inspect_installed_stage1_mzd1, install_stage1_toob_bytes,
    probe_ffx00_size_bytes, validate_factory_sector0, validate_factory_sector0_for_total,
    write_atomic_regular_backup,
};
use mzd_boot_layout::mzb1::{MZB1_STAGE1_ABI_V2, Mzb1NextAction};
use mzd_boot_layout::mzb1_io::{read_mzb1_from_boot1, update_mzb1_atomic_on_boot1};
use mzd_boot_layout::mzd1::MZD1_MAX_BYTES;
use mzd_boot_layout::os_meta::{
    DefaultOs, FACTORY_SECTOR0_REL_PATH, OS_DIR_REL_PATH, OS_NEXT_DIR_REL_PATH,
    OS_PREV_DIR_REL_PATH,
};
use mzd_boot_menu::mzd_boot_kexec::kexec::MzdBundleReader;
use std::fs;
use std::path::Path;

/// Optional `p3:/mzd-boot/factory/stage2-overlay.cpio[.gz]` refresh specification paired with
/// [`Stage1UpdateOptions`].
#[derive(Debug, Clone, Copy)]
pub struct Stage2OverlayRefresh<'a> {
    pub p3_rw_dir: &'a Path,
    pub overlay_bytes: &'a [u8],
    pub expected_sha256: Option<Digest>,
}

/// Options for [`update_stage1_bootloader`].
#[derive(Debug, Clone, Copy)]
pub struct Stage1UpdateOptions<'a> {
    pub ffx00_target: &'a Path,
    pub factory_sector0: &'a [u8; SECTOR_SIZE],
    pub stage1_bytes: &'a [u8],
    pub expected_stage1_sha256: Option<Digest>,
    pub expected_stock_sha256: Option<Digest>,
    pub boot1_path: Option<&'a Path>,
    pub p3_rw_overlay: Option<Stage2OverlayRefresh<'a>>,
    pub auth: WriteSafetyAuth,
}

fn refresh_p3_stage2_overlay_if_changed(
    refresh: Stage2OverlayRefresh<'_>,
) -> Result<bool, OptionA2Error> {
    let ov_bytes = refresh.overlay_bytes;
    let target_name = classify_stage2_overlay_filename(ov_bytes)?;
    let actual_ov_sha = Sha256::hash_bytes(ov_bytes);
    if let Some(exp) = refresh.expected_sha256
        && actual_ov_sha != exp
    {
        return Err(OptionA2Error::IntegrityMismatch(format!(
            "Boot Menu / Recovery SHA-256 mismatch (expected {exp}, got {actual_ov_sha})"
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
    write_atomic_regular_backup(&factory_dir.join(target_name), ov_bytes)?;
    // Flush p3 ext4 journal + block cache durably BEFORE touching `/dev/ffx00` NAND!
    sync_os_partition_durable(&factory_dir);
    Ok(true)
}

/// Update Bootloader (`boot/loader.bin`) in `/dev/ffx00` (~2 s via Stage-0 Stock-first 2-entry
/// TOOB), performing **zero NAND writes** when the live installed Bootloader SHA-256 already
/// matches! Optionally refreshes `p3:/mzd-boot/factory/stage2-overlay.cpio[.gz]` when
/// `p3_rw_overlay` is provided and its SHA-256 changed.
pub fn update_stage1_bootloader(
    opts: &Stage1UpdateOptions<'_>,
) -> Result<Stage1UpdateReport, OptionA2Error> {
    validate_factory_sector0(opts.factory_sector0)?;
    let s1_hdr = mzd_boot_layout::mzd1::parse_and_verify_mzd1(opts.stage1_bytes)
        .map_err(|e| OptionA2Error::IntegrityMismatch(format!("MZD1 verify failed: {e}")))?;
    if u32::from(s1_hdr.abi_ver) < MZB1_STAGE1_ABI_V2 {
        return Err(OptionA2Error::InvalidInput(format!(
            "bootloader ABI v{} is too old for MZB1 v2 (requires abi_ver >= {MZB1_STAGE1_ABI_V2})",
            s1_hdr.abi_ver
        )));
    }
    let target_sha = Sha256::hash_bytes(opts.stage1_bytes);
    if let Some(exp) = opts.expected_stage1_sha256
        && target_sha != exp
    {
        return Err(OptionA2Error::IntegrityMismatch(format!(
            "bootloader SHA-256 mismatch (expected {exp}, got {target_sha})"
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

    let rep = install_stage1_toob_bytes(
        opts.ffx00_target,
        opts.stage1_bytes,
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

fn require_mzb1_v2(opts: &SingleSlotUpdateOptions) -> Result<(), OptionA2Error> {
    let existing_v2 = read_mzb1_from_boot1(&opts.boot1_path, opts.auth.allow_regular_file)
        .map_err(OptionA2Error::Io)?;
    if existing_v2.is_some() {
        return Ok(());
    }
    Err(OptionA2Error::SafetyInterlock(format!(
        "OS update requires a valid MZB1 v2 control block on {}",
        opts.boot1_path.display()
    )))
}

struct VerifiedUpdateBootPayloads {
    mzd_boot_version: Option<String>,
    stage1_bytes: Option<(Vec<u8>, Digest)>,
    overlay_bytes: Option<(Vec<u8>, Digest)>,
}

fn validate_optional_boot_payloads_from_mzd(
    reader: &mut MzdBundleReader,
    opts: &SingleSlotUpdateOptions,
) -> Result<VerifiedUpdateBootPayloads, OptionA2Error> {
    let manifest = reader.manifest().clone();
    if opts.allow_p3_overlay_refresh
        && manifest.stage2_overlay.is_some()
        && manifest.stage1_bin.is_none()
    {
        return Err(OptionA2Error::InvalidInput(
            "Boot Menu / Recovery image requires paired Bootloader (boot/loader.bin)".to_string(),
        ));
    }

    let mut stage1_bytes = None;
    let mut overlay_bytes = None;
    let mzd_boot_version = if let (Some(s1_rel), Some(s1_sha)) =
        (manifest.stage1_bin.as_ref(), manifest.sha256.stage1_bin)
    {
        let bytes = read_verified_mzd_entry(
            reader,
            s1_rel.as_str(),
            s1_sha,
            MZD1_MAX_BYTES as u64,
            "bootloader loader.bin",
        )?;
        let hdr = mzd_boot_layout::mzd1::parse_and_verify_mzd1(&bytes)
            .map_err(|e| OptionA2Error::IntegrityMismatch(format!("MZD1 verify failed: {e}")))?;
        if u32::from(hdr.abi_ver) < MZB1_STAGE1_ABI_V2 {
            return Err(OptionA2Error::InvalidInput(format!(
                "bootloader ABI v{} is too old for MZB1 v2 (requires abi_ver >= {MZB1_STAGE1_ABI_V2})",
                hdr.abi_ver
            )));
        }
        let ver = hdr.semver_string();
        stage1_bytes = Some((bytes, s1_sha));
        if opts.allow_p3_overlay_refresh
            && let (Some(ov_rel), Some(ov_sha)) = (
                manifest.stage2_overlay.as_ref(),
                manifest.sha256.stage2_overlay,
            )
        {
            let ov = read_verified_mzd_entry(
                reader,
                ov_rel.as_str(),
                ov_sha,
                MAX_RECOVERY_OVERLAY_BYTES,
                "Boot Menu / Recovery image",
            )?;
            let _ = classify_stage2_overlay_filename(&ov)?;
            overlay_bytes = Some((ov, ov_sha));
        }
        Some(ver)
    } else if let Ok(Some(live_s1)) = inspect_installed_stage1_mzd1(&opts.ffx00_path) {
        Some(live_s1.header.semver_string())
    } else {
        None
    };

    Ok(VerifiedUpdateBootPayloads {
        mzd_boot_version,
        stage1_bytes,
        overlay_bytes,
    })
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

fn commit_mzb1_v2_after_update(opts: &SingleSlotUpdateOptions) -> Result<(), OptionA2Error> {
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
    restore_emmc_user_area_if_linux(!opts.auth.allow_regular_file)?;
    Ok(())
}

/// Inspect live `/dev/ffx00` Sector 0 directly: returns `Some(live_s0)` iff live `/dev/ffx00`
/// Sector 0 is currently valid `FactoryStock` (indicating an official Mazda `.up` update
/// superseded Stage 1 while leaving existing `p3`/`p4` intact).
fn detect_live_factory_stock_sector0(ffx00_path: &Path) -> Option<[u8; SECTOR_SIZE]> {
    let total_bytes = probe_ffx00_size_bytes(ffx00_path).ok()?;
    let total_sectors = (total_bytes / (SECTOR_SIZE as u64)) as u32;
    let live_s0 = read_prefix_512(ffx00_path).ok()?;
    validate_factory_sector0_for_total(&live_s0, total_sectors)
        .ok()
        .map(|_| live_s0)
}

/// Power-cut-safe single-slot OS update on `mmcblk0p4:/mzd-boot/os/` directly from a single-file
/// `.mzd` OS bundle (with zero temp files).
pub fn execute_single_slot_update(
    opts: &SingleSlotUpdateOptions,
) -> Result<SingleSlotUpdateReport, OptionA2Error> {
    execute_single_slot_update_with_progress(opts, |_, _| {})
}

/// Progress-reporting variant of [`execute_single_slot_update`].
pub fn execute_single_slot_update_with_progress<F>(
    opts: &SingleSlotUpdateOptions,
    mut on_progress: F,
) -> Result<SingleSlotUpdateReport, OptionA2Error>
where
    F: FnMut(PathAProgressPhase, u8),
{
    on_progress(PathAProgressPhase::Preparing, 0);
    on_progress(PathAProgressPhase::Verifying, 1);
    let mut reader = open_mzd_bundle(&opts.bundle_path)?;
    require_mzb1_v2(opts)?;
    let boot_payloads = validate_optional_boot_payloads_from_mzd(&mut reader, opts)?;

    // Invariant-based post-.up self-repair check (#103): if live `/dev/ffx00` Sector 0 is
    // valid `FactoryStock` on an existing `p3`/`p4` CMU, verify upfront (0 writes!) that the
    // bundle includes `boot/loader.bin` and live Stock components extract cleanly before touching p4.
    let live_factory_s0 = detect_live_factory_stock_sector0(&opts.ffx00_path);
    if let Some(ref live_s0) = live_factory_s0 {
        if boot_payloads.stage1_bytes.is_none() {
            return Err(OptionA2Error::InvalidInput(
                "reinstalling after a Mazda Connect update requires a bundle with Bootloader (boot/loader.bin)"
                    .to_string(),
            ));
        }
        let _ = extract_stock_components_from_ffx00(&opts.ffx00_path, live_s0)?;
    }

    on_progress(PathAProgressPhase::Preparing, 2);
    ensure_persist_dirs(&opts.p4_dir)?;
    let _ = recover_interrupted_os_swap(&opts.p4_dir)?;

    let (os_meta, rootfs_tree_sha) = stage_os_from_mzd_with_progress(
        &mut reader,
        &opts.p4_dir,
        OS_NEXT_DIR_REL_PATH,
        boot_payloads.mzd_boot_version.as_deref(),
        StageProgressRange {
            extract_start: 2,
            extract_end: 72,
            verify_end: 80,
            boot_start: 80,
            boot_end: 91,
        },
        &mut on_progress,
    )?;
    // Drop the `.mzd` file handle immediately before durable sync / unlink / RO remount!
    drop(reader);

    let mzd_boot_dir = opts.p4_dir.join("mzd-boot");
    let os_dir = opts.p4_dir.join(OS_DIR_REL_PATH);
    let os_next = opts.p4_dir.join(OS_NEXT_DIR_REL_PATH);
    let os_prev = opts.p4_dir.join(OS_PREV_DIR_REL_PATH);

    on_progress(PathAProgressPhase::InstallingOs, 91);
    sync_os_partition_durable(&mzd_boot_dir);

    on_progress(PathAProgressPhase::InstallingOs, 93);
    atomic_rotate_os_dirs(&mzd_boot_dir, &os_dir, &os_next, &os_prev)?;

    let mut mzd_boot_flash = None;
    if let Some((ref s1_bytes, s1_sha)) = boot_payloads.stage1_bytes {
        on_progress(PathAProgressPhase::UpdatingBootloader, 94);
        let (factory_s0, expected_stock_sha) = if let Some(live_s0) = live_factory_s0 {
            // Post-.up self-repair: refresh `p3:/mzd-boot/factory/{stock-zimage,stock-initrd,
            // stock-cmdline,ffx00-sector0.bin}` and `MZF1` (preserving `boot1_factory_fill` and
            // restoring EXT_CSD[179]=0!) from live `/dev/ffx00` before flashing Stage 1
            // (`require_clean_canvas = false` tolerates orphaned Stage 1 tail bytes).
            let live_stock = refresh_p3_stock_factory_files_from_live_ffx00(
                &opts.p3_dir,
                &opts.ffx00_path,
                &live_s0,
            )?;
            let _ = refresh_mzf1_anchor_from_live_stock(
                &opts.boot1_path,
                &live_s0,
                live_stock.stock_protected_sha256,
                opts.auth.allow_regular_file,
                false,
            )?;
            (live_s0, Some(live_stock.stock_protected_sha256))
        } else {
            (
                read_prefix_512(&opts.p3_dir.join(FACTORY_SECTOR0_REL_PATH))?,
                opts.expected_stock_sha256,
            )
        };
        let p3_rw_overlay = boot_payloads
            .overlay_bytes
            .as_ref()
            .map(|(ov_bytes, ov_sha)| Stage2OverlayRefresh {
                p3_rw_dir: opts.p3_dir.as_path(),
                overlay_bytes: ov_bytes.as_slice(),
                expected_sha256: Some(*ov_sha),
            });
        let upd = update_stage1_bootloader(&Stage1UpdateOptions {
            ffx00_target: &opts.ffx00_path,
            factory_sector0: &factory_s0,
            stage1_bytes: s1_bytes.as_slice(),
            expected_stage1_sha256: Some(s1_sha),
            expected_stock_sha256: expected_stock_sha,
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
    commit_mzb1_v2_after_update(opts)?;

    // Strictly AFTER `os/` + Bootloader + `MZB1 v2` are durably committed: remove `os.prev/`.
    let _ = remove_dir_or_file_nofollow(&os_prev)?;
    sync_os_partition_durable(&mzd_boot_dir);

    on_progress(PathAProgressPhase::Done, 100);
    Ok(SingleSlotUpdateReport {
        os_meta,
        rootfs_sha256: rootfs_tree_sha.to_string(),
        mzd_boot_flash,
        default_os: DefaultOs::Custom,
    })
}
