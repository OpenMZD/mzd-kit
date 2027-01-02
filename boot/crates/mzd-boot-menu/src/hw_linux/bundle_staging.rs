// SPDX-License-Identifier: GPL-3.0-or-later
//! USB `.mzd` OS bundle info builder and Bone-Stock `MZD_RECOVERY/stock-ffx00.bin`
//! fallback staging.

#![forbid(unsafe_code)]

use crate::state::{TwoStageBundleInfo, UsbBundleInfo};
use mzd_boot_kexec::kexec::VerifiedBundleReport;
use std::io::Write;
use std::path::{Path, PathBuf};

#[cfg(target_os = "linux")]
use super::jobs::KeepaliveWorkerToken;

/// Maximum valid Stock 3.0.35 `0..=7,783` snapshot size (`3,985,408 B` <= `4 MiB`).
const MAX_USB_STOCK_TOOB_BYTES: u64 = 4 * 1024 * 1024;

fn read_validated_usb_stock_toob(usb_root_dir: &Path) -> Option<Vec<u8>> {
    let rec_dir = usb_root_dir.join("MZD_RECOVERY");
    let rec_meta = match std::fs::symlink_metadata(&rec_dir) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return None,
        Err(e) => {
            eprintln!(
                "MZD_BOOT_STOCK_FALLBACK_SKIP: stat {}: {e}",
                rec_dir.display()
            );
            return None;
        }
    };
    if rec_meta.file_type().is_symlink() || !rec_meta.file_type().is_dir() {
        eprintln!(
            "MZD_BOOT_STOCK_FALLBACK_SKIP: rejecting non-dir/symlink {}",
            rec_dir.display()
        );
        return None;
    }
    let src = rec_dir.join("stock-ffx00.bin");
    let src_meta = match std::fs::symlink_metadata(&src) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return None,
        Err(e) => {
            eprintln!("MZD_BOOT_STOCK_FALLBACK_SKIP: stat {}: {e}", src.display());
            return None;
        }
    };
    if src_meta.file_type().is_symlink()
        || !src_meta.file_type().is_file()
        || src_meta.len() < 512
        || src_meta.len() > MAX_USB_STOCK_TOOB_BYTES
    {
        eprintln!(
            "MZD_BOOT_STOCK_FALLBACK_SKIP: invalid source {} (symlink={}, file={}, len={})",
            src.display(),
            src_meta.file_type().is_symlink(),
            src_meta.file_type().is_file(),
            src_meta.len()
        );
        return None;
    }
    let bytes = match std::fs::read(&src) {
        Ok(b) => b,
        Err(e) => {
            eprintln!("MZD_BOOT_STOCK_FALLBACK_SKIP: read {}: {e}", src.display());
            return None;
        }
    };
    if bytes.len() < 512 || bytes.len() as u64 > MAX_USB_STOCK_TOOB_BYTES || &bytes[..4] != b"TOOB"
    {
        eprintln!(
            "MZD_BOOT_STOCK_FALLBACK_SKIP: invalid TOOB header/len ({} B) in {}",
            bytes.len(),
            src.display()
        );
        return None;
    }
    Some(bytes)
}

fn write_atomic_stock_toob(dst: &Path, bytes: &[u8]) -> Option<PathBuf> {
    if let Some(parent) = dst.parent() {
        match std::fs::symlink_metadata(parent) {
            Ok(pm) => {
                if pm.file_type().is_symlink() || !pm.file_type().is_dir() {
                    eprintln!(
                        "MZD_BOOT_STOCK_FALLBACK_SKIP: rejecting dst parent {}",
                        parent.display()
                    );
                    return None;
                }
            }
            Err(_) => {
                if let Err(e) = std::fs::create_dir_all(parent) {
                    eprintln!(
                        "MZD_BOOT_STOCK_FALLBACK_SKIP: mkdir {}: {e}",
                        parent.display()
                    );
                    return None;
                }
            }
        }
    }
    if let Ok(dm) = std::fs::symlink_metadata(dst) {
        if dm.file_type().is_symlink() {
            eprintln!(
                "MZD_BOOT_STOCK_FALLBACK_SKIP: rejecting symlink dst {}",
                dst.display()
            );
            return None;
        }
    }
    let tmp = dst.with_extension(format!("tmp.{}", std::process::id()));
    let _ = std::fs::remove_file(&tmp);
    {
        let mut f = match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp)
        {
            Ok(f) => f,
            Err(e) => {
                eprintln!(
                    "MZD_BOOT_STOCK_FALLBACK_SKIP: create {}: {e}",
                    tmp.display()
                );
                return None;
            }
        };
        if let Err(e) = f.write_all(bytes).and_then(|()| f.sync_all()) {
            eprintln!(
                "MZD_BOOT_STOCK_FALLBACK_SKIP: write/sync {}: {e}",
                tmp.display()
            );
            let _ = std::fs::remove_file(&tmp);
            return None;
        }
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if let Err(e) = std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o444)) {
            eprintln!("MZD_BOOT_STOCK_FALLBACK_SKIP: chmod {}: {e}", tmp.display());
        }
    }
    if let Err(e) = std::fs::rename(&tmp, dst) {
        eprintln!(
            "MZD_BOOT_STOCK_FALLBACK_SKIP: rename {} -> {}: {e}",
            tmp.display(),
            dst.display()
        );
        let _ = std::fs::remove_file(&tmp);
        return None;
    }
    Some(dst.to_path_buf())
}

/// Best-effort fail-closed copy of a Bone-Stock USB handoff snapshot
/// (`<usb_root_dir>/MZD_RECOVERY/stock-ffx00.bin`) into a RAM destination (e.g.
/// `/run/mzd-boot/ffx00-stock.bin`) when no on-board `/lib/stock/ffx00-stock.bin` exists yet.
/// Rejects symlinks, invalid sizes, and non-`TOOB` payloads (logging loudly when a present
/// snapshot is rejected or fails I/O).
pub fn stage_usb_stock_toob_fallback(usb_root_dir: &Path, dst: &Path) -> Option<PathBuf> {
    let bytes = read_validated_usb_stock_toob(usb_root_dir)?;
    write_atomic_stock_toob(dst, &bytes)
}

/// Single-source builder converting a verified `.mzd` [`VerifiedBundleReport`] into
/// [`UsbBundleInfo`], populating bootloader metadata, inline `install_tips`, and upfront rootfs
/// extractability while holding zero open file handles.
pub fn build_usb_bundle_info_from_report(
    bundle_path: PathBuf,
    rep: VerifiedBundleReport,
) -> UsbBundleInfo {
    let two_stage = match (
        rep.stage1_bin_sha256,
        rep.stage1_version,
        rep.stage2_overlay_sha256,
    ) {
        (Some(s1_sha), Some(s1_ver), Some(s2_sha)) => Some(TwoStageBundleInfo {
            stage1_bin_sha256: s1_sha,
            stage1_version: s1_ver,
            stage2_overlay_sha256: s2_sha,
            slot_initramfs_sha256: rep.slot_initramfs_sha256,
        }),
        _ => None,
    };
    UsbBundleInfo {
        bundle_path,
        id: rep.id,
        name: rep.name,
        version: rep.version,
        kernel_sha256: rep.kernel_sha256,
        dtb_sha256: rep.dtb_sha256,
        initramfs_sha256: rep.initramfs_sha256,
        two_stage,
        cmdline: rep.cmdline,
        bundled_mzd_boot_sha256: rep.mzd_boot_payload_sha256,
        bundled_mzd_boot_version: rep.mzd_boot_version,
        install_tips: rep.install_tips,
        rootfs_install_error: rep.initramfs_install_error,
    }
}

#[cfg(target_os = "linux")]
pub(super) fn stage_usb_stock_toob_fallback_blocking(
    _worker: KeepaliveWorkerToken,
    usb_root_dir: &Path,
    dst: &Path,
) -> Option<PathBuf> {
    stage_usb_stock_toob_fallback(usb_root_dir, dst)
}
