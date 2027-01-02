// SPDX-License-Identifier: GPL-3.0-or-later
//! Domain value types and structured error enum for `.mzd` bundle `manifest.toml` (schema v2).

#![forbid(unsafe_code)]

use crate::sha256::DigestParseError;
use serde::de::value::StrDeserializer;
use serde::{Deserialize, Serialize};
use std::fmt;
use std::path::{Component, Path, PathBuf};

/// Return `true` iff `s` contains NUL or any ASCII control character (`< 0x20` or `0x7f`).
pub(super) fn has_control_chars(s: &str) -> bool {
    s.bytes().any(|b| b < 0x20 || b == 0x7f)
}

/// Strictly validate a relative POSIX artifact path (`1..=256` bytes, no leading/trailing slash,
/// no backslashes, no colons, no control bytes, no `//`, and strictly `Component::Normal`).
pub fn validate_safe_rel_path(raw: &str) -> Result<(), &'static str> {
    if raw.is_empty() {
        return Err("path must not be empty");
    }
    if raw.len() > 256 {
        return Err("path exceeds 256 bytes");
    }
    if raw.starts_with('/') || raw.starts_with('\\') {
        return Err("absolute paths are forbidden");
    }
    if raw.ends_with('/') || raw.ends_with('\\') {
        return Err("trailing slash is forbidden");
    }
    if raw.contains('\\') {
        return Err("backslashes are forbidden; use forward slashes");
    }
    if raw.contains(':') {
        return Err("colons / drive prefixes are forbidden");
    }
    if has_control_chars(raw) {
        return Err("control characters and NUL bytes are forbidden");
    }
    let mut seg_count = 0usize;
    for seg in raw.split('/') {
        if seg.is_empty() {
            return Err("empty path segment ('//') is forbidden");
        }
        if seg == "." || seg == ".." {
            return Err("relative traversal segments ('.' or '..') are forbidden");
        }
        seg_count += 1;
    }
    if seg_count == 0 {
        return Err("path must contain at least one component");
    }
    for comp in Path::new(raw).components() {
        if !matches!(comp, Component::Normal(_)) {
            return Err("path contains non-normal component");
        }
    }
    Ok(())
}

/// Payload slots declared under `[files]` in a `.mzd` bundle `manifest.toml` (schema v2).
#[derive(Debug, Copy, Clone, PartialEq, Eq, Hash)]
pub enum PayloadKind {
    KexecModule,
    Kernel,
    Dtb,
    Initramfs,
    Stage1Bin,
    Stage2Overlay,
    SlotInitramfs,
}

impl PayloadKind {
    pub const ALL: [Self; 4] = [Self::KexecModule, Self::Kernel, Self::Dtb, Self::Initramfs];

    pub fn as_key(self) -> &'static str {
        match self {
            Self::KexecModule => "kexec_module",
            Self::Kernel => "kernel",
            Self::Dtb => "dtb",
            Self::Initramfs => "initramfs",
            Self::Stage1Bin => "stage1_bin",
            Self::Stage2Overlay => "stage2_overlay",
            Self::SlotInitramfs => "slot_initramfs",
        }
    }
}

impl fmt::Display for PayloadKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_key())
    }
}

/// Validated relative POSIX path guaranteed to stay strictly inside the boot partition root.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct SafeRelPath(String);

impl SafeRelPath {
    /// Validate a relative path from `manifest.toml`.
    pub fn parse(raw: &str) -> Result<Self, ManifestError> {
        validate_safe_rel_path(raw).map_err(|reason| ManifestError::InvalidPath {
            path: raw.to_string(),
            reason: reason.to_string(),
        })?;
        Ok(Self(raw.to_string()))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }

    pub fn segments(&self) -> impl Iterator<Item = &str> {
        self.0.split('/')
    }

    pub fn join_under(&self, root: &Path) -> PathBuf {
        let mut out = root.to_path_buf();
        for seg in self.segments() {
            out.push(seg);
        }
        out
    }

    pub fn to_path_buf(&self) -> PathBuf {
        PathBuf::from(&self.0)
    }
}

impl AsRef<Path> for SafeRelPath {
    fn as_ref(&self) -> &Path {
        Path::new(&self.0)
    }
}

impl fmt::Display for SafeRelPath {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// Chainload handoff mode for `boot/kexec.ko`.
#[derive(Debug, Copy, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum KexecMode {
    /// Decoupled `oc_kexec_jump.ko` + `GLK2` cached `__copy_from_user` DDR3 handoff.
    #[default]
    Staged,
}

impl KexecMode {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Staged => "staged",
        }
    }

    pub fn parse(s: &str) -> Result<Self, ManifestError> {
        Self::deserialize(StrDeserializer::<serde::de::value::Error>::new(s)).map_err(|err| {
            ManifestError::InvalidValue {
                field: "kexec_mode".to_string(),
                reason: err.to_string(),
            }
        })
    }
}

impl fmt::Display for KexecMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Escape hatch policy during early boot.
#[derive(Debug, Copy, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum EscapeHatch {
    /// Holding the Commander Back button during early boot skips chainload to stock Mazda.
    HoldBack,
    /// Escape hatch disabled.
    None,
}

impl EscapeHatch {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::HoldBack => "hold-back",
            Self::None => "none",
        }
    }

    pub fn parse(s: &str) -> Result<Self, ManifestError> {
        Self::deserialize(StrDeserializer::<serde::de::value::Error>::new(s)).map_err(|err| {
            ManifestError::InvalidValue {
                field: "safety.escape_hatch".to_string(),
                reason: err.to_string(),
            }
        })
    }
}

impl fmt::Display for EscapeHatch {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Errors produced while parsing or validating a `.mzd` bundle `manifest.toml`.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ManifestError {
    #[error("failed to read manifest {}: {detail}", path.display())]
    Io { path: PathBuf, detail: String },
    #[error("TOML parse error: {0}")]
    Toml(String),
    #[error("missing required manifest field `{0}`")]
    MissingField(&'static str),
    #[error("unsupported manifest schema {got} (expected {expected})")]
    UnsupportedSchema { got: u32, expected: u32 },
    #[error("invalid payload path {path:?}: {reason}")]
    InvalidPath { path: String, reason: String },
    #[error("invalid SHA-256 digest in `{field}`: {source}")]
    InvalidDigest {
        field: String,
        #[source]
        source: DigestParseError,
    },
    #[error("invalid value for `{field}`: {reason}")]
    InvalidValue { field: String, reason: String },
}
