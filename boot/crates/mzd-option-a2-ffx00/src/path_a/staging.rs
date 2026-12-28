// SPDX-License-Identifier: GPL-3.0-or-later
//! Atomic staging of `p3:/mzd-boot/factory/` vehicle backups and `p4:/mzd-boot/os[.next]/`
//! rootfs + boot files with double-buffered incremental `sync_file_range` progress reporting.

use super::payloads::{
    classify_slot_initramfs_filename, classify_stage2_overlay_filename,
    remove_dir_or_file_nofollow, sanitize_two_stage_slot_cmdline, sync_dir_durable,
    sync_os_partition_durable, validate_dtb_bytes, validate_zimage_bytes,
};
use super::{OsInstallSpec, PathAProgressPhase, RootfsSource, lerp_pct};
use crate::sha256::{Digest, Sha256};
use crate::tar_stream::{
    TarTreePolicy, TarWritebackMode, archive_dir_to_tar_with_policy,
    extract_tar_to_dir_with_writeback, hash_dir_tree_with_policy,
};
use crate::{
    OptionA2Error, SECTOR_SIZE, extract_stock_components_from_ffx00,
    write_atomic_regular_backup_with_progress,
};
use mzd_boot_layout::os_meta::{
    FACTORY_MBR_REL_PATH, FACTORY_SECTOR0_REL_PATH, OsMeta, save_os_meta_atomic,
};
use mzd_boot_layout::two_stage_mbr::{
    STAGE2_STOCK_CMDLINE_REL, STAGE2_STOCK_INITRD_REL, STAGE2_STOCK_ZIMAGE_REL,
};
use std::fs;
use std::path::Path;

/// Populate `p3:/mzd-boot/factory/` with this vehicle's own extracted Stock `3.0.35` boot images
/// (`stock-zimage`, `stock-initrd`, `stock-cmdline` from `/dev/ffx00` `1..=7,788` — zero
/// redistribution!), factory backups (`mbr-factory.bin`, `ffx00-sector0.bin`), and the verified
/// Stage 2 overlay (`stage2-overlay.cpio.gz` or `stage2-overlay.cpio`).
pub fn stage_two_stage_p3_factory_files(
    p3_dir: &Path,
    raw_mbr: &[u8; SECTOR_SIZE],
    raw_s0: &[u8; SECTOR_SIZE],
    ffx00_path: &Path,
    stage2_overlay_path: &Path,
    expected_stage2_overlay_sha256: Option<Digest>,
) -> Result<(), OptionA2Error> {
    stage_two_stage_p3_factory_files_with_progress(
        p3_dir,
        raw_mbr,
        raw_s0,
        ffx00_path,
        stage2_overlay_path,
        expected_stage2_overlay_sha256,
        |_, _| {},
    )
}

/// Progress-reporting variant of [`stage_two_stage_p3_factory_files`] using incremental
/// double-buffered `sync_file_range` writeback for `stock-zimage`, `stock-initrd`, and
/// `stage2-overlay`.
pub(super) fn stage_two_stage_p3_factory_files_with_progress<F>(
    p3_dir: &Path,
    raw_mbr: &[u8; SECTOR_SIZE],
    raw_s0: &[u8; SECTOR_SIZE],
    ffx00_path: &Path,
    stage2_overlay_path: &Path,
    expected_stage2_overlay_sha256: Option<Digest>,
    mut on_progress: F,
) -> Result<(), OptionA2Error>
where
    F: FnMut(u64, u64),
{
    let factory_dir = p3_dir.join("mzd-boot/factory");
    fs::create_dir_all(&factory_dir)
        .map_err(|e| OptionA2Error::Io(format!("create {}: {e}", factory_dir.display())))?;

    let stock = extract_stock_components_from_ffx00(ffx00_path, raw_s0)?;
    let cmd_bytes = format!("{}\n", stock.stock_cmdline.trim());

    let ov_bytes = fs::read(stage2_overlay_path).map_err(|e| {
        OptionA2Error::Io(format!(
            "read stage2_overlay {}: {e}",
            stage2_overlay_path.display()
        ))
    })?;
    let target_name = classify_stage2_overlay_filename(&ov_bytes)?;
    let actual_ov_sha = Sha256::hash_bytes(&ov_bytes);
    if let Some(exp) = expected_stage2_overlay_sha256
        && actual_ov_sha != exp
    {
        return Err(OptionA2Error::IntegrityMismatch(format!(
            "stage2_overlay SHA-256 mismatch (expected {exp}, got {actual_ov_sha})"
        )));
    }

    let total_bytes = (raw_mbr.len()
        + raw_s0.len()
        + stock.stock_zimage.len()
        + stock.stock_initrd.len()
        + cmd_bytes.len()
        + ov_bytes.len()) as u64;
    let mut done_bytes = 0u64;
    on_progress(0, total_bytes);

    let staged_files: [(&str, &[u8]); 5] = [
        (FACTORY_MBR_REL_PATH, raw_mbr),
        (FACTORY_SECTOR0_REL_PATH, raw_s0),
        (STAGE2_STOCK_ZIMAGE_REL, &stock.stock_zimage),
        (STAGE2_STOCK_INITRD_REL, &stock.stock_initrd),
        (STAGE2_STOCK_CMDLINE_REL, cmd_bytes.as_bytes()),
    ];
    for (rel_path, data) in staged_files {
        write_atomic_regular_backup_with_progress(&p3_dir.join(rel_path), data, |done, _| {
            on_progress(
                done_bytes.saturating_add(done).min(total_bytes),
                total_bytes,
            );
        })?;
        done_bytes = done_bytes.saturating_add(data.len() as u64);
    }

    let sibling = if target_name == "stage2-overlay.cpio.gz" {
        "stage2-overlay.cpio"
    } else {
        "stage2-overlay.cpio.gz"
    };
    let _ = fs::remove_file(factory_dir.join(sibling));
    let written_sha = write_atomic_regular_backup_with_progress(
        &factory_dir.join(target_name),
        &ov_bytes,
        |done, _| {
            on_progress(
                done_bytes.saturating_add(done).min(total_bytes),
                total_bytes,
            );
        },
    )?;
    if written_sha != actual_ov_sha {
        return Err(OptionA2Error::IntegrityMismatch(
            "stage2_overlay write SHA-256 mismatch".to_string(),
        ));
    }
    sync_os_partition_durable(&factory_dir);
    on_progress(total_bytes, total_bytes);
    Ok(())
}

/// Stage Stage 1's canonical single-slot OS boot files (`zImage`, `board.dtb`, optional
/// `initramfs.cpio.{lz4,zst,gz}` / `initrd.cpio`, sanitized `cmdline`) inside `<os_dir>/boot/` —
/// 100% matching `boot/stage1/board/mazda/cmu_gen1/cmu_gen1.c::try_boot_linux_dir`.
#[cfg(test)]
pub(super) fn stage_os_boot_files(
    os_dir: &Path,
    kernel_path: &Path,
    dtb_path: &Path,
    initramfs_path: Option<&Path>,
    cmdline: Option<&str>,
) -> Result<(), OptionA2Error> {
    stage_os_boot_files_with_progress(
        os_dir,
        kernel_path,
        dtb_path,
        initramfs_path,
        cmdline,
        |_, _| {},
    )
}

/// Progress-reporting variant of [`stage_os_boot_files`] streaming `zImage`, `board.dtb`,
/// optional initramfs, and `cmdline` with double-buffered `512 KiB` `sync_file_range` writeback.
fn stage_os_boot_files_with_progress<F>(
    os_dir: &Path,
    kernel_path: &Path,
    dtb_path: &Path,
    initramfs_path: Option<&Path>,
    cmdline: Option<&str>,
    mut on_progress: F,
) -> Result<(), OptionA2Error>
where
    F: FnMut(u64, u64),
{
    let boot_dir = os_dir.join("boot");
    fs::create_dir_all(&boot_dir)
        .map_err(|e| OptionA2Error::Io(format!("create {}: {e}", boot_dir.display())))?;

    let k_bytes = fs::read(kernel_path)
        .map_err(|e| OptionA2Error::Io(format!("read {}: {e}", kernel_path.display())))?;
    validate_zimage_bytes(&k_bytes, "OS zImage")?;

    let d_bytes = fs::read(dtb_path)
        .map_err(|e| OptionA2Error::Io(format!("read {}: {e}", dtb_path.display())))?;
    validate_dtb_bytes(&d_bytes, "OS board.dtb")?;

    let ir_staged = if let Some(ir_path) = initramfs_path {
        let ir_bytes = fs::read(ir_path)
            .map_err(|e| OptionA2Error::Io(format!("read {}: {e}", ir_path.display())))?;
        let ir_name = classify_slot_initramfs_filename(&ir_bytes)?;
        Some((ir_name, ir_bytes))
    } else {
        None
    };

    let cmd_bytes = cmdline.and_then(|raw_cmd| {
        let clean = sanitize_two_stage_slot_cmdline(raw_cmd);
        if clean.is_empty() {
            None
        } else {
            Some(format!("{clean}\n").into_bytes())
        }
    });

    let total_bytes = (k_bytes.len()
        + d_bytes.len()
        + ir_staged.as_ref().map_or(0, |(_, b)| b.len())
        + cmd_bytes.as_ref().map_or(0, Vec::len)) as u64;
    let mut done_bytes = 0u64;
    on_progress(0, total_bytes);

    for (name, data) in [
        ("zImage", k_bytes.as_slice()),
        ("board.dtb", d_bytes.as_slice()),
    ] {
        let _ =
            write_atomic_regular_backup_with_progress(&boot_dir.join(name), data, |done, _| {
                on_progress(
                    done_bytes.saturating_add(done).min(total_bytes),
                    total_bytes,
                );
            })?;
        done_bytes = done_bytes.saturating_add(data.len() as u64);
    }

    // Remove all known initrd filenames first so Stage 1 can never pick a stale older format.
    for old_name in mzd_boot_layout::SlotInitramfsFormat::ALL_OS_BOOT_FILENAMES {
        let _ = fs::remove_file(boot_dir.join(old_name));
    }
    if let Some((ir_name, ir_bytes)) = ir_staged {
        let _ = write_atomic_regular_backup_with_progress(
            &boot_dir.join(ir_name),
            &ir_bytes,
            |done, _| {
                on_progress(
                    done_bytes.saturating_add(done).min(total_bytes),
                    total_bytes,
                );
            },
        )?;
        done_bytes = done_bytes.saturating_add(ir_bytes.len() as u64);
    }

    let cmd_file = boot_dir.join("cmdline");
    if let Some(bytes) = cmd_bytes {
        write_atomic_regular_backup_with_progress(&cmd_file, &bytes, |done, _| {
            on_progress(
                done_bytes.saturating_add(done).min(total_bytes),
                total_bytes,
            );
        })?;
    } else {
        let _ = fs::remove_file(&cmd_file);
    }
    sync_dir_durable(&boot_dir);
    on_progress(total_bytes, total_bytes);
    Ok(())
}

#[derive(Debug, Clone, Copy)]
pub(super) struct StageProgressRange {
    pub(super) extract_start: u8,
    pub(super) extract_end: u8,
    pub(super) verify_end: u8,
    pub(super) boot_start: u8,
    pub(super) boot_end: u8,
}

pub(super) struct OsStageRequest<'a> {
    pub(super) p4_dir: &'a Path,
    pub(super) os_rel: &'a str,
    pub(super) spec: &'a OsInstallSpec,
    pub(super) kernel_path: &'a Path,
    pub(super) dtb_path: &'a Path,
    pub(super) initramfs_path: Option<&'a Path>,
    pub(super) cmdline: Option<&'a str>,
    pub(super) mzd_boot_version: Option<&'a str>,
}

fn stage_rootfs_payload(
    p4_dir: &Path,
    rootfs_dst: &Path,
    source: &RootfsSource,
    range: StageProgressRange,
    on_progress: &mut dyn FnMut(PathAProgressPhase, u8),
) -> Result<(Digest, Option<Digest>), OptionA2Error> {
    match source {
        RootfsSource::Directory(src_dir) => {
            // Stream via tar into a temp archive and extract into `rootfs_dst` so permissions,
            // symlinks, and canonical `tree_sha256` verification are 100% uniform!
            let tmp_tar = p4_dir.join(format!("mzd-boot/.os-stage-{}.tar", std::process::id()));
            let _ = fs::remove_file(&tmp_tar);
            let mid = range
                .extract_start
                .saturating_add((range.extract_end.saturating_sub(range.extract_start)) / 2);
            let rep = archive_dir_to_tar_with_policy(
                src_dir,
                &tmp_tar,
                TarTreePolicy::OsRootfs,
                |done, total| {
                    on_progress(
                        PathAProgressPhase::InstallingOs,
                        lerp_pct(range.extract_start, mid, done, total),
                    );
                },
            )?;
            let ext_res = extract_tar_to_dir_with_writeback(
                &tmp_tar,
                rootfs_dst,
                Some(rep.tar_sha256),
                TarTreePolicy::OsRootfs,
                TarWritebackMode::Incremental,
                |done, total| {
                    on_progress(
                        PathAProgressPhase::InstallingOs,
                        lerp_pct(mid, range.extract_end, done, total),
                    );
                },
            );
            let _ = fs::remove_file(&tmp_tar);
            ext_res?;
            on_progress(PathAProgressPhase::Verifying, range.extract_end);
            let verify =
                hash_dir_tree_with_policy(rootfs_dst, TarTreePolicy::OsRootfs, |done, total| {
                    on_progress(
                        PathAProgressPhase::Verifying,
                        lerp_pct(range.extract_end, range.verify_end, done, total),
                    );
                })?;
            if verify.tree_sha256 != rep.tree_sha256 {
                return Err(OptionA2Error::IntegrityMismatch(
                    "OS rootfs readback SHA-256 mismatch".to_string(),
                ));
            }
            Ok((verify.tree_sha256, None))
        }
        RootfsSource::TarFile {
            path,
            expected_sha256,
        } => {
            // Direct FAT32-safe `.tar` streaming straight into `os[.next]/rootfs` with
            // double-buffered incremental `sync_file_range` writeback (zero temp copy on
            // `mmcblk0p4`, preserving POSIX modes & symlinks!).
            let ext = extract_tar_to_dir_with_writeback(
                path,
                rootfs_dst,
                *expected_sha256,
                TarTreePolicy::OsRootfs,
                TarWritebackMode::Incremental,
                |done, total| {
                    on_progress(
                        PathAProgressPhase::InstallingOs,
                        lerp_pct(range.extract_start, range.extract_end, done, total),
                    );
                },
            )?;
            if ext.extracted_files == 0 {
                return Err(OptionA2Error::InvalidInput(format!(
                    "rootfs tar archive {} contains zero regular files",
                    path.display()
                )));
            }
            on_progress(PathAProgressPhase::Verifying, range.extract_end);
            let verify =
                hash_dir_tree_with_policy(rootfs_dst, TarTreePolicy::OsRootfs, |done, total| {
                    on_progress(
                        PathAProgressPhase::Verifying,
                        lerp_pct(range.extract_end, range.verify_end, done, total),
                    );
                })?;
            Ok((verify.tree_sha256, Some(ext.tar_sha256)))
        }
    }
}

#[cfg(test)]
pub(super) fn stage_os_into_dir(
    req: &OsStageRequest<'_>,
) -> Result<(OsMeta, Digest), OptionA2Error> {
    let mut noop = |_, _| {};
    stage_os_into_dir_with_progress(
        req,
        StageProgressRange {
            extract_start: 2,
            extract_end: 72,
            verify_end: 80,
            boot_start: 80,
            boot_end: 91,
        },
        &mut noop,
    )
}

pub(super) fn stage_os_into_dir_with_progress(
    req: &OsStageRequest<'_>,
    range: StageProgressRange,
    on_progress: &mut dyn FnMut(PathAProgressPhase, u8),
) -> Result<(OsMeta, Digest), OptionA2Error> {
    let os_dir = req.p4_dir.join(req.os_rel);
    let rootfs_dst = os_dir.join("rootfs");
    remove_dir_or_file_nofollow(&os_dir)?;
    fs::create_dir_all(&rootfs_dst)
        .map_err(|e| OptionA2Error::Io(format!("mkdir {}: {e}", rootfs_dst.display())))?;

    on_progress(PathAProgressPhase::InstallingOs, range.extract_start);
    let (rootfs_tree_sha, rootfs_tar_sha) = stage_rootfs_payload(
        req.p4_dir,
        &rootfs_dst,
        &req.spec.rootfs_source,
        range,
        on_progress,
    )?;

    on_progress(PathAProgressPhase::InstallingOs, range.boot_start);
    stage_os_boot_files_with_progress(
        os_dir.as_path(),
        req.kernel_path,
        req.dtb_path,
        req.initramfs_path,
        req.cmdline,
        |done, total| {
            on_progress(
                PathAProgressPhase::InstallingOs,
                lerp_pct(range.boot_start, range.boot_end, done, total),
            );
        },
    )?;

    let meta = OsMeta {
        id: req.spec.os_id.clone(),
        name: req.spec.os_name.clone(),
        version: req.spec.os_version.clone(),
        rootfs_tar_sha256: rootfs_tar_sha.map(|d| d.to_string()),
        mzd_boot_version: req.mzd_boot_version.map(ToString::to_string),
    };
    save_os_meta_atomic(&os_dir.join("meta.toml"), &meta)
        .map_err(|e| OptionA2Error::Io(e.to_string()))?;
    sync_dir_durable(&os_dir);
    on_progress(PathAProgressPhase::InstallingOs, range.boot_end);

    Ok((meta, rootfs_tree_sha))
}
