// SPDX-License-Identifier: GPL-3.0-or-later
//! Atomic, integrity-verified snapshot vaults for runtime key & pairing directories
//! (BlueZ `/var/lib/bluetooth` and CarPlay/HomeKit `/var/lib/greenlight/carplay`).
//!
//! Why atomic bundle snapshots instead of raw `cp -a`?
//! 1. **Zero torn pairings on 0.41 s ACC-OFF power drop:** An entire BlueZ adapter +
//!    device pairing tree commits in a single double-buffered `tmp -> fsync -> rename -> fsync(dir)`
//!    operation (with `.bak` rollback if primary is ever damaged).
//! 2. **POSIX permission preservation on FAT32 USB drives:** Secret pairing keys keep
//!    owner-only `0600`/`0400` file modes and `0700` directory modes when restored into
//!    volatile tmpfs at early boot.
//! 3. **Zero wear on unchanged state:** Content fingerprinting skips SD writes completely
//!    when no new device was paired or updated.

mod capture;
mod restore;
mod sync;

pub use capture::capture_runtime_dir;
pub use restore::{
    restore_snapshot_to_runtime_dir, restore_vault_from_disk, restore_vault_from_disk_on_dev,
};
pub use sync::{
    clear_vault_on_disk, clear_vault_on_disk_on_dev, sync_vault_to_disk, sync_vault_to_disk_on_dev,
};

use crate::integrity::{IntegrityError, crc32, zeroize_string};
use serde::{Deserialize, Serialize};
use std::fmt;
use std::path::{Component, Path, PathBuf};

/// Schema version for `.vault` GLP1 bundles.
pub const VAULT_SCHEMA_V1: u32 = 1;

/// Subdirectory inside `<data_dir>` holding persisted `.vault` snapshots (`0700`).
pub const VAULTS_SUBDIR: &str = "vaults";

/// Default live runtime BlueZ pairing directory (tmpfs on initramfs).
pub const DEFAULT_BLUEZ_RUNTIME_DIR: &str = "/var/lib/bluetooth";

/// Default live runtime CarPlay/HomeKit pairing directory (tmpfs on initramfs).
pub const DEFAULT_CARPLAY_RUNTIME_DIR: &str = "/var/lib/greenlight/carplay";

/// Default root directory for mzd-kit guest application persistent state (`/var/lib/mzd/guest/<id>/`).
pub const DEFAULT_GUEST_RUNTIME_ROOT: &str = "/var/lib/mzd/guest";

/// Maximum guest identifier length so `guest-<id>` always fits within the 48-byte vault name limit.
pub const MAX_GUEST_ID_LEN: usize = 42;

/// Default maximum total raw payload size per vault (4 MiB — BlueZ/HAP trees are typically <64 KiB).
pub const DEFAULT_MAX_VAULT_RAW_BYTES: u64 = 4 * 1024 * 1024;

/// Maximum serialized `.vault` file size (accounts for base64 + JSON overhead).
pub const MAX_VAULT_ENCODED_BYTES: u64 = 8 * 1024 * 1024;

/// Maximum files permitted inside a single runtime vault snapshot.
pub const MAX_VAULT_ENTRIES: usize = 512;

/// Maximum directory nesting depth inside a runtime vault capture.
pub const MAX_VAULT_RECURSION_DEPTH: usize = 16;

/// Well-known and extensible key vault identities.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum VaultKind {
    /// BlueZ Bluetooth adapter & bonded device link keys (`/var/lib/bluetooth`).
    Bluez,
    /// HomeKit / Wireless CarPlay accessory identity & controller keys.
    CarPlayHomeKit,
    /// Additional named vault (validated lowercase `[a-z0-9_-]`, excluding FAT32 reserved names).
    Custom(String),
}

impl VaultKind {
    pub fn vault_name(&self) -> &str {
        match self {
            Self::Bluez => "bluez",
            Self::CarPlayHomeKit => "carplay-homekit",
            Self::Custom(s) => s.as_str(),
        }
    }

    pub fn filename(&self) -> String {
        format!("{}.vault", self.vault_name())
    }

    pub fn validate(&self) -> Result<(), VaultError> {
        let name = self.vault_name();
        if name.is_empty()
            || name.len() > 48
            || !name
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-' || b == b'_')
        {
            return Err(VaultError::InvalidName(name.to_string()));
        }
        if is_fat32_reserved_name(name) {
            return Err(VaultError::InvalidName(format!(
                "{name} (reserved FAT32/Windows device name)"
            )));
        }
        Ok(())
    }

    /// Construct a validated guest application vault identity (`guest-<id>`).
    pub fn guest(guest_id: &str) -> Result<Self, VaultError> {
        validate_guest_id(guest_id)?;
        let kind = Self::Custom(format!("guest-{guest_id}"));
        kind.validate()?;
        Ok(kind)
    }
}

/// Validate a guest application identifier for `/var/lib/mzd/guest/<id>/`.
///
/// Enforces lowercase ASCII `[a-z0-9][a-z0-9_-]{0,41}` and rejects FAT32/Windows reserved device
/// names and path traversal characters (`..`, `/`, `\`, NUL).
pub fn validate_guest_id(guest_id: &str) -> Result<(), VaultError> {
    let bytes = guest_id.as_bytes();
    if bytes.is_empty()
        || bytes.len() > MAX_GUEST_ID_LEN
        || !(bytes[0].is_ascii_lowercase() || bytes[0].is_ascii_digit())
        || !bytes
            .iter()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || *b == b'-' || *b == b'_')
    {
        return Err(VaultError::InvalidName(guest_id.to_string()));
    }
    if is_fat32_reserved_name(guest_id) {
        return Err(VaultError::InvalidName(format!(
            "{guest_id} (reserved FAT32/Windows device name)"
        )));
    }
    Ok(())
}

/// Resolve the runtime directory `<root>/<guest_id>` (typically `/var/lib/mzd/guest/<id>`).
pub fn guest_runtime_dir(
    runtime_root: impl AsRef<Path>,
    guest_id: &str,
) -> Result<PathBuf, VaultError> {
    validate_guest_id(guest_id)?;
    Ok(runtime_root.as_ref().join(guest_id))
}

fn is_fat32_reserved_name(name: &str) -> bool {
    matches!(
        name,
        "con"
            | "prn"
            | "aux"
            | "nul"
            | "com1"
            | "com2"
            | "com3"
            | "com4"
            | "com5"
            | "com6"
            | "com7"
            | "com8"
            | "com9"
            | "lpt1"
            | "lpt2"
            | "lpt3"
            | "lpt4"
            | "lpt5"
            | "lpt6"
            | "lpt7"
            | "lpt8"
            | "lpt9"
    )
}

impl fmt::Display for VaultKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.vault_name())
    }
}

/// Binding between a persisted vault and its live volatile runtime directory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VaultBinding {
    pub kind: VaultKind,
    pub runtime_dir: PathBuf,
    pub max_raw_bytes: u64,
}

impl VaultBinding {
    pub fn bluez(runtime_dir: impl Into<PathBuf>) -> Self {
        Self {
            kind: VaultKind::Bluez,
            runtime_dir: runtime_dir.into(),
            max_raw_bytes: DEFAULT_MAX_VAULT_RAW_BYTES,
        }
    }

    pub fn carplay_homekit(runtime_dir: impl Into<PathBuf>) -> Self {
        Self {
            kind: VaultKind::CarPlayHomeKit,
            runtime_dir: runtime_dir.into(),
            max_raw_bytes: DEFAULT_MAX_VAULT_RAW_BYTES,
        }
    }

    /// Bind a crash-safe guest application state vault for `/var/lib/mzd/guest/<id>/`.
    pub fn guest(guest_id: &str, runtime_root: impl AsRef<Path>) -> Result<Self, VaultError> {
        let kind = VaultKind::guest(guest_id)?;
        let runtime_dir = guest_runtime_dir(runtime_root, guest_id)?;
        Ok(Self {
            kind,
            runtime_dir,
            max_raw_bytes: DEFAULT_MAX_VAULT_RAW_BYTES,
        })
    }
}

/// Single regular file captured inside a vault snapshot.
///
/// Implements redacted [`fmt::Debug`] (never prints `data_b64`) and zeroes `data_b64` on [`Drop`].
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VaultFileEntry {
    /// Strict relative POSIX path inside `runtime_dir` (no `..`, no leading `/`).
    pub rel_path: String,
    /// POSIX permission bits (clamped to owner-only `(mode & 0o600) | 0o400` on restore).
    pub mode: u32,
    /// Raw byte length before base64 encoding.
    pub size_bytes: u64,
    /// IEEE CRC32 of raw file bytes.
    pub crc32: u32,
    /// Standard RFC 4648 base64 encoding of file contents.
    pub data_b64: String,
}

impl fmt::Debug for VaultFileEntry {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("VaultFileEntry")
            .field("rel_path", &self.rel_path)
            .field("mode", &format_args!("{:#o}", self.mode))
            .field("size_bytes", &self.size_bytes)
            .field("crc32", &format_args!("{:08x}", self.crc32))
            .field(
                "data_b64",
                &format_args!("<redacted len={}>", self.data_b64.len()),
            )
            .finish()
    }
}

impl Drop for VaultFileEntry {
    fn drop(&mut self) {
        zeroize_string(&mut self.data_b64);
    }
}

/// Complete serialized vault snapshot stored inside a `GLP1` envelope.
///
/// Implements redacted [`fmt::Debug`] so secret pairing material is never logged.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VaultSnapshot {
    pub vault_name: String,
    /// Deterministic fingerprint (CRC32 + total size) over sorted `(rel_path, mode, bytes)` entries.
    pub content_crc32: u32,
    pub total_raw_bytes: u64,
    pub files: Vec<VaultFileEntry>,
}

impl fmt::Debug for VaultSnapshot {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("VaultSnapshot")
            .field("vault_name", &self.vault_name)
            .field("content_crc32", &format_args!("{:08x}", self.content_crc32))
            .field("total_raw_bytes", &self.total_raw_bytes)
            .field("files", &self.files)
            .finish()
    }
}

/// Result of syncing or explicitly clearing a runtime directory into persistent storage.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VaultSyncOutcome {
    /// Runtime directory changed and was atomically committed + fsync'd.
    Synced {
        vault: VaultKind,
        file_count: usize,
        raw_bytes: u64,
        generation: u64,
    },
    /// Runtime directory matches persisted vault fingerprint; 0 bytes written.
    Unchanged { vault: VaultKind, file_count: usize },
    /// Runtime directory does not exist or has no files yet; skipped cleanly without overwriting backup.
    RuntimeEmpty { vault: VaultKind },
    /// Explicitly cleared via `clear_vault` (empty snapshot persisted so removed pairings stay removed).
    Cleared { vault: VaultKind, generation: u64 },
}

/// Result of restoring a persisted vault into a volatile runtime directory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VaultRestoreOutcome {
    Restored {
        vault: VaultKind,
        file_count: usize,
        raw_bytes: u64,
        recovered_from_backup: bool,
    },
    /// No persisted vault file exists yet (first boot).
    NoPersistedVault { vault: VaultKind },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VaultError {
    InvalidName(String),
    InvalidEntryPath { rel_path: String, reason: String },
    SymlinkRejected(PathBuf),
    SizeLimitExceeded { limit: u64 },
    EntryLimitExceeded { limit: usize },
    DepthLimitExceeded { limit: usize },
    CorruptEntry { rel_path: String, reason: String },
    Integrity(IntegrityError),
    Io { path: PathBuf, source: String },
}

impl fmt::Display for VaultError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidName(n) => write!(f, "invalid vault name {n:?}"),
            Self::InvalidEntryPath { rel_path, reason } => {
                write!(f, "unsafe vault path {rel_path:?}: {reason}")
            }
            Self::SymlinkRejected(p) => write!(f, "symlink rejected in vault: {}", p.display()),
            Self::SizeLimitExceeded { limit } => {
                write!(f, "vault exceeds maximum raw byte cap of {limit} bytes")
            }
            Self::EntryLimitExceeded { limit } => {
                write!(f, "vault exceeds maximum file count of {limit}")
            }
            Self::DepthLimitExceeded { limit } => {
                write!(f, "vault exceeds maximum directory depth of {limit}")
            }
            Self::CorruptEntry { rel_path, reason } => {
                write!(f, "corrupt vault entry {rel_path:?}: {reason}")
            }
            Self::Integrity(e) => write!(f, "vault integrity error: {e}"),
            Self::Io { path, source } => {
                write!(f, "vault I/O error at {}: {source}", path.display())
            }
        }
    }
}

impl std::error::Error for VaultError {}

impl From<IntegrityError> for VaultError {
    fn from(e: IntegrityError) -> Self {
        match e {
            IntegrityError::SymlinkRejected { path } => Self::SymlinkRejected(path),
            other => Self::Integrity(other),
        }
    }
}

/// Validate a relative POSIX path inside a vault snapshot (zero path traversal or escape).
pub fn validate_vault_rel_path(rel: &str) -> Result<(), VaultError> {
    if rel.is_empty()
        || rel.starts_with('/')
        || rel.ends_with('/')
        || rel.contains('\\')
        || rel.contains('\0')
        || rel.bytes().any(|b| b < 0x20 || b == 0x7f)
    {
        return Err(VaultError::InvalidEntryPath {
            rel_path: rel.to_string(),
            reason: "must be a clean relative POSIX path".to_string(),
        });
    }
    for seg in rel.split('/') {
        if seg.is_empty() || seg == "." || seg == ".." {
            return Err(VaultError::InvalidEntryPath {
                rel_path: rel.to_string(),
                reason: "empty or traversal segment forbidden".to_string(),
            });
        }
    }
    for comp in Path::new(rel).components() {
        if !matches!(comp, Component::Normal(_)) {
            return Err(VaultError::InvalidEntryPath {
                rel_path: rel.to_string(),
                reason: "non-normal path component".to_string(),
            });
        }
    }
    Ok(())
}

/// Clamp restored secret-vault file permissions to owner-only readable (`0o400` or `0o600`):
/// strips all group/world and execute bits while ensuring owner read access.
pub fn clamp_vault_file_mode(mode: u32) -> u32 {
    (mode & 0o600) | 0o400
}

pub(super) fn compute_snapshot_fingerprint(files: &[VaultFileEntry]) -> u32 {
    let refs: Vec<&VaultFileEntry> = files.iter().collect();
    compute_snapshot_fingerprint_refs(&refs)
}

pub(super) fn compute_snapshot_fingerprint_refs(files: &[&VaultFileEntry]) -> u32 {
    let mut buf = Vec::new();
    for f in files {
        buf.extend_from_slice(&(f.rel_path.len() as u32).to_be_bytes());
        buf.extend_from_slice(f.rel_path.as_bytes());
        buf.extend_from_slice(&f.mode.to_be_bytes());
        buf.extend_from_slice(&f.size_bytes.to_be_bytes());
        buf.extend_from_slice(&f.crc32.to_be_bytes());
    }
    crc32(&buf)
}
