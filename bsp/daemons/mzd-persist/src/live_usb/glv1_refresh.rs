// SPDX-License-Identifier: GPL-3.0-or-later
//! On-disk `GLV1` Stage-1 RAM vault collection, zero-clobber refresh, and fallback restore.

use super::glv1::{
    GLV1_KIND_BLUEZ_FILE, GLV1_KIND_CARPLAY_FILE, GLV1_KIND_LAST_BT_MAC, GLV1_KIND_TIMEZONE,
    GLV1_KIND_WIFI_PSK, Glv1Decoded, Glv1Entry, decode_glv1_bytes, encode_glv1_entries,
    most_recent_bt_mac, read_small_plain_text, validate_and_normalize_bt_mac,
    validate_posix_tz_for_vault,
};
use super::{
    GLV1_MAX_HANDOFF_BYTES, LEGACY_LIVE_USB_VAULT_CACHE_FILENAME, LIVE_USB_LAST_BT_MAC_FILENAME,
    LIVE_USB_TIMEZONE_FILENAME, LIVE_USB_VAULT_CACHE_FILENAME, LIVE_USB_WIFI_PSK_FILENAME,
    LiveUsbError, LiveUsbVaultCacheOutcome,
};
use crate::integrity::{
    DoubleBufferLoad, ZeroizingBytes, atomic_write_file, atomic_write_file_on_dev, b64_decode,
    crc32, load_double_buffered_validated, read_regular_bounded, zeroize_string,
};
use crate::manager::{
    CARPLAY_PAIRINGS_FILENAME, MAX_PAIRINGS_BYTES, MAX_SETTINGS_BYTES, SETTINGS_FILENAME,
};
use crate::schema::{
    CARPLAY_PAIRINGS_SCHEMA_V1, CarPlayPairingRegistry, SETTINGS_SCHEMA_V1, UserSettings,
    validate_wpa2_passphrase,
};
use crate::vault::{
    MAX_VAULT_ENCODED_BYTES, VAULT_SCHEMA_V1, VAULTS_SUBDIR, VaultBinding, VaultKind,
    VaultSnapshot, clamp_vault_file_mode, validate_vault_rel_path,
};
use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

fn load_vault_files_map(vaults_dir: &Path, kind: &VaultKind) -> BTreeMap<String, (u16, Vec<u8>)> {
    let mut out = BTreeMap::new();
    let Ok(
        DoubleBufferLoad::Primary { value, .. }
        | DoubleBufferLoad::RecoveredFromBackup { value, .. },
    ) = load_double_buffered_validated::<VaultSnapshot, _>(
        vaults_dir,
        &kind.filename(),
        VAULT_SCHEMA_V1,
        MAX_VAULT_ENCODED_BYTES,
        |_| Ok(()),
    )
    else {
        return out;
    };
    for entry in &value.files {
        if validate_vault_rel_path(&entry.rel_path).is_err() {
            continue;
        }
        if let Ok(raw) = b64_decode(&entry.data_b64)
            && raw.len() as u64 == entry.size_bytes
            && crc32(&raw) == entry.crc32
        {
            out.insert(entry.rel_path.clone(), ((entry.mode as u16) & 0o777, raw));
        }
    }
    out
}

struct Glv1Tiers {
    base: Vec<Glv1Entry>,
    with_carplay: Vec<Glv1Entry>,
    full: Vec<Glv1Entry>,
}

fn collect_glv1_tiers(data_dir: &Path) -> Glv1Tiers {
    let mut wifi_psk: Option<String> =
        read_small_plain_text(&data_dir.join(LIVE_USB_WIFI_PSK_FILENAME), 128)
            .filter(|p| validate_wpa2_passphrase(p).is_ok());
    let mut timezone: Option<String> =
        read_small_plain_text(&data_dir.join(LIVE_USB_TIMEZONE_FILENAME), 128)
            .and_then(|t| validate_posix_tz_for_vault(&t));
    let mut last_bt_mac: Option<String> =
        read_small_plain_text(&data_dir.join(LIVE_USB_LAST_BT_MAC_FILENAME), 64)
            .and_then(|m| validate_and_normalize_bt_mac(&m));

    if let Ok(
        DoubleBufferLoad::Primary { value, .. }
        | DoubleBufferLoad::RecoveredFromBackup { value, .. },
    ) = load_double_buffered_validated::<UserSettings, _>(
        data_dir,
        SETTINGS_FILENAME,
        SETTINGS_SCHEMA_V1,
        MAX_SETTINGS_BYTES,
        |_| Ok(()),
    ) && let Some(tz) = validate_posix_tz_for_vault(&value.display.timezone)
    {
        timezone = Some(tz);
    }

    if let Ok(
        DoubleBufferLoad::Primary { mut value, .. }
        | DoubleBufferLoad::RecoveredFromBackup { mut value, .. },
    ) = load_double_buffered_validated::<CarPlayPairingRegistry, _>(
        data_dir,
        CARPLAY_PAIRINGS_FILENAME,
        CARPLAY_PAIRINGS_SCHEMA_V1,
        MAX_PAIRINGS_BYTES,
        |r| r.validate(),
    ) {
        value.normalize();
        if let Some(ref psk) = value.wifi_wpa2_passphrase
            && validate_wpa2_passphrase(psk).is_ok()
        {
            wifi_psk = Some(psk.clone());
        }
        if value.controllers.is_empty() {
            last_bt_mac = None;
        } else if last_bt_mac.is_none() {
            last_bt_mac = most_recent_bt_mac(&value);
        }
    }

    let vaults_dir = data_dir.join(VAULTS_SUBDIR);
    let vaults_dir_safe = vaults_dir.is_dir()
        && !fs::symlink_metadata(&vaults_dir).is_ok_and(|m| m.file_type().is_symlink());
    let carplay_files = if vaults_dir_safe {
        load_vault_files_map(&vaults_dir, &VaultKind::CarPlayHomeKit)
    } else {
        BTreeMap::new()
    };
    let bluez_files = if vaults_dir_safe {
        load_vault_files_map(&vaults_dir, &VaultKind::Bluez)
    } else {
        BTreeMap::new()
    };

    let mut base = Vec::new();
    if let Some(mut psk) = wifi_psk {
        base.push(Glv1Entry {
            kind: GLV1_KIND_WIFI_PSK,
            mode: 0o600,
            rel_path: String::new(),
            data: psk.as_bytes().to_vec(),
        });
        zeroize_string(&mut psk);
    }
    if let Some(tz) = timezone {
        base.push(Glv1Entry {
            kind: GLV1_KIND_TIMEZONE,
            mode: 0o644,
            rel_path: String::new(),
            data: tz.into_bytes(),
        });
    }
    if let Some(mac) = last_bt_mac {
        base.push(Glv1Entry {
            kind: GLV1_KIND_LAST_BT_MAC,
            mode: 0o644,
            rel_path: String::new(),
            data: mac.into_bytes(),
        });
    }

    let mut with_carplay = base.clone();
    for (rel_path, (mode, data)) in &carplay_files {
        with_carplay.push(Glv1Entry {
            kind: GLV1_KIND_CARPLAY_FILE,
            mode: *mode,
            rel_path: rel_path.clone(),
            data: data.clone(),
        });
    }
    let mut full = with_carplay.clone();
    for (rel_path, (mode, data)) in &bluez_files {
        full.push(Glv1Entry {
            kind: GLV1_KIND_BLUEZ_FILE,
            mode: *mode,
            rel_path: rel_path.clone(),
            data: data.clone(),
        });
    }

    Glv1Tiers {
        base,
        with_carplay,
        full,
    }
}

fn would_clobber_prev_glv1(prev: &Glv1Decoded, new_entries: &[Glv1Entry]) -> bool {
    let new_bz = new_entries
        .iter()
        .filter(|e| e.kind == GLV1_KIND_BLUEZ_FILE)
        .count();
    let new_cp = new_entries
        .iter()
        .filter(|e| e.kind == GLV1_KIND_CARPLAY_FILE)
        .count();
    let new_has_psk = new_entries.iter().any(|e| e.kind == GLV1_KIND_WIFI_PSK);

    let (prev_bz, prev_cp) = prev.pairing_file_counts();
    let drops_pairings = (prev_bz > 0 || prev_cp > 0) && new_bz == 0 && new_cp == 0;
    let drops_psk_to_unpaired = prev.has_wifi_psk() && !new_has_psk && new_bz == 0 && new_cp == 0;
    drops_pairings || drops_psk_to_unpaired
}

pub(super) fn refresh_glv1_vault_cache_on_dev(
    root_dir: &Path,
    data_dir: &Path,
    root_st_dev: u64,
    allow_shrink: bool,
) -> Result<LiveUsbVaultCacheOutcome, LiveUsbError> {
    let tiers = collect_glv1_tiers(data_dir);
    let dest_path = root_dir.join(LIVE_USB_VAULT_CACHE_FILENAME);
    let legacy_dest_path = root_dir.join(LEGACY_LIVE_USB_VAULT_CACHE_FILENAME);
    if let Ok(meta) = fs::symlink_metadata(&dest_path)
        && meta.file_type().is_symlink()
    {
        return Err(LiveUsbError::SymlinkRejected(dest_path));
    }

    if tiers.full.is_empty() {
        if allow_shrink {
            let mut removed = false;
            if dest_path.exists() {
                let _ = fs::remove_file(&dest_path);
                removed = true;
            }
            if fs::symlink_metadata(&legacy_dest_path).is_ok_and(|m| m.file_type().is_file()) {
                let _ = fs::remove_file(&legacy_dest_path);
                removed = true;
            }
            if removed {
                return Ok(LiveUsbVaultCacheOutcome::Removed);
            }
        }
        return Ok(LiveUsbVaultCacheOutcome::SkippedEmpty);
    }

    // Fit within strict 8 KiB Stage-1 RAM vault handoff cap; degrade gracefully to
    // metadata+CarPlay or metadata-only if >8 KiB (full .vault files remain on greenlight-data/).
    let (chosen_entries, encoded) = match encode_glv1_entries(&tiers.full) {
        Ok(enc) => (tiers.full, enc),
        Err(_) => match encode_glv1_entries(&tiers.with_carplay) {
            Ok(enc) => (tiers.with_carplay, enc),
            Err(_) => {
                let enc = encode_glv1_entries(&tiers.base)?;
                (tiers.base, enc)
            }
        },
    };

    if let Ok(Some(existing_vec)) = read_regular_bounded(&dest_path, GLV1_MAX_HANDOFF_BYTES as u64)
    {
        let existing = ZeroizingBytes::from_vec(existing_vec);
        if existing.as_ref() == encoded.as_ref() {
            return Ok(LiveUsbVaultCacheOutcome::Unchanged {
                bytes: encoded.len(),
                entries: chosen_entries.len(),
            });
        }
        if !allow_shrink
            && let Ok(prev) = decode_glv1_bytes(&existing)
            && would_clobber_prev_glv1(&prev, &chosen_entries)
        {
            return Ok(LiveUsbVaultCacheOutcome::RefusedClobber);
        }
    } else if !allow_shrink
        && let Ok(Some(legacy_vec)) =
            read_regular_bounded(&legacy_dest_path, GLV1_MAX_HANDOFF_BYTES as u64)
    {
        let existing = ZeroizingBytes::from_vec(legacy_vec);
        if let Ok(prev) = decode_glv1_bytes(&existing)
            && would_clobber_prev_glv1(&prev, &chosen_entries)
        {
            return Ok(LiveUsbVaultCacheOutcome::RefusedClobber);
        }
    }

    atomic_write_file_on_dev(
        root_dir,
        LIVE_USB_VAULT_CACHE_FILENAME,
        &encoded,
        0o600,
        Some(root_st_dev),
    )?;
    Ok(LiveUsbVaultCacheOutcome::Written {
        bytes: encoded.len(),
        entries: chosen_entries.len(),
    })
}

pub(super) fn extract_scalar_fields_from_glv1(
    dec: &Glv1Decoded,
    wifi_psk: &mut Option<String>,
    timezone: &mut Option<String>,
    last_bt_mac: &mut Option<String>,
) {
    for entry in &dec.entries {
        match entry.kind {
            GLV1_KIND_WIFI_PSK if wifi_psk.is_none() => {
                if let Ok(s) = std::str::from_utf8(&entry.data) {
                    let t = s.trim();
                    if validate_wpa2_passphrase(t).is_ok() {
                        *wifi_psk = Some(t.to_string());
                    }
                }
            }
            GLV1_KIND_TIMEZONE if timezone.is_none() => {
                if let Ok(s) = std::str::from_utf8(&entry.data)
                    && let Some(tz) = validate_posix_tz_for_vault(s)
                {
                    *timezone = Some(tz);
                }
            }
            GLV1_KIND_LAST_BT_MAC if last_bt_mac.is_none() => {
                if let Ok(s) = std::str::from_utf8(&entry.data)
                    && let Some(mac) = validate_and_normalize_bt_mac(s)
                {
                    *last_bt_mac = Some(mac);
                }
            }
            _ => {}
        }
    }
}

pub(super) fn restore_vault_files_from_glv1(
    dec: &Glv1Decoded,
    vaults: &[VaultBinding],
) -> Result<bool, LiveUsbError> {
    let mut restored_any = false;
    for entry in &dec.entries {
        let target_kind = match entry.kind {
            GLV1_KIND_BLUEZ_FILE => VaultKind::Bluez,
            GLV1_KIND_CARPLAY_FILE => VaultKind::CarPlayHomeKit,
            _ => continue,
        };
        let Some(binding) = vaults.iter().find(|v| v.kind == target_kind) else {
            continue;
        };
        validate_vault_rel_path(&entry.rel_path)?;
        let dest = binding.runtime_dir.join(&entry.rel_path);
        let Some(parent) = dest.parent() else {
            continue;
        };
        let Some(fname) = dest.file_name().and_then(|s| s.to_str()) else {
            continue;
        };
        fs::create_dir_all(parent).map_err(|e| LiveUsbError::Io {
            path: parent.to_path_buf(),
            source: e.to_string(),
        })?;
        let mode = clamp_vault_file_mode(u32::from(entry.mode));
        atomic_write_file(parent, fname, &entry.data, mode)?;
        restored_any = true;
    }
    Ok(restored_any)
}
