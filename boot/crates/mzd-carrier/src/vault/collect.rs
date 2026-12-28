// SPDX-License-Identifier: GPL-3.0-or-later
//! Vault collection, guarded cache writer, and bounded `O_NOFOLLOW` cache reader.

use super::glp1::load_from_gl_data_dir;
use super::{
    MAX_VAULT_HANDOFF_BYTES, MAX_VAULT_PAYLOAD_BYTES, VaultBundle, VaultEntry, VaultEntryKind,
    VaultHandoffError, ZeroizingRawBuf, atomic_write_nofollow, validate_and_normalize_bt_mac,
    validate_posix_tz, validate_vault_rel_path, validate_wifi_psk, zeroize_bytes,
};
use std::collections::BTreeMap;
use std::fs::{self, OpenOptions};
use std::io::{self, Read};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

/// Inputs for building a `<8 KiB` `GLV1` bundle from either a persisted `GL_DATA/greenlight-data`
/// directory (`GLP1` files) and/or live runtime directories/files.
#[derive(Debug, Default, Clone)]
pub struct VaultPackSources {
    /// Persisted `GL_DATA/greenlight-data` directory containing `settings.glp`,
    /// `carplay_pairings.glp`, `vaults/bluez.vault`, and `vaults/carplay-homekit.vault`.
    pub data_dir: Option<PathBuf>,
    /// Optional plain-text Wi-Fi PSK file (e.g. `/run/greenlight/wifi-psk`).
    pub wifi_psk_file: Option<PathBuf>,
    /// Optional live BlueZ directory (e.g. `/var/lib/bluetooth`).
    pub bluez_dir: Option<PathBuf>,
    /// Optional live CarPlay/HomeKit directory (e.g. `/var/lib/greenlight/carplay`).
    pub carplay_dir: Option<PathBuf>,
    /// Optional plain-text POSIX timezone file (e.g. `/run/greenlight/timezone`).
    pub timezone_file: Option<PathBuf>,
    /// Optional plain-text Bluetooth MAC file (e.g. `/run/greenlight/last-bt-mac`).
    pub last_bt_mac_file: Option<PathBuf>,
}

/// Collect vault material from persisted `GL_DATA` and/or live runtime sources into a bounded
/// `<8 KiB` [`VaultBundle`].
///
/// Priority order when fitting into `8,192 B`:
/// 1. `WiFiPsk`, `Timezone`, `LastBtMac` (tiny critical bootstrap metadata, `< 150 B`)
/// 2. `CarPlayHomeKitFile` (HomeKit accessory/controller keys, typically `~0.5–1.5 KiB`)
/// 3. `BluezFile` (BlueZ adapter & link keys, typically `~4.7 KiB`)
///
/// If adding an optional vault would overflow the strict `8 KiB` cap, it returns
/// [`VaultHandoffError::Overflow`] so callers can decide whether to fail (`vault-pack`) or skip
/// gracefully (`boot`, falling back to `/dev/sda4`).
pub fn collect_vault_bundle(sources: &VaultPackSources) -> Result<VaultBundle, VaultHandoffError> {
    let mut wifi_psk: Option<String> = None;
    let mut timezone: Option<String> = None;
    let mut last_bt_mac: Option<String> = None;
    let mut bluez_files: BTreeMap<String, (u16, Vec<u8>)> = BTreeMap::new();
    let mut carplay_files: BTreeMap<String, (u16, Vec<u8>)> = BTreeMap::new();

    if let Some(ref data_dir) = sources.data_dir {
        load_from_gl_data_dir(
            data_dir,
            &mut wifi_psk,
            &mut timezone,
            &mut last_bt_mac,
            &mut bluez_files,
            &mut carplay_files,
        )?;
    }

    if let Some(ref p) = sources.wifi_psk_file
        && let Some(raw) = read_optional_small_text(p, 128)?
    {
        let t = raw.trim();
        validate_wifi_psk(t)?;
        wifi_psk = Some(t.to_string());
    }
    if let Some(ref p) = sources.timezone_file
        && let Some(raw) = read_optional_small_text(p, 128)?
    {
        let t = raw.trim();
        validate_posix_tz(t)?;
        timezone = Some(t.to_string());
    }
    if let Some(ref p) = sources.last_bt_mac_file
        && let Some(raw) = read_optional_small_text(p, 64)?
    {
        last_bt_mac = Some(validate_and_normalize_bt_mac(&raw)?);
    }
    if let Some(ref dir) = sources.bluez_dir
        && dir.is_dir()
    {
        bluez_files.clear();
        collect_runtime_dir_files(dir, dir, 0, &mut bluez_files)?;
    }
    if let Some(ref dir) = sources.carplay_dir
        && dir.is_dir()
    {
        carplay_files.clear();
        collect_runtime_dir_files(dir, dir, 0, &mut carplay_files)?;
    }

    let mut entries = Vec::new();
    if let Some(mut psk) = wifi_psk {
        entries.push(VaultEntry {
            kind: VaultEntryKind::WiFiPsk,
            mode: 0o600,
            rel_path: String::new(),
            data: psk.as_bytes().to_vec(),
        });
        unsafe { zeroize_bytes(psk.as_bytes_mut()) };
    }
    if let Some(tz) = timezone {
        entries.push(VaultEntry {
            kind: VaultEntryKind::Timezone,
            mode: 0o644,
            rel_path: String::new(),
            data: tz.into_bytes(),
        });
    }
    if let Some(mac) = last_bt_mac {
        entries.push(VaultEntry {
            kind: VaultEntryKind::LastBtMac,
            mode: 0o644,
            rel_path: String::new(),
            data: mac.into_bytes(),
        });
    }
    for (rel_path, (mode, data)) in carplay_files {
        entries.push(VaultEntry {
            kind: VaultEntryKind::CarPlayHomeKitFile,
            mode,
            rel_path,
            data,
        });
    }
    for (rel_path, (mode, data)) in bluez_files {
        entries.push(VaultEntry {
            kind: VaultEntryKind::BluezFile,
            mode,
            rel_path,
            data,
        });
    }

    let bundle = VaultBundle { entries };
    // Verify it fits cleanly in 8 KiB right now.
    let mut encoded = bundle.encode()?;
    zeroize_bytes(&mut encoded);
    Ok(bundle)
}

/// Outcome of [`write_vault_cache_guarded`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VaultPackWriteOutcome {
    /// Atomically wrote a fresh or updated `GLV1` cache file (temp + `fsync` + `rename` + dir `fsync`).
    Written { bytes: usize, entries: usize },
    /// Existing file already contains the exact byte-for-byte `GLV1` payload (skipped FAT32 wear).
    Unchanged { bytes: usize, entries: usize },
}

/// Fail-closed, atomic writer for `CMUBOOT/mzd-vault.bin` (`P0-2`, `#45`):
/// - Rejects pre-existing symlink destinations (`O_NOFOLLOW`).
/// - Refuses to write a 0-entry vault unless `allow_empty == true` (never creates/clobbers with
///   empty state if `/mnt/data` wasn't mounted or was hijacked by an unrelated USB stick).
/// - If `out_path` already contains a valid `GLV1` vault:
///   - Returns `Unchanged` with zero disk writes when bytes are identical (zero SD wear).
///   - Refuses to overwrite a populated vault (carrying BlueZ/CarPlay pairing files, or Wi-Fi PSK
///     when the new bundle drops Wi-Fi PSK too) with an unpaired/degenerate bundle unless
///     `allow_empty == true` — preserving the existing `mzd-vault.bin` untouched!
/// - Commits via sibling temp file (`O_CREAT|O_EXCL|O_NOFOLLOW`) + `fsync` + `rename` + dir `fsync`.
pub fn write_vault_cache_guarded(
    out_path: &Path,
    bundle: &VaultBundle,
    allow_empty: bool,
) -> Result<VaultPackWriteOutcome, VaultHandoffError> {
    if let Ok(meta) = fs::symlink_metadata(out_path)
        && meta.file_type().is_symlink()
    {
        return Err(VaultHandoffError::Io(format!(
            "refusing to overwrite symlink {}",
            out_path.display()
        )));
    }

    if !allow_empty && bundle.entries.is_empty() {
        return Err(VaultHandoffError::RefusedEmpty(format!(
            "collected 0 vault entries for {} (pass --allow-empty to override)",
            out_path.display()
        )));
    }

    let encoded = ZeroizingRawBuf(bundle.encode()?);
    let byte_len = encoded.0.len();
    let entry_count = bundle.entries.len();

    if let Ok(existing_raw_vec) = load_vault_cache_file(out_path) {
        let existing_raw = ZeroizingRawBuf(existing_raw_vec);
        if existing_raw.0.as_slice() == encoded.0.as_slice() {
            return Ok(VaultPackWriteOutcome::Unchanged {
                bytes: byte_len,
                entries: entry_count,
            });
        }
        if !allow_empty && let Ok(prev) = VaultBundle::decode(&existing_raw.0) {
            let (prev_bz, prev_cp) = prev.pairing_file_counts();
            let (new_bz, new_cp) = bundle.pairing_file_counts();
            let drops_pairings = (prev_bz > 0 || prev_cp > 0) && new_bz == 0 && new_cp == 0;
            let drops_psk_to_unpaired =
                prev.has_wifi_psk() && !bundle.has_wifi_psk() && new_bz == 0 && new_cp == 0;
            if drops_pairings || drops_psk_to_unpaired {
                return Err(VaultHandoffError::RefusedClobber(format!(
                    "existing {} holds {} BlueZ + {} CarPlay pairing file(s) (wifi_psk={}); \
                     refusing overwrite with {} BlueZ + {} CarPlay file(s) (entries={entry_count}, wifi_psk={}; \
                     pass --allow-empty to override)",
                    out_path.display(),
                    prev_bz,
                    prev_cp,
                    prev.has_wifi_psk(),
                    new_bz,
                    new_cp,
                    bundle.has_wifi_psk(),
                )));
            }
        }
    }

    atomic_write_nofollow(out_path, &encoded.0, 0o600)?;
    Ok(VaultPackWriteOutcome::Written {
        bytes: byte_len,
        entries: entry_count,
    })
}

/// Load a pre-packed `<8 KiB` `GLV1` binary file from disk (`O_NOFOLLOW`, bounded to `8,192 B`).
pub fn load_vault_cache_file(path: &Path) -> Result<Vec<u8>, VaultHandoffError> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(path)
        .map_err(|e| VaultHandoffError::Io(format!("open {}: {e}", path.display())))?;
    let meta = file
        .metadata()
        .map_err(|e| VaultHandoffError::Io(format!("fstat {}: {e}", path.display())))?;
    if !meta.file_type().is_file() {
        return Err(VaultHandoffError::Io(format!(
            "{} is not a regular file",
            path.display()
        )));
    }
    if meta.len() as usize > MAX_VAULT_HANDOFF_BYTES {
        return Err(VaultHandoffError::Overflow {
            needed: meta.len() as usize,
            max: MAX_VAULT_HANDOFF_BYTES,
        });
    }
    let mut buf = Vec::with_capacity(meta.len() as usize);
    file.take((MAX_VAULT_HANDOFF_BYTES + 1) as u64)
        .read_to_end(&mut buf)
        .map_err(|e| VaultHandoffError::Io(format!("read {}: {e}", path.display())))?;
    if buf.len() > MAX_VAULT_HANDOFF_BYTES {
        zeroize_bytes(&mut buf);
        return Err(VaultHandoffError::Overflow {
            needed: buf.len(),
            max: MAX_VAULT_HANDOFF_BYTES,
        });
    }
    // Validate magic + version + CRC32 + entry bounds before returning raw wire bytes.
    let _validated = VaultBundle::decode(&buf)?;
    Ok(buf)
}

pub(super) fn read_optional_small_text(
    path: &Path,
    max_bytes: u64,
) -> Result<Option<String>, VaultHandoffError> {
    let file = match OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(path)
    {
        Ok(f) => f,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => {
            return Err(VaultHandoffError::Io(format!(
                "open {}: {e}",
                path.display()
            )));
        }
    };
    let meta = file
        .metadata()
        .map_err(|e| VaultHandoffError::Io(format!("fstat {}: {e}", path.display())))?;
    if !meta.file_type().is_file() {
        return Err(VaultHandoffError::Io(format!(
            "{} is not a regular file",
            path.display()
        )));
    }
    let mut s = String::new();
    file.take(max_bytes + 1)
        .read_to_string(&mut s)
        .map_err(|e| VaultHandoffError::Io(format!("read {}: {e}", path.display())))?;
    if s.len() as u64 > max_bytes {
        return Err(VaultHandoffError::Overflow {
            needed: s.len(),
            max: max_bytes as usize,
        });
    }
    Ok(Some(s))
}

fn collect_runtime_dir_files(
    root: &Path,
    dir: &Path,
    depth: usize,
    out: &mut BTreeMap<String, (u16, Vec<u8>)>,
) -> Result<(), VaultHandoffError> {
    if depth > 8 {
        return Err(VaultHandoffError::InvalidEntry(
            "runtime vault directory exceeds max recursion depth 8".to_string(),
        ));
    }
    let mut entries: Vec<PathBuf> = fs::read_dir(dir)
        .map_err(|e| VaultHandoffError::Io(format!("readdir {}: {e}", dir.display())))?
        .filter_map(|e| e.ok().map(|de| de.path()))
        .collect();
    entries.sort();

    for path in entries {
        let meta = fs::symlink_metadata(&path)
            .map_err(|e| VaultHandoffError::Io(format!("lstat {}: {e}", path.display())))?;
        if meta.file_type().is_symlink() {
            continue;
        }
        if meta.file_type().is_dir() {
            collect_runtime_dir_files(root, &path, depth + 1, out)?;
        } else if meta.file_type().is_file() {
            let rel = path
                .strip_prefix(root)
                .map_err(|e| VaultHandoffError::Io(e.to_string()))?
                .to_str()
                .ok_or_else(|| {
                    VaultHandoffError::InvalidEntry(format!("non-UTF-8 path {}", path.display()))
                })?
                .to_string();
            validate_vault_rel_path(&rel)?;
            let f = OpenOptions::new()
                .read(true)
                .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
                .open(&path)
                .map_err(|e| VaultHandoffError::Io(format!("open {}: {e}", path.display())))?;
            let mut data = Vec::new();
            f.take((MAX_VAULT_PAYLOAD_BYTES + 1) as u64)
                .read_to_end(&mut data)
                .map_err(|e| VaultHandoffError::Io(format!("read {}: {e}", path.display())))?;
            if data.len() > MAX_VAULT_PAYLOAD_BYTES {
                zeroize_bytes(&mut data);
                return Err(VaultHandoffError::Overflow {
                    needed: data.len(),
                    max: MAX_VAULT_PAYLOAD_BYTES,
                });
            }
            let mode = (meta.permissions().mode() as u16) & 0o777;
            out.insert(rel, (mode, data));
        }
    }
    Ok(())
}
