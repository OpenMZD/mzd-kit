// SPDX-License-Identifier: GPL-3.0-or-later
//! Fail-closed Live-USB directory & Two-Stage `rootfs.tar` bundle verifier (`mzd-pack verify`).

use crate::verify_strict::{
    verify_guest_initramfs_with_required, verify_slot_initramfs_strict,
    verify_stage2_overlay_strict,
};
use crate::{
    INSTALL_TIPS_REL_PATH, MAX_INSTALL_TIPS_FILE_BYTES, MAX_SLOT_INITRAMFS_BYTES,
    MAX_STAGE2_OVERLAY_BYTES, PackError, lookup_sha256sums_digest, manifest,
    read_regular_no_symlink, sha256_bytes, stream_sha256_file,
};
use mzd_boot_kexec::manifest::{LiveUsbManifest, parse_manifest};
use mzd_boot_kexec::sha256::Digest as KexecDigest;
use mzd_boot_layout::mzd1::{MZD1_MAX_BYTES, parse_and_verify_mzd1};
use option_a2_ffx00::sha256::Digest as A2Digest;
use option_a2_ffx00::tar_stream::{validate_tar_file_header, verify_cpio_zst_file};
use std::fs;
use std::path::Path;

/// Verify an already-packed FAT32 Live-USB directory against `cmu-boot.toml` via `mzd-boot-kexec`.
///
/// For Two-Stage bundles (`stage1_bin` / `stage2_overlay`), fails closed unless either:
/// - legacy `[sha256].rootfs_tar` is declared and matches a valid, `SHA256SUMS`-covered `rootfs.tar`,
/// - or `initramfs` is a valid, `SHA256SUMS`-covered unified `.cpio.zst` / SVR4 `newc` CPIO archive.
///
/// Use [`verify_live_usb_dir_with_options`] with `allow_no_rootfs = true` only for legacy
/// live-only bundles.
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

    if manifest.rootfs_tar_sha256.is_some() && !found_rootfs {
        return Err(PackError::Integrity(
            "cmu-boot.toml declares [sha256].rootfs_tar but rootfs.tar is missing".to_string(),
        ));
    }
    if found_rootfs {
        if require_rootfs && manifest.rootfs_tar_sha256.is_none() {
            return Err(PackError::Integrity(
                "Two-Stage bundle includes rootfs.tar but cmu-boot.toml is missing [sha256].rootfs_tar"
                    .to_string(),
            ));
        }
        return Ok(());
    }
    if !require_rootfs {
        return Ok(());
    }

    let (Some(ir_rel), Some(ir_expected)) = (&manifest.initramfs, manifest.initramfs_sha256) else {
        return Err(PackError::Integrity(
            "Two-Stage bundle is missing both rootfs.tar ([sha256].rootfs_tar) and unified initramfs (pass --allow-no-rootfs for legacy live-only bundles)"
                .to_string(),
        ));
    };
    let ir_rel_str = ir_rel.to_string_lossy();
    match lookup_sha256sums_digest(dir, &ir_rel_str)? {
        Some(sum_digest) if sum_digest != ir_expected => {
            return Err(PackError::Integrity(format!(
                "{ir_rel_str} SHA-256 mismatch against SHA256SUMS"
            )));
        }
        Some(_) => {}
        None => {
            return Err(PackError::Integrity(format!(
                "{ir_rel_str} is missing from SHA256SUMS (required for unified Two-Stage bundles)"
            )));
        }
    }
    verify_cpio_zst_file(&dir.join(ir_rel), Some(A2Digest(ir_expected.0))).map_err(|e| {
        PackError::Integrity(format!(
            "Two-Stage unified initramfs {ir_rel_str} failed rootfs extraction validation ({e}); supply --rootfs-dir/--rootfs-tar or pass --allow-no-rootfs for live-only bundles"
        ))
    })?;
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
    verify_live_usb_dir_strict(dir, allow_no_rootfs, false)
}

fn check_no_bench_tokens(label: &str, bytes: &[u8]) -> Result<(), PackError> {
    const FORBIDDEN: &[&[u8]] = &[
        b"mzd.bench=1",
        b"mzd.telnet=1",
        b"greenlight.bench=1",
        b"greenlight.telnet=1",
        b"greenlight.bench_overlay=1",
        b"greenlight.bench_gps=1",
    ];
    for tok in FORBIDDEN {
        if bytes.windows(tok.len()).any(|w| w == *tok) {
            return Err(PackError::Safety(format!(
                "consumer stick {label} contains forbidden bench/telnet token `{}`",
                String::from_utf8_lossy(tok)
            )));
        }
    }
    Ok(())
}

fn require_sha256sums_match(
    dir: &Path,
    rel: &str,
    actual: mzd_boot_kexec::sha256::Digest,
) -> Result<(), PackError> {
    match lookup_sha256sums_digest(dir, rel)? {
        Some(expected) if expected == actual => Ok(()),
        Some(_) => Err(PackError::Integrity(format!(
            "{rel} SHA-256 mismatch against SHA256SUMS"
        ))),
        None => Err(PackError::Integrity(format!(
            "{rel} missing from SHA256SUMS"
        ))),
    }
}

fn verify_verified_payload(
    dir: &Path,
    rel: &Path,
    expected: KexecDigest,
    max_bytes: usize,
    label: &str,
    strict_consumer: bool,
) -> Result<Vec<u8>, PackError> {
    let bytes = read_regular_no_symlink(&dir.join(rel), max_bytes)?;
    let sha = sha256_bytes(&bytes);
    if sha != expected {
        return Err(PackError::Integrity(format!("{label} SHA-256 mismatch")));
    }
    if strict_consumer {
        require_sha256sums_match(dir, &rel.to_string_lossy(), sha)?;
    }
    Ok(bytes)
}

fn verify_two_stage_payloads(
    dir: &Path,
    manifest: &LiveUsbManifest,
    strict_consumer: bool,
) -> Result<(), PackError> {
    if manifest.stage1_bin.is_some() != manifest.stage2_overlay.is_some() {
        return Err(PackError::Integrity(
            "cmu-boot.toml must pair stage1_bin and stage2_overlay together".to_string(),
        ));
    }
    if let (Some(s1_path), Some(expected)) = (&manifest.stage1_bin, manifest.stage1_bin_sha256) {
        let s1_bytes = verify_verified_payload(
            dir,
            s1_path,
            expected,
            MZD1_MAX_BYTES,
            "stage1_bin",
            strict_consumer,
        )?;
        parse_and_verify_mzd1(&s1_bytes).map_err(|e| {
            PackError::Integrity(format!("stage1_bin failed MZD1 verification: {e}"))
        })?;
    }
    if let (Some(ov_path), Some(expected)) =
        (&manifest.stage2_overlay, manifest.stage2_overlay_sha256)
    {
        let ov_bytes = verify_verified_payload(
            dir,
            ov_path,
            expected,
            MAX_STAGE2_OVERLAY_BYTES,
            "stage2_overlay",
            strict_consumer,
        )?;
        if strict_consumer {
            verify_stage2_overlay_strict(&ov_bytes)?;
        }
    }
    if let (Some(si_path), Some(expected)) =
        (&manifest.slot_initramfs, manifest.slot_initramfs_sha256)
    {
        let si_bytes = verify_verified_payload(
            dir,
            si_path,
            expected,
            MAX_SLOT_INITRAMFS_BYTES,
            "slot_initramfs",
            strict_consumer,
        )?;
        if mzd_boot_layout::SlotInitramfsFormat::classify_magic(&si_bytes).is_none() {
            return Err(PackError::Integrity(
                "slot_initramfs must be an lz4-legacy/zstd/gzip compressed or uncompressed SVR4 newc CPIO archive (xz is unsupported by Stage 1)"
                    .to_string(),
            ));
        }
        if strict_consumer {
            verify_slot_initramfs_strict(&si_bytes)?;
        }
    }
    Ok(())
}

/// Verify an already-packed FAT32 Live-USB directory directly via Stage 2 `mzd-boot-kexec`,
/// `mzd-boot-layout::mzd1`, and `option-a2-ffx00::tar_stream`, with optional strict consumer
/// stick checks (production cmdline/DTB gate, Two-Stage payload caps, `SHA256SUMS` coverage).
pub fn verify_live_usb_dir_strict(
    dir: &Path,
    allow_no_rootfs: bool,
    strict_consumer: bool,
) -> Result<LiveUsbManifest, PackError> {
    verify_live_usb_dir_with_required_files(dir, allow_no_rootfs, strict_consumer, &[] as &[&str])
}

/// Verify an already-packed FAT32 Live-USB directory with optional strict consumer checks and
/// explicit required non-empty regular file paths inside the packed guest `initramfs`.
pub fn verify_live_usb_dir_with_required_files(
    dir: &Path,
    allow_no_rootfs: bool,
    strict_consumer: bool,
    required_initramfs_files: &[impl AsRef<str>],
) -> Result<LiveUsbManifest, PackError> {
    let raw = read_regular_no_symlink(&dir.join("cmu-boot.toml"), 64 * 1024)?;
    let text = std::str::from_utf8(&raw)
        .map_err(|_| PackError::Integrity("cmu-boot.toml is not UTF-8".to_string()))?;
    let manifest = parse_manifest(text)
        .map_err(|e| PackError::Integrity(format!("cmu-boot.toml parse failed: {e}")))?;

    if strict_consumer {
        require_sha256sums_match(dir, "cmu-boot.toml", sha256_bytes(&raw))?;
        if let Some(ref cmdline) = manifest.cmdline {
            check_no_bench_tokens("cmu-boot.toml cmdline", cmdline.as_bytes())?;
        }
        if let Ok(rd) = fs::read_dir(dir) {
            for ent in rd.flatten() {
                let name = ent.file_name().to_string_lossy().into_owned();
                if name.starts_with("mzd_boot_initramfs") {
                    return Err(PackError::Safety(format!(
                        "retired artifact `{name}` forbidden on consumer stick"
                    )));
                }
            }
        }
    }

    let k_bytes = verify_verified_payload(
        dir,
        &manifest.kernel,
        manifest.kernel_sha256,
        64 * 1024 * 1024,
        "kernel",
        strict_consumer,
    )?;
    let d_bytes = verify_verified_payload(
        dir,
        &manifest.dtb,
        manifest.dtb_sha256,
        2 * 1024 * 1024,
        "dtb",
        strict_consumer,
    )?;
    if strict_consumer {
        check_no_bench_tokens("DTB", &d_bytes)?;
        if k_bytes.len().saturating_add(d_bytes.len()) > 16 * 1024 * 1024 {
            return Err(PackError::Safety(format!(
                "zImage+DTB ({} B) exceeds 16 MiB Live-USB cap",
                k_bytes.len() + d_bytes.len()
            )));
        }
    }
    if let (Some(ir_path), Some(expected)) = (&manifest.initramfs, manifest.initramfs_sha256) {
        let ir_bytes = verify_verified_payload(
            dir,
            ir_path,
            expected,
            64 * 1024 * 1024,
            "initramfs",
            strict_consumer,
        )?;
        if strict_consumer || !required_initramfs_files.is_empty() {
            verify_guest_initramfs_with_required(
                &ir_bytes,
                strict_consumer,
                required_initramfs_files,
            )?;
        }
    } else if !required_initramfs_files.is_empty() {
        return Err(PackError::Safety(
            "cmu-boot.toml has no initramfs entry to satisfy --require-initramfs-file".to_string(),
        ));
    }
    if let (Some(ko_path), Some(expected)) = (&manifest.kexec_module, manifest.kexec_module_sha256)
    {
        let _ = verify_verified_payload(
            dir,
            ko_path,
            expected,
            16 * 1024 * 1024,
            "kexec_module",
            strict_consumer,
        )?;
    }
    verify_two_stage_payloads(dir, &manifest, strict_consumer)?;
    verify_rootfs_tar_in_live_usb(dir, &manifest, allow_no_rootfs)?;
    verify_install_tips_in_live_usb(dir)?;
    Ok(manifest)
}
