// SPDX-License-Identifier: GPL-3.0-or-later
//! Immutable single-slot OS metadata (`p4:/mzd-boot/os/meta.toml`) and shared `DefaultOs`
//! power-on policy enum for Two-Stage `mzd-boot` (`MZB1 v2`).
//!
//! Layout on `mmcblk0p4` (`ext4`, writable custom OS sandbox):
//! ```text
//! /mzd-boot/
//! ├── os/
//! │   ├── boot/                # zImage, board.dtb, initramfs.cpio.{zst,gz}, optional cmdline
//! │   ├── rootfs/              # Installed OS rootfs (mounted RO + switch_root by slot-init)
//! │   └── meta.toml            # Immutable OS identity (schema, id, name, version, rootfs_tar_sha256)
//! └── persist/                 # Persistent OS data (bluetooth, carplay, mzd, shaders, init)
//! ```
//!
//! All mutable boot-control state (3-strike trial counter, `default_os`, `next_action`, and
//! `last_stage1_rc`) lives exclusively in the atomic dual-sector `MZB1 v2` control block on
//! `/dev/mmcblk0boot1` sectors `1` and `5` (`crate::mzb1`).

#![forbid(unsafe_code)]

use serde::{Deserialize, Serialize};
use std::fmt;
use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::ops::Range;
use std::path::Path;

/// Supported `meta.toml` schema version.
pub const OS_META_SCHEMA: u32 = 1;
/// Maximum bounded size of `meta.toml` (`16 KiB`).
pub const MAX_OS_META_BYTES: u64 = 16 * 1024;
/// Canonical relative path of the installed OS directory inside mounted `mmcblk0p4`.
pub const OS_DIR_REL_PATH: &str = "mzd-boot/os";
/// Staging directory used during power-cut-safe single-slot atomic update (`os.next -> os`).
pub const OS_NEXT_DIR_REL_PATH: &str = "mzd-boot/os.next";
/// Temporary backup directory held across the 2-rename atomic swap (`os -> os.prev`).
pub const OS_PREV_DIR_REL_PATH: &str = "mzd-boot/os.prev";
/// Canonical relative path of the installed OS boot payload directory inside `mmcblk0p4`.
pub const OS_BOOT_DIR_REL_PATH: &str = "mzd-boot/os/boot";
/// Canonical relative path of the installed OS rootfs directory inside `mmcblk0p4`.
pub const OS_ROOTFS_DIR_REL_PATH: &str = "mzd-boot/os/rootfs";
/// Canonical relative path of `meta.toml` inside mounted `mmcblk0p4`.
pub const OS_META_REL_PATH: &str = "mzd-boot/os/meta.toml";
/// Canonical relative path of backed-up 512 B factory MBR inside mounted `mmcblk0p3`.
pub const FACTORY_MBR_REL_PATH: &str = "mzd-boot/factory/mbr-factory.bin";
/// Canonical relative path of backed-up 512 B factory `/dev/ffx00` Sector 0 inside mounted `mmcblk0p3`.
pub const FACTORY_SECTOR0_REL_PATH: &str = "mzd-boot/factory/ffx00-sector0.bin";
/// Default fallback display label when an OS omits `name`.
pub const DEFAULT_UNNAMED_OS: &str = "<unnamed>";
/// Maximum permitted `id` length (`[a-z0-9][a-z0-9_-]{0,47}`).
pub const MAX_OS_ID_BYTES: usize = 48;

/// Power-on default OS selection toggled via the Mazda physical `★` Favorites button (`VIP 0x00b6`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DefaultOs {
    /// Boot the installed custom OS on `mmcblk0p4:/mzd-boot/os/` automatically.
    Custom,
    /// Boot preserved factory Mazda Connect automatically from `mmcblk0p3:/mzd-boot/factory/`.
    Stock,
}

impl DefaultOs {
    pub fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "custom" => Some(Self::Custom),
            "stock" => Some(Self::Stock),
            _ => None,
        }
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Custom => "custom",
            Self::Stock => "stock",
        }
    }
}

/// Validate an optional stable machine OS identifier (`[a-z0-9][a-z0-9_-]{0,47}`).
pub fn is_valid_os_id(raw: &str) -> bool {
    let bytes = raw.as_bytes();
    if bytes.is_empty() || bytes.len() > MAX_OS_ID_BYTES {
        return false;
    }
    if !(bytes[0].is_ascii_lowercase() || bytes[0].is_ascii_digit()) {
        return false;
    }
    bytes
        .iter()
        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || *b == b'-' || *b == b'_')
}

/// Errors returned while parsing, validating, loading, or saving `meta.toml` or `journal.toml`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OsMetaError {
    Io(String),
    SymlinkRejected(String),
    TooLarge { actual: u64, max: u64 },
    Parse { line: usize, detail: String },
    InvalidSchema(u32),
    InvalidField { field: &'static str, detail: String },
}

impl fmt::Display for OsMetaError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(e) => write!(f, "I/O error: {e}"),
            Self::SymlinkRejected(p) => write!(f, "symlink rejected: {p}"),
            Self::TooLarge { actual, max } => {
                write!(f, "file too large ({actual} bytes > {max} bytes)")
            }
            Self::Parse { line, detail } => write!(f, "TOML parse error at line {line}: {detail}"),
            Self::InvalidSchema(v) => write!(f, "unsupported schema version {v}"),
            Self::InvalidField { field, detail } => write!(f, "invalid `{field}`: {detail}"),
        }
    }
}

impl std::error::Error for OsMetaError {}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawOsMeta {
    schema: Option<u32>,
    id: Option<String>,
    name: Option<String>,
    version: Option<String>,
    rootfs_tar_sha256: Option<String>,
    mzd_boot_version: Option<String>,
}

/// Immutable identity metadata for the single installed OS at `p4:/mzd-boot/os/meta.toml`.
///
/// Serialized strictly as flat top-level `key = "value"` lines (no TOML sections) so
/// `slot-init` can parse it cleanly without nested table state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OsMeta {
    pub id: Option<String>,
    pub name: String,
    pub version: Option<String>,
    pub rootfs_tar_sha256: Option<String>,
    pub mzd_boot_version: Option<String>,
}

impl Default for OsMeta {
    fn default() -> Self {
        Self {
            id: None,
            name: DEFAULT_UNNAMED_OS.to_string(),
            version: None,
            rootfs_tar_sha256: None,
            mzd_boot_version: None,
        }
    }
}

impl OsMeta {
    /// Formatted display label (`"<name> <version>"` or `"<name>"`), avoiding duplicate versions.
    pub fn display_label(&self) -> String {
        let name = self.name.trim();
        let name = if name.is_empty() {
            DEFAULT_UNNAMED_OS
        } else {
            name
        };
        match self
            .version
            .as_deref()
            .map(str::trim)
            .filter(|v| !v.is_empty())
        {
            Some(ver) if !name.contains(ver) => format!("{name} {ver}"),
            _ => name.to_string(),
        }
    }

    /// Strictly validate every field before writing or trusting loaded metadata.
    pub fn validate(&self) -> Result<(), OsMetaError> {
        if let Some(ref id) = self.id {
            if !is_valid_os_id(id) {
                return Err(OsMetaError::InvalidField {
                    field: "id",
                    detail: format!("`{id}` must match [a-z0-9][a-z0-9_-]{{0,47}}"),
                });
            }
        }
        validate_printable_field("name", &self.name, 64)?;
        if let Some(ref ver) = self.version {
            validate_printable_field("version", ver, 48)?;
        }
        if let Some(ref sha) = self.rootfs_tar_sha256 {
            validate_sha256_hex("rootfs_tar_sha256", sha)?;
        }
        if let Some(ref mbv) = self.mzd_boot_version {
            validate_printable_field("mzd_boot_version", mbv, 32)?;
        }
        Ok(())
    }

    /// Serialize to canonical deterministic flat TOML.
    pub fn to_toml(&self) -> Result<String, OsMetaError> {
        self.validate()?;
        let raw = RawOsMeta {
            schema: Some(OS_META_SCHEMA),
            id: self.id.clone(),
            name: Some(self.name.trim().to_string()),
            version: self.version.as_deref().map(|v| v.trim().to_string()),
            rootfs_tar_sha256: self
                .rootfs_tar_sha256
                .as_deref()
                .map(str::to_ascii_lowercase),
            mzd_boot_version: self
                .mzd_boot_version
                .as_deref()
                .map(|v| v.trim().to_string()),
        };
        let body = toml::to_string(&raw).map_err(|e| OsMetaError::Parse {
            line: 0,
            detail: e.to_string(),
        })?;
        Ok(format!(
            "# mzd-boot single-slot OS metadata (immutable per install)\n{body}"
        ))
    }

    /// Strictly parse flat `meta.toml` (rejects sections, unknown keys, duplicate keys, bad schema).
    pub fn parse(raw: &str) -> Result<Self, OsMetaError> {
        if raw.len() as u64 > MAX_OS_META_BYTES {
            return Err(OsMetaError::TooLarge {
                actual: raw.len() as u64,
                max: MAX_OS_META_BYTES,
            });
        }
        let parsed: RawOsMeta = toml::from_str(raw).map_err(|e| OsMetaError::Parse {
            line: line_from_span(raw, e.span()),
            detail: e.message().to_string(),
        })?;

        let schema_v = parsed.schema.ok_or(OsMetaError::InvalidField {
            field: "schema",
            detail: "missing required `schema = 1`".to_string(),
        })?;
        if schema_v != OS_META_SCHEMA {
            return Err(OsMetaError::InvalidSchema(schema_v));
        }

        let name = match parsed.name {
            Some(s) => validate_printable_field("name", &s, 64)?.to_string(),
            None => DEFAULT_UNNAMED_OS.to_string(),
        };
        let version = match parsed.version {
            Some(s) if !s.is_empty() => {
                Some(validate_printable_field("version", &s, 48)?.to_string())
            }
            _ => None,
        };
        let mzd_boot_version = match parsed.mzd_boot_version {
            Some(s) if !s.is_empty() => {
                Some(validate_printable_field("mzd_boot_version", &s, 32)?.to_string())
            }
            _ => None,
        };

        let meta = Self {
            id: parsed.id.filter(|s| !s.is_empty()),
            name,
            version,
            rootfs_tar_sha256: parsed
                .rootfs_tar_sha256
                .filter(|s| !s.is_empty())
                .map(|s| s.to_ascii_lowercase()),
            mzd_boot_version,
        };
        meta.validate()?;
        Ok(meta)
    }
}

/// Strictly load `meta.toml` from disk (rejects symlinks and oversized files).
pub fn load_os_meta(path: &Path) -> Result<OsMeta, OsMetaError> {
    let md = fs::symlink_metadata(path)
        .map_err(|e| OsMetaError::Io(format!("stat {}: {e}", path.display())))?;
    if md.file_type().is_symlink() {
        return Err(OsMetaError::SymlinkRejected(path.display().to_string()));
    }
    if !md.file_type().is_file() {
        return Err(OsMetaError::Io(format!(
            "{} is not a regular file",
            path.display()
        )));
    }
    if md.len() > MAX_OS_META_BYTES {
        return Err(OsMetaError::TooLarge {
            actual: md.len(),
            max: MAX_OS_META_BYTES,
        });
    }
    let raw = fs::read_to_string(path)
        .map_err(|e| OsMetaError::Io(format!("read {}: {e}", path.display())))?;
    OsMeta::parse(&raw)
}

/// Atomically persist `meta.toml` (`write .tmp -> fsync -> rename -> dir fsync`), rejecting symlinks.
pub fn save_os_meta_atomic(path: &Path, meta: &OsMeta) -> Result<(), OsMetaError> {
    let serialized = meta.to_toml()?;
    if let Ok(md) = fs::symlink_metadata(path) {
        if md.file_type().is_symlink() {
            return Err(OsMetaError::SymlinkRejected(path.display().to_string()));
        }
    }
    let parent = path
        .parent()
        .ok_or_else(|| OsMetaError::Io(format!("{} has no parent directory", path.display())))?;
    if let Ok(pmd) = fs::symlink_metadata(parent) {
        if pmd.file_type().is_symlink() {
            return Err(OsMetaError::SymlinkRejected(parent.display().to_string()));
        }
    } else {
        fs::create_dir_all(parent)
            .map_err(|e| OsMetaError::Io(format!("mkdir {}: {e}", parent.display())))?;
    }

    let tmp_name = format!(
        ".{}.tmp",
        path.file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("meta.toml")
    );
    let tmp_path = parent.join(tmp_name);
    if let Ok(tmd) = fs::symlink_metadata(&tmp_path) {
        if tmd.file_type().is_symlink() {
            return Err(OsMetaError::SymlinkRejected(tmp_path.display().to_string()));
        }
        let _ = fs::remove_file(&tmp_path);
    }

    let mut f = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&tmp_path)
        .map_err(|e| OsMetaError::Io(format!("create {}: {e}", tmp_path.display())))?;
    f.write_all(serialized.as_bytes())
        .map_err(|e| OsMetaError::Io(format!("write {}: {e}", tmp_path.display())))?;
    f.sync_all()
        .map_err(|e| OsMetaError::Io(format!("fsync {}: {e}", tmp_path.display())))?;
    drop(f);

    fs::rename(&tmp_path, path).map_err(|e| {
        let _ = fs::remove_file(&tmp_path);
        OsMetaError::Io(format!(
            "rename {} -> {}: {e}",
            tmp_path.display(),
            path.display()
        ))
    })?;

    if let Ok(dir) = File::open(parent) {
        let _ = dir.sync_all();
    }
    Ok(())
}

pub(crate) fn line_from_span(input: &str, span: Option<Range<usize>>) -> usize {
    let offset = span.map(|r| r.start).unwrap_or(0).min(input.len());
    input.as_bytes()[..offset]
        .iter()
        .filter(|&&b| b == b'\n')
        .count()
        + 1
}

fn validate_printable_field<'a>(
    field: &'static str,
    raw: &'a str,
    max_len: usize,
) -> Result<&'a str, OsMetaError> {
    if raw.chars().any(char::is_control) {
        return Err(OsMetaError::InvalidField {
            field,
            detail: "must not contain control characters".to_string(),
        });
    }
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.len() > max_len {
        return Err(OsMetaError::InvalidField {
            field,
            detail: format!("must be 1..={max_len} printable bytes"),
        });
    }
    Ok(trimmed)
}

pub(crate) fn validate_sha256_hex(field: &'static str, s: &str) -> Result<(), OsMetaError> {
    if s.len() != 64 || !s.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(OsMetaError::InvalidField {
            field,
            detail: format!("expected 64-char hex SHA-256, got len={}", s.len()),
        });
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    struct TempDir(PathBuf);
    impl TempDir {
        fn new(tag: &str) -> Self {
            let p = std::env::temp_dir().join(format!(
                "mzd-os-meta-{tag}-{}-{}",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_nanos()
            ));
            fs::create_dir_all(&p).unwrap();
            Self(p)
        }
    }
    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn os_meta_roundtrip_atomic_save_load_and_display_label() {
        let tmp = TempDir::new("rt");
        let path = tmp.0.join("mzd-boot/os/meta.toml");
        let meta = OsMeta {
            id: Some("greenlight".to_string()),
            name: "Greenlight".to_string(),
            version: Some("2.0.0".to_string()),
            rootfs_tar_sha256: Some("a".repeat(64)),
            mzd_boot_version: Some("0.5.0".to_string()),
        };
        assert_eq!(meta.display_label(), "Greenlight 2.0.0");

        save_os_meta_atomic(&path, &meta).expect("atomic save");
        let loaded = load_os_meta(&path).expect("load back");
        assert_eq!(loaded, meta);

        // Flat TOML (zero section headers) so slot-init can parse cleanly.
        let txt = fs::read_to_string(&path).unwrap();
        assert!(!txt.contains('['));
        assert!(txt.contains("schema = 1\n"));
        assert!(txt.contains("id = \"greenlight\"\n"));
        assert!(txt.contains("name = \"Greenlight\"\n"));
        assert!(txt.contains("version = \"2.0.0\"\n"));
    }

    #[test]
    fn os_meta_rejects_bad_id_bad_sha_sections_unknown_keys_and_symlinks() {
        assert!(OsMeta::parse("schema = 1\n[slot_a]\nname = \"X\"\n").is_err());
        assert!(OsMeta::parse("schema = 1\n[name]\nfoo = \"X\"\n").is_err());
        assert!(matches!(
            OsMeta::parse("schema = 2\nname = \"X\"\n"),
            Err(OsMetaError::InvalidSchema(2))
        ));
        assert!(OsMeta::parse("schema = 1\nunknown = \"X\"\n").is_err());
        assert!(OsMeta::parse("schema = 1\nname = \"A\"\nname = \"B\"\n").is_err());
        assert!(OsMeta::parse("schema = 1\nid = \"Bad_ID\"\nname = \"X\"\n").is_err());
        assert!(OsMeta::parse("schema = 1\nrootfs_tar_sha256 = \"short\"\n").is_err());

        let tmp = TempDir::new("sym");
        let real = tmp.0.join("real.toml");
        fs::write(&real, "schema = 1\nname = \"Greenlight\"\n").unwrap();
        let link = tmp.0.join("meta.toml");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        assert!(matches!(
            load_os_meta(&link),
            Err(OsMetaError::SymlinkRejected(_))
        ));
        assert!(matches!(
            save_os_meta_atomic(&link, &OsMeta::default()),
            Err(OsMetaError::SymlinkRejected(_))
        ));
    }

    #[test]
    fn os_meta_rejects_leading_trailing_control_chars_and_multiline_strings() {
        for bad in [
            "schema = 1\nname = \"Greenlight\\n\"\n",
            "schema = 1\nname = \"\\tGreenlight\"\n",
            "schema = 1\nname = \"\"\"\nGreenlight\n\"\"\"\n",
            "schema = 1\nname = \"Greenlight\"\nversion = \"2.0.0\\r\"\n",
            "schema = 1\nname = \"Greenlight\"\nversion = \"\"\"\n2.0.0\n\"\"\"\n",
            "schema = 1\nname = \"Greenlight\"\nmzd_boot_version = \"\\u000b0.5.0\"\n",
            "schema = 1\nname = \"Greenlight\"\nmzd_boot_version = \"\"\"\n0.5.0\n\"\"\"\n",
        ] {
            assert!(
                matches!(OsMeta::parse(bad), Err(OsMetaError::InvalidField { .. })),
                "expected InvalidField for {bad:?}"
            );
        }

        let trimmed = OsMeta::parse(
            "schema = 1\nname = \"  Greenlight  \"\nversion = \" 2.0.0 \"\nmzd_boot_version = \" 0.5.0 \"\n",
        )
        .expect("printable surrounding spaces trim cleanly");
        assert_eq!(trimmed.name, "Greenlight");
        assert_eq!(trimmed.version.as_deref(), Some("2.0.0"));
        assert_eq!(trimmed.mzd_boot_version.as_deref(), Some("0.5.0"));

        for (field, meta) in [
            (
                "name",
                OsMeta {
                    name: "Greenlight\n".to_string(),
                    ..OsMeta::default()
                },
            ),
            (
                "version",
                OsMeta {
                    name: "Greenlight".to_string(),
                    version: Some("\t2.0.0".to_string()),
                    ..OsMeta::default()
                },
            ),
            (
                "mzd_boot_version",
                OsMeta {
                    name: "Greenlight".to_string(),
                    mzd_boot_version: Some("0.5.0\r".to_string()),
                    ..OsMeta::default()
                },
            ),
        ] {
            assert!(matches!(
                meta.validate(),
                Err(OsMetaError::InvalidField { field: got, .. }) if got == field
            ));
        }
    }
}
