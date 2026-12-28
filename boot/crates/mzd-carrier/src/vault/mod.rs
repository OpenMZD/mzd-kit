// SPDX-License-Identifier: GPL-3.0-or-later
//! `<8 KiB` RAM Vault Handoff ABI (`GLV1`, physical `0x37ff2000..0x37ff3fff`) (#45).
//!
//! Bridges Greenlight OS pairing secrets & runtime bootstrap metadata across the Stock 3.0.35 ->
//! Linux 7 soft-kexec boundary so Linux 7 `/init` launches `hostapd`, `bluetoothd`, and
//! `greenlight-carplay-rx` immediately at `T = 0.5 s` with **ZERO `/dev/sda4` USB wait**:
//!
//! - Physical address: `0x37ff_2000` (`8,192 B` = `0x2000`, inside Stock 3.0.35's `galcore`
//!   carveout right after `0x37ff_0000` trampoline & `0x37ff_1000` `"GLKX"`/`"GLK2"` header,
//!   and protected on Linux 7 via `/reserved-memory/greenlight-vault@37ff2000 { no-map; }`).
//! - Wire format (`GLV1`, little-endian, max `8,192 B`):
//!   - `[0..4]`   `magic`       = `0x3156_4c47` (`b"GLV1"`)
//!   - `[4..6]`   `version`     = `1u16`
//!   - `[6..8]`   `entry_count` = `u16` (`<= 128`)
//!   - `[8..12]`  `payload_len` = `u32` (`<= 8,176`)
//!   - `[12..16]` `crc32`       = `u32` (IEEE 802.3 CRC32 over `header[0..12] || payload`)
//!   - Followed by `entry_count` TLV records inside `payload[0..payload_len]`:
//!     - `[0]`     `kind: u8` (`1=WiFiPsk`, `2=BluezFile`, `3=CarPlayHomeKitFile`, `4=Timezone`, `5=LastBtMac`)
//!     - `[1]`     `flags: u8` (reserved `0`)
//!     - `[2..4]`  `mode: u16` (POSIX mode bits, clamped on unpack)
//!     - `[4..6]`  `path_len: u16`
//!     - `[6..8]`  `data_len: u16`
//!     - `path[path_len]` (UTF-8 relative path for kinds `2`/`3`; empty for `1`/`4`/`5`)
//!     - `data[data_len]` (raw payload bytes)
//!
//! Security & fail-closed invariants:
//! - Zero external crates (`std` + `libc` only).
//! - Secret buffers are scrubbed with `write_volatile` + `compiler_fence` on `Drop` and redacted
//!   in `Debug` (keys/passphrases are never logged).
//! - All unpacked paths are strictly validated via `validate_vault_rel_path` (allowing POSIX
//!   BlueZ MAC colons while rejecting traversal/symlinks/control chars) and written atomically
//!   using `O_NOFOLLOW | O_CLOEXEC` with owner-only `0600`/`0700` permissions for secrets.
//! - After unpacking into tmpfs, `vault-unpack --scrub` immediately zeroes `0x37ff2000..0x37ff3fff`
//!   so key material never lingers in DDR3.
//! - Note: Direct `"/dev/mem"` access is isolated strictly inside `platform/` (`AGENTS.md` #4).

mod codec;
mod collect;
mod glp1;
mod unpack;

pub use collect::{
    VaultPackSources, VaultPackWriteOutcome, collect_vault_bundle, load_vault_cache_file,
    write_vault_cache_guarded,
};
pub use unpack::{
    VaultUnpackPaths, VaultUnpackSummary, atomic_write_nofollow, unpack_bundle_to_roots,
};

use std::fmt;
use std::path::{Component, Path};
use std::sync::atomic::{Ordering, compiler_fence};

/// Physical base address of the 8 KiB RAM vault handoff slot inside Stock 3.0.35's `galcore`
/// carveout (`0x37ff_2000..0x37ff_4000`, right after trampoline `0x37ff_0000` & header `0x37ff_1000`).
pub const PHYS_VAULT: u64 = 0x37ff_2000;

/// Total reserved RAM size for the vault handoff region (8 KiB).
pub const MAX_VAULT_HANDOFF_BYTES: usize = 8 * 1024;

/// Fixed 16-byte `GLV1` binary header size.
pub const VAULT_HEADER_LEN: usize = 16;

/// Maximum TLV payload bytes following the 16-byte header (`8,176 B`).
pub const MAX_VAULT_PAYLOAD_BYTES: usize = MAX_VAULT_HANDOFF_BYTES - VAULT_HEADER_LEN;

/// Maximum TLV entries permitted in a single `GLV1` vault blob.
pub const MAX_VAULT_ENTRY_COUNT: usize = 128;

/// Maximum relative path byte length per TLV entry.
pub const MAX_VAULT_PATH_LEN: usize = 192;

/// Little-endian magic `"GLV1"` (`0x31564c47`).
pub const VAULT_MAGIC: u32 = u32::from_le_bytes(*b"GLV1");

/// `GLV1` schema version.
pub const VAULT_VERSION: u16 = 1;

/// Default filename for the pre-packed `<8 KiB` `GLV1` vault cache on FAT32 `CMUBOOT`.
pub const DEFAULT_VAULT_CACHE_FILENAME: &str = "mzd-vault.bin";

/// Legacy filename accepted read-only as a migration fallback when `mzd-vault.bin` is absent.
pub const LEGACY_VAULT_CACHE_FILENAME: &str = "greenlight-vault.bin";

/// Standard IEEE 802.3 CRC32 (matches `greenlight-persist`).
pub fn crc32_ieee(bytes: &[u8]) -> u32 {
    crc32_update(0xffff_ffffu32, bytes) ^ 0xffff_ffffu32
}

pub(super) fn crc32_update(mut crc: u32, bytes: &[u8]) -> u32 {
    for &b in bytes {
        crc ^= u32::from(b);
        for _ in 0..8 {
            let mask = (crc & 1).wrapping_neg();
            crc = (crc >> 1) ^ (0xedb8_8320u32 & mask);
        }
    }
    crc
}

/// Scrub a mutable byte slice in place with volatile writes so the compiler cannot elide it.
pub fn zeroize_bytes(buf: &mut [u8]) {
    for b in buf.iter_mut() {
        unsafe {
            std::ptr::write_volatile(b, 0);
        }
    }
    compiler_fence(Ordering::SeqCst);
}

/// RAII zeroizing byte buffer ensuring raw secret payloads are scrubbed on EVERY exit path.
pub(super) struct ZeroizingRawBuf(pub(super) Vec<u8>);

impl Drop for ZeroizingRawBuf {
    fn drop(&mut self) {
        zeroize_bytes(&mut self.0);
    }
}

/// Typed TLV record kind inside a `GLV1` RAM vault handoff blob.
#[derive(Debug, Copy, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[repr(u8)]
pub enum VaultEntryKind {
    /// Per-car WPA2-PSK passphrase (`8..=63` printable ASCII) -> `/run/greenlight/wifi-psk` (`0600`).
    WiFiPsk = 1,
    /// Relative file under `/var/lib/bluetooth` (`0600`/`0700`).
    BluezFile = 2,
    /// Relative file under `/var/lib/greenlight/carplay` (`0600`/`0700`).
    CarPlayHomeKitFile = 3,
    /// Validated POSIX TZ string -> `/run/greenlight/timezone` (`0644`).
    Timezone = 4,
    /// Last-paired iPhone Bluetooth MAC (`XX:XX:XX:XX:XX:XX`) -> `/run/greenlight/last-bt-mac`
    /// AND `/var/lib/greenlight/carplay/bt-last.txt` (`0644`).
    LastBtMac = 5,
}

impl VaultEntryKind {
    pub fn from_u8(raw: u8) -> Option<Self> {
        match raw {
            1 => Some(Self::WiFiPsk),
            2 => Some(Self::BluezFile),
            3 => Some(Self::CarPlayHomeKitFile),
            4 => Some(Self::Timezone),
            5 => Some(Self::LastBtMac),
            _ => None,
        }
    }

    pub fn requires_path(self) -> bool {
        matches!(self, Self::BluezFile | Self::CarPlayHomeKitFile)
    }

    pub fn is_secret(self) -> bool {
        matches!(
            self,
            Self::WiFiPsk | Self::BluezFile | Self::CarPlayHomeKitFile
        )
    }
}

/// Single validated record inside a [`VaultBundle`].
///
/// Redacts `data` in [`fmt::Debug`] and zeroes `data` on [`Drop`].
#[derive(Clone, PartialEq, Eq)]
pub struct VaultEntry {
    pub kind: VaultEntryKind,
    pub mode: u16,
    pub rel_path: String,
    pub data: Vec<u8>,
}

impl fmt::Debug for VaultEntry {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("VaultEntry")
            .field("kind", &self.kind)
            .field("mode", &format_args!("{:#o}", self.mode))
            .field("rel_path", &self.rel_path)
            .field("data", &format_args!("<redacted len={}>", self.data.len()))
            .finish()
    }
}

impl Drop for VaultEntry {
    fn drop(&mut self) {
        zeroize_bytes(&mut self.data);
    }
}

/// Decoded or staged `GLV1` `<8 KiB` RAM vault handoff bundle.
#[derive(Clone, Default, PartialEq, Eq)]
pub struct VaultBundle {
    pub entries: Vec<VaultEntry>,
}

impl fmt::Debug for VaultBundle {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("VaultBundle")
            .field("entry_count", &self.entries.len())
            .field("entries", &self.entries)
            .finish()
    }
}

impl VaultBundle {
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Count `(bluez_files, carplay_files)` pairing entries in this bundle.
    pub fn pairing_file_counts(&self) -> (usize, usize) {
        let mut bluez = 0usize;
        let mut carplay = 0usize;
        for e in &self.entries {
            match e.kind {
                VaultEntryKind::BluezFile => bluez += 1,
                VaultEntryKind::CarPlayHomeKitFile => carplay += 1,
                _ => {}
            }
        }
        (bluez, carplay)
    }

    /// Return `true` iff this bundle carries a validated `WiFiPsk` entry.
    pub fn has_wifi_psk(&self) -> bool {
        self.entries
            .iter()
            .any(|e| e.kind == VaultEntryKind::WiFiPsk)
    }
}

/// Structured error for `GLV1` encode/decode/pack/unpack operations.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VaultHandoffError {
    EmptySlot,
    InvalidMagic(u32),
    UnsupportedVersion(u16),
    Truncated(String),
    CrcMismatch { expected: u32, actual: u32 },
    Overflow { needed: usize, max: usize },
    InvalidEntry(String),
    RefusedEmpty(String),
    RefusedClobber(String),
    Io(String),
}

impl fmt::Display for VaultHandoffError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::EmptySlot => write!(f, "vault handoff slot is empty (all zeros)"),
            Self::InvalidMagic(m) => write!(
                f,
                "invalid vault handoff magic 0x{m:08x} (expected GLV1 0x{VAULT_MAGIC:08x})"
            ),
            Self::UnsupportedVersion(v) => {
                write!(
                    f,
                    "unsupported vault handoff version {v} (expected {VAULT_VERSION})"
                )
            }
            Self::Truncated(s) => write!(f, "truncated vault handoff buffer: {s}"),
            Self::CrcMismatch { expected, actual } => write!(
                f,
                "vault handoff CRC32 mismatch: expected 0x{expected:08x}, got 0x{actual:08x}"
            ),
            Self::Overflow { needed, max } => {
                write!(
                    f,
                    "vault handoff exceeds 8 KiB budget ({needed} > {max} bytes)"
                )
            }
            Self::InvalidEntry(s) => write!(f, "invalid vault entry: {s}"),
            Self::RefusedEmpty(s) => write!(f, "refusing to write empty vault: {s}"),
            Self::RefusedClobber(s) => write!(f, "refusing to clobber populated vault: {s}"),
            Self::Io(s) => write!(f, "vault I/O error: {s}"),
        }
    }
}

impl std::error::Error for VaultHandoffError {}

/// Validate a WPA2-PSK passphrase (`8..=63` printable non-whitespace ASCII).
pub fn validate_wifi_psk(psk: &str) -> Result<(), VaultHandoffError> {
    if !(8..=63).contains(&psk.len()) {
        return Err(VaultHandoffError::InvalidEntry(format!(
            "wifi_psk length {} outside 8..=63",
            psk.len()
        )));
    }
    if !psk.bytes().all(|b| (0x21..=0x7e).contains(&b)) {
        return Err(VaultHandoffError::InvalidEntry(
            "wifi_psk contains non-printable or whitespace byte".to_string(),
        ));
    }
    Ok(())
}

/// Validate a POSIX TZ string (`1..=64` safe TZ characters, no path traversal or leading `/`).
pub fn validate_posix_tz(tz: &str) -> Result<(), VaultHandoffError> {
    if tz.is_empty() || tz.len() > 64 {
        return Err(VaultHandoffError::InvalidEntry(format!(
            "timezone length {} outside 1..=64",
            tz.len()
        )));
    }
    if tz.starts_with('/') || tz.starts_with('-') || tz.contains("..") {
        return Err(VaultHandoffError::InvalidEntry(
            "timezone contains forbidden prefix or traversal".to_string(),
        ));
    }
    if !tz.bytes().all(|b| {
        b.is_ascii_alphanumeric() || matches!(b, b'_' | b'+' | b',' | b'.' | b':' | b'/' | b'-')
    }) {
        return Err(VaultHandoffError::InvalidEntry(
            "timezone contains invalid character".to_string(),
        ));
    }
    Ok(())
}

/// Validate a Bluetooth MAC (`XX:XX:XX:XX:XX:XX`, non-zero, non-broadcast) and normalize uppercase.
pub fn validate_and_normalize_bt_mac(raw: &str) -> Result<String, VaultHandoffError> {
    let trimmed = raw.trim();
    let bytes = trimmed.as_bytes();
    if bytes.len() != 17 {
        return Err(VaultHandoffError::InvalidEntry(
            "bt_mac must be 17 chars (XX:XX:XX:XX:XX:XX)".to_string(),
        ));
    }
    for (idx, &b) in bytes.iter().enumerate() {
        if idx % 3 == 2 {
            if b != b':' {
                return Err(VaultHandoffError::InvalidEntry(
                    "bt_mac missing colon separator".to_string(),
                ));
            }
        } else if !b.is_ascii_hexdigit() {
            return Err(VaultHandoffError::InvalidEntry(
                "bt_mac contains non-hex digit".to_string(),
            ));
        }
    }
    let upper = trimmed.to_ascii_uppercase();
    if upper == "00:00:00:00:00:00" || upper == "FF:FF:FF:FF:FF:FF" {
        return Err(VaultHandoffError::InvalidEntry(
            "bt_mac must not be all-zero or broadcast".to_string(),
        ));
    }
    Ok(upper)
}

/// Strict relative POSIX path validator matching `greenlight-persist::validate_vault_rel_path`.
/// Permits colons (required for BlueZ `/var/lib/bluetooth/<ADAPTER>/<DEVICE>/info` MAC paths)
/// while rejecting empty paths, leading/trailing `/`, `\`, NUL/control bytes, `.`/`..`, and any
/// non-normal component.
pub(super) fn validate_vault_rel_path(rel: &str) -> Result<(), VaultHandoffError> {
    if rel.is_empty()
        || rel.len() > MAX_VAULT_PATH_LEN
        || rel.starts_with('/')
        || rel.ends_with('/')
        || rel.contains('\\')
        || rel.contains('\0')
        || rel.bytes().any(|b| b < 0x20 || b == 0x7f)
    {
        return Err(VaultHandoffError::InvalidEntry(format!(
            "unsafe rel_path {rel:?}: must be a clean relative POSIX path"
        )));
    }
    for seg in rel.split('/') {
        if seg.is_empty() || seg == "." || seg == ".." {
            return Err(VaultHandoffError::InvalidEntry(format!(
                "unsafe rel_path {rel:?}: empty or traversal segment forbidden"
            )));
        }
    }
    for comp in Path::new(rel).components() {
        if !matches!(comp, Component::Normal(_)) {
            return Err(VaultHandoffError::InvalidEntry(format!(
                "unsafe rel_path {rel:?}: non-normal path component"
            )));
        }
    }
    Ok(())
}

pub(super) fn validate_entry(entry: &VaultEntry) -> Result<(), VaultHandoffError> {
    if entry.kind.requires_path() {
        if entry.rel_path.is_empty() || entry.rel_path.len() > MAX_VAULT_PATH_LEN {
            return Err(VaultHandoffError::InvalidEntry(format!(
                "{:?} rel_path length {} outside 1..={MAX_VAULT_PATH_LEN}",
                entry.kind,
                entry.rel_path.len()
            )));
        }
        validate_vault_rel_path(&entry.rel_path)?;
    } else if !entry.rel_path.is_empty() {
        return Err(VaultHandoffError::InvalidEntry(format!(
            "{:?} must have empty rel_path",
            entry.kind
        )));
    }

    match entry.kind {
        VaultEntryKind::WiFiPsk => {
            let s = std::str::from_utf8(&entry.data).map_err(|_| {
                VaultHandoffError::InvalidEntry("wifi_psk is not UTF-8".to_string())
            })?;
            validate_wifi_psk(s)?;
        }
        VaultEntryKind::Timezone => {
            let s = std::str::from_utf8(&entry.data).map_err(|_| {
                VaultHandoffError::InvalidEntry("timezone is not UTF-8".to_string())
            })?;
            validate_posix_tz(s)?;
        }
        VaultEntryKind::LastBtMac => {
            let s = std::str::from_utf8(&entry.data).map_err(|_| {
                VaultHandoffError::InvalidEntry("last_bt_mac is not UTF-8".to_string())
            })?;
            let _ = validate_and_normalize_bt_mac(s)?;
        }
        VaultEntryKind::BluezFile | VaultEntryKind::CarPlayHomeKitFile => {
            if entry.data.len() > MAX_VAULT_PAYLOAD_BYTES {
                return Err(VaultHandoffError::Overflow {
                    needed: entry.data.len(),
                    max: MAX_VAULT_PAYLOAD_BYTES,
                });
            }
        }
    }
    Ok(())
}
