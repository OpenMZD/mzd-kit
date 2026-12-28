// SPDX-License-Identifier: GPL-3.0-or-later
//! Strictly read-only, fail-closed `cmu-boot.toml` OS bundle verification.

#![forbid(unsafe_code)]

use super::{KexecError, MAX_LINUX_DTB_BYTES, MAX_LINUX_INITRD_BYTES};
use crate::fdt::read_chosen_bootargs;
use crate::manifest::{parse_manifest, LiveUsbManifest, MAX_MANIFEST_BYTES};
use crate::sha256::{Digest, Sha256};
use crate::toob::{
    read_regular_bounded, read_regular_bounded_cancellable,
    stream_hash_regular_bounded_cancellable, StreamedArtifactHash,
};
use crate::zimage::{validate_zimage_header, MAX_ZIMAGE_BYTES};
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

/// Maximum bounded size for an optional Stock 3.0.35 `kexec_module` (`.ko`, 16 MiB).
const MAX_KEXEC_MODULE_BYTES: u64 = 16 * 1024 * 1024;
const MAX_STAGE2_OVERLAY_BYTES: u64 = 12 * 1024 * 1024;

/// Resolve a relative path strictly beneath `root`, verifying NO path component is a symlink.
pub(super) fn resolve_artifact_under_root(root: &Path, rel: &Path) -> Result<PathBuf, KexecError> {
    let mut cur = root.to_path_buf();
    for comp in rel.components() {
        match comp {
            Component::Normal(seg) => {
                cur.push(seg);
                let meta = fs::symlink_metadata(&cur)
                    .map_err(|e| KexecError::Io(format!("lstat {}: {e}", cur.display())))?;
                if meta.file_type().is_symlink() {
                    return Err(KexecError::InvalidInput(format!(
                        "refusing symlink in Live-USB artifact path: {}",
                        cur.display()
                    )));
                }
            }
            _ => {
                return Err(KexecError::InvalidInput(format!(
                    "refusing non-relative Live-USB artifact path: {}",
                    rel.display()
                )));
            }
        }
    }
    Ok(cur)
}

/// Read a relative path strictly beneath `root`, verifying NO path component is a symlink.
pub(super) fn read_artifact_under_root(
    root: &Path,
    rel: &Path,
    max_bytes: u64,
) -> Result<Vec<u8>, KexecError> {
    let cur = resolve_artifact_under_root(root, rel)?;
    read_regular_bounded(&cur, max_bytes)
        .map_err(|e| KexecError::Io(format!("read Live-USB artifact {}: {e}", cur.display())))
}

fn read_artifact_under_root_cancellable(
    root: &Path,
    rel: &Path,
    max_bytes: u64,
    cancel: &AtomicBool,
) -> Result<Vec<u8>, KexecError> {
    if cancel.load(Ordering::Relaxed) {
        return Err(KexecError::Cancelled);
    }
    let cur = resolve_artifact_under_root(root, rel)?;
    match read_regular_bounded_cancellable(&cur, max_bytes, cancel)
        .map_err(|e| KexecError::Io(format!("read Live-USB artifact {}: {e}", cur.display())))?
    {
        Some(bytes) => Ok(bytes),
        None => Err(KexecError::Cancelled),
    }
}

fn stream_hash_artifact_under_root_cancellable(
    root: &Path,
    rel: &Path,
    max_bytes: u64,
    cancel: &AtomicBool,
) -> Result<StreamedArtifactHash, KexecError> {
    if cancel.load(Ordering::Relaxed) {
        return Err(KexecError::Cancelled);
    }
    let cur = resolve_artifact_under_root(root, rel)?;
    match stream_hash_regular_bounded_cancellable(&cur, max_bytes, cancel)
        .map_err(|e| KexecError::Io(format!("read Live-USB artifact {}: {e}", cur.display())))?
    {
        Some(info) => Ok(info),
        None => Err(KexecError::Cancelled),
    }
}

/// Validate gzip (`1f 8b`), zstd (`28 b5 2f fd`), Linux LZ4-legacy (`02 21 4c 18`),
/// or SVR4 newc/crc CPIO (`070701`/`070702`) magic via single-source `SlotInitramfsFormat`.
pub(super) fn has_valid_initramfs_magic(buf: &[u8], allow_modern_compression: bool) -> bool {
    match mzd_boot_layout::SlotInitramfsFormat::classify_magic(buf) {
        Some(fmt) => allow_modern_compression || fmt.is_stock_3_0_35_compatible(),
        None => false,
    }
}

/// Verified read-only summary of an OS-agnostic `cmu-boot.toml` bundle directory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VerifiedBundleReport {
    pub schema: u32,
    pub id: Option<String>,
    pub name: String,
    pub version: Option<String>,
    pub display_name: String,
    pub board: String,
    pub kexec_module_path: Option<PathBuf>,
    pub kexec_module_bytes: Option<usize>,
    pub kexec_module_sha256: Option<String>,
    pub kernel_path: PathBuf,
    pub kernel_bytes: usize,
    pub kernel_sha256: String,
    pub dtb_path: PathBuf,
    pub dtb_bytes: usize,
    pub dtb_sha256: String,
    pub dtb_bootargs: Option<String>,
    pub initramfs_path: Option<PathBuf>,
    pub initramfs_bytes: Option<usize>,
    pub initramfs_sha256: Option<String>,
    pub stage1_bin_path: Option<PathBuf>,
    pub stage1_bin_bytes: Option<usize>,
    pub stage1_bin_sha256: Option<String>,
    pub stage1_version: Option<String>,
    pub stage2_overlay_path: Option<PathBuf>,
    pub stage2_overlay_bytes: Option<usize>,
    pub stage2_overlay_sha256: Option<String>,
    pub slot_initramfs_path: Option<PathBuf>,
    pub slot_initramfs_bytes: Option<usize>,
    pub slot_initramfs_sha256: Option<String>,
    pub mzd_boot_version: Option<String>,
    pub mzd_boot_payload_sha256: Option<String>,
    pub rootfs_tar_sha256: Option<String>,
    pub cmdline: Option<String>,
    pub max_unsettled_boots: u32,
    pub defer_on_reverse: bool,
    pub escape_hatch: String,
}

fn lookup_bundle_sha256sums_entry(boot_dir: &Path, rel: &str) -> Option<String> {
    let raw = read_artifact_under_root(boot_dir, Path::new("SHA256SUMS"), 64 * 1024).ok()?;
    let text = std::str::from_utf8(&raw).ok()?;
    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let mut parts = trimmed.split_whitespace();
        let (Some(hex), Some(name)) = (parts.next(), parts.next()) else {
            continue;
        };
        if name.trim_start_matches('*').trim_start_matches("./") == rel {
            if let Ok(d) = Digest::from_hex(hex) {
                return Some(d.to_hex());
            }
        }
    }
    None
}

/// Normalize target `/dev/ffx00` `type=2` internal Fast-Boot cmdline:
/// strips transient Live-USB/PID-1 flags and guarantees `mzd.direct_ibc=1` or
/// `greenlight.direct_ibc=1` so internal cold boots keep 0 ms USB polling overhead.
pub fn ensure_internal_fastboot_cmdline(raw: Option<&str>) -> String {
    let mut tokens: Vec<&str> = raw
        .unwrap_or("")
        .split_whitespace()
        .filter(|t| {
            !matches!(
                *t,
                "mzd_boot.live_usb=1"
                    | "mzd_boot.stock_pid1=1"
                    | "mzd_boot.skip_p3=1"
                    | "mzd_boot.confirm_install=1"
            )
        })
        .collect();
    if tokens.is_empty() {
        return "mzd.direct_ibc=1".to_string();
    }
    let has_direct_ibc = tokens
        .iter()
        .any(|t| matches!(*t, "mzd.direct_ibc=1" | "greenlight.direct_ibc=1"));
    if !has_direct_ibc {
        tokens.push("mzd.direct_ibc=1");
    }
    tokens.join(" ")
}

#[derive(Clone, Copy)]
enum InitramfsMagicCheck {
    None,
    StockCompatible,
    ModernAllowed,
}

struct VerifiedOptionalArtifact {
    bytes: Option<usize>,
    sha256: Option<String>,
}

struct VerifiedStage1Artifact {
    bytes: Option<usize>,
    sha256: Option<String>,
    version: Option<String>,
}

fn read_and_parse_bundle_manifest(
    boot_dir: &Path,
    cancel: &AtomicBool,
) -> Result<LiveUsbManifest, KexecError> {
    let dir_meta = fs::symlink_metadata(boot_dir)
        .map_err(|e| KexecError::Io(format!("lstat {}: {e}", boot_dir.display())))?;
    if dir_meta.file_type().is_symlink() || !dir_meta.file_type().is_dir() {
        return Err(KexecError::InvalidInput(format!(
            "boot_dir {} must be a real directory (symlinks rejected)",
            boot_dir.display()
        )));
    }

    let manifest_path = boot_dir.join("cmu-boot.toml");
    let manifest_meta = fs::symlink_metadata(&manifest_path)
        .map_err(|e| KexecError::Io(format!("lstat {}: {e}", manifest_path.display())))?;
    if !manifest_meta.file_type().is_file() {
        return Err(KexecError::InvalidInput(format!(
            "{} is not a regular file",
            manifest_path.display()
        )));
    }

    let manifest_bytes =
        match read_regular_bounded_cancellable(&manifest_path, MAX_MANIFEST_BYTES, cancel)
            .map_err(|e| KexecError::Io(format!("read cmu-boot.toml: {e}")))?
        {
            Some(b) => b,
            None => return Err(KexecError::Cancelled),
        };
    let manifest_str = std::str::from_utf8(&manifest_bytes)
        .map_err(|e| KexecError::InvalidInput(format!("cmu-boot.toml is not valid UTF-8: {e}")))?;
    parse_manifest(manifest_str)
        .map_err(|e| KexecError::InvalidInput(format!("invalid cmu-boot.toml: {e}")))
}

fn verify_streamed_optional_artifact(
    boot_dir: &Path,
    label: &str,
    rel: Option<&PathBuf>,
    expected: Option<&Digest>,
    max_bytes: u64,
    magic_check: InitramfsMagicCheck,
    cancel: &AtomicBool,
) -> Result<VerifiedOptionalArtifact, KexecError> {
    let (Some(rel), Some(expected)) = (rel, expected) else {
        return Ok(VerifiedOptionalArtifact {
            bytes: None,
            sha256: None,
        });
    };
    let info = stream_hash_artifact_under_root_cancellable(boot_dir, rel, max_bytes, cancel)?;
    if info.digest != *expected {
        return Err(KexecError::IntegrityMismatch(format!(
            "{label} SHA-256 mismatch: got {}, expected {expected}",
            info.digest
        )));
    }
    let prefix = &info.prefix[..info.prefix_len];
    match magic_check {
        InitramfsMagicCheck::None => {}
        InitramfsMagicCheck::StockCompatible => {
            if !has_valid_initramfs_magic(prefix, false) {
                return Err(KexecError::InvalidInput(format!(
                    "{label} {} must be gzip or uncompressed newc CPIO (Stock 3.0.35 compatible)",
                    rel.display()
                )));
            }
        }
        InitramfsMagicCheck::ModernAllowed => {
            if !has_valid_initramfs_magic(prefix, true) {
                return Err(KexecError::InvalidInput(format!(
                    "{label} {} missing lz4-legacy/zstd/gzip/newc CPIO magic",
                    rel.display()
                )));
            }
        }
    }
    Ok(VerifiedOptionalArtifact {
        bytes: Some(info.bytes),
        sha256: Some(info.digest.to_hex()),
    })
}

fn verify_stage1_bin_artifact(
    boot_dir: &Path,
    rel: Option<&PathBuf>,
    expected: Option<&Digest>,
    cancel: &AtomicBool,
) -> Result<VerifiedStage1Artifact, KexecError> {
    let (Some(rel), Some(expected)) = (rel, expected) else {
        return Ok(VerifiedStage1Artifact {
            bytes: None,
            sha256: None,
            version: None,
        });
    };
    let buf = read_artifact_under_root_cancellable(
        boot_dir,
        rel,
        mzd_boot_layout::mzd1::MZD1_MAX_BYTES as u64,
        cancel,
    )?;
    if cancel.load(Ordering::Relaxed) {
        return Err(KexecError::Cancelled);
    }
    let actual_s1 = Sha256::hash_bytes(&buf);
    if actual_s1 != *expected {
        return Err(KexecError::IntegrityMismatch(format!(
            "stage1_bin SHA-256 mismatch: got {actual_s1}, expected {expected}"
        )));
    }
    let hdr = mzd_boot_layout::mzd1::parse_and_verify_mzd1(&buf).map_err(|e| {
        KexecError::InvalidInput(format!("stage1_bin MZD1 verification failed: {e}"))
    })?;
    Ok(VerifiedStage1Artifact {
        bytes: Some(buf.len()),
        sha256: Some(actual_s1.to_hex()),
        version: Some(hdr.semver_string()),
    })
}

fn resolve_sidecar_mzd_boot_version(boot_dir: &Path) -> Option<String> {
    let raw = read_artifact_under_root(boot_dir, Path::new("mzd-boot-version"), 64).ok()?;
    let s = std::str::from_utf8(&raw).ok()?.trim();
    if !s.is_empty()
        && s.len() <= crate::manifest::MAX_VERSION_BYTES
        && s.bytes().all(|b| (0x20..=0x7e).contains(&b))
    {
        Some(s.to_string())
    } else {
        None
    }
}

struct VerifiedKernelArtifact {
    bytes: usize,
    sha256: String,
}

struct VerifiedDtbArtifact {
    bytes: usize,
    sha256: String,
    bootargs: Option<String>,
}

fn verify_kernel_artifact(
    boot_dir: &Path,
    rel: &Path,
    expected: &Digest,
    cancel: &AtomicBool,
) -> Result<VerifiedKernelArtifact, KexecError> {
    let kernel =
        read_artifact_under_root_cancellable(boot_dir, rel, MAX_ZIMAGE_BYTES as u64, cancel)?;
    if cancel.load(Ordering::Relaxed) {
        return Err(KexecError::Cancelled);
    }
    let actual_k = Sha256::hash_bytes(&kernel);
    if actual_k != *expected {
        return Err(KexecError::IntegrityMismatch(format!(
            "kernel SHA-256 mismatch: got {actual_k}, expected {expected}"
        )));
    }
    validate_zimage_header(&kernel).map_err(|e| KexecError::InvalidInput(e.to_string()))?;
    Ok(VerifiedKernelArtifact {
        bytes: kernel.len(),
        sha256: actual_k.to_hex(),
    })
}

fn verify_dtb_artifact(
    boot_dir: &Path,
    rel: &Path,
    expected: &Digest,
    cancel: &AtomicBool,
) -> Result<VerifiedDtbArtifact, KexecError> {
    let dtb =
        read_artifact_under_root_cancellable(boot_dir, rel, MAX_LINUX_DTB_BYTES as u64, cancel)?;
    if cancel.load(Ordering::Relaxed) {
        return Err(KexecError::Cancelled);
    }
    let actual_d = Sha256::hash_bytes(&dtb);
    if actual_d != *expected {
        return Err(KexecError::IntegrityMismatch(format!(
            "dtb SHA-256 mismatch: got {actual_d}, expected {expected}"
        )));
    }
    let bootargs =
        read_chosen_bootargs(&dtb).map_err(|e| KexecError::InvalidInput(e.to_string()))?;
    Ok(VerifiedDtbArtifact {
        bytes: dtb.len(),
        sha256: actual_d.to_hex(),
        bootargs,
    })
}

/// Strictly read-only, fail-closed verifier for any OS-agnostic `cmu-boot.toml` bundle
/// (kernel `zImage` + FDT `dtb` + optional `initramfs` + optional `kexec_module`).
///
/// Rejects symlinks on `boot_dir`, `cmu-boot.toml`, and every artifact path component;
/// checks SHA-256 digests, ARMv7 `zImage` magic/size, and FDT v17 structure with zero
/// assumptions about `mzdd`, `libmzd`, or guest userspace.
pub fn verify_os_bundle(boot_dir: &Path) -> Result<VerifiedBundleReport, KexecError> {
    let never_cancel = AtomicBool::new(false);
    verify_os_bundle_cancellable(boot_dir, &never_cancel)
}

/// Cancellable variant of [`verify_os_bundle`] polling `cancel` between 64 KiB read chunks so
/// async USB scanners abort cleanly within `< 5 ms` when the user selects a menu action mid-hash.
pub fn verify_os_bundle_cancellable(
    boot_dir: &Path,
    cancel: &AtomicBool,
) -> Result<VerifiedBundleReport, KexecError> {
    if cancel.load(Ordering::Relaxed) {
        return Err(KexecError::Cancelled);
    }
    let manifest = read_and_parse_bundle_manifest(boot_dir, cancel)?;

    let kexec_mod = verify_streamed_optional_artifact(
        boot_dir,
        "kexec_module",
        manifest.kexec_module.as_ref(),
        manifest.kexec_module_sha256.as_ref(),
        MAX_KEXEC_MODULE_BYTES,
        InitramfsMagicCheck::None,
        cancel,
    )?;
    let kernel =
        verify_kernel_artifact(boot_dir, &manifest.kernel, &manifest.kernel_sha256, cancel)?;
    let dtb = verify_dtb_artifact(boot_dir, &manifest.dtb, &manifest.dtb_sha256, cancel)?;
    let initramfs = verify_streamed_optional_artifact(
        boot_dir,
        "initramfs",
        manifest.initramfs.as_ref(),
        manifest.initramfs_sha256.as_ref(),
        MAX_LINUX_INITRD_BYTES as u64,
        InitramfsMagicCheck::None,
        cancel,
    )?;
    let stage1 = verify_stage1_bin_artifact(
        boot_dir,
        manifest.stage1_bin.as_ref(),
        manifest.stage1_bin_sha256.as_ref(),
        cancel,
    )?;
    let stage2 = verify_streamed_optional_artifact(
        boot_dir,
        "stage2_overlay",
        manifest.stage2_overlay.as_ref(),
        manifest.stage2_overlay_sha256.as_ref(),
        MAX_STAGE2_OVERLAY_BYTES,
        InitramfsMagicCheck::StockCompatible,
        cancel,
    )?;
    let slot_initramfs = verify_streamed_optional_artifact(
        boot_dir,
        "slot_initramfs",
        manifest.slot_initramfs.as_ref(),
        manifest.slot_initramfs_sha256.as_ref(),
        MAX_LINUX_INITRD_BYTES as u64,
        InitramfsMagicCheck::ModernAllowed,
        cancel,
    )?;

    // Fingerprint the standalone `mzd-boot` payload destined for `/dev/ffx00`:
    // strictly the verified Two-Stage `MZD1` Stage 1 binary SHA-256.
    let mzd_boot_payload_sha256 = stage1.sha256.clone();
    let display_name = manifest.display_name();
    let mzd_boot_version = stage1
        .version
        .clone()
        .or(manifest.mzd_boot_version)
        .or_else(|| resolve_sidecar_mzd_boot_version(boot_dir));
    let rootfs_tar_sha256 = manifest.rootfs_tar_sha256.map(|d| d.to_hex()).or_else(|| {
        lookup_bundle_sha256sums_entry(boot_dir, "rootfs.tar")
            .or_else(|| lookup_bundle_sha256sums_entry(boot_dir, "boot/rootfs.tar"))
    });

    Ok(VerifiedBundleReport {
        schema: manifest.schema,
        id: manifest.id,
        name: manifest.name,
        version: manifest.version,
        display_name,
        board: manifest.board,
        kexec_module_path: manifest.kexec_module,
        kexec_module_bytes: kexec_mod.bytes,
        kexec_module_sha256: kexec_mod.sha256,
        kernel_path: manifest.kernel,
        kernel_bytes: kernel.bytes,
        kernel_sha256: kernel.sha256,
        dtb_path: manifest.dtb,
        dtb_bytes: dtb.bytes,
        dtb_sha256: dtb.sha256,
        dtb_bootargs: dtb.bootargs,
        initramfs_path: manifest.initramfs,
        initramfs_bytes: initramfs.bytes,
        initramfs_sha256: initramfs.sha256,
        stage1_bin_path: manifest.stage1_bin,
        stage1_bin_bytes: stage1.bytes,
        stage1_bin_sha256: stage1.sha256,
        stage1_version: stage1.version,
        stage2_overlay_path: manifest.stage2_overlay,
        stage2_overlay_bytes: stage2.bytes,
        stage2_overlay_sha256: stage2.sha256,
        slot_initramfs_path: manifest.slot_initramfs,
        slot_initramfs_bytes: slot_initramfs.bytes,
        slot_initramfs_sha256: slot_initramfs.sha256,
        mzd_boot_version,
        mzd_boot_payload_sha256,
        rootfs_tar_sha256,
        cmdline: manifest.cmdline,
        max_unsettled_boots: manifest.safety.max_unsettled_boots,
        defer_on_reverse: manifest.safety.defer_on_reverse,
        escape_hatch: manifest.safety.escape_hatch,
    })
}
