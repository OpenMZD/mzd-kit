// SPDX-License-Identifier: GPL-3.0-or-later
//! Strictly read-only, fail-closed `cmu-boot.toml` OS bundle verification.

#![forbid(unsafe_code)]

use super::{KexecError, MAX_LINUX_DTB_BYTES, MAX_LINUX_INITRD_BYTES};
use crate::fdt::read_chosen_bootargs;
use crate::manifest::{parse_manifest, LiveUsbManifest, MANIFEST_SCHEMA_V2, MAX_MANIFEST_BYTES};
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

pub(super) enum BundleSource<'a> {
    Dir(&'a Path),
    Mzd(&'a mut super::mzd_bundle::MzdBundleReader),
}

impl BundleSource<'_> {
    fn read_bounded(
        &mut self,
        rel: &Path,
        max_bytes: u64,
        cancel: &AtomicBool,
    ) -> Result<Vec<u8>, KexecError> {
        match self {
            Self::Dir(root) => read_artifact_under_root_cancellable(root, rel, max_bytes, cancel),
            Self::Mzd(r) => r.read_entry_bounded(&rel.to_string_lossy(), max_bytes, cancel),
        }
    }

    fn stream_hash_bounded(
        &mut self,
        rel: &Path,
        max_bytes: u64,
        cancel: &AtomicBool,
    ) -> Result<StreamedArtifactHash, KexecError> {
        match self {
            Self::Dir(root) => {
                stream_hash_artifact_under_root_cancellable(root, rel, max_bytes, cancel)
            }
            Self::Mzd(r) => r.stream_hash_entry_bounded(&rel.to_string_lossy(), max_bytes, cancel),
        }
    }
}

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

/// Validate that a bundle initramfs header prefix is extractable for permanent slot install
/// (zstd `.cpio.zst` or uncompressed SVR4 `newc`/`crc` CPIO).
pub fn validate_install_initramfs_magic(prefix: &[u8]) -> Result<(), String> {
    match mzd_boot_layout::SlotInitramfsFormat::classify_magic(prefix) {
        Some(
            mzd_boot_layout::SlotInitramfsFormat::Zstd
            | mzd_boot_layout::SlotInitramfsFormat::NewcCpio,
        ) => Ok(()),
        Some(mzd_boot_layout::SlotInitramfsFormat::Gzip) => Err(
            "bundle initramfs is gzip; install requires zstd (.cpio.zst) or newc CPIO".to_string(),
        ),
        Some(mzd_boot_layout::SlotInitramfsFormat::Lz4Legacy) => Err(
            "bundle initramfs is lz4; install requires zstd (.cpio.zst) or newc CPIO".to_string(),
        ),
        None => {
            Err("bundle initramfs has unsupported format (expected zstd or newc CPIO)".to_string())
        }
    }
}

/// Verify that `path` is a regular non-symlink file carrying zstd or SVR4 `newc` CPIO magic
/// suitable for Stage 2 permanent slot extraction.
pub fn check_initramfs_file_installable(path: &Path) -> Result<(), String> {
    use std::io::Read;
    let meta = fs::symlink_metadata(path)
        .map_err(|e| format!("lstat initramfs {}: {e}", path.display()))?;
    if meta.file_type().is_symlink() || !meta.file_type().is_file() {
        return Err(format!(
            "refusing non-regular or symlink initramfs {}",
            path.display()
        ));
    }
    let mut f =
        fs::File::open(path).map_err(|e| format!("open initramfs {}: {e}", path.display()))?;
    let mut buf = [0u8; 8];
    let n = f
        .read(&mut buf)
        .map_err(|e| format!("read initramfs header {}: {e}", path.display()))?;
    validate_install_initramfs_magic(&buf[..n])
}

/// Verified payload buffers optionally retained during bundle verification so host tools
/// (`mzd-pack verify`) inspect the exact SHA-256-verified bytes in a single read pass.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct RetainedBundlePayloads {
    pub dtb: Option<Vec<u8>>,
    pub initramfs: Option<Vec<u8>>,
    pub stage2_overlay: Option<Vec<u8>>,
    pub slot_initramfs: Option<Vec<u8>>,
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
    /// `Some(reason)` when the bundle cannot be permanently installed by Stage 2 (missing
    /// initramfs or non-zstd/non-newc initramfs format), while still permitting Live-USB try.
    pub initramfs_install_error: Option<String>,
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
    pub install_tips: Vec<String>,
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
    prefix: [u8; 16],
    prefix_len: usize,
    data: Option<Vec<u8>>,
}

struct OptionalArtifactSpec<'a> {
    label: &'a str,
    rel: Option<&'a PathBuf>,
    expected: Option<&'a Digest>,
    max_bytes: u64,
    magic_check: InitramfsMagicCheck,
    match_v2_ext: bool,
    retain: bool,
}

fn expected_v2_cpio_format(rel: &Path) -> Option<mzd_boot_layout::SlotInitramfsFormat> {
    let s = rel.to_str()?;
    if s.ends_with(".cpio.zst") {
        Some(mzd_boot_layout::SlotInitramfsFormat::Zstd)
    } else if s.ends_with(".cpio.gz") {
        Some(mzd_boot_layout::SlotInitramfsFormat::Gzip)
    } else if s.ends_with(".cpio.lz4") {
        Some(mzd_boot_layout::SlotInitramfsFormat::Lz4Legacy)
    } else if s.ends_with(".cpio") {
        Some(mzd_boot_layout::SlotInitramfsFormat::NewcCpio)
    } else {
        None
    }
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

fn verify_optional_artifact(
    src: &mut BundleSource<'_>,
    spec: OptionalArtifactSpec<'_>,
    cancel: &AtomicBool,
) -> Result<VerifiedOptionalArtifact, KexecError> {
    let (Some(rel), Some(expected)) = (spec.rel, spec.expected) else {
        return Ok(VerifiedOptionalArtifact {
            bytes: None,
            sha256: None,
            prefix: [0u8; 16],
            prefix_len: 0,
            data: None,
        });
    };
    let (bytes, digest, prefix, prefix_len, data) = if spec.retain {
        let buf = src.read_bounded(rel, spec.max_bytes, cancel)?;
        if cancel.load(Ordering::Relaxed) {
            return Err(KexecError::Cancelled);
        }
        let digest = Sha256::hash_bytes(&buf);
        let mut prefix = [0u8; 16];
        let prefix_len = buf.len().min(prefix.len());
        prefix[..prefix_len].copy_from_slice(&buf[..prefix_len]);
        (buf.len(), digest, prefix, prefix_len, Some(buf))
    } else {
        let info = src.stream_hash_bounded(rel, spec.max_bytes, cancel)?;
        (info.bytes, info.digest, info.prefix, info.prefix_len, None)
    };
    if digest != *expected {
        return Err(KexecError::IntegrityMismatch(format!(
            "{} SHA-256 mismatch: got {digest}, expected {expected}",
            spec.label
        )));
    }
    let prefix_slice = &prefix[..prefix_len];
    match spec.magic_check {
        InitramfsMagicCheck::None => {}
        InitramfsMagicCheck::StockCompatible => {
            if !has_valid_initramfs_magic(prefix_slice, false) {
                return Err(KexecError::InvalidInput(format!(
                    "{} {} must be gzip or uncompressed newc CPIO (Stock 3.0.35 compatible)",
                    spec.label,
                    rel.display()
                )));
            }
        }
        InitramfsMagicCheck::ModernAllowed => {
            if !has_valid_initramfs_magic(prefix_slice, true) {
                return Err(KexecError::InvalidInput(format!(
                    "{} {} missing lz4-legacy/zstd/gzip/newc CPIO magic",
                    spec.label,
                    rel.display()
                )));
            }
        }
    }
    if spec.match_v2_ext {
        let expected_fmt = expected_v2_cpio_format(rel);
        let actual_fmt = mzd_boot_layout::SlotInitramfsFormat::classify_magic(prefix_slice);
        if expected_fmt.is_none() || actual_fmt != expected_fmt {
            return Err(KexecError::InvalidInput(format!(
                "{} {} payload magic ({actual_fmt:?}) does not match declared extension ({expected_fmt:?})",
                spec.label,
                rel.display()
            )));
        }
    }
    Ok(VerifiedOptionalArtifact {
        bytes: Some(bytes),
        sha256: Some(digest.to_hex()),
        prefix,
        prefix_len,
        data,
    })
}

fn verify_stage1_bin_artifact(
    src: &mut BundleSource<'_>,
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
    let buf = src.read_bounded(rel, mzd_boot_layout::mzd1::MZD1_MAX_BYTES as u64, cancel)?;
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
    data: Vec<u8>,
}

fn verify_kernel_artifact(
    src: &mut BundleSource<'_>,
    rel: &Path,
    expected: &Digest,
    cancel: &AtomicBool,
) -> Result<VerifiedKernelArtifact, KexecError> {
    let kernel = src.read_bounded(rel, MAX_ZIMAGE_BYTES as u64, cancel)?;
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
    src: &mut BundleSource<'_>,
    rel: &Path,
    expected: &Digest,
    cancel: &AtomicBool,
) -> Result<VerifiedDtbArtifact, KexecError> {
    let dtb = src.read_bounded(rel, MAX_LINUX_DTB_BYTES as u64, cancel)?;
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
        data: dtb,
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
    verify_bundle_from_source(
        &mut BundleSource::Dir(boot_dir),
        manifest,
        Some(boot_dir),
        false,
        false,
        cancel,
    )
    .map(|(rep, _)| rep)
}

struct VerifiedBundleArtifacts {
    kexec_mod: VerifiedOptionalArtifact,
    kernel: VerifiedKernelArtifact,
    dtb: VerifiedDtbArtifact,
    initramfs: VerifiedOptionalArtifact,
    stage1: VerifiedStage1Artifact,
    stage2: VerifiedOptionalArtifact,
    slot_initramfs: VerifiedOptionalArtifact,
}

fn assemble_verified_bundle(
    manifest: LiveUsbManifest,
    legacy_dir: Option<&Path>,
    retain_strict_extras: bool,
    art: VerifiedBundleArtifacts,
) -> (VerifiedBundleReport, RetainedBundlePayloads) {
    let initramfs_install_error = if manifest.initramfs.is_some() {
        validate_install_initramfs_magic(&art.initramfs.prefix[..art.initramfs.prefix_len]).err()
    } else {
        Some("bundle manifest has no initramfs entry for install".to_string())
    };
    let mzd_boot_payload_sha256 = art.stage1.sha256.clone();
    let display_name = manifest.display_name();
    let mzd_boot_version = art
        .stage1
        .version
        .clone()
        .or(manifest.mzd_boot_version)
        .or_else(|| legacy_dir.and_then(resolve_sidecar_mzd_boot_version));
    let rootfs_tar_sha256 = manifest.rootfs_tar_sha256.map(|d| d.to_hex()).or_else(|| {
        legacy_dir.and_then(|d| {
            lookup_bundle_sha256sums_entry(d, "rootfs.tar")
                .or_else(|| lookup_bundle_sha256sums_entry(d, "boot/rootfs.tar"))
        })
    });

    let retained = RetainedBundlePayloads {
        dtb: retain_strict_extras.then_some(art.dtb.data),
        initramfs: art.initramfs.data,
        stage2_overlay: art.stage2.data,
        slot_initramfs: art.slot_initramfs.data,
    };
    let report = VerifiedBundleReport {
        schema: manifest.schema,
        id: manifest.id,
        name: manifest.name,
        version: manifest.version,
        display_name,
        board: manifest.board,
        kexec_module_path: manifest.kexec_module,
        kexec_module_bytes: art.kexec_mod.bytes,
        kexec_module_sha256: art.kexec_mod.sha256,
        kernel_path: manifest.kernel,
        kernel_bytes: art.kernel.bytes,
        kernel_sha256: art.kernel.sha256,
        dtb_path: manifest.dtb,
        dtb_bytes: art.dtb.bytes,
        dtb_sha256: art.dtb.sha256,
        dtb_bootargs: art.dtb.bootargs,
        initramfs_path: manifest.initramfs,
        initramfs_bytes: art.initramfs.bytes,
        initramfs_sha256: art.initramfs.sha256,
        initramfs_install_error,
        stage1_bin_path: manifest.stage1_bin,
        stage1_bin_bytes: art.stage1.bytes,
        stage1_bin_sha256: art.stage1.sha256,
        stage1_version: art.stage1.version,
        stage2_overlay_path: manifest.stage2_overlay,
        stage2_overlay_bytes: art.stage2.bytes,
        stage2_overlay_sha256: art.stage2.sha256,
        slot_initramfs_path: manifest.slot_initramfs,
        slot_initramfs_bytes: art.slot_initramfs.bytes,
        slot_initramfs_sha256: art.slot_initramfs.sha256,
        mzd_boot_version,
        mzd_boot_payload_sha256,
        rootfs_tar_sha256,
        cmdline: manifest.cmdline,
        install_tips: manifest.install_tips,
        max_unsettled_boots: manifest.safety.max_unsettled_boots,
        defer_on_reverse: manifest.safety.defer_on_reverse,
        escape_hatch: manifest.safety.escape_hatch,
    };
    (report, retained)
}

pub(super) fn verify_bundle_from_source(
    src: &mut BundleSource<'_>,
    manifest: LiveUsbManifest,
    legacy_dir: Option<&Path>,
    retain_strict_extras: bool,
    retain_initramfs: bool,
    cancel: &AtomicBool,
) -> Result<(VerifiedBundleReport, RetainedBundlePayloads), KexecError> {
    if cancel.load(Ordering::Relaxed) {
        return Err(KexecError::Cancelled);
    }
    let is_v2 = manifest.schema == MANIFEST_SCHEMA_V2;
    let kexec_mod = verify_optional_artifact(
        src,
        OptionalArtifactSpec {
            label: "kexec_module",
            rel: manifest.kexec_module.as_ref(),
            expected: manifest.kexec_module_sha256.as_ref(),
            max_bytes: MAX_KEXEC_MODULE_BYTES,
            magic_check: InitramfsMagicCheck::None,
            match_v2_ext: false,
            retain: false,
        },
        cancel,
    )?;
    let kernel = verify_kernel_artifact(src, &manifest.kernel, &manifest.kernel_sha256, cancel)?;
    let dtb = verify_dtb_artifact(src, &manifest.dtb, &manifest.dtb_sha256, cancel)?;
    let initramfs = verify_optional_artifact(
        src,
        OptionalArtifactSpec {
            label: "initramfs",
            rel: manifest.initramfs.as_ref(),
            expected: manifest.initramfs_sha256.as_ref(),
            max_bytes: MAX_LINUX_INITRD_BYTES as u64,
            magic_check: InitramfsMagicCheck::None,
            match_v2_ext: is_v2,
            retain: retain_initramfs,
        },
        cancel,
    )?;
    let stage1 = verify_stage1_bin_artifact(
        src,
        manifest.stage1_bin.as_ref(),
        manifest.stage1_bin_sha256.as_ref(),
        cancel,
    )?;
    let stage2 = verify_optional_artifact(
        src,
        OptionalArtifactSpec {
            label: "stage2_overlay",
            rel: manifest.stage2_overlay.as_ref(),
            expected: manifest.stage2_overlay_sha256.as_ref(),
            max_bytes: MAX_STAGE2_OVERLAY_BYTES,
            magic_check: InitramfsMagicCheck::StockCompatible,
            match_v2_ext: is_v2,
            retain: retain_strict_extras,
        },
        cancel,
    )?;
    let slot_initramfs = verify_optional_artifact(
        src,
        OptionalArtifactSpec {
            label: "slot_initramfs",
            rel: manifest.slot_initramfs.as_ref(),
            expected: manifest.slot_initramfs_sha256.as_ref(),
            max_bytes: MAX_LINUX_INITRD_BYTES as u64,
            magic_check: InitramfsMagicCheck::ModernAllowed,
            match_v2_ext: is_v2,
            retain: retain_strict_extras,
        },
        cancel,
    )?;

    Ok(assemble_verified_bundle(
        manifest,
        legacy_dir,
        retain_strict_extras,
        VerifiedBundleArtifacts {
            kexec_mod,
            kernel,
            dtb,
            initramfs,
            stage1,
            stage2,
            slot_initramfs,
        },
    ))
}
