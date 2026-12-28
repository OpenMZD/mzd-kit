// SPDX-License-Identifier: GPL-3.0-or-later
//! Two-Stage payload magic/header validation, `p4` crash-recovery swap reconciliation, cmdline
//! sanitization, and filesystem durability helpers.

use super::{OsSwapRecovery, PathAInstallOptions, PathAOps, TwoStagePayloadSpec, read_prefix_512};
use crate::sha256::{Digest, Sha256};
use crate::tar_stream::measure_dir_tree;
use crate::{
    ARM_ZIMAGE_MAGIC_LE, ARM_ZIMAGE_MAGIC_OFFSET, FDT_MAGIC_BE, OptionA2Error, SECTOR_SIZE,
};
use mzd_boot_layout::mzb1::MZB1_STAGE1_ABI_V2;
use mzd_boot_layout::os_meta::{
    OS_DIR_REL_PATH, OS_NEXT_DIR_REL_PATH, OS_PREV_DIR_REL_PATH, load_os_meta,
};
use mzd_boot_layout::parse_factory_mbr_sector;
use mzd_boot_layout::two_stage_mbr::plan_two_stage_install;
use std::fs;
use std::path::Path;

/// Sanitize a Two-Stage OS `cmdline` file written to `p4:/mzd-boot/os/boot/cmdline`:
/// removes transient Live-USB, PID-1, and Stage 1 handoff tokens (Stage 1 appends fresh
/// `mzd_boot.stage1_*` and `mzd_boot.target=os` tokens dynamically at boot).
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
///
/// Safe to invoke on Stage 2 startup (once `p4` is mounted RW) AND immediately before every update:
/// - If `os/` is complete and stale `os.next` or `os.prev` exists: removes stale temp dirs.
/// - If `os/` is missing/incomplete and `os.next/` is complete (power cut between the 2 renames):
///   finishes `rename(os.next -> os)` + `fsync(mzd-boot)` and removes `os.prev`.
/// - If `os/` is missing/incomplete, `os.next/` is incomplete, and `os.prev/` is complete:
///   restores `rename(os.prev -> os)` + `fsync(mzd-boot)` and removes incomplete `os.next`.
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
            "stage2-overlay must be gzip (1f 8b) or uncompressed newc CPIO (070701/070702)"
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
                "slot initramfs missing lz4-legacy (02 21 4c 18), zstd (28 b5 2f fd), gzip (1f 8b), or newc CPIO magic"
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

pub(super) fn validate_two_stage_payload_upfront(
    ts: &TwoStagePayloadSpec,
) -> Result<(), OptionA2Error> {
    let s1 = fs::read(&ts.stage1_bin_path).map_err(|e| {
        OptionA2Error::Io(format!(
            "read stage1_bin {}: {e}",
            ts.stage1_bin_path.display()
        ))
    })?;
    let s1_hdr = mzd_boot_layout::mzd1::parse_and_verify_mzd1(&s1)
        .map_err(|e| OptionA2Error::IntegrityMismatch(format!("stage1_bin MZD1 verify: {e}")))?;
    if u32::from(s1_hdr.abi_ver) < MZB1_STAGE1_ABI_V2 {
        return Err(OptionA2Error::InvalidInput(format!(
            "stage1_bin ABI v{} is too old for MZB1 v2 single-slot (requires abi_ver >= {MZB1_STAGE1_ABI_V2})",
            s1_hdr.abi_ver
        )));
    }
    if let Some(exp) = ts.expected_stage1_sha256 {
        let actual = Sha256::hash_bytes(&s1);
        if actual != exp {
            return Err(OptionA2Error::IntegrityMismatch(format!(
                "stage1_bin SHA-256 mismatch (expected {exp}, got {actual})"
            )));
        }
    }

    let ov = fs::read(&ts.stage2_overlay_path).map_err(|e| {
        OptionA2Error::Io(format!(
            "read stage2_overlay {}: {e}",
            ts.stage2_overlay_path.display()
        ))
    })?;
    let _ = classify_stage2_overlay_filename(&ov)?;
    if let Some(exp) = ts.expected_stage2_overlay_sha256 {
        let actual = Sha256::hash_bytes(&ov);
        if actual != exp {
            return Err(OptionA2Error::IntegrityMismatch(format!(
                "stage2_overlay SHA-256 mismatch (expected {exp}, got {actual})"
            )));
        }
    }

    let k = fs::read(&ts.slot_kernel_path).map_err(|e| {
        OptionA2Error::Io(format!(
            "read slot kernel {}: {e}",
            ts.slot_kernel_path.display()
        ))
    })?;
    validate_zimage_bytes(&k, "slot zImage")?;

    let d = fs::read(&ts.slot_dtb_path).map_err(|e| {
        OptionA2Error::Io(format!("read slot dtb {}: {e}", ts.slot_dtb_path.display()))
    })?;
    validate_dtb_bytes(&d, "slot board.dtb")?;

    if let Some(ref ir_path) = ts.slot_initramfs_path {
        let ir = fs::read(ir_path).map_err(|e| {
            OptionA2Error::Io(format!("read slot initramfs {}: {e}", ir_path.display()))
        })?;
        let _ = classify_slot_initramfs_filename(&ir)?;
    }
    Ok(())
}

/// Check if an existing `p3:/mzd-boot/factory/stage2-overlay.{cpio.gz,cpio}` already matches
/// `expected_sha256` (strictly read-only — lets Stage 2 avoid unnecessary RW remount of `p3`).
pub fn p3_stage2_overlay_matches_sha256(p3_dir: &Path, expected_sha256: Digest) -> bool {
    let factory_dir = p3_dir.join("mzd-boot/factory");
    for name in ["stage2-overlay.cpio.gz", "stage2-overlay.cpio"] {
        let p = factory_dir.join(name);
        if let Ok(bytes) = fs::read(&p)
            && Sha256::hash_bytes(&bytes) == expected_sha256
        {
            return true;
        }
    }
    false
}

pub(super) struct UpfrontInstallPreflight {
    pub(super) raw_mbr: [u8; 512],
    pub(super) factory_s0: [u8; 512],
    pub(super) used_p1_bytes: u64,
    pub(super) target_p1_sectors: u64,
    pub(super) target_p3_start: u64,
    pub(super) target_p3_sectors: u64,
}

/// Strictly read-only upfront preflight executed BEFORE creating `MZD_RECOVERY/journal.toml`
/// (fresh install) and before mutating eMMC/NAND (resumed pre-MBR install):
/// - Validates Two-Stage payloads (`MZD1`, `stage2-overlay`, slot kernel/dtb/initramfs)
/// - Guard #1: verifies `/dev/mmcblk0boot1` is blank or known `MZB1`/`MZF1`/`GLC1` (refuses
///   unknown non-zero `boot1` bytes fail-closed before any write!)
/// - Guard #4: reads factory MBR, walks RO `p1` (`measure_dir_tree`), and proves the shrink plan
///   (`plan_two_stage_install`) succeeds with zero orphan journal on failure
/// - Guard #2: validates factory `/dev/ffx00` Sector 0 against live `/dev/ffx00` capacity.
pub(super) fn run_upfront_install_preflight<O: PathAOps>(
    ops: &O,
    opts: &PathAInstallOptions,
) -> Result<UpfrontInstallPreflight, OptionA2Error> {
    validate_two_stage_payload_upfront(&opts.two_stage)?;
    if ops.p4_dir().is_none() {
        return Err(OptionA2Error::InvalidInput(
            "two-stage 4-partition install requires ops.p4_dir()".to_string(),
        ));
    }
    let boot1 = ops.boot1_path().ok_or_else(|| {
        OptionA2Error::SafetyInterlock(
            "two-stage install requires /dev/mmcblk0boot1 for MZB1 + MZF1".to_string(),
        )
    })?;
    crate::preflight::verify_boot1_clean_canvas(
        boot1,
        true,
        crate::preflight::DEFAULT_GREENLIGHT_BOOT1_MAGICS,
    )?;
    let raw_mbr = ops.read_mbr()?;
    let factory_mbr = parse_factory_mbr_sector(&raw_mbr, ops.disk_geometry())
        .map_err(|e| OptionA2Error::SafetyInterlock(e.to_string()))?;
    let (_files, used_p1_bytes) = measure_dir_tree(ops.p1_dir())?;
    let plan = plan_two_stage_install(&factory_mbr, used_p1_bytes.max(4096), &opts.policy)
        .map_err(|e| OptionA2Error::SafetyInterlock(e.to_string()))?;
    let factory_s0 = read_prefix_512(ops.ffx00_path())?;
    let ffx_bytes = crate::probe_ffx00_size_bytes(ops.ffx00_path())?;
    let ffx_sectors = (ffx_bytes / (SECTOR_SIZE as u64)) as u32;
    crate::validate_factory_sector0_for_total(&factory_s0, ffx_sectors)?;

    Ok(UpfrontInstallPreflight {
        raw_mbr,
        factory_s0,
        used_p1_bytes,
        target_p1_sectors: plan.installed.p1.sector_count,
        target_p3_start: plan.installed.p3.start_sector,
        target_p3_sectors: plan.installed.p3.sector_count,
    })
}
