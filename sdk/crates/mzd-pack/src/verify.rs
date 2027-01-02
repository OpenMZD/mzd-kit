// SPDX-License-Identifier: GPL-3.0-or-later
//! Fail-closed `.mzd` OS bundle verifier (`mzd-pack verify --bundle <FILE.mzd>`).

use crate::PackError;
use crate::verify_strict::{
    verify_guest_initramfs_with_required, verify_slot_initramfs_strict,
    verify_stage2_overlay_strict,
};
use mzd_boot_kexec::kexec::MzdBundleReader;
use mzd_boot_kexec::manifest::BootManifest;
use option_a2_ffx00::tar_stream::verify_cpio_zst_bytes;
use std::path::Path;
use std::sync::atomic::AtomicBool;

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
                "consumer bundle {label} contains forbidden bench/telnet token `{}`",
                String::from_utf8_lossy(tok)
            )));
        }
    }
    Ok(())
}

fn verify_strict_consumer_payloads(
    manifest: &BootManifest,
    kernel_bytes: usize,
    dtb_bytes: &[u8],
    stage2_overlay: Option<&[u8]>,
    slot_initramfs: Option<&[u8]>,
) -> Result<(), PackError> {
    if let Some(ref cmdline) = manifest.cmdline {
        check_no_bench_tokens("manifest.toml cmdline", cmdline.as_bytes())?;
    }
    check_no_bench_tokens("DTB", dtb_bytes)?;
    if kernel_bytes.saturating_add(dtb_bytes.len()) > 16 * 1024 * 1024 {
        return Err(PackError::Safety(format!(
            "zImage+DTB ({} B) exceeds 16 MiB cap",
            kernel_bytes + dtb_bytes.len()
        )));
    }
    if let Some(ov_bytes) = stage2_overlay {
        verify_stage2_overlay_strict(ov_bytes)?;
    }
    if let Some(si_bytes) = slot_initramfs {
        verify_slot_initramfs_strict(si_bytes)?;
    }
    Ok(())
}

/// Verify a single-file `.mzd` OS bundle archive (`manifest.toml` schema v2).
pub fn verify_mzd_bundle_file(bundle_path: &Path) -> Result<BootManifest, PackError> {
    verify_mzd_bundle_file_with_required_files(bundle_path, false, false, &[] as &[&str])
}

/// Verify a single-file `.mzd` OS bundle archive with optional strict consumer checks.
pub fn verify_mzd_bundle_file_strict(
    bundle_path: &Path,
    allow_no_rootfs: bool,
    strict_consumer: bool,
) -> Result<BootManifest, PackError> {
    verify_mzd_bundle_file_with_required_files(
        bundle_path,
        allow_no_rootfs,
        strict_consumer,
        &[] as &[&str],
    )
}

/// Verify a single-file `.mzd` OS bundle archive via `mzd_boot_kexec::kexec::MzdBundleReader`
/// plus optional strict consumer checks and required non-empty regular files inside `initramfs`.
///
/// Reads and hashes every inspected payload in a single pass via `verify_and_retain` (zero TOCTOU
/// double-reads).
pub fn verify_mzd_bundle_file_with_required_files(
    bundle_path: &Path,
    allow_no_rootfs: bool,
    strict_consumer: bool,
    required_initramfs_files: &[impl AsRef<str>],
) -> Result<BootManifest, PackError> {
    let never_cancel = AtomicBool::new(false);
    let mut reader = MzdBundleReader::open(bundle_path)
        .map_err(|e| PackError::Integrity(format!(".mzd bundle open failed: {e}")))?;
    let manifest = reader.manifest().clone();
    let require_unified_rootfs =
        (manifest.stage1_bin.is_some() || manifest.stage2_overlay.is_some()) && !allow_no_rootfs;
    let need_initramfs =
        strict_consumer || !required_initramfs_files.is_empty() || require_unified_rootfs;
    let (report, retained) = reader
        .verify_and_retain(strict_consumer, need_initramfs, &never_cancel)
        .map_err(|e| PackError::Integrity(format!(".mzd bundle verification failed: {e}")))?;

    if strict_consumer {
        let dtb_bytes = retained.dtb.as_deref().ok_or_else(|| {
            PackError::Integrity("verified .mzd bundle missing retained DTB".to_string())
        })?;
        verify_strict_consumer_payloads(
            &manifest,
            report.kernel_bytes,
            dtb_bytes,
            retained.stage2_overlay.as_deref(),
            retained.slot_initramfs.as_deref(),
        )?;
    }

    if let (Some(ir_rel), Some(_ir_expected)) = (&manifest.initramfs, manifest.sha256.initramfs) {
        if need_initramfs {
            let ir_bytes = retained.initramfs.ok_or_else(|| {
                PackError::Integrity("verified .mzd bundle missing retained initramfs".to_string())
            })?;
            if strict_consumer || !required_initramfs_files.is_empty() {
                verify_guest_initramfs_with_required(
                    &ir_bytes,
                    strict_consumer,
                    required_initramfs_files,
                )?;
            }
            if require_unified_rootfs {
                // SHA-256 was already verified by `verify_and_retain`; validate Stage-2 `ruzstd`
                // / newc rootfs extractability without re-hashing the stream.
                verify_cpio_zst_bytes(&ir_bytes, None).map_err(|e| {
                    PackError::Integrity(format!(
                        "bundle initramfs {ir_rel} failed rootfs extraction validation ({e}); pass --allow-no-rootfs for live-only bundles"
                    ))
                })?;
            }
        }
        return Ok(manifest);
    }

    if !required_initramfs_files.is_empty() {
        return Err(PackError::Safety(
            "manifest.toml has no initramfs entry to satisfy --require-initramfs-file".to_string(),
        ));
    }
    if require_unified_rootfs {
        return Err(PackError::Integrity(
            "installable .mzd bundle is missing unified os/initramfs.cpio.zst (pass --allow-no-rootfs for live-only bundles)"
                .to_string(),
        ));
    }
    Ok(manifest)
}
