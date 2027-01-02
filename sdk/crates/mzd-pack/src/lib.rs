// SPDX-License-Identifier: GPL-3.0-or-later
//! `mzd-pack` — Zero-kernel-compile ~2-second guest overlay packer for `mzd-kit`.
//!
//! Combines a pinned `mzd-kit-base-<ver>.tar.zst` (verified against `mzd-kit.lock`) with a
//! compiled guest binary + assets described in `mzd-guest.toml`, producing a 4-byte-aligned
//! Linux `newc` CPIO guest overlay appended directly onto the base initramfs (`0x1C00_0000`).
//!
//! Emits and verifies strictly single-file `.mzd` OS bundle archives (`README.txt`,
//! `manifest.toml` schema v2 with `[files]` + inline `install_tips`, `os/{zImage,board.dtb,
//! initramfs.cpio.*}`, and optional `boot/{loader.bin,recovery.cpio.*,early-init.cpio.*,
//! kexec.ko}`). `mzd-pack` stays 100% decoupled from `mzd-bootstrap` and Stock USB triggers.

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
    check_lock_bundle_compatibility, extract_bootstrap_from_base, write_lock_for_bundle,
    write_lock_for_bundle_and_layers,
};
pub use bsp::{
    ArtifactReport, BOOTSTRAP_BIN_TAR_PATH, BaseBundleOptions, OwnedCpioEntry,
    SlotInitramfsOptions, Stage1PackOptions, Stage1Report, decode_initramfs_stream,
    is_usb_wifi_firmware, pack_base_bundle, pack_layer_tarball, pack_slot_initramfs,
    pack_stage1_bin, pack_stage2_overlay, parse_all_newc_entries, verify_stage1_bin,
    verify_static_arm32_elf,
};
pub use overlay::{
    append_compressed_overlay_to_initramfs, append_overlay_to_initramfs, build_guest_overlay_cpio,
    build_guest_overlay_cpio_with_binary, build_layers_overlay_cpio, validate_overlay_target_path,
};
pub use pack::{PackExtras, pack_guest, pack_guest_with_extras};
pub use verify::{
    verify_mzd_bundle_file, verify_mzd_bundle_file_strict,
    verify_mzd_bundle_file_with_required_files,
};

use crate::archive::TarError;
use crate::compat::CompatWarning;
use crate::manifest::PackManifestError;
use mzd_boot_kexec::manifest::BootManifest;
use mzd_boot_kexec::sha256::{Digest, Sha256};
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

/// Maximum total guest overlay raw payload cap (32 MiB).
pub const MAX_GUEST_OVERLAY_BYTES: usize = 32 * 1024 * 1024;
/// Maximum number of asset files inside a single guest overlay.
pub const MAX_GUEST_ASSET_FILES: usize = 1024;
/// Maximum size of a Pure-Stock-`3.0.35` Boot Menu / Recovery CPIO archive (`12 MiB`).
pub const MAX_STAGE2_OVERLAY_BYTES: usize = 12 * 1024 * 1024;
/// Maximum size of an optional minimal Stage 1 `early-init` initramfs (`64 MiB`).
pub const MAX_SLOT_INITRAMFS_BYTES: usize = 64 * 1024 * 1024;

/// Packing options for emitting a single-file `.mzd` OS bundle archive.
#[derive(Debug, Clone)]
pub struct PackOptions {
    pub guest_dir: PathBuf,
    pub guest_manifest_path: PathBuf,
    pub lock_path: PathBuf,
    pub binary_override: Option<PathBuf>,
    pub base_bundle_override: Option<PathBuf>,
    pub layer_overrides: BTreeMap<String, PathBuf>,
    /// Output `.mzd` OS bundle file path (e.g. `dist/my-os-1.0.0.mzd`).
    pub out_bundle: PathBuf,
    /// Optional `#38` bare-metal Stage 1 bootloader (`boot/loader.bin`, `MZD1` header + CRC-32
    /// verified). Must be paired with `stage2_overlay` (or auto-discovered from the base tarball).
    pub stage1_bin: Option<PathBuf>,
    /// Optional `#37` Pure-Stock-`3.0.35` Boot Menu / Recovery archive (`boot/recovery.cpio.*`).
    /// Must be paired with `stage1_bin` (or auto-discovered from the base tarball).
    pub stage2_overlay: Option<PathBuf>,
    /// Optional minimal Stage 1 early-init (`boot/early-init.cpio.*`) staged into
    /// `p4:/mzd-boot/os/boot/` for fast `switch_root`.
    pub slot_initramfs: Option<PathBuf>,
    pub allow_host_binary: bool,
    pub allow_bench_cmdline: bool,
    /// Explicit opt-in to pack a `.mzd` bundle with bootloader/recovery payloads and a
    /// non-zstd/non-newc base initramfs (live-only test bundles that cannot run OS install/update).
    /// Defaults to `false` (fail-closed).
    pub allow_live_only_no_rootfs: bool,
}

/// Summary returned after a successful `.mzd` pack run.
#[derive(Debug, Clone)]
pub struct PackReport {
    pub guest_id: String,
    pub kit_version: String,
    pub profile: String,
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
    pub elapsed: Duration,
    pub mzd_bundle: PathBuf,
    pub verified_manifest: BootManifest,
    pub compat_warnings: Vec<CompatWarning>,
}

/// Unified fail-closed error type for `mzd-pack`.
#[derive(Debug, thiserror::Error)]
pub enum PackError {
    #[error("I/O error: {0}")]
    Io(String),
    #[error("manifest error: {0}")]
    Manifest(#[from] PackManifestError),
    #[error("base bundle tar error: {0}")]
    Tar(#[from] TarError),
    #[error("integrity error: {0}")]
    Integrity(String),
    #[error("safety violation: {0}")]
    Safety(String),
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
