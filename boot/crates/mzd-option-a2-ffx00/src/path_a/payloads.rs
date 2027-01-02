// SPDX-License-Identifier: GPL-3.0-or-later
//! `.mzd` OS bundle payload validation, `relrs` read-only install preflight, `p4` crash-recovery
//! swap reconciliation, cmdline sanitization, and filesystem durability helpers.

use super::{OsSwapRecovery, PathAInstallOptions, PathAOps, map_relrs_error};
use crate::mzf1::{
    ensure_mzf1_anchor, read_mzb1_guarded, read_mzf1_anchor, refresh_mzf1_anchor_from_live_stock,
};
use crate::sha256::{Digest, Sha256};
use crate::tar_stream::{MAX_CPIO_ZST_COMPRESSED_BYTES, verify_cpio_zst_reader};
use crate::{
    ARM_ZIMAGE_MAGIC_LE, ARM_ZIMAGE_MAGIC_OFFSET, FDT_MAGIC_BE, OptionA2Error, SECTOR_SIZE,
};
use mzd_boot_layout::mzb1::MZB1_STAGE1_ABI_V2;
use mzd_boot_layout::mzd1::MZD1_MAX_BYTES;
use mzd_boot_layout::os_meta::{
    OS_DIR_REL_PATH, OS_NEXT_DIR_REL_PATH, OS_PREV_DIR_REL_PATH, load_os_meta,
};
use mzd_boot_layout::two_stage_mbr::{
    TwoStageInstallPlan, TwoStageMbrLayout, parse_two_stage_mbr_sector, plan_two_stage_install,
    reconstruct_factory_mbr_sector_from_two_stage,
};
use mzd_boot_layout::{MIB, parse_factory_mbr_sector};
use mzd_boot_menu::mzd_boot_kexec::kexec::{
    KexecError, MAX_LINUX_DTB_BYTES, MAX_LINUX_INITRD_BYTES, MzdBundleReader,
};
use mzd_boot_menu::mzd_boot_kexec::zimage::MAX_ZIMAGE_BYTES;
use relrs::resize::{ResizeOptions, grow_volume, shrink_volume};
use relrs::volume::Volume;
use std::fs;
use std::path::Path;
use std::sync::atomic::AtomicBool;

/// Maximum compressed `boot/recovery.cpio.*` size (`12 MiB`).
pub(super) const MAX_RECOVERY_OVERLAY_BYTES: u64 = 12 * 1024 * 1024;

pub(super) enum BundleStreamErr {
    Kexec(KexecError),
    A2(OptionA2Error),
}

impl From<KexecError> for BundleStreamErr {
    fn from(e: KexecError) -> Self {
        Self::Kexec(e)
    }
}

impl BundleStreamErr {
    pub(super) fn into_a2(self) -> OptionA2Error {
        match self {
            Self::Kexec(e) => map_kexec_error(e),
            Self::A2(e) => e,
        }
    }
}

pub(super) fn map_kexec_error(e: KexecError) -> OptionA2Error {
    match e {
        KexecError::IntegrityMismatch(m) => OptionA2Error::IntegrityMismatch(m),
        KexecError::Io(m) => OptionA2Error::Io(m),
        other => OptionA2Error::InvalidInput(other.to_string()),
    }
}

pub(super) fn open_mzd_bundle(bundle_path: &Path) -> Result<MzdBundleReader, OptionA2Error> {
    MzdBundleReader::open(bundle_path).map_err(map_kexec_error)
}

pub(super) fn read_verified_mzd_entry(
    reader: &mut MzdBundleReader,
    rel: &str,
    expected: Digest,
    max_bytes: u64,
    label: &str,
) -> Result<Vec<u8>, OptionA2Error> {
    let never_cancel = AtomicBool::new(false);
    let buf = reader
        .read_entry_bounded(rel, max_bytes, &never_cancel)
        .map_err(map_kexec_error)?;
    let actual = Sha256::hash_bytes(&buf);
    if actual != expected {
        return Err(OptionA2Error::IntegrityMismatch(format!(
            "{label} SHA-256 mismatch (expected {expected}, got {actual})"
        )));
    }
    Ok(buf)
}

/// Sanitize an installed OS `cmdline` file written to `p4:/mzd-boot/os/boot/cmdline`:
/// removes transient Live-USB, PID-1, and bootloader handoff tokens.
pub fn sanitize_two_stage_slot_cmdline(raw: &str) -> String {
    raw.split_whitespace()
        .filter(|tok| {
            !tok.is_empty()
                && tok.bytes().all(|b| (0x21..=0x7e).contains(&b))
                && !tok.starts_with("mzd_boot.live_usb=")
                && !tok.starts_with("mzd_boot.stock_pid1=")
                && !tok.starts_with("mzd_boot.skip_p3=")
                && !tok.starts_with("mzd_boot.confirm_install=")
                && !tok.starts_with("mzd_boot.initial_screen=")
                && !tok.starts_with("mzd_boot.stage1_")
                && !tok.starts_with("mzd_boot.slot=")
                && !tok.starts_with("mzd_boot.target=")
                && !tok.starts_with("mzd_boot.attempt=")
                && !tok.starts_with("rdinit=")
        })
        .collect::<Vec<_>>()
        .join(" ")
}

pub(super) fn ensure_persist_dirs(root: &Path) -> Result<(), OptionA2Error> {
    for rel in [
        "mzd-boot",
        "mzd-boot/persist",
        "mzd-boot/persist/bluetooth",
        "mzd-boot/persist/carplay",
        "mzd-boot/persist/mzd",
        "mzd-boot/persist/shaders",
        "mzd-boot/persist/init",
    ] {
        fs::create_dir_all(root.join(rel))
            .map_err(|e| OptionA2Error::Io(format!("create {rel}: {e}")))?;
    }
    Ok(())
}

pub(super) fn sync_dir_durable(dir: &Path) {
    if let Ok(d) = fs::File::open(dir) {
        let _ = d.sync_all();
    }
}

pub(super) fn sync_os_partition_durable(mzd_boot_dir: &Path) {
    sync_dir_durable(mzd_boot_dir);
    #[cfg(target_os = "linux")]
    crate::pid1_helper::linux_sys::sync_all_filesystems();
}

fn is_complete_os_dir(dir: &Path) -> bool {
    let Ok(md) = fs::symlink_metadata(dir) else {
        return false;
    };
    if md.file_type().is_symlink() || !md.file_type().is_dir() {
        return false;
    }
    load_os_meta(&dir.join("meta.toml")).is_ok()
        && dir.join("boot/zImage").is_file()
        && dir.join("boot/board.dtb").is_file()
        && dir.join("rootfs").is_dir()
}

pub(super) fn remove_dir_or_file_nofollow(path: &Path) -> Result<bool, OptionA2Error> {
    match fs::symlink_metadata(path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(OptionA2Error::Io(format!("lstat {}: {e}", path.display()))),
        Ok(md) => {
            if md.file_type().is_symlink() || md.file_type().is_file() {
                fs::remove_file(path)
                    .map_err(|e| OptionA2Error::Io(format!("unlink {}: {e}", path.display())))?;
            } else {
                fs::remove_dir_all(path)
                    .map_err(|e| OptionA2Error::Io(format!("rm -rf {}: {e}", path.display())))?;
            }
            Ok(true)
        }
    }
}

/// Crash-recovery reconciliation for interrupted single-slot atomic OS updates (`os.next` / `os.prev`).
pub fn recover_interrupted_os_swap(p4_dir: &Path) -> Result<OsSwapRecovery, OptionA2Error> {
    let mzd_boot = p4_dir.join("mzd-boot");
    let os_dir = p4_dir.join(OS_DIR_REL_PATH);
    let os_next = p4_dir.join(OS_NEXT_DIR_REL_PATH);
    let os_prev = p4_dir.join(OS_PREV_DIR_REL_PATH);

    let has_next = fs::symlink_metadata(&os_next).is_ok();
    let has_prev = fs::symlink_metadata(&os_prev).is_ok();
    if !has_next && !has_prev {
        return Ok(OsSwapRecovery::NoOp);
    }

    if is_complete_os_dir(&os_dir) {
        let mut cleaned = false;
        cleaned |= remove_dir_or_file_nofollow(&os_next)?;
        cleaned |= remove_dir_or_file_nofollow(&os_prev)?;
        if cleaned {
            sync_dir_durable(&mzd_boot);
            return Ok(OsSwapRecovery::CleanedStaleTemp);
        }
        return Ok(OsSwapRecovery::NoOp);
    }

    if is_complete_os_dir(&os_next) {
        remove_dir_or_file_nofollow(&os_dir)?;
        fs::rename(&os_next, &os_dir).map_err(|e| {
            OptionA2Error::Io(format!(
                "recover rename {} -> {}: {e}",
                os_next.display(),
                os_dir.display()
            ))
        })?;
        sync_os_partition_durable(&mzd_boot);
        let _ = remove_dir_or_file_nofollow(&os_prev)?;
        sync_dir_durable(&mzd_boot);
        return Ok(OsSwapRecovery::CompletedForwardSwap);
    }

    if is_complete_os_dir(&os_prev) {
        remove_dir_or_file_nofollow(&os_dir)?;
        remove_dir_or_file_nofollow(&os_next)?;
        fs::rename(&os_prev, &os_dir).map_err(|e| {
            OptionA2Error::Io(format!(
                "rollback rename {} -> {}: {e}",
                os_prev.display(),
                os_dir.display()
            ))
        })?;
        sync_os_partition_durable(&mzd_boot);
        return Ok(OsSwapRecovery::RolledBackToPrev);
    }

    let mut cleaned = false;
    cleaned |= remove_dir_or_file_nofollow(&os_next)?;
    cleaned |= remove_dir_or_file_nofollow(&os_prev)?;
    if cleaned {
        sync_dir_durable(&mzd_boot);
        Ok(OsSwapRecovery::CleanedStaleTemp)
    } else {
        Ok(OsSwapRecovery::NoOp)
    }
}

pub(super) fn classify_stage2_overlay_filename(
    bytes: &[u8],
) -> Result<&'static str, OptionA2Error> {
    match mzd_boot_layout::SlotInitramfsFormat::classify_magic(bytes) {
        Some(mzd_boot_layout::SlotInitramfsFormat::Gzip) => Ok("stage2-overlay.cpio.gz"),
        Some(mzd_boot_layout::SlotInitramfsFormat::NewcCpio) => Ok("stage2-overlay.cpio"),
        _ => Err(OptionA2Error::InvalidInput(
            "Boot Menu / Recovery image must be gzip (1f 8b) or uncompressed newc CPIO (070701/070702)"
                .to_string(),
        )),
    }
}

pub(super) fn classify_slot_initramfs_filename(
    bytes: &[u8],
) -> Result<&'static str, OptionA2Error> {
    mzd_boot_layout::SlotInitramfsFormat::classify_magic(bytes)
        .map(mzd_boot_layout::SlotInitramfsFormat::os_boot_filename)
        .ok_or_else(|| {
            OptionA2Error::InvalidInput(
                "boot initramfs missing lz4-legacy (02 21 4c 18), zstd (28 b5 2f fd), gzip (1f 8b), or newc CPIO magic"
                    .to_string(),
            )
        })
}

pub(super) fn validate_zimage_bytes(bytes: &[u8], label: &str) -> Result<(), OptionA2Error> {
    if bytes.len() < 0x30
        || bytes[ARM_ZIMAGE_MAGIC_OFFSET..ARM_ZIMAGE_MAGIC_OFFSET + 4] != ARM_ZIMAGE_MAGIC_LE
    {
        return Err(OptionA2Error::InvalidInput(format!(
            "{label} missing ARM32 zImage magic (0x016f2818 @ 0x24)"
        )));
    }
    let start = u32::from_le_bytes(bytes[0x28..0x2c].try_into().unwrap());
    let end = u32::from_le_bytes(bytes[0x2c..0x30].try_into().unwrap());
    if end <= start || (end - start) as usize > bytes.len() {
        return Err(OptionA2Error::InvalidInput(format!(
            "{label} invalid zImage bounds (_start={start}, _end={end}, len={})",
            bytes.len()
        )));
    }
    Ok(())
}

pub(super) fn validate_dtb_bytes(bytes: &[u8], label: &str) -> Result<(), OptionA2Error> {
    if bytes.len() < 40 || bytes[0..4] != FDT_MAGIC_BE {
        return Err(OptionA2Error::InvalidInput(format!(
            "{label} missing FDT magic (0xd00dfeed)"
        )));
    }
    let totalsize = u32::from_be_bytes(bytes[4..8].try_into().unwrap()) as usize;
    if totalsize < 40 || totalsize > bytes.len() {
        return Err(OptionA2Error::InvalidInput(format!(
            "{label} truncated FDT (totalsize={totalsize}, len={})",
            bytes.len()
        )));
    }
    Ok(())
}

/// Strictly read-only upfront verification of an `.mzd` OS bundle required for first-time
/// install: verifies `boot/loader.bin` (`MZD1` ABI >= 2), `boot/recovery.cpio.*`, `os/zImage`,
/// `os/board.dtb`, optional `boot/early-init.cpio.*`, and stream-verifies `os/initramfs.cpio.*`
/// directly from the ZIP with zero temp files or full-initramfs RAM buffering.
fn validate_mzd_bundle_for_first_time_install(bundle_path: &Path) -> Result<String, OptionA2Error> {
    let mut reader = open_mzd_bundle(bundle_path)?;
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
    let (Some(ir_rel), Some(ir_sha)) = (manifest.initramfs.as_ref(), manifest.sha256.initramfs)
    else {
        return Err(OptionA2Error::InvalidInput(
            "OS bundle missing OS rootfs archive (os/initramfs.cpio.*)".to_string(),
        ));
    };

    let s1 = read_verified_mzd_entry(
        &mut reader,
        s1_rel.as_str(),
        s1_sha,
        MZD1_MAX_BYTES as u64,
        "bootloader loader.bin",
    )?;
    let s1_hdr = mzd_boot_layout::mzd1::parse_and_verify_mzd1(&s1)
        .map_err(|e| OptionA2Error::IntegrityMismatch(format!("bootloader MZD1 verify: {e}")))?;
    if u32::from(s1_hdr.abi_ver) < MZB1_STAGE1_ABI_V2 {
        return Err(OptionA2Error::InvalidInput(format!(
            "bootloader ABI v{} is too old for MZB1 v2 (requires abi_ver >= {MZB1_STAGE1_ABI_V2})",
            s1_hdr.abi_ver
        )));
    }

    let ov = read_verified_mzd_entry(
        &mut reader,
        ov_rel.as_str(),
        ov_sha,
        MAX_RECOVERY_OVERLAY_BYTES,
        "Boot Menu / Recovery image",
    )?;
    let _ = classify_stage2_overlay_filename(&ov)?;

    let k = read_verified_mzd_entry(
        &mut reader,
        manifest.kernel.as_str(),
        manifest.sha256.kernel,
        MAX_ZIMAGE_BYTES as u64,
        "OS zImage",
    )?;
    validate_zimage_bytes(&k, "OS zImage")?;

    let d = read_verified_mzd_entry(
        &mut reader,
        manifest.dtb.as_str(),
        manifest.sha256.dtb,
        MAX_LINUX_DTB_BYTES as u64,
        "OS board.dtb",
    )?;
    validate_dtb_bytes(&d, "OS board.dtb")?;

    if let (Some(ei_rel), Some(ei_sha)) = (
        manifest.slot_initramfs.as_ref(),
        manifest.sha256.slot_initramfs,
    ) {
        let ei = read_verified_mzd_entry(
            &mut reader,
            ei_rel.as_str(),
            ei_sha,
            MAX_LINUX_INITRD_BYTES as u64,
            "early-init image",
        )?;
        let _ = classify_slot_initramfs_filename(&ei)?;
    }

    reader
        .with_entry_reader(ir_rel.as_str(), MAX_CPIO_ZST_COMPRESSED_BYTES, |r, sz| {
            verify_cpio_zst_reader(r, sz, ir_rel.as_str(), Some(ir_sha))
                .map(|_| ())
                .map_err(BundleStreamErr::A2)
        })
        .map_err(BundleStreamErr::into_a2)?;

    Ok(manifest.name)
}

/// Check if `p3:/mzd-boot/factory/` contains **exactly one** `stage2-overlay.{cpio.gz,cpio}`
/// file (no stale alternate-extension sibling left behind by an interrupted `.cpio.gz <-> .cpio`
/// transition) and its SHA-256 matches `expected_sha256` (strictly read-only — lets Recovery
/// avoid unnecessary RW remount of `p3`).
pub fn p3_stage2_overlay_matches_sha256(p3_dir: &Path, expected_sha256: Digest) -> bool {
    let factory_dir = p3_dir.join("mzd-boot/factory");
    let gz_path = factory_dir.join("stage2-overlay.cpio.gz");
    let raw_path = factory_dir.join("stage2-overlay.cpio");
    let gz_exists = fs::symlink_metadata(&gz_path).is_ok();
    let raw_exists = fs::symlink_metadata(&raw_path).is_ok();
    let only_path = match (gz_exists, raw_exists) {
        (true, false) => &gz_path,
        (false, true) => &raw_path,
        // Missing OR both siblings coexist (e.g. power cut between write+sync and sibling unlink)
        // -> force refresh so any stale sibling shadowing Stage 1 is cleaned up!
        _ => return false,
    };
    fs::read(only_path).is_ok_and(|bytes| Sha256::hash_bytes(&bytes) == expected_sha256)
}

/// Remove the alternate-extension `stage2-overlay` sibling strictly AFTER the new overlay has
/// been written and synced durably, ignoring only `NotFound` and failing loudly on any other I/O
/// error so a stale `.cpio.gz` can never silently shadow a newer `.cpio`.
pub(super) fn remove_stage2_overlay_sibling(
    factory_dir: &Path,
    target_name: &str,
) -> Result<(), OptionA2Error> {
    let sibling = if target_name == "stage2-overlay.cpio.gz" {
        "stage2-overlay.cpio"
    } else {
        "stage2-overlay.cpio.gz"
    };
    let sibling_path = factory_dir.join(sibling);
    match fs::remove_file(&sibling_path) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(OptionA2Error::Io(format!(
            "remove stale Stage 2 overlay sibling {}: {e}",
            sibling_path.display()
        ))),
    }
}

/// Planned `relrs` action computed strictly read-only during upfront install preflight.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum RelFsInstallAction {
    /// Normal fresh install: `master.volume_bytes() > target_p1_bytes`.
    Shrink,
    /// Power-cut recovery after a prior shrink left `master.volume_bytes() < target_p1_bytes`
    /// while the factory 2-part MBR is still active: grow back up to exact `target_p1_bytes`.
    GrowToTarget,
    /// Power-cut recovery right after `relrs` Block 0 commit: `master.volume_bytes() == target_p1_bytes`.
    AlreadyAtTarget,
}

pub(super) struct UpfrontInstallPreflight {
    pub(super) raw_factory_mbr: [u8; 512],
    pub(super) factory_s0: [u8; 512],
    pub(super) live_stock_sha: Digest,
    pub(super) mzf1_needs_refresh: bool,
    pub(super) installed_layout: TwoStageMbrLayout,
    pub(super) mbr_plan: Option<TwoStageInstallPlan>,
    pub(super) target_p1_bytes: u64,
    pub(super) relfs_action: RelFsInstallAction,
    pub(super) resumed_from_partial: bool,
}

/// Measure live used bytes on `p1_dev_path` strictly via `relrs::volume::Volume::open` +
/// `inspect_report(false)` (NO `relfs.ko` mount of `p1`!), verifying `!vol.has_corrupt_backup_slot`.
pub(super) fn inspect_relfs_volume_ro(
    p1_dev_path: &Path,
) -> Result<(Volume, relrs::volume::InspectReport, u64), OptionA2Error> {
    let mut vol = Volume::open(p1_dev_path)
        .map_err(|e| map_relrs_error(&format!("open RelFS volume {}", p1_dev_path.display()), e))?;
    if vol.has_corrupt_backup_slot {
        return Err(OptionA2Error::IntegrityMismatch(format!(
            "RelFS volume {} has a corrupt backup Metaroot/JMET slot; refusing resize",
            p1_dev_path.display()
        )));
    }
    let report = vol.inspect_report(false).map_err(|e| {
        map_relrs_error(
            &format!("inspect RelFS volume {}", p1_dev_path.display()),
            e,
        )
    })?;
    let live_blocks = u64::from(report.live_data_blocks)
        .checked_add(u64::from(report.live_metadata_blocks))
        .ok_or_else(|| {
            OptionA2Error::IntegrityMismatch("RelFS live block count overflow".into())
        })?;
    let used_bytes = live_blocks
        .checked_mul(u64::from(vol.master.block_size.bytes()))
        .ok_or_else(|| OptionA2Error::IntegrityMismatch("RelFS live byte size overflow".into()))?;
    Ok((vol, report, used_bytes))
}

/// Strictly read-only upfront preflight executed BEFORE ANY WRITE to ANY partition (`p1`, MBR,
/// `p3`, `p4`, `boot1`, `/dev/ffx00`).
///
/// Supports both fresh Bone-Stock cars and idempotent completion after a power cut right after
/// `relrs` Block 0 commit (before MBR update) or right after 4-part MBR commit (before Stage 1
/// Sector 0 commit).
pub(super) fn run_upfront_install_preflight<O: PathAOps>(
    ops: &mut O,
    opts: &PathAInstallOptions,
) -> Result<UpfrontInstallPreflight, OptionA2Error> {
    let _os_name = validate_mzd_bundle_for_first_time_install(&opts.bundle_path)?;
    if ops.p4_dir().is_none() {
        return Err(OptionA2Error::InvalidInput(
            "4-partition install requires ops.p4_dir()".to_string(),
        ));
    }
    let boot1 = ops
        .boot1_path()
        .ok_or_else(|| {
            OptionA2Error::SafetyInterlock(
                "install requires /dev/mmcblk0boot1 for MZB1 + MZF1".to_string(),
            )
        })?
        .to_path_buf();

    // Ensure p1 is unmounted before inspecting raw block device via relrs.
    ops.unmount_p1_if_mounted()?;

    // Verify /dev/ffx00 Sector 0 is valid FactoryStock (never overwrite an already-installed Stage 1
    // via first-time install!) and hash live protected Stock sectors strictly read-only upfront.
    let opened_ffx = crate::ffx_io::open_target(ops.ffx00_path(), false, None)?;
    let mut factory_s0 = [0u8; SECTOR_SIZE];
    crate::ffx_io::read_exact_at_offset(&opened_ffx.file, &mut factory_s0, 0)?;
    let (_tbl, ffx_layout) =
        crate::validate_factory_sector0_for_total(&factory_s0, opened_ffx.total_sectors)?;
    let live_stock_sha = crate::ffx_io::hash_stock_protected_range(
        &opened_ffx.file,
        ffx_layout.stock_protected_end_excl,
    )?;
    drop(opened_ffx);
    if let Some(expected) = opts.expected_stock_sha256
        && live_stock_sha != expected
    {
        return Err(OptionA2Error::IntegrityMismatch(format!(
            "Stock protected sectors 1..={} SHA-256 mismatch before install: got {live_stock_sha}, expected {expected}",
            ffx_layout.stock_protected_last_sector_incl()
        )));
    }

    let geom = ops.disk_geometry();
    let cur_mbr = ops.read_mbr()?;
    let p1_dev = ops.p1_dev_path().to_path_buf();

    // Path 1: Factory 2-partition MBR (fresh Bone-Stock install OR power-cut right after relrs
    // Block 0 commit before 4-part MBR commit).
    if let Ok(factory_mbr) = parse_factory_mbr_sector(&cur_mbr, geom) {
        return preflight_factory_mbr_install(
            ops,
            &boot1,
            &p1_dev,
            cur_mbr,
            factory_mbr,
            factory_s0,
            live_stock_sha,
            geom,
            opts,
        );
    }

    // Path 2: Power cut AFTER 4-part MBR commit BEFORE Stage 1 Sector 0 commit!
    if let Ok(installed) = parse_two_stage_mbr_sector(&cur_mbr, geom) {
        return preflight_partial_two_stage_mbr_install(
            ops,
            &boot1,
            &p1_dev,
            &cur_mbr,
            installed,
            factory_s0,
            live_stock_sha,
            geom,
            opts,
        );
    }

    Err(OptionA2Error::SafetyInterlock(
        "unrecognized eMMC MBR partition layout; refusing first-time install".to_string(),
    ))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Mzf1PreflightState {
    Absent,
    MatchesLive,
    NeedsRefresh,
}

/// Strictly read-only preflight inspection of `MZF1` on `boot1` BEFORE any mutation to `p1`/MBR.
/// Always runs a dry-run (`ensure_mzf1_anchor` or `refresh_mzf1_anchor_from_live_stock`) so
/// corrupt/torn non-blank `0x00400`/`0x00C00` bytes, disagreeing slots, or disallowed `boot1`
/// targets fail closed upfront with zero writes instead of late inside Step 5.
fn preflight_check_mzf1_state(
    boot1: &Path,
    factory_s0: &[u8; SECTOR_SIZE],
    live_stock_sha: Digest,
    allow_regular_file: bool,
) -> Result<Mzf1PreflightState, OptionA2Error> {
    match read_mzf1_anchor(boot1) {
        Ok(None) => {
            let _ =
                ensure_mzf1_anchor(boot1, factory_s0, live_stock_sha, allow_regular_file, true)?;
            Ok(Mzf1PreflightState::Absent)
        }
        Ok(Some(loaded)) => {
            if loaded.anchor.factory_sector0 == *factory_s0
                && loaded.anchor.stock_protected_sha256 == live_stock_sha
            {
                let _ = ensure_mzf1_anchor(
                    boot1,
                    factory_s0,
                    live_stock_sha,
                    allow_regular_file,
                    true,
                )?;
                Ok(Mzf1PreflightState::MatchesLive)
            } else {
                // Stale pre-`.up` MZF1 (e.g. interrupted Restore followed by official `.up`):
                // validate fill-preserving refresh dry-run upfront with zero writes!
                let _ = refresh_mzf1_anchor_from_live_stock(
                    boot1,
                    factory_s0,
                    live_stock_sha,
                    allow_regular_file,
                    true,
                )?;
                Ok(Mzf1PreflightState::NeedsRefresh)
            }
        }
        Err(OptionA2Error::IntegrityMismatch(_)) => {
            // Torn MZF1 refresh where Slot A != Slot B: dry-run validates whether one slot matches
            // live Stock + identical fill (recoverable) and fails closed otherwise!
            let _ = refresh_mzf1_anchor_from_live_stock(
                boot1,
                factory_s0,
                live_stock_sha,
                allow_regular_file,
                true,
            )?;
            Ok(Mzf1PreflightState::NeedsRefresh)
        }
        Err(e) => Err(e),
    }
}

#[allow(clippy::too_many_arguments)]
fn preflight_factory_mbr_install<O: PathAOps>(
    ops: &O,
    boot1: &Path,
    p1_dev: &Path,
    cur_mbr: [u8; 512],
    factory_mbr: mzd_boot_layout::FactoryMbrLayout,
    factory_s0: [u8; 512],
    live_stock_sha: Digest,
    geom: mzd_boot_layout::DiskGeometry,
    opts: &PathAInstallOptions,
) -> Result<UpfrontInstallPreflight, OptionA2Error> {
    crate::preflight::verify_boot1_clean_canvas(boot1, true)?;
    let mzf1_needs_refresh = preflight_check_mzf1_state(
        boot1,
        &factory_s0,
        live_stock_sha,
        ops.write_auth().allow_regular_file,
    )? == Mzf1PreflightState::NeedsRefresh;
    let (vol, _report, used_p1_bytes) = inspect_relfs_volume_ro(p1_dev)?;
    let block_size = u64::from(vol.master.block_size.bytes());
    let plan = plan_two_stage_install(&factory_mbr, used_p1_bytes.max(block_size), &opts.policy)
        .map_err(|e| OptionA2Error::SafetyInterlock(e.to_string()))?;
    let target_p1_bytes = plan
        .installed
        .p1
        .size_bytes(geom.sector_size)
        .map_err(|e| OptionA2Error::SafetyInterlock(e.to_string()))?;
    if target_p1_bytes == 0
        || !target_p1_bytes.is_multiple_of(block_size)
        || target_p1_bytes != plan.installed.p1.sector_count.saturating_mul(512)
    {
        return Err(OptionA2Error::SafetyInterlock(format!(
            "computed p1 target ({target_p1_bytes} B / {} sectors) is not aligned to RelFS block size ({block_size} B)",
            plan.installed.p1.sector_count
        )));
    }

    let current_vol_bytes = vol.master.volume_bytes();
    drop(vol);

    let dry_opts = ResizeOptions {
        dry_run: true,
        record_write_log: false,
        no_truncate: true,
    };
    let (relfs_action, resumed_from_partial) = if current_vol_bytes > target_p1_bytes {
        // Mandatory dry-run shrink BEFORE any write to any partition!
        let _ = shrink_volume(p1_dev, target_p1_bytes, &dry_opts)
            .map_err(|e| map_relrs_error("RelFS shrink preflight dry-run failed", e))?;
        (RelFsInstallAction::Shrink, false)
    } else if current_vol_bytes == target_p1_bytes {
        (RelFsInstallAction::AlreadyAtTarget, true)
    } else {
        // Power cut after a prior shrink left MAST slightly smaller than recomputed target
        // while factory 2-part MBR is still active: verify grow back up to exact target_p1_bytes.
        let _ = grow_volume(p1_dev, target_p1_bytes, &dry_opts)
            .map_err(|e| map_relrs_error("RelFS align-grow preflight dry-run failed", e))?;
        (RelFsInstallAction::GrowToTarget, true)
    };

    Ok(UpfrontInstallPreflight {
        raw_factory_mbr: cur_mbr,
        factory_s0,
        live_stock_sha,
        mzf1_needs_refresh,
        installed_layout: plan.installed,
        mbr_plan: Some(plan),
        target_p1_bytes,
        relfs_action,
        resumed_from_partial,
    })
}

#[allow(clippy::too_many_arguments)]
fn preflight_partial_two_stage_mbr_install<O: PathAOps>(
    ops: &O,
    boot1: &Path,
    p1_dev: &Path,
    cur_mbr: &[u8; 512],
    installed: mzd_boot_layout::two_stage_mbr::TwoStageMbrLayout,
    factory_s0: [u8; 512],
    live_stock_sha: Digest,
    geom: mzd_boot_layout::DiskGeometry,
    opts: &PathAInstallOptions,
) -> Result<UpfrontInstallPreflight, OptionA2Error> {
    let raw_factory_mbr = reconstruct_factory_mbr_sector_from_two_stage(cur_mbr, geom)
        .map_err(|e| OptionA2Error::SafetyInterlock(e.to_string()))?;
    let target_p1_bytes = installed
        .p1
        .size_bytes(geom.sector_size)
        .map_err(|e| OptionA2Error::SafetyInterlock(e.to_string()))?;
    let min_p1_bytes = opts.policy.min_p1_mib.saturating_mul(MIB);
    if target_p1_bytes < min_p1_bytes {
        return Err(OptionA2Error::SafetyInterlock(format!(
            "existing shrunk p1 ({target_p1_bytes} B) is below required regional floor ({min_p1_bytes} B)"
        )));
    }

    // Strictly verify `boot1`: accept cleanly blank `0x00`/`0xFF` OR an already-written `MZB1 v2`
    // whose `p3`/`p4` geometry matches `installed` (plus valid/refreshable `MZF1`). Propagate any
    // non-`SafetyInterlock` I/O or validation error loudly instead of swallowing it!
    let allow_regular = ops.write_auth().allow_regular_file;
    let boot1_blank = match crate::preflight::verify_boot1_clean_canvas(boot1, false) {
        Ok(_) => true,
        Err(OptionA2Error::SafetyInterlock(_)) => false,
        Err(e) => return Err(e),
    };
    let mzf1_needs_refresh = if boot1_blank {
        let _ = ensure_mzf1_anchor(boot1, &factory_s0, live_stock_sha, allow_regular, true)?;
        false
    } else {
        // Still enforce boot1 >= 512 KiB and no unrecognized non-MZB1/MZF1 garbage!
        crate::preflight::verify_boot1_clean_canvas(boot1, true)?;
        let mzb1 = read_mzb1_guarded(boot1, allow_regular)?;
        if let Some(ref arb) = mzb1 {
            let geom_matches = arb.block.p3_start_lba == installed.p3.start_sector
                && arb.block.p3_sectors == installed.p3.sector_count
                && arb.block.p4_start_lba == installed.p4.start_sector
                && arb.block.p4_sectors == installed.p4.sector_count;
            if !geom_matches {
                return Err(OptionA2Error::SafetyInterlock(format!(
                    "boot1 MZB1 geometry (p3={}..+{}, p4={}..+{}) does not match partial 4-partition MBR (p3={}..+{}, p4={}..+{})",
                    arb.block.p3_start_lba,
                    arb.block.p3_sectors,
                    arb.block.p4_start_lba,
                    arb.block.p4_sectors,
                    installed.p3.start_sector,
                    installed.p3.sector_count,
                    installed.p4.start_sector,
                    installed.p4.sector_count,
                )));
            }
        }
        let mzf1_state =
            preflight_check_mzf1_state(boot1, &factory_s0, live_stock_sha, allow_regular)?;
        if mzb1.is_none() && mzf1_state == Mzf1PreflightState::Absent {
            return Err(OptionA2Error::SafetyInterlock(
                "boot1 contains unexpected non-factory data on partial 4-partition MBR".to_string(),
            ));
        }
        mzf1_state == Mzf1PreflightState::NeedsRefresh
    };

    let (vol, _report, _used) = inspect_relfs_volume_ro(p1_dev)?;
    if vol.backing_size_bytes != vol.master.volume_bytes()
        || vol.master.volume_bytes() != target_p1_bytes
    {
        return Err(OptionA2Error::IntegrityMismatch(format!(
            "partial 4-partition MBR p1 geometry mismatch: backing={} B, MAST={} B, MBR={} B",
            vol.backing_size_bytes,
            vol.master.volume_bytes(),
            target_p1_bytes
        )));
    }
    Ok(UpfrontInstallPreflight {
        raw_factory_mbr,
        factory_s0,
        live_stock_sha,
        mzf1_needs_refresh,
        installed_layout: installed,
        mbr_plan: None,
        target_p1_bytes,
        relfs_action: RelFsInstallAction::AlreadyAtTarget,
        resumed_from_partial: true,
    })
}
