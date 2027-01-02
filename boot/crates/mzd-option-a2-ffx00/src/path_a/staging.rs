// SPDX-License-Identifier: GPL-3.0-or-later
//! Atomic staging of `p3:/mzd-boot/factory/` vehicle backups and `p4:/mzd-boot/os[.next]/`
//! rootfs + boot files directly from an `.mzd` OS bundle with zero temporary files.

use super::payloads::{
    BundleStreamErr, classify_slot_initramfs_filename, classify_stage2_overlay_filename,
    read_verified_mzd_entry, remove_dir_or_file_nofollow, sanitize_two_stage_slot_cmdline,
    sync_dir_durable, sync_os_partition_durable, validate_dtb_bytes, validate_zimage_bytes,
};
use super::{PathAProgressPhase, lerp_pct};
use crate::sha256::{Digest, Sha256};
use crate::tar_stream::{
    MAX_CPIO_ZST_COMPRESSED_BYTES, TarTreePolicy, TarWritebackMode,
    extract_cpio_zst_reader_to_dir_with_writeback, hash_dir_tree_with_policy,
};
use crate::{
    ExtractedStockComponents, OptionA2Error, SECTOR_SIZE, extract_stock_components_from_ffx00,
    write_atomic_regular_backup, write_atomic_regular_backup_with_progress,
};
use mzd_boot_layout::os_meta::{
    FACTORY_MBR_REL_PATH, FACTORY_SECTOR0_REL_PATH, OsMeta, save_os_meta_atomic,
};
use mzd_boot_layout::two_stage_mbr::{
    STAGE2_STOCK_CMDLINE_REL, STAGE2_STOCK_INITRD_REL, STAGE2_STOCK_ZIMAGE_REL,
};
use mzd_boot_menu::mzd_boot_kexec::kexec::{
    MAX_LINUX_DTB_BYTES, MAX_LINUX_INITRD_BYTES, MzdBundleReader,
};
use mzd_boot_menu::mzd_boot_kexec::zimage::MAX_ZIMAGE_BYTES;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;

/// Populate `p3:/mzd-boot/factory/` with this vehicle's own extracted Stock `3.0.35` boot images
/// (`stock-zimage`, `stock-initrd`, `stock-cmdline` from `/dev/ffx00` `1..=7,788` — zero
/// redistribution!), factory backups (`mbr-factory.bin`, `ffx00-sector0.bin`), and the verified
/// Boot Menu / Recovery image (`stage2-overlay.cpio.gz` or `stage2-overlay.cpio`).
pub fn stage_two_stage_p3_factory_files(
    p3_dir: &Path,
    raw_mbr: &[u8; SECTOR_SIZE],
    raw_s0: &[u8; SECTOR_SIZE],
    ffx00_path: &Path,
    stage2_overlay_bytes: &[u8],
    expected_stage2_overlay_sha256: Option<Digest>,
) -> Result<(), OptionA2Error> {
    stage_two_stage_p3_factory_files_with_progress(
        p3_dir,
        raw_mbr,
        raw_s0,
        ffx00_path,
        stage2_overlay_bytes,
        expected_stage2_overlay_sha256,
        |_, _| {},
    )
}

/// Refresh `p3:/mzd-boot/factory/{ffx00-sector0.bin,stock-zimage,stock-initrd,stock-cmdline}`
/// atomically from live `/dev/ffx00` `FactoryStock` during post-`.up` self-repair, preserving
/// the existing original `mbr-factory.bin` untouched!
pub(super) fn refresh_p3_stock_factory_files_from_live_ffx00(
    p3_rw_dir: &Path,
    ffx00_path: &Path,
    live_factory_s0: &[u8; SECTOR_SIZE],
) -> Result<ExtractedStockComponents, OptionA2Error> {
    let factory_dir = p3_rw_dir.join("mzd-boot/factory");
    fs::create_dir_all(&factory_dir)
        .map_err(|e| OptionA2Error::Io(format!("create {}: {e}", factory_dir.display())))?;

    let stock = extract_stock_components_from_ffx00(ffx00_path, live_factory_s0)?;
    let cmd_bytes = format!("{}\n", stock.stock_cmdline.trim());
    for (rel_path, data) in [
        (FACTORY_SECTOR0_REL_PATH, live_factory_s0.as_slice()),
        (STAGE2_STOCK_ZIMAGE_REL, stock.stock_zimage.as_slice()),
        (STAGE2_STOCK_INITRD_REL, stock.stock_initrd.as_slice()),
        (STAGE2_STOCK_CMDLINE_REL, cmd_bytes.as_bytes()),
    ] {
        write_atomic_regular_backup(&p3_rw_dir.join(rel_path), data)?;
    }
    sync_os_partition_durable(&factory_dir);
    Ok(stock)
}

/// Progress-reporting variant of [`stage_two_stage_p3_factory_files`] using incremental
/// double-buffered `sync_file_range` writeback for `stock-zimage`, `stock-initrd`, and
/// `stage2-overlay`.
pub(super) fn stage_two_stage_p3_factory_files_with_progress<F>(
    p3_dir: &Path,
    raw_mbr: &[u8; SECTOR_SIZE],
    raw_s0: &[u8; SECTOR_SIZE],
    ffx00_path: &Path,
    ov_bytes: &[u8],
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

    let target_name = classify_stage2_overlay_filename(ov_bytes)?;
    let actual_ov_sha = Sha256::hash_bytes(ov_bytes);
    if let Some(exp) = expected_stage2_overlay_sha256
        && actual_ov_sha != exp
    {
        return Err(OptionA2Error::IntegrityMismatch(format!(
            "Boot Menu / Recovery SHA-256 mismatch (expected {exp}, got {actual_ov_sha})"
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
        ov_bytes,
        |done, _| {
            on_progress(
                done_bytes.saturating_add(done).min(total_bytes),
                total_bytes,
            );
        },
    )?;
    if written_sha != actual_ov_sha {
        return Err(OptionA2Error::IntegrityMismatch(
            "Boot Menu / Recovery write SHA-256 mismatch".to_string(),
        ));
    }
    sync_os_partition_durable(&factory_dir);
    on_progress(total_bytes, total_bytes);
    Ok(())
}

/// Stream a verified boot initramfs entry directly from an `.mzd` ZIP entry into `<boot_dir>`
/// (classifying the destination filename from the first bytes, hashing SHA-256 in flight,
/// fsyncing, and atomically renaming into place without buffering a 64 MiB archive in RAM).
fn stream_mzd_initrd_to_boot_dir(
    reader: &mut MzdBundleReader,
    boot_dir: &Path,
    rel: &str,
    expected_sha: Digest,
    on_chunk_progress: &mut dyn FnMut(u64),
) -> Result<(), OptionA2Error> {
    let tmp_path = boot_dir.join(format!(".initrd.tmp.{}", std::process::id()));
    let _ = fs::remove_file(&tmp_path);

    let res = reader
        .with_entry_reader(rel, MAX_LINUX_INITRD_BYTES as u64, |r, _sz| {
            let mut out = OpenOptions::new()
                .write(true)
                .create_new(true)
                .custom_flags(crate::os_o_nofollow() | crate::os_o_cloexec())
                .open(&tmp_path)
                .map_err(|e| {
                    BundleStreamErr::A2(OptionA2Error::Io(format!(
                        "create {}: {e}",
                        tmp_path.display()
                    )))
                })?;
            let mut hasher = Sha256::new();
            let mut buf = vec![0u8; 64 * 1024];
            let mut prefix = [0u8; 16];
            let mut prefix_len = 0usize;
            let mut written = 0u64;
            loop {
                let n = r.read(&mut buf).map_err(|e| {
                    BundleStreamErr::A2(OptionA2Error::Io(format!("stream `{rel}`: {e}")))
                })?;
                if n == 0 {
                    break;
                }
                if prefix_len < prefix.len() {
                    let take = (prefix.len() - prefix_len).min(n);
                    prefix[prefix_len..prefix_len + take].copy_from_slice(&buf[..take]);
                    prefix_len += take;
                }
                hasher.update(&buf[..n]);
                out.write_all(&buf[..n]).map_err(|e| {
                    BundleStreamErr::A2(OptionA2Error::Io(format!(
                        "write {}: {e}",
                        tmp_path.display()
                    )))
                })?;
                written = written.saturating_add(n as u64);
                on_chunk_progress(written);
            }
            out.sync_all().map_err(|e| {
                BundleStreamErr::A2(OptionA2Error::Io(format!(
                    "fsync {}: {e}",
                    tmp_path.display()
                )))
            })?;
            let actual = hasher.finalize();
            if actual != expected_sha {
                return Err(BundleStreamErr::A2(OptionA2Error::IntegrityMismatch(
                    format!("boot initramfs `{rel}` SHA-256 mismatch (expected {expected_sha}, got {actual})"),
                )));
            }
            let target_name = classify_slot_initramfs_filename(&prefix[..prefix_len])
                .map_err(BundleStreamErr::A2)?;
            Ok(target_name)
        })
        .map_err(BundleStreamErr::into_a2);

    let target_name = match res {
        Ok(name) => name,
        Err(e) => {
            let _ = fs::remove_file(&tmp_path);
            return Err(e);
        }
    };
    for old_name in mzd_boot_layout::SlotInitramfsFormat::ALL_OS_BOOT_FILENAMES {
        let _ = fs::remove_file(boot_dir.join(old_name));
    }
    fs::rename(&tmp_path, boot_dir.join(target_name)).map_err(|e| {
        let _ = fs::remove_file(&tmp_path);
        OptionA2Error::Io(format!("rename boot initramfs -> {target_name}: {e}"))
    })?;
    Ok(())
}

/// Stage the bootloader's canonical single-slot OS boot files (`zImage`, `board.dtb`,
/// `initramfs.cpio.{lz4,zst,gz}` / `initrd.cpio`, sanitized `cmdline`) inside `<os_dir>/boot/`
/// directly from an open `.mzd` bundle archive.
fn stage_os_boot_files_from_mzd_with_progress<F>(
    reader: &mut MzdBundleReader,
    os_dir: &Path,
    mut on_progress: F,
) -> Result<(), OptionA2Error>
where
    F: FnMut(u64, u64),
{
    let manifest = reader.manifest().clone();
    let boot_dir = os_dir.join("boot");
    fs::create_dir_all(&boot_dir)
        .map_err(|e| OptionA2Error::Io(format!("create {}: {e}", boot_dir.display())))?;

    let k_bytes = read_verified_mzd_entry(
        reader,
        manifest.kernel.as_str(),
        manifest.sha256.kernel,
        MAX_ZIMAGE_BYTES as u64,
        "OS zImage",
    )?;
    validate_zimage_bytes(&k_bytes, "OS zImage")?;

    let d_bytes = read_verified_mzd_entry(
        reader,
        manifest.dtb.as_str(),
        manifest.sha256.dtb,
        MAX_LINUX_DTB_BYTES as u64,
        "OS board.dtb",
    )?;
    validate_dtb_bytes(&d_bytes, "OS board.dtb")?;

    let initrd_entry: Option<(String, Digest)> = match (
        manifest.slot_initramfs.as_ref(),
        manifest.sha256.slot_initramfs,
    ) {
        (Some(rel), Some(sha)) => Some((rel.as_str().to_string(), sha)),
        _ => match (manifest.initramfs.as_ref(), manifest.sha256.initramfs) {
            (Some(rel), Some(sha)) => Some((rel.as_str().to_string(), sha)),
            _ => None,
        },
    };
    let initrd_est_bytes = initrd_entry
        .as_ref()
        .and_then(|(rel, _)| {
            reader
                .with_entry_reader(rel, MAX_LINUX_INITRD_BYTES as u64, |_, sz| {
                    Ok::<u64, BundleStreamErr>(sz)
                })
                .ok()
        })
        .unwrap_or(0);

    let cmd_bytes = manifest.cmdline.as_deref().and_then(|raw_cmd| {
        let clean = sanitize_two_stage_slot_cmdline(raw_cmd);
        if clean.is_empty() {
            None
        } else {
            Some(format!("{clean}\n").into_bytes())
        }
    });

    let total_bytes = (k_bytes.len() as u64)
        .saturating_add(d_bytes.len() as u64)
        .saturating_add(initrd_est_bytes)
        .saturating_add(cmd_bytes.as_ref().map_or(0, |v| v.len() as u64));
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

    if let Some((ir_rel, ir_sha)) = initrd_entry {
        let base_done = done_bytes;
        let mut emit_ir = |done: u64| {
            on_progress(base_done.saturating_add(done).min(total_bytes), total_bytes);
        };
        stream_mzd_initrd_to_boot_dir(reader, &boot_dir, &ir_rel, ir_sha, &mut emit_ir)?;
        done_bytes = done_bytes.saturating_add(initrd_est_bytes);
    } else {
        for old_name in mzd_boot_layout::SlotInitramfsFormat::ALL_OS_BOOT_FILENAMES {
            let _ = fs::remove_file(boot_dir.join(old_name));
        }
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

/// Stream-extract `os/initramfs.cpio.*` and stage `os/{zImage,board.dtb}` + optional
/// `boot/early-init.cpio.*` + `meta.toml` straight from an open `.mzd` OS bundle into
/// `<p4_dir>/<os_rel>` with zero temporary files.
pub(super) fn stage_os_from_mzd_with_progress(
    reader: &mut MzdBundleReader,
    p4_dir: &Path,
    os_rel: &str,
    mzd_boot_version: Option<&str>,
    range: StageProgressRange,
    on_progress: &mut dyn FnMut(PathAProgressPhase, u8),
) -> Result<(OsMeta, Digest), OptionA2Error> {
    let manifest = reader.manifest().clone();
    let (Some(ir_rel), Some(ir_sha)) = (manifest.initramfs.as_ref(), manifest.sha256.initramfs)
    else {
        return Err(OptionA2Error::InvalidInput(
            "OS bundle missing OS rootfs archive (os/initramfs.cpio.*)".to_string(),
        ));
    };

    let os_dir = p4_dir.join(os_rel);
    let rootfs_dst = os_dir.join("rootfs");
    remove_dir_or_file_nofollow(&os_dir)?;
    fs::create_dir_all(&rootfs_dst)
        .map_err(|e| OptionA2Error::Io(format!("mkdir {}: {e}", rootfs_dst.display())))?;

    on_progress(PathAProgressPhase::InstallingOs, range.extract_start);
    let ext = reader
        .with_entry_reader(ir_rel.as_str(), MAX_CPIO_ZST_COMPRESSED_BYTES, |r, sz| {
            extract_cpio_zst_reader_to_dir_with_writeback(
                r,
                ir_rel.as_str(),
                sz,
                &rootfs_dst,
                Some(ir_sha),
                TarWritebackMode::Incremental,
                |done, total| {
                    on_progress(
                        PathAProgressPhase::InstallingOs,
                        lerp_pct(range.extract_start, range.extract_end, done, total),
                    );
                },
            )
            .map_err(BundleStreamErr::A2)
        })
        .map_err(BundleStreamErr::into_a2)?;
    if ext.extracted_files == 0 {
        return Err(OptionA2Error::InvalidInput(format!(
            "OS rootfs archive `{}` contains zero regular files",
            ir_rel.as_str()
        )));
    }
    on_progress(PathAProgressPhase::Verifying, range.extract_end);
    let verify = hash_dir_tree_with_policy(&rootfs_dst, TarTreePolicy::OsRootfs, |done, total| {
        on_progress(
            PathAProgressPhase::Verifying,
            lerp_pct(range.extract_end, range.verify_end, done, total),
        );
    })?;

    on_progress(PathAProgressPhase::InstallingOs, range.boot_start);
    stage_os_boot_files_from_mzd_with_progress(reader, os_dir.as_path(), |done, total| {
        on_progress(
            PathAProgressPhase::InstallingOs,
            lerp_pct(range.boot_start, range.boot_end, done, total),
        );
    })?;

    let meta = OsMeta {
        id: manifest.id,
        name: manifest.name,
        version: manifest.version,
        rootfs_tar_sha256: Some(ext.archive_sha256.to_string()),
        mzd_boot_version: mzd_boot_version.map(ToString::to_string),
    };
    save_os_meta_atomic(&os_dir.join("meta.toml"), &meta)
        .map_err(|e| OptionA2Error::Io(e.to_string()))?;
    sync_dir_durable(&os_dir);
    on_progress(PathAProgressPhase::InstallingOs, range.boot_end);

    Ok((meta, verify.tree_sha256))
}
