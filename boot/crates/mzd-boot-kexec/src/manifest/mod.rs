// SPDX-License-Identifier: GPL-3.0-or-later
//! Canonical `.mzd` OS bundle `manifest.toml` (schema v2) types, parser, validator, and serializer.
//!
//! Single source of truth shared directly by `mzd-boot-kexec`, `mzd-carrier`, `mzd-bootstrap`,
//! `mzd-option-a2-ffx00`, and `mzd-pack`. Rejects unknown/duplicate keys and tables, unlisted
//! paths, control characters, unpaired bootloader/recovery slots, and missing SHA-256 digests.

#![forbid(unsafe_code)]

mod parser;
#[cfg(test)]
mod tests;
mod types;

pub use parser::{parse_bundle_manifest, validate_install_tip};
pub use types::{
    validate_safe_rel_path, EscapeHatch, KexecMode, ManifestError, PayloadKind, SafeRelPath,
};

use crate::sha256::{Digest, Sha256};

/// Supported `.mzd` OS bundle `manifest.toml` schema version.
pub const MANIFEST_SCHEMA_V2: u32 = 2;
/// Canonical manifest filename inside a `.mzd` OS bundle archive.
pub const BUNDLE_MANIFEST_FILENAME: &str = "manifest.toml";
/// Canonical human-facing README filename inside a `.mzd` OS bundle archive.
pub const BUNDLE_README_FILENAME: &str = "README.txt";
/// Maximum number of OS-sourced first-time install tips in `manifest.toml` (`install_tips`).
pub const MAX_INSTALL_TIPS: usize = 8;
/// Maximum byte length of each printable-ASCII install tip (`INTER_REG_22` 736 px footer).
pub const MAX_INSTALL_TIP_BYTES: usize = 72;
/// Default anti-bootloop attempt budget if `[safety]` or `max_unsettled_boots` is omitted.
pub const DEFAULT_MAX_UNSETTLED_BOOTS: u32 = 2;
/// Upper bound on `max_unsettled_boots` for carrier chainloads.
pub const MAX_UNSETTLED_BOOTS_LIMIT: u32 = 64;
/// Upper bound on `max_unsettled_boots` for `.mzd` OS bundles.
pub const MAX_LIVE_USB_UNSETTLED_BOOTS: u32 = 10;
/// Maximum accepted `manifest.toml` file size (`64 KiB`).
pub const MAX_MANIFEST_BYTES: u64 = 64 * 1024;
/// Default display label when optional `name` is omitted or blank in `manifest.toml`.
pub const DEFAULT_UNNAMED_OS: &str = "<unnamed>";
/// Alias retained for compatibility.
pub const DEFAULT_USB_OS_NAME: &str = DEFAULT_UNNAMED_OS;
/// Maximum length of optional short ASCII `version` in `manifest.toml`.
pub const MAX_VERSION_BYTES: usize = 24;
/// Maximum length of optional machine-stable `id` in `manifest.toml`.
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

/// SHA-256 digests extracted from `[files]` of a `.mzd` bundle `manifest.toml`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Sha256Manifest {
    pub kexec_module: Option<Digest>,
    pub kernel: Digest,
    pub dtb: Digest,
    pub initramfs: Option<Digest>,
    pub stage1_bin: Option<Digest>,
    pub stage2_overlay: Option<Digest>,
    pub slot_initramfs: Option<Digest>,
}

impl Sha256Manifest {
    pub fn get(&self, kind: PayloadKind) -> Option<Digest> {
        match kind {
            PayloadKind::KexecModule => self.kexec_module,
            PayloadKind::Kernel => Some(self.kernel),
            PayloadKind::Dtb => Some(self.dtb),
            PayloadKind::Initramfs => self.initramfs,
            PayloadKind::Stage1Bin => self.stage1_bin,
            PayloadKind::Stage2Overlay => self.stage2_overlay,
            PayloadKind::SlotInitramfs => self.slot_initramfs,
        }
    }
}

/// `[safety]` section of `manifest.toml`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SafetyPolicy {
    pub max_unsettled_boots: u32,
    pub defer_on_reverse: bool,
    pub escape_hatch: EscapeHatch,
}

impl Default for SafetyPolicy {
    fn default() -> Self {
        Self {
            max_unsettled_boots: DEFAULT_MAX_UNSETTLED_BOOTS,
            defer_on_reverse: true,
            escape_hatch: EscapeHatch::HoldBack,
        }
    }
}

/// Canonical parsed and strictly validated `.mzd` bundle `manifest.toml` (schema v2).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BootManifest {
    pub schema: u32,
    pub id: Option<String>,
    pub name: String,
    pub version: Option<String>,
    pub mzd_boot_version: Option<String>,
    pub board: String,
    pub kexec_mode: KexecMode,
    pub kexec_module: Option<SafeRelPath>,
    pub kernel: SafeRelPath,
    pub dtb: SafeRelPath,
    pub initramfs: Option<SafeRelPath>,
    pub stage1_bin: Option<SafeRelPath>,
    pub stage2_overlay: Option<SafeRelPath>,
    pub slot_initramfs: Option<SafeRelPath>,
    pub cmdline: Option<String>,
    pub install_tips: Vec<String>,
    pub sha256: Sha256Manifest,
    pub safety: SafetyPolicy,
}

impl BootManifest {
    /// Parse and strictly validate a `.mzd` bundle `manifest.toml` document (`schema = 2`).
    pub fn parse_bundle(input: &str) -> Result<Self, ManifestError> {
        parser::parse_bundle_manifest(input)
    }

    /// Display label formatted as `<Name> <Version>` when `version` is present, else `<Name>`.
    pub fn display_name(&self) -> String {
        format_os_display_name(&self.name, self.version.as_deref())
    }

    /// Return all declared payloads in canonical verification order.
    pub fn payloads(&self) -> Vec<(PayloadKind, &SafeRelPath, Digest)> {
        let mut out = Vec::with_capacity(7);
        if let (Some(rel), Some(digest)) = (&self.kexec_module, self.sha256.kexec_module) {
            out.push((PayloadKind::KexecModule, rel, digest));
        }
        out.push((PayloadKind::Kernel, &self.kernel, self.sha256.kernel));
        out.push((PayloadKind::Dtb, &self.dtb, self.sha256.dtb));
        if let (Some(rel), Some(digest)) = (&self.initramfs, self.sha256.initramfs) {
            out.push((PayloadKind::Initramfs, rel, digest));
        }
        if let (Some(rel), Some(digest)) = (&self.stage1_bin, self.sha256.stage1_bin) {
            out.push((PayloadKind::Stage1Bin, rel, digest));
        }
        if let (Some(rel), Some(digest)) = (&self.stage2_overlay, self.sha256.stage2_overlay) {
            out.push((PayloadKind::Stage2Overlay, rel, digest));
        }
        if let (Some(rel), Some(digest)) = (&self.slot_initramfs, self.sha256.slot_initramfs) {
            out.push((PayloadKind::SlotInitramfs, rel, digest));
        }
        out
    }

    /// Compute a canonical fingerprint of this boot image (board, paths, cmdline, and digests).
    pub fn fingerprint(&self) -> Digest {
        let mut h = Sha256::new();
        h.update(b"mzd-carrier-v1\0");
        h.update(&self.schema.to_be_bytes());
        hash_len_prefixed(&mut h, self.board.as_bytes());
        for (kind, rel, digest) in self.payloads() {
            hash_len_prefixed(&mut h, kind.as_key().as_bytes());
            hash_len_prefixed(&mut h, rel.as_str().as_bytes());
            h.update(digest.as_bytes());
        }
        if let Some(ref cmd) = self.cmdline {
            h.update(&[1]);
            hash_len_prefixed(&mut h, cmd.as_bytes());
        } else {
            h.update(&[0]);
        }
        hash_len_prefixed(&mut h, self.kexec_mode.as_str().as_bytes());
        h.finalize()
    }

    /// Serialize into canonical `.mzd` bundle `manifest.toml` (schema v2, plain-English keys).
    pub fn to_bundle_toml_string(&self) -> String {
        parser::serialize_bundle_manifest(self)
    }
}

fn hash_len_prefixed(h: &mut Sha256, bytes: &[u8]) {
    h.update(&(bytes.len() as u64).to_be_bytes());
    h.update(bytes);
}
