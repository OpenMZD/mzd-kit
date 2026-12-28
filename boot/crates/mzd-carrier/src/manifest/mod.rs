// SPDX-License-Identifier: GPL-3.0-or-later
//! Strict schema v1 parser, validator, and serializer for `/cmu-boot.toml`.
//!
//! Implements the Generic CMU SD-Card Chainload Boot Specification (`docs/boot-spec.md`):
//! - Requires `schema = 1`, `name`, `board`, relative payload paths (`kexec_module`, `kernel`,
//!   `dtb`, plus optional `initramfs` for backward compatibility), and matching `[sha256]` digests.
//! - Rejects path traversal (`..`), `.`, absolute paths, backslashes, drive
//!   prefixes, control chars, duplicate keys/tables, and unknown keys/tables.

mod parser;
mod toml_lex;

use crate::sha256::{Digest, DigestParseError, Sha256};
use std::fmt;
use std::fs;
use std::io::Read;
use std::path::{Component, Path, PathBuf};
use toml_lex::toml_quote;

/// Supported `cmu-boot.toml` schema version.
pub const MANIFEST_SCHEMA_V1: u32 = 1;

/// Default descriptor filename at the root of the FAT32 `CMUBOOT` partition.
pub const DEFAULT_MANIFEST_FILENAME: &str = "cmu-boot.toml";

/// Default anti-bootloop attempt budget if `[safety]` or `max_unsettled_boots` is omitted.
pub const DEFAULT_MAX_UNSETTLED_BOOTS: u32 = 2;

/// Upper bound on `max_unsettled_boots` to prevent accidentally disabling bootloop protection.
pub const MAX_UNSETTLED_BOOTS_LIMIT: u32 = 64;

/// Maximum accepted `cmu-boot.toml` file size (64 KiB).
pub const MAX_MANIFEST_BYTES: u64 = 64 * 1024;

/// Chainload & optional standalone bootloader payload slots defined by schema v1.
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
    /// Validate a relative path from `cmu-boot.toml`.
    pub fn parse(raw: &str) -> Result<Self, ManifestError> {
        let err = |reason: &str| ManifestError::InvalidPath {
            path: raw.to_string(),
            reason: reason.to_string(),
        };
        if raw.is_empty() {
            return Err(err("path must not be empty"));
        }
        if raw.starts_with('/') || raw.starts_with('\\') {
            return Err(err("absolute paths are forbidden"));
        }
        if raw.ends_with('/') || raw.ends_with('\\') {
            return Err(err("trailing slash is forbidden"));
        }
        if raw.contains('\\') {
            return Err(err("backslashes are forbidden; use forward slashes"));
        }
        if raw.contains(':') {
            return Err(err("colons / drive prefixes are forbidden"));
        }
        if raw.bytes().any(|b| b < 0x20 || b == 0x7f) {
            return Err(err("control characters and NUL bytes are forbidden"));
        }

        let mut segment_count = 0usize;
        for seg in raw.split('/') {
            if seg.is_empty() {
                return Err(err("empty path segment ('//') is forbidden"));
            }
            if seg == "." || seg == ".." {
                return Err(err(
                    "relative traversal segments ('.' or '..') are forbidden",
                ));
            }
            segment_count += 1;
        }
        if segment_count == 0 {
            return Err(err("path must contain at least one component"));
        }

        // Cross-check with std::path::Path components as defense in depth.
        for comp in Path::new(raw).components() {
            if !matches!(comp, Component::Normal(_)) {
                return Err(err("path contains non-normal component"));
            }
        }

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
}

impl fmt::Display for SafeRelPath {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// Chainload handoff mode for `kexec_module` in `cmu-boot.toml`.
///
/// Legacy monolithic `.incbin` (`embedded`) mode has been removed in Phase 1.5; all builds
/// standardize on decoupled `oc_kexec_jump.ko` + `GLK2` cached `__copy_from_user` DDR3 handoff.
#[derive(Debug, Copy, Clone, PartialEq, Eq, Default)]
pub enum KexecMode {
    /// Decoupled ~6 KiB `oc_kexec_jump.ko` + `GLK2` cached `__copy_from_user` DDR3 handoff
    /// (`0x37ff1000` descriptor -> `0x38000000` staging), supporting payloads up to 64 MiB.
    #[default]
    Staged,
}

impl KexecMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Staged => "staged",
        }
    }

    pub fn parse(s: &str) -> Result<Self, ManifestError> {
        match s {
            "staged" => Ok(Self::Staged),
            "embedded" => Err(ManifestError::InvalidValue {
                field: "kexec_mode".to_string(),
                reason: "legacy \"embedded\" kexec_mode has been removed; use \"staged\" (oc_kexec_jump.ko)"
                    .to_string(),
            }),
            other => Err(ManifestError::InvalidValue {
                field: "kexec_mode".to_string(),
                reason: format!("unsupported kexec_mode {other:?} (expected \"staged\")"),
            }),
        }
    }
}

impl fmt::Display for KexecMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Escape hatch policy during early boot.
#[derive(Debug, Copy, Clone, PartialEq, Eq)]
pub enum EscapeHatch {
    /// Holding the Commander Back button during early boot skips chainload -> stock Mazda.
    HoldBack,
    /// Escape hatch disabled.
    None,
}

impl EscapeHatch {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::HoldBack => "hold-back",
            Self::None => "none",
        }
    }

    pub fn parse(s: &str) -> Result<Self, ManifestError> {
        match s {
            "hold-back" => Ok(Self::HoldBack),
            "none" => Ok(Self::None),
            other => Err(ManifestError::InvalidValue {
                field: "safety.escape_hatch".to_string(),
                reason: format!(
                    "unsupported escape_hatch {other:?} (expected \"hold-back\" or \"none\")"
                ),
            }),
        }
    }
}

impl fmt::Display for EscapeHatch {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// `[sha256]` section of `cmu-boot.toml`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Sha256Manifest {
    pub kexec_module: Digest,
    pub kernel: Digest,
    pub dtb: Digest,
    /// Optional (`None`) when initramfs is embedded directly inside `zImage`
    /// (`CONFIG_INITRAMFS_SOURCE`). Must be paired with `manifest.initramfs`.
    pub initramfs: Option<Digest>,
    /// Optional `#38` Stage 1 bare-metal SPL (`mzd-stage1.bin`) SHA-256 digest.
    pub stage1_bin: Option<Digest>,
    /// Optional `#37` Stock-`3.0.35` Stage 2 overlay (`stage2-overlay.cpio[.gz]`) SHA-256 digest.
    pub stage2_overlay: Option<Digest>,
    /// Optional minimal slot initramfs (`slot-initramfs.cpio.zst`) SHA-256 digest.
    pub slot_initramfs: Option<Digest>,
    /// Optional precomputed `rootfs.tar` SHA-256 digest (`[sha256].rootfs_tar` or
    /// `[sha256].rootfs_tar_sha256`) used for zero-unpack OS identity matching.
    pub rootfs_tar: Option<Digest>,
}

impl Sha256Manifest {
    pub fn get(&self, kind: PayloadKind) -> Option<Digest> {
        match kind {
            PayloadKind::KexecModule => Some(self.kexec_module),
            PayloadKind::Kernel => Some(self.kernel),
            PayloadKind::Dtb => Some(self.dtb),
            PayloadKind::Initramfs => self.initramfs,
            PayloadKind::Stage1Bin => self.stage1_bin,
            PayloadKind::Stage2Overlay => self.stage2_overlay,
            PayloadKind::SlotInitramfs => self.slot_initramfs,
        }
    }
}

/// `[safety]` section of `cmu-boot.toml`.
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

/// Parsed and strictly validated `cmu-boot.toml` (schema v1).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BootManifest {
    pub schema: u32,
    /// Optional stable slug identifier (`[a-z0-9][a-z0-9_-]{0,47}`, e.g. `"greenlight"`).
    pub id: Option<String>,
    pub name: String,
    pub version: Option<String>,
    pub mzd_boot_version: Option<String>,
    pub board: String,
    pub kexec_mode: KexecMode,
    pub kexec_module: SafeRelPath,
    pub kernel: SafeRelPath,
    pub dtb: SafeRelPath,
    /// Optional legacy standalone initramfs path (omitted when initramfs is embedded inside
    /// the single-pass `zImage` to fit CMUBOOT FAT32).
    pub initramfs: Option<SafeRelPath>,
    /// Optional `#38` Stage 1 bare-metal SPL (`mzd-stage1.bin`) path.
    pub stage1_bin: Option<SafeRelPath>,
    /// Optional `#37` Stock-`3.0.35` Stage 2 overlay (`stage2-overlay.cpio[.gz]`) path.
    pub stage2_overlay: Option<SafeRelPath>,
    /// Optional minimal slot initramfs (`slot-initramfs.cpio.zst`) path.
    pub slot_initramfs: Option<SafeRelPath>,
    pub cmdline: Option<String>,
    pub sha256: Sha256Manifest,
    pub safety: SafetyPolicy,
}

impl BootManifest {
    /// Load and validate a `cmu-boot.toml` file from disk (size-capped to 64 KiB).
    pub fn from_file(path: &Path) -> Result<Self, ManifestError> {
        use std::os::unix::fs::OpenOptionsExt;

        let f = fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
            .open(path)
            .map_err(|e| {
                if e.raw_os_error() == Some(libc::ELOOP) {
                    ManifestError::InvalidValue {
                        field: "manifest".to_string(),
                        reason: format!(
                            "{} is a symlink (rejected via O_NOFOLLOW)",
                            path.display()
                        ),
                    }
                } else {
                    ManifestError::Io {
                        path: path.to_path_buf(),
                        source: e.to_string(),
                    }
                }
            })?;
        let meta = f.metadata().map_err(|e| ManifestError::Io {
            path: path.to_path_buf(),
            source: e.to_string(),
        })?;
        if !meta.file_type().is_file() {
            return Err(ManifestError::InvalidValue {
                field: "manifest".to_string(),
                reason: format!("{} must be a regular file", path.display()),
            });
        }
        if meta.len() > MAX_MANIFEST_BYTES {
            return Err(ManifestError::InvalidValue {
                field: "manifest".to_string(),
                reason: format!(
                    "manifest exceeds maximum size of {MAX_MANIFEST_BYTES} bytes (got {})",
                    meta.len()
                ),
            });
        }
        let mut buf = Vec::new();
        f.take(MAX_MANIFEST_BYTES + 1)
            .read_to_end(&mut buf)
            .map_err(|e| ManifestError::Io {
                path: path.to_path_buf(),
                source: e.to_string(),
            })?;
        if buf.len() as u64 > MAX_MANIFEST_BYTES {
            return Err(ManifestError::InvalidValue {
                field: "manifest".to_string(),
                reason: format!("manifest exceeds maximum size of {MAX_MANIFEST_BYTES} bytes"),
            });
        }
        let text = String::from_utf8(buf).map_err(|e| ManifestError::Syntax {
            line: 1,
            reason: format!("manifest is not valid UTF-8: {e}"),
        })?;
        Self::parse(&text)
    }

    /// Parse and strictly validate a `cmu-boot.toml` document.
    pub fn parse(input: &str) -> Result<Self, ManifestError> {
        parser::parse_manifest(input)
    }

    /// Return all declared payloads in canonical verification order.
    pub fn payloads(&self) -> Vec<(PayloadKind, &SafeRelPath, Digest)> {
        let mut out = Vec::with_capacity(7);
        out.push((
            PayloadKind::KexecModule,
            &self.kexec_module,
            self.sha256.kexec_module,
        ));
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

    /// Compute a canonical fingerprint of this boot image (board, paths, cmdline, and 4 digests).
    ///
    /// Used by the anti-bootloop state machine so flashing a newly packed image onto the SD card
    /// cleanly resets an exhausted attempt budget from a prior broken build.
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

    /// Serialize into canonical, human-readable `cmu-boot.toml` (schema v1).
    pub fn to_toml_string(&self) -> String {
        let mut out = String::new();
        out.push_str("# mzd-boot SD-Card Chainload Descriptor (schema v1)\n");
        out.push_str(&format!("schema = {}\n", self.schema));
        push_opt_str(&mut out, "id", self.id.as_deref());
        out.push_str(&format!("name = {}\n", toml_quote(&self.name)));
        push_opt_str(&mut out, "version", self.version.as_deref());
        push_opt_str(
            &mut out,
            "mzd_boot_version",
            self.mzd_boot_version.as_deref(),
        );
        out.push_str(&format!("board = {}\n", toml_quote(&self.board)));
        out.push_str(&format!(
            "kexec_mode = {}\n\n",
            toml_quote(self.kexec_mode.as_str())
        ));
        out.push_str("# Files relative to the boot partition root\n");
        out.push_str(&format!(
            "kexec_module = {}\nkernel = {}\ndtb = {}\n",
            toml_quote(self.kexec_module.as_str()),
            toml_quote(self.kernel.as_str()),
            toml_quote(self.dtb.as_str()),
        ));
        push_opt_str(
            &mut out,
            "initramfs",
            self.initramfs.as_ref().map(SafeRelPath::as_str),
        );
        push_opt_str(
            &mut out,
            "stage1_bin",
            self.stage1_bin.as_ref().map(SafeRelPath::as_str),
        );
        push_opt_str(
            &mut out,
            "stage2_overlay",
            self.stage2_overlay.as_ref().map(SafeRelPath::as_str),
        );
        push_opt_str(
            &mut out,
            "slot_initramfs",
            self.slot_initramfs.as_ref().map(SafeRelPath::as_str),
        );
        if let Some(ref cmd) = self.cmdline {
            out.push_str(&format!(
                "\n# Optional kernel cmdline override\ncmdline = {}\n",
                toml_quote(cmd)
            ));
        }
        out.push_str(
            "\n# Integrity (required — chainloader refuses to boot on SHA-256 mismatch)\n[sha256]\n",
        );
        out.push_str(&format!(
            "kexec_module = {}\nkernel = {}\ndtb = {}\n",
            toml_quote(&self.sha256.kexec_module.to_hex()),
            toml_quote(&self.sha256.kernel.to_hex()),
            toml_quote(&self.sha256.dtb.to_hex()),
        ));
        push_opt_digest(&mut out, "initramfs", self.sha256.initramfs);
        push_opt_digest(&mut out, "stage1_bin", self.sha256.stage1_bin);
        push_opt_digest(&mut out, "stage2_overlay", self.sha256.stage2_overlay);
        push_opt_digest(&mut out, "slot_initramfs", self.sha256.slot_initramfs);
        push_opt_digest(&mut out, "rootfs_tar", self.sha256.rootfs_tar);
        out.push_str(&format!(
            "\n# Safety policy\n[safety]\nmax_unsettled_boots = {}\ndefer_on_reverse = {}\nescape_hatch = {}\n",
            self.safety.max_unsettled_boots,
            self.safety.defer_on_reverse,
            toml_quote(self.safety.escape_hatch.as_str()),
        ));
        out
    }
}

fn push_opt_str(out: &mut String, key: &str, val: Option<&str>) {
    if let Some(v) = val {
        out.push_str(&format!("{key} = {}\n", toml_quote(v)));
    }
}

fn push_opt_digest(out: &mut String, key: &str, val: Option<Digest>) {
    if let Some(d) = val {
        out.push_str(&format!("{key} = {}\n", toml_quote(&d.to_hex())));
    }
}

fn hash_len_prefixed(h: &mut Sha256, bytes: &[u8]) {
    h.update(&(bytes.len() as u64).to_be_bytes());
    h.update(bytes);
}

/// Errors produced while loading, parsing, or validating `cmu-boot.toml`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ManifestError {
    Io {
        path: PathBuf,
        source: String,
    },
    Syntax {
        line: usize,
        reason: String,
    },
    UnknownTable {
        line: usize,
        table: String,
    },
    DuplicateTable {
        line: usize,
        table: String,
    },
    UnknownKey {
        line: usize,
        key: String,
    },
    DuplicateKey {
        line: usize,
        key: String,
    },
    MissingField(&'static str),
    UnsupportedSchema {
        got: u32,
        expected: u32,
    },
    InvalidPath {
        path: String,
        reason: String,
    },
    InvalidDigest {
        field: String,
        source: DigestParseError,
    },
    InvalidValue {
        field: String,
        reason: String,
    },
}

impl fmt::Display for ManifestError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io { path, source } => {
                write!(f, "failed to read manifest {}: {source}", path.display())
            }
            Self::Syntax { line, reason } => {
                write!(f, "TOML syntax error on line {line}: {reason}")
            }
            Self::UnknownTable { line, table } => {
                write!(f, "unknown TOML table [{table}] on line {line}")
            }
            Self::DuplicateTable { line, table } => {
                write!(f, "duplicate TOML table [{table}] on line {line}")
            }
            Self::UnknownKey { line, key } => {
                write!(f, "unknown TOML key `{key}` on line {line}")
            }
            Self::DuplicateKey { line, key } => {
                write!(f, "duplicate TOML key `{key}` on line {line}")
            }
            Self::MissingField(field) => write!(f, "missing required manifest field `{field}`"),
            Self::UnsupportedSchema { got, expected } => {
                write!(f, "unsupported manifest schema {got} (expected {expected})")
            }
            Self::InvalidPath { path, reason } => {
                write!(f, "invalid payload path {path:?}: {reason}")
            }
            Self::InvalidDigest { field, source } => {
                write!(f, "invalid SHA-256 digest in `{field}`: {source}")
            }
            Self::InvalidValue { field, reason } => {
                write!(f, "invalid value for `{field}`: {reason}")
            }
        }
    }
}

impl std::error::Error for ManifestError {}
