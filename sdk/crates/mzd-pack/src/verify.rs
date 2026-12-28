// SPDX-License-Identifier: GPL-3.0-or-later
//! Fail-closed Live-USB directory & Two-Stage `rootfs.tar` bundle verifier (`mzd-pack verify`).

use crate::{
    INSTALL_TIPS_REL_PATH, MAX_INSTALL_TIPS_FILE_BYTES, MAX_SLOT_INITRAMFS_BYTES,
    MAX_STAGE2_OVERLAY_BYTES, PackError, lookup_sha256sums_digest, manifest,
    read_regular_no_symlink, sha256_bytes, stream_sha256_file,
};
use mzd_boot_kexec::manifest::{LiveUsbManifest, parse_manifest};
use mzd_boot_layout::mzd1::{MZD1_MAX_BYTES, parse_and_verify_mzd1};
use option_a2_ffx00::tar_stream::validate_tar_file_header;
use std::fs;
use std::path::Path;

/// Verify an already-packed FAT32 Live-USB directory against `cmu-boot.toml` via `mzd-boot-kexec`.
///
/// For Two-Stage bundles (`stage1_bin` / `stage2_overlay`), fails closed unless `[sha256].rootfs_tar`
/// is declared and matches a non-empty, valid, `SHA256SUMS`-covered `rootfs.tar` (or
/// `boot/rootfs.tar`). Use [`verify_live_usb_dir_with_options`] with `allow_no_rootfs = true`
/// only for legacy live-only bundles.
pub fn verify_live_usb_dir(dir: &Path) -> Result<LiveUsbManifest, PackError> {
    verify_live_usb_dir_with_options(dir, false)
}

fn verify_rootfs_tar_in_live_usb(
    dir: &Path,
    manifest: &LiveUsbManifest,
    allow_no_rootfs: bool,
) -> Result<(), PackError> {
    let is_two_stage = manifest.stage1_bin.is_some() || manifest.stage2_overlay.is_some();
    let require_rootfs = is_two_stage && !allow_no_rootfs;

    if require_rootfs && manifest.rootfs_tar_sha256.is_none() {
        return Err(PackError::Integrity(
            "Two-Stage bundle cmu-boot.toml is missing required [sha256].rootfs_tar (pass --allow-no-rootfs for legacy live-only bundles)"
                .to_string(),
        ));
    }

    let mut found_rootfs = false;
    for rel in ["rootfs.tar", "boot/rootfs.tar"] {
        let tar_path = dir.join(rel);
        if fs::symlink_metadata(&tar_path).is_ok() {
            found_rootfs = true;
            validate_tar_file_header(&tar_path)
                .map_err(|e| PackError::Integrity(format!("invalid {rel}: {e}")))?;
            let (tar_bytes, actual) = stream_sha256_file(&tar_path)?;
            if tar_bytes == 0 {
                return Err(PackError::Integrity(format!("{rel} is empty")));
            }
            if let Some(manifest_expected) = manifest.rootfs_tar_sha256
                && actual != manifest_expected
            {
                return Err(PackError::Integrity(format!(
                    "{rel} SHA-256 mismatch against cmu-boot.toml [sha256].rootfs_tar"
                )));
            }
            match lookup_sha256sums_digest(dir, rel)? {
                Some(expected) if actual != expected => {
                    return Err(PackError::Integrity(format!(
                        "{rel} SHA-256 mismatch against SHA256SUMS"
                    )));
                }
                Some(_) => {}
                None if require_rootfs => {
                    return Err(PackError::Integrity(format!(
                        "{rel} is missing from SHA256SUMS (required for Two-Stage bundles)"
                    )));
                }
                None => {}
            }
        }
    }

    if (require_rootfs || manifest.rootfs_tar_sha256.is_some()) && !found_rootfs {
        return Err(PackError::Integrity(
            "Two-Stage or [sha256].rootfs_tar bundle is missing required non-empty rootfs.tar"
                .to_string(),
        ));
    }
    Ok(())
}

fn verify_install_tips_in_live_usb(dir: &Path) -> Result<(), PackError> {
    for rel in [INSTALL_TIPS_REL_PATH, "install-tips.txt"] {
        let tips_path = dir.join(rel);
        if fs::symlink_metadata(&tips_path).is_ok() {
            let bytes = read_regular_no_symlink(&tips_path, MAX_INSTALL_TIPS_FILE_BYTES)?;
            let text = std::str::from_utf8(&bytes)
                .map_err(|_| PackError::Integrity(format!("{rel} is not valid UTF-8")))?;
            let mut count = 0usize;
            for (idx, line) in text.lines().enumerate() {
                let t = line.trim();
                if t.is_empty() {
                    continue;
                }
                count += 1;
                if count > manifest::MAX_INSTALL_TIPS {
                    return Err(PackError::Integrity(format!(
                        "{rel} exceeds max {} tips",
                        manifest::MAX_INSTALL_TIPS
                    )));
                }
                if t.len() > manifest::MAX_INSTALL_TIP_BYTES
                    || !t.bytes().all(|b| (0x20..=0x7e).contains(&b))
                {
                    return Err(PackError::Integrity(format!(
                        "{rel}:{} invalid printable ASCII tip",
                        idx + 1
                    )));
                }
            }
            if let Some(expected) = lookup_sha256sums_digest(dir, rel)?
                && sha256_bytes(&bytes) != expected
            {
                return Err(PackError::Integrity(format!("{rel} SHA-256 mismatch")));
            }
        }
    }
    Ok(())
}

/// Verify an already-packed FAT32 Live-USB directory with explicit legacy live-only opt-in.
pub fn verify_live_usb_dir_with_options(
    dir: &Path,
    allow_no_rootfs: bool,
) -> Result<LiveUsbManifest, PackError> {
    let raw = read_regular_no_symlink(&dir.join("cmu-boot.toml"), 64 * 1024)?;
    let text = std::str::from_utf8(&raw)
        .map_err(|_| PackError::Integrity("cmu-boot.toml is not UTF-8".to_string()))?;
    let manifest = parse_manifest(text)
        .map_err(|e| PackError::Integrity(format!("cmu-boot.toml parse failed: {e}")))?;

    let k_bytes = read_regular_no_symlink(&dir.join(&manifest.kernel), 64 * 1024 * 1024)?;
    if sha256_bytes(&k_bytes) != manifest.kernel_sha256 {
        return Err(PackError::Integrity("kernel SHA-256 mismatch".to_string()));
    }
    let d_bytes = read_regular_no_symlink(&dir.join(&manifest.dtb), 2 * 1024 * 1024)?;
    if sha256_bytes(&d_bytes) != manifest.dtb_sha256 {
        return Err(PackError::Integrity("dtb SHA-256 mismatch".to_string()));
    }
    if let (Some(ir_path), Some(expected)) = (&manifest.initramfs, manifest.initramfs_sha256) {
        let ir_bytes = read_regular_no_symlink(&dir.join(ir_path), 64 * 1024 * 1024)?;
        if sha256_bytes(&ir_bytes) != expected {
            return Err(PackError::Integrity(
                "initramfs SHA-256 mismatch".to_string(),
            ));
        }
    }
    if let (Some(ko_path), Some(expected)) = (&manifest.kexec_module, manifest.kexec_module_sha256)
    {
        let ko_bytes = read_regular_no_symlink(&dir.join(ko_path), 16 * 1024 * 1024)?;
        if sha256_bytes(&ko_bytes) != expected {
            return Err(PackError::Integrity(
                "kexec_module SHA-256 mismatch".to_string(),
            ));
        }
    }
    if manifest.stage1_bin.is_some() != manifest.stage2_overlay.is_some() {
        return Err(PackError::Integrity(
            "cmu-boot.toml must pair stage1_bin and stage2_overlay together".to_string(),
        ));
    }
    if let (Some(s1_path), Some(expected)) = (&manifest.stage1_bin, manifest.stage1_bin_sha256) {
        let s1_bytes = read_regular_no_symlink(&dir.join(s1_path), MZD1_MAX_BYTES)?;
        if sha256_bytes(&s1_bytes) != expected {
            return Err(PackError::Integrity(
                "stage1_bin SHA-256 mismatch".to_string(),
            ));
        }
        parse_and_verify_mzd1(&s1_bytes).map_err(|e| {
            PackError::Integrity(format!("stage1_bin failed MZD1 verification: {e}"))
        })?;
    }
    if let (Some(ov_path), Some(expected)) =
        (&manifest.stage2_overlay, manifest.stage2_overlay_sha256)
    {
        let ov_bytes = read_regular_no_symlink(&dir.join(ov_path), MAX_STAGE2_OVERLAY_BYTES)?;
        if sha256_bytes(&ov_bytes) != expected {
            return Err(PackError::Integrity(
                "stage2_overlay SHA-256 mismatch".to_string(),
            ));
        }
    }
    if let (Some(si_path), Some(expected)) =
        (&manifest.slot_initramfs, manifest.slot_initramfs_sha256)
    {
        let si_bytes = read_regular_no_symlink(&dir.join(si_path), MAX_SLOT_INITRAMFS_BYTES)?;
        if sha256_bytes(&si_bytes) != expected {
            return Err(PackError::Integrity(
                "slot_initramfs SHA-256 mismatch".to_string(),
            ));
        }
        if mzd_boot_layout::SlotInitramfsFormat::classify_magic(&si_bytes).is_none() {
            return Err(PackError::Integrity(
                "slot_initramfs must be an lz4-legacy/zstd/gzip compressed or uncompressed SVR4 newc CPIO archive (xz is unsupported by Stage 1)"
                    .to_string(),
            ));
        }
    }
    verify_rootfs_tar_in_live_usb(dir, &manifest, allow_no_rootfs)?;
    verify_install_tips_in_live_usb(dir)?;
    Ok(manifest)
}
