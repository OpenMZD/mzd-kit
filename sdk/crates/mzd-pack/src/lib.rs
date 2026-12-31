// SPDX-License-Identifier: GPL-3.0-or-later
//! `mzd-pack` — Zero-kernel-compile ~2-second guest overlay packer for `mzd-kit`.
//!
//! Combines a pinned `mzd-kit-base-<ver>.tar.zst` (verified against `mzd-kit.lock`) with a
//! compiled guest binary + assets described in `mzd-guest.toml`, producing a 4-byte-aligned
//! Linux `newc` CPIO guest overlay appended directly onto the base initramfs (`0x1C00_0000`).
//!
//! Emits a ready-to-drop plain FAT32 Live-USB directory (`cmu-boot.toml` validated through
//! `mzd_boot_kexec::manifest::parse_manifest`, `zImage`, DTB, guest `initramfs`, optional
//! Two-Stage `mzd-stage1.bin` / `stage2-overlay.cpio.gz` / `slot-initramfs.cpio.zst` and
//! `rootfs.tar`, plus `SHA256SUMS`).

#![forbid(unsafe_code)]

pub mod archive;
mod base;
pub mod bsp;
pub mod compat;
pub mod manifest;
mod overlay;
mod pack;
mod verify;
mod verify_strict;

pub use base::{
    check_lock_bundle_compatibility, write_lock_for_bundle, write_lock_for_bundle_and_layers,
};
pub use bsp::{
    ArtifactReport, BaseBundleOptions, OwnedCpioEntry, SlotInitramfsOptions, Stage1PackOptions,
    Stage1Report, decode_initramfs_stream, pack_base_bundle, pack_layer_tarball,
    pack_slot_initramfs, pack_stage1_bin, pack_stage2_overlay, parse_all_newc_entries,
    verify_stage1_bin, verify_static_arm32_elf,
};
pub use overlay::{
    append_compressed_overlay_to_initramfs, append_overlay_to_initramfs, build_guest_overlay_cpio,
    build_guest_overlay_cpio_with_binary, build_layers_overlay_cpio, validate_overlay_target_path,
};
pub use pack::{PackExtras, pack_guest, pack_guest_with_extras};
pub use verify::{
    verify_live_usb_dir, verify_live_usb_dir_strict, verify_live_usb_dir_with_options,
};

use crate::archive::TarError;
use crate::compat::CompatWarning;
use crate::manifest::PackManifestError;
use mzd_boot_kexec::manifest::LiveUsbManifest;
use mzd_boot_kexec::sha256::{Digest, Sha256};
use std::collections::BTreeMap;
use std::fmt;
use std::fs;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;

/// Maximum total guest overlay raw payload cap (32 MiB).
pub const MAX_GUEST_OVERLAY_BYTES: usize = 32 * 1024 * 1024;
/// Relative path of optional OS-sourced first-time install tips inside a Live-USB bundle.
pub const INSTALL_TIPS_REL_PATH: &str = "boot/install-tips.txt";
/// Maximum byte length of `boot/install-tips.txt` (8 lines × 72 bytes + newlines fits in <= 1 KiB;
/// capped strictly at 4 KiB to bound Stage 2 memory usage).
pub const MAX_INSTALL_TIPS_FILE_BYTES: usize = 4096;

/// Maximum number of asset files inside a single guest overlay.
pub const MAX_GUEST_ASSET_FILES: usize = 1024;
/// Maximum size of a Pure-Stock-`3.0.35` Stage 2 overlay CPIO archive (`12 MiB`).
pub const MAX_STAGE2_OVERLAY_BYTES: usize = 12 * 1024 * 1024;
/// Maximum size of an optional minimal Stage 1 `slot-initramfs` (`64 MiB`).
pub const MAX_SLOT_INITRAMFS_BYTES: usize = 64 * 1024 * 1024;

/// Output artifact format emitted by `mzd-pack`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OutputFormat {
    LiveUsb,
}

/// Packing options.
#[derive(Debug, Clone)]
pub struct PackOptions {
    pub guest_dir: PathBuf,
    pub guest_manifest_path: PathBuf,
    pub lock_path: PathBuf,
    pub binary_override: Option<PathBuf>,
    pub base_bundle_override: Option<PathBuf>,
    pub layer_overrides: BTreeMap<String, PathBuf>,
    pub out_dir: PathBuf,
    pub format: OutputFormat,
    /// Optional OS rootfs directory archived into `<live-usb>/rootfs.tar` (`TarTreePolicy::OsRootfs`)
    /// so a single plain FAT32 USB stick carries both Live-USB `Try` and Two-Stage `Install` payloads.
    pub rootfs_dir: Option<PathBuf>,
    /// Optional prebuilt POSIX USTAR `rootfs.tar` staged directly into `<live-usb>/rootfs.tar`.
    /// Mutually exclusive with `rootfs_dir`.
    pub rootfs_tar: Option<PathBuf>,
    /// Optional `#38` bare-metal Stage 1 bootloader (`mzd-stage1.bin`, `MZD1` header + CRC-32
    /// verified). Must be paired with `stage2_overlay` (or auto-discovered from the base tarball).
    pub stage1_bin: Option<PathBuf>,
    /// Optional `#37` Pure-Stock-`3.0.35` Stage 2 overlay (`stage2-overlay.cpio.gz` or `.cpio`).
    /// Must be paired with `stage1_bin` (or auto-discovered from the base tarball).
    pub stage2_overlay: Option<PathBuf>,
    /// Optional minimal Stage 1 slot initramfs (`slot-initramfs.cpio.zst` / `.gz` / `.cpio`)
    /// staged into `p4:/mzd-boot/slots/{a|b}/boot/` for fast `switch_root`.
    pub slot_initramfs: Option<PathBuf>,
    pub allow_host_binary: bool,
    pub allow_bench_cmdline: bool,
    /// Explicit opt-in to pack a Two-Stage (`stage1_bin` / `stage2_overlay`) Live-USB bundle
    /// without `rootfs.tar` (live-only test bundles that cannot run Mazda Boot OS install/update).
    /// Defaults to `false` (fail-closed).
    pub allow_live_only_no_rootfs: bool,
}

/// Summary returned after a successful pack run.
#[derive(Debug, Clone)]
pub struct PackReport {
    pub guest_id: String,
    pub kit_version: String,
    pub profile: String,
    pub format: OutputFormat,
    pub layers_applied: Vec<String>,
    pub layer_overlay_cpio_bytes: usize,
    pub guest_overlay_cpio_bytes: usize,
    pub final_initramfs_bytes: usize,
    pub stage1_bin_bytes: Option<usize>,
    pub stage1_version: Option<String>,
    pub stage2_overlay_bytes: Option<usize>,
    pub slot_initramfs_bytes: Option<usize>,
    pub zimage_bytes: usize,
    pub dtb_bytes: usize,
    pub rootfs_tar_bytes: Option<u64>,
    pub rootfs_tar_sha256: Option<Digest>,
    pub elapsed: Duration,
    pub live_usb_dir: Option<PathBuf>,
    pub verified_manifest: Option<LiveUsbManifest>,
    pub compat_warnings: Vec<CompatWarning>,
}

/// Unified fail-closed error type for `mzd-pack`.
#[derive(Debug)]
pub enum PackError {
    Io(String),
    Manifest(PackManifestError),
    Tar(TarError),
    Integrity(String),
    Safety(String),
}

impl fmt::Display for PackError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(s) => write!(f, "I/O error: {s}"),
            Self::Manifest(e) => write!(f, "manifest error: {e}"),
            Self::Tar(e) => write!(f, "base bundle tar error: {e}"),
            Self::Integrity(s) => write!(f, "integrity error: {s}"),
            Self::Safety(s) => write!(f, "safety violation: {s}"),
        }
    }
}

impl std::error::Error for PackError {}

impl From<PackManifestError> for PackError {
    fn from(e: PackManifestError) -> Self {
        Self::Manifest(e)
    }
}

impl From<TarError> for PackError {
    fn from(e: TarError) -> Self {
        Self::Tar(e)
    }
}

/// Verify that `bytes` is a 32-bit little-endian ARM ELF (`ELFCLASS32`, `ELFDATA2LSB`, `EM_ARM = 40`).
pub fn is_valid_arm32_elf(bytes: &[u8]) -> bool {
    if bytes.len() < 52 {
        return false;
    }
    if &bytes[0..4] != b"\x7fELF" || bytes[4] != 1 || bytes[5] != 1 {
        return false;
    }
    let e_machine = u16::from_le_bytes([bytes[18], bytes[19]]);
    e_machine == 40
}

pub(crate) fn sha256_bytes(data: &[u8]) -> Digest {
    Sha256::hash_bytes(data)
}

pub(crate) fn read_regular_no_symlink(path: &Path, max_bytes: usize) -> Result<Vec<u8>, PackError> {
    let meta = fs::symlink_metadata(path)
        .map_err(|e| PackError::Io(format!("stat {}: {e}", path.display())))?;
    if meta.file_type().is_symlink() || !meta.is_file() {
        return Err(PackError::Safety(format!(
            "refusing non-regular or symlink path: {}",
            path.display()
        )));
    }
    if meta.len() as usize > max_bytes {
        return Err(PackError::Safety(format!(
            "file {} exceeds cap {} bytes ({} bytes)",
            path.display(),
            max_bytes,
            meta.len()
        )));
    }
    fs::read(path).map_err(|e| PackError::Io(format!("read {}: {e}", path.display())))
}

pub(crate) fn write_file_strict(path: &Path, bytes: &[u8]) -> Result<(), PackError> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .map_err(|e| PackError::Io(format!("mkdir {}: {e}", parent.display())))?;
    }
    if let Ok(meta) = fs::symlink_metadata(path)
        && meta.file_type().is_symlink()
    {
        return Err(PackError::Safety(format!(
            "refusing to overwrite symlink: {}",
            path.display()
        )));
    }
    fs::write(path, bytes).map_err(|e| PackError::Io(format!("write {}: {e}", path.display())))
}

pub(crate) fn write_sha256sums(dir: &Path, files: &[(&str, Digest)]) -> Result<(), PackError> {
    let mut lines = String::new();
    let mut sorted: Vec<(&str, Digest)> = files.to_vec();
    sorted.sort_by(|a, b| a.0.cmp(b.0));
    for (name, digest) in sorted {
        lines.push_str(&format!("{}  {}\n", digest.to_hex(), name));
    }
    write_file_strict(&dir.join("SHA256SUMS"), lines.as_bytes())
}

pub(crate) fn stream_sha256_file(path: &Path) -> Result<(u64, Digest), PackError> {
    let meta = fs::symlink_metadata(path)
        .map_err(|e| PackError::Io(format!("stat {}: {e}", path.display())))?;
    if meta.file_type().is_symlink() || !meta.file_type().is_file() {
        return Err(PackError::Safety(format!(
            "refusing non-regular or symlink path: {}",
            path.display()
        )));
    }
    let mut src =
        fs::File::open(path).map_err(|e| PackError::Io(format!("open {}: {e}", path.display())))?;
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; 64 * 1024];
    let mut total = 0u64;
    loop {
        let n = src
            .read(&mut buf)
            .map_err(|e| PackError::Io(format!("read {}: {e}", path.display())))?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
        total = total.saturating_add(n as u64);
    }
    Ok((total, hasher.finalize()))
}

pub(crate) fn stream_copy_regular_hashed(
    src_path: &Path,
    dst_path: &Path,
) -> Result<(u64, Digest), PackError> {
    if matches!(fs::symlink_metadata(dst_path), Ok(meta) if meta.file_type().is_symlink()) {
        return Err(PackError::Safety(format!(
            "refusing to overwrite symlink: {}",
            dst_path.display()
        )));
    }
    let mut src = fs::File::open(src_path)
        .map_err(|e| PackError::Io(format!("open {}: {e}", src_path.display())))?;
    let tmp_path = dst_path.with_extension(format!("tar.tmp.{}", std::process::id()));
    let _ = fs::remove_file(&tmp_path);
    let mut dst = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&tmp_path)
        .map_err(|e| PackError::Io(format!("create {}: {e}", tmp_path.display())))?;
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; 64 * 1024];
    let mut total = 0u64;
    loop {
        let n = src
            .read(&mut buf)
            .map_err(|e| PackError::Io(format!("read {}: {e}", src_path.display())))?;
        if n == 0 {
            break;
        }
        dst.write_all(&buf[..n]).map_err(|e| {
            let _ = fs::remove_file(&tmp_path);
            PackError::Io(format!("write {}: {e}", tmp_path.display()))
        })?;
        hasher.update(&buf[..n]);
        total = total.saturating_add(n as u64);
    }
    dst.sync_all().map_err(|e| {
        let _ = fs::remove_file(&tmp_path);
        PackError::Io(format!("fsync {}: {e}", tmp_path.display()))
    })?;
    drop(dst);
    fs::rename(&tmp_path, dst_path).map_err(|e| {
        let _ = fs::remove_file(&tmp_path);
        PackError::Io(format!("rename -> {}: {e}", dst_path.display()))
    })?;
    Ok((total, hasher.finalize()))
}

pub(crate) fn lookup_sha256sums_digest(dir: &Path, rel: &str) -> Result<Option<Digest>, PackError> {
    let sums_path = dir.join("SHA256SUMS");
    if fs::symlink_metadata(&sums_path).is_err() {
        return Ok(None);
    }
    let raw = read_regular_no_symlink(&sums_path, 64 * 1024)?;
    let text = std::str::from_utf8(&raw)
        .map_err(|_| PackError::Integrity("SHA256SUMS is not UTF-8".to_string()))?;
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
            let d = Digest::from_hex(hex).map_err(|e| {
                PackError::Integrity(format!("invalid SHA256SUMS entry for `{rel}`: {e}"))
            })?;
            return Ok(Some(d));
        }
    }
    Ok(None)
}
