// SPDX-License-Identifier: GPL-3.0-or-later
//! Strict fail-closed parser for `cmu-boot.toml` (schema = 1) USB Live-CD manifests.
//!
//! 100% compatible with plain 1-partition FAT32 Live-CD USB sticks (including Greenlight OS
//! and third-party Mazda Connect Gen-1 OS images). Rejects unknown/duplicate keys, path
//! traversal (`..`), absolute paths, control characters, and missing SHA-256 digests.

#![forbid(unsafe_code)]

mod parser;
#[cfg(test)]
mod tests;

pub use parser::parse_manifest;

use crate::sha256::Digest;
use std::fmt;
use std::path::PathBuf;

/// Supported `cmu-boot.toml` schema version.
pub const SUPPORTED_SCHEMA: u32 = 1;

/// Default display label when optional `name` is omitted or blank in `cmu-boot.toml`.
pub const DEFAULT_UNNAMED_OS: &str = "<unnamed>";
/// Alias retained for compatibility.
pub const DEFAULT_USB_OS_NAME: &str = DEFAULT_UNNAMED_OS;
/// Maximum length of optional short ASCII `version` in `cmu-boot.toml`.
pub const MAX_VERSION_BYTES: usize = 24;
/// Maximum length of optional machine-stable `id` in `cmu-boot.toml`.
pub const MAX_ID_BYTES: usize = 48;

/// Validate an optional stable machine OS identifier (`[a-z0-9][a-z0-9_-]{0,47}`).
pub fn is_valid_manifest_id(raw: &str) -> bool {
    let bytes = raw.as_bytes();
    if bytes.is_empty() || bytes.len() > MAX_ID_BYTES {
        return false;
    }
    if !(bytes[0].is_ascii_lowercase() || bytes[0].is_ascii_digit()) {
        return false;
    }
    bytes
        .iter()
        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || *b == b'-' || *b == b'_')
}

/// Format `<Name> <Version>` when `version` is non-empty, or `<Name>` (or `<unnamed>`) with
/// zero trailing whitespace when `version` is omitted or blank.
pub fn format_os_display_name(name: &str, version: Option<&str>) -> String {
    let base = name.trim();
    let base = if base.is_empty() {
        DEFAULT_UNNAMED_OS
    } else {
        base
    };
    match version.map(str::trim).filter(|v| !v.is_empty()) {
        Some(v) if !base.contains(v) => format!("{base} {v}"),
        _ => base.to_string(),
    }
}

/// Maximum permitted `cmu-boot.toml` size (`64 KiB`).
pub const MAX_MANIFEST_BYTES: u64 = 64 * 1024;

/// Parsed safety policy from `[safety]`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ManifestSafety {
    pub max_unsettled_boots: u32,
    pub defer_on_reverse: bool,
    pub escape_hatch: String,
}

impl Default for ManifestSafety {
    fn default() -> Self {
        Self {
            max_unsettled_boots: 2,
            defer_on_reverse: true,
            escape_hatch: "hold-back".to_string(),
        }
    }
}

/// Parsed and validated `cmu-boot.toml` manifest.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LiveUsbManifest {
    pub schema: u32,
    pub id: Option<String>,
    pub name: String,
    pub version: Option<String>,
    pub mzd_boot_version: Option<String>,
    pub board: String,
    pub kexec_module: Option<PathBuf>,
    pub kernel: PathBuf,
    pub dtb: PathBuf,
    pub initramfs: Option<PathBuf>,
    /// Optional `#38` Stage 1 bare-metal SPL image (`MZD1` header + CRC-32 verified, `<= 256 KiB`)
    /// flashed into `/dev/ffx00` during Two-Stage 4-partition installs and bootloader updates.
    pub stage1_bin: Option<PathBuf>,
    /// Optional `#37` Pure-Stock-`3.0.35` Stage 2 overlay (`stage2-overlay.cpio.gz` or `.cpio`)
    /// installed into `p3:/mzd-boot/factory/` and used for direct Bone-Stock OEM -> Stage 2 entry.
    pub stage2_overlay: Option<PathBuf>,
    /// Optional minimal slot switch-root initramfs staged into `p4:/mzd-boot/slots/{a|b}/boot/`.
    pub slot_initramfs: Option<PathBuf>,
    pub cmdline: Option<String>,
    pub kexec_module_sha256: Option<Digest>,
    pub kernel_sha256: Digest,
    pub dtb_sha256: Digest,
    pub initramfs_sha256: Option<Digest>,
    pub stage1_bin_sha256: Option<Digest>,
    pub stage2_overlay_sha256: Option<Digest>,
    pub slot_initramfs_sha256: Option<Digest>,
    /// Optional pack-time SHA-256 of `rootfs.tar` for zero-unpack OS identity matching.
    pub rootfs_tar_sha256: Option<Digest>,
    pub safety: ManifestSafety,
}

impl LiveUsbManifest {
    /// Display label formatted as `<Name> <Version>` when `version` is present, else `<Name>`
    /// (or `<unnamed>` when `name` was omitted/blank).
    pub fn display_name(&self) -> String {
        format_os_display_name(&self.name, self.version.as_deref())
    }
}

/// Manifest parsing or validation error.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ManifestError(pub String);

impl fmt::Display for ManifestError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for ManifestError {}
