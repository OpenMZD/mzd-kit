// SPDX-License-Identifier: GPL-3.0-or-later
//! True Zero-USB `~40 s` Restore Factory via `relrs` in-place Copy-on-Write RelFS grow (`INV-05`).
//!
//! Power-cut-safe sequence (`INV-05` + `fsck.relfs -V:3` exact `1:1` geometry):
//! 0. Preflight (0 writes): Load & verify factory MBR (`p3:/mzd-boot/factory/mbr-factory.bin` or
//!    deterministic fallback reconstruction matching immutable `p2`) + verified factory `/dev/ffx00`
//!    Sector 0 (preserving live valid `FactoryStock` Sector 0 per PR #113 if post-`.up`, else `p3`,
//!    else `MZF1`/fallback) into RAM; dry-run verify `/dev/ffx00` Stock protected hash; verify
//!    `Volume::open("/dev/mmcblk0p1")` clean; unmount `p3`/`p4`.
//! 1. Atomically restore `/dev/ffx00` Sector 0 **ONLY** (`restore_erased_fill: false`, `< 5 ms`,
//!    no-op if already `FactoryStock`). From this instant onward, IBC ALWAYS boots native Stock
//!    Mazda Connect straight off `/dev/ffx00` + `/dev/ffx01p1`, completely independent of `p3`/`p4`
//!    (never leaving Stage 1 paired with a 2-partition MBR that lacks `p3`/`p4`).
//! 2. Restore exact factory 2-partition MBR (`p1` expanded back to exact factory sector count,
//!    `p2` bit-exact immutable, `p3`/`p4` deleted) + kernel partition sync.
//! 3. If `master.volume_bytes() < factory_p1_bytes`, run
//!    `relrs::resize::grow_volume_with_progress("/dev/mmcblk0p1", factory_p1_bytes, ...)` and
//!    strictly verify `Volume::open("/dev/mmcblk0p1")` exact `1:1`
//!    `backing_size_bytes == master.volume_bytes() == factory_p1_bytes` & `!has_corrupt_backup_slot`.
//! 4. Scrub `/dev/ffx00` tail strictly past live `stock_protected_end_excl` (`restore_erased_fill:
//!    true`; Sector 0 already matches), then scrub `mmcblk0boot1` to `boot1_factory_fill` +
//!    unconditionally restore `EXT_CSD[179] = 0`.

use super::payloads::inspect_relfs_volume_ro;
use super::{
    PathAOps, PathAProgressPhase, PathAUninstallOptions, PathAUninstallReport, map_relrs_error,
    map_relrs_progress, read_prefix_512,
};
use crate::mzf1::{resolve_factory_sector0_with_fallback, scrub_boot1_to_factory_fill};
use crate::sha256::Sha256;
use crate::{
    OptionA2Error, RevertOptions, SECTOR_SIZE, probe_ffx00_size_bytes,
    revert_to_factory_from_bytes, validate_factory_sector0_for_total,
};
use mzd_boot_layout::os_meta::{FACTORY_MBR_REL_PATH, FACTORY_SECTOR0_REL_PATH};
use mzd_boot_layout::two_stage_mbr::{
    parse_two_stage_mbr_sector, reconstruct_factory_mbr_sector_from_two_stage,
    restore_factory_mbr_sector_from_two_stage,
};
use mzd_boot_layout::{DiskGeometry, FactoryMbrLayout, parse_factory_mbr_sector};
use relrs::resize::{ResizeOptions, grow_volume_with_progress};
use relrs::volume::BlockOwner;
use std::path::Path;

const RESTORE_ETA_SHORT: Option<&str> = Some("Less than 1 min remaining");

/// Resolve the exact 512-byte factory 2-partition MBR into RAM before unmounting `p3`.
///
/// Handles both:
/// - Normal installed 4-partition MBR (prefers verified `p3:/mzd-boot/factory/mbr-factory.bin`,
///   falling back cleanly to bit-exact `reconstruct_factory_mbr_sector_from_two_stage` matching
///   immutable `p2` if `p3` was not finalized).
/// - Already-restored factory 2-partition MBR (power-cut retry after Step 1!).
fn resolve_factory_mbr_in_ram(
    cur_mbr: &[u8; 512],
    p3_dir: &Path,
    geom: DiskGeometry,
) -> Result<([u8; 512], FactoryMbrLayout, bool), OptionA2Error> {
    if parse_two_stage_mbr_sector(cur_mbr, geom).is_ok() {
        let p3_mbr_path = p3_dir.join(FACTORY_MBR_REL_PATH);
        let raw_factory_mbr = if p3_mbr_path.is_file() {
            let candidate = read_prefix_512(&p3_mbr_path)?;
            restore_factory_mbr_sector_from_two_stage(cur_mbr, &candidate, geom)
                .map_err(|e| OptionA2Error::SafetyInterlock(e.to_string()))?
        } else {
            reconstruct_factory_mbr_sector_from_two_stage(cur_mbr, geom)
                .map_err(|e| OptionA2Error::SafetyInterlock(e.to_string()))?
        };
        let parsed = parse_factory_mbr_sector(&raw_factory_mbr, geom)
            .map_err(|e| OptionA2Error::SafetyInterlock(e.to_string()))?;
        return Ok((raw_factory_mbr, parsed, false));
    }

    if let Ok(parsed) = parse_factory_mbr_sector(cur_mbr, geom) {
        return Ok((*cur_mbr, parsed, true));
    }

    Err(OptionA2Error::SafetyInterlock(
        "unrecognized eMMC MBR partition layout; refusing factory restore".to_string(),
    ))
}

/// Resolve the verified 512-byte factory `/dev/ffx00` Sector 0 into RAM before unmounting `p3`.
///
/// Preserves live valid `FactoryStock` Sector 0 untouched (PR #113 post-`.up` safety!) instead of
/// clobbering a newer Stock firmware with stale `p3` / `MZF1` backups.
fn resolve_factory_sector0_in_ram<O: PathAOps>(
    ops: &O,
    opts: &PathAUninstallOptions,
) -> Result<([u8; SECTOR_SIZE], bool), OptionA2Error> {
    let live_ffx_bytes = probe_ffx00_size_bytes(ops.ffx00_path())?;
    let live_ffx_sectors = (live_ffx_bytes / (SECTOR_SIZE as u64)) as u32;
    let live_s0 = read_prefix_512(ops.ffx00_path())?;
    if validate_factory_sector0_for_total(&live_s0, live_ffx_sectors).is_ok() {
        return Ok((live_s0, true));
    }

    let p3_s0_path = ops.p3_dir().join(FACTORY_SECTOR0_REL_PATH);
    if p3_s0_path.is_file() {
        let s0 = read_prefix_512(&p3_s0_path)?;
        validate_factory_sector0_for_total(&s0, live_ffx_sectors)?;
        return Ok((s0, false));
    }

    let resolved = resolve_factory_sector0_with_fallback(
        ops.boot1_path(),
        opts.stock_toob_fallback.as_deref(),
    )?
    .factory_sector0;
    validate_factory_sector0_for_total(&resolved, live_ffx_sectors)?;
    Ok((resolved, false))
}

fn preflight_p1_for_grow(p1_dev: &Path, factory_p1_bytes: u64) -> Result<(), OptionA2Error> {
    let (vol, _rep, _used) = inspect_relfs_volume_ro(p1_dev)?;
    let block_size = u64::from(vol.master.block_size.bytes());
    if factory_p1_bytes == 0 || !factory_p1_bytes.is_multiple_of(block_size) {
        return Err(OptionA2Error::SafetyInterlock(format!(
            "factory p1 size ({factory_p1_bytes} B) is not aligned to RelFS block size ({block_size} B)"
        )));
    }
    if vol.master.volume_bytes() > factory_p1_bytes {
        return Err(OptionA2Error::SafetyInterlock(format!(
            "current RelFS volume ({} B) exceeds factory p1 size ({factory_p1_bytes} B)",
            vol.master.volume_bytes()
        )));
    }
    if vol.block_owners().any(|o| o == BlockOwner::FreePending) {
        return Err(OptionA2Error::SafetyInterlock(
            "RelFS volume has unresolved pending-free extents; refusing grow".to_string(),
        ));
    }
    Ok(())
}

fn grow_and_verify_p1_exact<O: PathAOps>(
    ops: &mut O,
    p1_dev: &Path,
    factory_p1_bytes: u64,
) -> Result<u64, OptionA2Error> {
    let current_vol_bytes = {
        let (vol, _rep, _used) = inspect_relfs_volume_ro(p1_dev)?;
        if vol.backing_size_bytes != factory_p1_bytes {
            return Err(OptionA2Error::IntegrityMismatch(format!(
                "post-MBR p1 backing size ({} B) != factory p1 size ({factory_p1_bytes} B)",
                vol.backing_size_bytes
            )));
        }
        vol.master.volume_bytes()
    };

    ops.on_progress(PathAProgressPhase::RestoringMazda, 22, RESTORE_ETA_SHORT);
    if current_vol_bytes < factory_p1_bytes {
        let grow_opts = ResizeOptions {
            dry_run: false,
            record_write_log: false,
            no_truncate: true,
        };
        let _ = grow_volume_with_progress(p1_dev, factory_p1_bytes, &grow_opts, |p| {
            let pct = map_relrs_progress(22, 70, p);
            ops.on_progress(PathAProgressPhase::RestoringMazda, pct, RESTORE_ETA_SHORT);
        })
        .map_err(|e| map_relrs_error("RelFS in-place grow failed", e))?;
    }
    ops.on_progress(PathAProgressPhase::Verifying, 72, RESTORE_ETA_SHORT);

    let (verified_vol, verified_report, _used) = inspect_relfs_volume_ro(p1_dev)?;
    if verified_vol.backing_size_bytes != verified_vol.master.volume_bytes()
        || verified_vol.master.volume_bytes() != factory_p1_bytes
    {
        return Err(OptionA2Error::IntegrityMismatch(format!(
            "post-grow RelFS 1:1 geometry mismatch: backing={} B, MAST={} B, factory={} B",
            verified_vol.backing_size_bytes,
            verified_vol.master.volume_bytes(),
            factory_p1_bytes
        )));
    }
    Ok(u64::from(verified_report.live_data_blocks)
        .saturating_add(u64::from(verified_report.live_metadata_blocks)))
}

/// Execute true Zero-USB `~40 s` Restore Factory via `relrs` in-place CoW grow (`INV-05`).
pub fn execute_path_a_uninstall<O: PathAOps>(
    ops: &mut O,
    opts: &PathAUninstallOptions,
) -> Result<PathAUninstallReport, OptionA2Error> {
    ops.on_progress(PathAProgressPhase::Preparing, 0, None);
    let geom = ops.disk_geometry();
    let cur_mbr = ops.read_mbr()?;
    let (raw_factory_mbr, factory_mbr, mbr_already_factory) =
        resolve_factory_mbr_in_ram(&cur_mbr, ops.p3_dir(), geom)?;
    let (factory_s0, preserved_live_factory_sector0) = resolve_factory_sector0_in_ram(ops, opts)?;
    let factory_p1_bytes = factory_mbr
        .p1
        .size_bytes(geom.sector_size)
        .map_err(|e| OptionA2Error::SafetyInterlock(e.to_string()))?;

    // Step 0 (Preflight, 0 writes): unmount p1, verify RelFS health & /dev/ffx00 Stock hash.
    ops.unmount_p1_if_mounted()?;
    let p1_dev = ops.p1_dev_path().to_path_buf();
    preflight_p1_for_grow(&p1_dev, factory_p1_bytes)?;
    let _ = revert_to_factory_from_bytes(
        ops.ffx00_path(),
        &factory_s0,
        &RevertOptions {
            expected_stock_sha256: opts.expected_stock_sha256,
            restore_erased_fill: false,
            boot1_path: None,
            scrub_boot1: false,
            dry_run: true,
            auth: ops.write_auth(),
        },
    )?;

    ops.unmount_p3_and_p4()?;
    ops.mark_car_writes_started();

    // STEP 1 (INV-05): Atomically restore `/dev/ffx00` Sector 0 ONLY (< 5 ms, no-op if already
    // `FactoryStock`) BEFORE removing `p3`/`p4` from the MBR! From this instant onward, IBC always
    // boots native Stock Mazda Connect straight off `/dev/ffx00` + `/dev/ffx01p1`, preventing any
    // power cut from landing in Stage 1 with `-ENOENT` on `p3`/`p4`.
    ops.on_progress(PathAProgressPhase::UpdatingBootloader, 8, RESTORE_ETA_SHORT);
    revert_to_factory_from_bytes(
        ops.ffx00_path(),
        &factory_s0,
        &RevertOptions {
            expected_stock_sha256: opts.expected_stock_sha256,
            restore_erased_fill: false,
            boot1_path: None,
            scrub_boot1: false,
            dry_run: false,
            auth: ops.write_auth(),
        },
    )?;

    // STEP 2 (MBR-before-grow): Restore exact factory 2-partition MBR (`p1` expanded back to
    // exact factory sector count, `p2` bit-exact immutable, `p3`/`p4` deleted) + partition sync!
    ops.on_progress(PathAProgressPhase::UpdatingStorage, 15, RESTORE_ETA_SHORT);
    if !mbr_already_factory {
        ops.write_mbr_and_verify(&raw_factory_mbr)?;
    }
    ops.on_progress(PathAProgressPhase::UpdatingStorage, 20, RESTORE_ETA_SHORT);

    // STEP 3: Grow `p1` in place via `relrs` CoW grow + strict 1:1 `Volume::open` check.
    let p1_live_blocks = grow_and_verify_p1_exact(ops, &p1_dev, factory_p1_bytes)?;

    // STEP 4: Scrub `/dev/ffx00` tail strictly past live `stock_protected_end_excl` (Sector 0
    // already matches `factory_s0`) and scrub `mmcblk0boot1` back to `boot1_factory_fill` +
    // unconditionally restore `EXT_CSD[179] = 0`.
    ops.on_progress(PathAProgressPhase::Finalizing, 82, RESTORE_ETA_SHORT);
    revert_to_factory_from_bytes(
        ops.ffx00_path(),
        &factory_s0,
        &RevertOptions {
            expected_stock_sha256: opts.expected_stock_sha256,
            restore_erased_fill: true,
            boot1_path: None,
            scrub_boot1: false,
            dry_run: false,
            auth: ops.write_auth(),
        },
    )?;

    ops.on_progress(PathAProgressPhase::Finalizing, 92, None);
    let mut boot1_scrubbed = false;
    if let Some(b1) = ops.boot1_path() {
        let _ = scrub_boot1_to_factory_fill(b1, None, ops.write_auth().allow_regular_file, false)?;
        boot1_scrubbed = true;
    }

    ops.on_progress(PathAProgressPhase::Done, 100, None);
    Ok(PathAUninstallReport {
        resumed_from_partial: mbr_already_factory,
        p1_volume_bytes: factory_p1_bytes,
        p1_live_blocks,
        restored_mbr_sha256: Sha256::hash_bytes(&raw_factory_mbr),
        restored_sector0_sha256: Sha256::hash_bytes(&factory_s0),
        boot1_scrubbed,
        preserved_live_factory_sector0,
    })
}
