// SPDX-License-Identifier: GPL-3.0-or-later
//! Read-only Live-USB load and cold-boot runtime restore operations for [`LiveUsbStore`].

use super::glv1::{
    decode_glv1_bytes, most_recent_bt_mac, read_small_plain_text, validate_and_normalize_bt_mac,
    validate_posix_tz_for_vault,
};
use super::glv1_refresh::{extract_scalar_fields_from_glv1, restore_vault_files_from_glv1};
use super::lock::resolve_existing_vault_cache_path;
use super::shader::restore_live_usb_shader_cache;
use super::{
    DEFAULT_USB_LOCK_TIMEOUT, GLV1_MAX_HANDOFF_BYTES, LIVE_USB_LAST_BT_MAC_FILENAME,
    LIVE_USB_TIMEZONE_FILENAME, LIVE_USB_WIFI_PSK_FILENAME, LiveUsbError, LiveUsbLoadedState,
    LiveUsbRestoreSummary, LiveUsbStore,
};
use crate::integrity::{
    DoubleBufferLoad, atomic_write_file, load_double_buffered_validated, open_dir_nofollow,
    read_regular_bounded, zeroize_string,
};
use crate::manager::{
    CARPLAY_PAIRINGS_FILENAME, LoadStatus, MAX_PAIRINGS_BYTES, MAX_SETTINGS_BYTES,
    SETTINGS_FILENAME, unwrap_double_buffer_load,
};
use crate::schema::{
    CARPLAY_PAIRINGS_SCHEMA_V1, CarPlayPairingRegistry, SETTINGS_SCHEMA_V1, UserSettings,
    validate_wpa2_passphrase,
};
use crate::shader_archive::ShaderCacheOutcome;
use crate::storage::{DATA_SUBDIR_NAME, StoragePlatform};
use crate::vault::{VaultBinding, VaultRestoreOutcome, restore_vault_from_disk_on_dev};
use std::fs;
use std::path::Path;

fn check_data_dir_exists(data_dir: &Path, root_dev: u64) -> Result<bool, LiveUsbError> {
    match fs::symlink_metadata(data_dir) {
        Ok(m) if m.file_type().is_symlink() => {
            Err(LiveUsbError::SymlinkRejected(data_dir.to_path_buf()))
        }
        Ok(m) if m.file_type().is_dir() => {
            let _ = open_dir_nofollow(data_dir, Some(root_dev))?;
            Ok(true)
        }
        _ => Ok(false),
    }
}

fn load_state_without_data_dir(
    vault_cache_path: Option<&Path>,
) -> (LiveUsbLoadedState, ShaderCacheOutcome) {
    let mut wifi_psk = None;
    let mut timezone = None;
    let mut last_bt_mac = None;
    if let Some(vc_path) = vault_cache_path
        && let Ok(Some(raw)) = read_regular_bounded(vc_path, GLV1_MAX_HANDOFF_BYTES as u64)
        && let Ok(dec) = decode_glv1_bytes(&raw)
    {
        extract_scalar_fields_from_glv1(&dec, &mut wifi_psk, &mut timezone, &mut last_bt_mac);
    }
    let mut pairings = CarPlayPairingRegistry::default();
    pairings.wifi_wpa2_passphrase = wifi_psk.clone();
    (
        LiveUsbLoadedState {
            settings: UserSettings::default(),
            settings_gen: 0,
            settings_status: LoadStatus::FreshDefaults,
            pairings,
            pairings_gen: 0,
            pairings_status: LoadStatus::FreshDefaults,
            wifi_psk,
            timezone,
            last_bt_mac,
            has_vault_cache: vault_cache_path.is_some(),
        },
        ShaderCacheOutcome::Empty,
    )
}

fn load_state_from_data_dir(
    data_dir: &Path,
    has_vault_cache: bool,
    shader_cache: Option<(&Path, &str)>,
) -> (LiveUsbLoadedState, ShaderCacheOutcome) {
    let mut settings_loaded =
        unwrap_double_buffer_load(load_double_buffered_validated::<UserSettings, _>(
            data_dir,
            SETTINGS_FILENAME,
            SETTINGS_SCHEMA_V1,
            MAX_SETTINGS_BYTES,
            |_| Ok(()),
        ));
    settings_loaded.value.sanitize();

    let mut pairings_loaded =
        unwrap_double_buffer_load(load_double_buffered_validated::<CarPlayPairingRegistry, _>(
            data_dir,
            CARPLAY_PAIRINGS_FILENAME,
            CARPLAY_PAIRINGS_SCHEMA_V1,
            MAX_PAIRINGS_BYTES,
            |reg| reg.validate(),
        ));
    pairings_loaded.value.normalize();

    let plain_psk = read_small_plain_text(&data_dir.join(LIVE_USB_WIFI_PSK_FILENAME), 128)
        .filter(|p| validate_wpa2_passphrase(p).is_ok());
    let wifi_psk = pairings_loaded
        .value
        .wifi_wpa2_passphrase
        .clone()
        .filter(|p| validate_wpa2_passphrase(p).is_ok())
        .or(plain_psk);
    if pairings_loaded.value.wifi_wpa2_passphrase.is_none() {
        pairings_loaded.value.wifi_wpa2_passphrase = wifi_psk.clone();
    }

    let plain_tz = read_small_plain_text(&data_dir.join(LIVE_USB_TIMEZONE_FILENAME), 128)
        .and_then(|t| validate_posix_tz_for_vault(&t));
    let timezone = if settings_loaded.generation > 0 {
        validate_posix_tz_for_vault(&settings_loaded.value.display.timezone).or(plain_tz)
    } else {
        plain_tz
    };

    let plain_mac = read_small_plain_text(&data_dir.join(LIVE_USB_LAST_BT_MAC_FILENAME), 64)
        .and_then(|m| validate_and_normalize_bt_mac(&m));
    let last_bt_mac =
        if pairings_loaded.generation > 0 && pairings_loaded.value.controllers.is_empty() {
            None
        } else {
            most_recent_bt_mac(&pairings_loaded.value).or(plain_mac)
        };

    let shader_outcome = if let Some((shader_dir, mesa_build_id)) = shader_cache {
        restore_live_usb_shader_cache(data_dir, shader_dir, mesa_build_id)
    } else {
        ShaderCacheOutcome::Empty
    };

    (
        LiveUsbLoadedState {
            settings: settings_loaded.value,
            settings_gen: settings_loaded.generation,
            settings_status: settings_loaded.status,
            pairings: pairings_loaded.value,
            pairings_gen: pairings_loaded.generation,
            pairings_status: pairings_loaded.status,
            wifi_psk,
            timezone,
            last_bt_mac,
            has_vault_cache,
        },
        shader_outcome,
    )
}

struct RestoredScalars {
    wifi_psk: Option<String>,
    timezone: Option<String>,
    last_bt_mac: Option<String>,
    shader_cache: ShaderCacheOutcome,
}

fn restore_from_data_dir(
    data_dir: &Path,
    root_dev: u64,
    vaults: &[VaultBinding],
    shader_cache: Option<(&Path, &str)>,
) -> Result<(Vec<VaultRestoreOutcome>, RestoredScalars), LiveUsbError> {
    let mut outcomes = Vec::with_capacity(vaults.len());
    for binding in vaults {
        outcomes.push(restore_vault_from_disk_on_dev(
            data_dir,
            binding,
            Some(root_dev),
        )?);
    }

    let mut wifi_psk = read_small_plain_text(&data_dir.join(LIVE_USB_WIFI_PSK_FILENAME), 128)
        .filter(|p| validate_wpa2_passphrase(p).is_ok());
    let mut timezone = read_small_plain_text(&data_dir.join(LIVE_USB_TIMEZONE_FILENAME), 128)
        .and_then(|t| validate_posix_tz_for_vault(&t));
    let mut last_bt_mac = read_small_plain_text(&data_dir.join(LIVE_USB_LAST_BT_MAC_FILENAME), 64)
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
        |reg| reg.validate(),
    ) {
        value.normalize();
        if let Some(ref psk) = value.wifi_wpa2_passphrase
            && validate_wpa2_passphrase(psk).is_ok()
        {
            wifi_psk = Some(psk.clone());
        }
        if value.controllers.is_empty() {
            last_bt_mac = None;
        } else if let Some(mac) = most_recent_bt_mac(&value) {
            last_bt_mac = Some(mac);
        }
    }

    let shader_outcome = if let Some((shader_dir, mesa_build_id)) = shader_cache {
        restore_live_usb_shader_cache(data_dir, shader_dir, mesa_build_id)
    } else {
        ShaderCacheOutcome::Empty
    };

    Ok((
        outcomes,
        RestoredScalars {
            wifi_psk,
            timezone,
            last_bt_mac,
            shader_cache: shader_outcome,
        },
    ))
}

fn write_ram_file_atomic(out_path: &Path, bytes: &[u8], mode: u32) -> Result<(), LiveUsbError> {
    let fname = out_path
        .file_name()
        .and_then(|s| s.to_str())
        .ok_or_else(|| {
            LiveUsbError::Validation(format!("invalid output file path {}", out_path.display()))
        })?;
    let parent = out_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent).map_err(|e| LiveUsbError::Io {
        path: parent.to_path_buf(),
        source: e.to_string(),
    })?;
    atomic_write_file(parent, fname, bytes, mode)?;
    Ok(())
}

impl LiveUsbStore {
    /// Read settings, pairings, Wi-Fi PSK, timezone, and last BT MAC — and optionally restore
    /// `<usb>/greenlight-data/mesa-shader-cache.glm1` — in ONE single strictly-RO burst (`<20 ms`,
    /// zero RW mount, zero extra mount cycles on steady-state paired Drive #2+ when `vault_complete=1`).
    pub fn load_state_and_shaders_ro(
        &self,
        platform: &mut dyn StoragePlatform,
        shader_cache: Option<(&Path, &str)>,
    ) -> Result<(LiveUsbLoadedState, ShaderCacheOutcome), LiveUsbError> {
        self.with_mounted(
            platform,
            false,
            DEFAULT_USB_LOCK_TIMEOUT,
            |root, root_dev| {
                let vault_cache_path = resolve_existing_vault_cache_path(root);
                let data_dir = root.join(DATA_SUBDIR_NAME);
                if !check_data_dir_exists(&data_dir, root_dev)? {
                    return Ok(load_state_without_data_dir(vault_cache_path.as_deref()));
                }
                Ok(load_state_from_data_dir(
                    &data_dir,
                    vault_cache_path.is_some(),
                    shader_cache,
                ))
            },
        )
    }

    /// Boot-time RO restore (`<20 ms`): mounts Live-USB RO, restores `vaults/bluez.vault` &
    /// `vaults/carplay-homekit.vault` into volatile RAM runtime dirs (falling back to
    /// `mzd-vault.bin` (or legacy `greenlight-vault.bin`) if `greenlight-data/` is absent), writes optional `wifi_psk` /
    /// `timezone` / `last_bt_mac` files into RAM, and immediately unmounts.
    pub fn restore_runtime_ro(
        &self,
        platform: &mut dyn StoragePlatform,
        vaults: &[VaultBinding],
        wifi_psk_out: Option<&Path>,
        timezone_out: Option<&Path>,
        last_bt_mac_out: Option<&Path>,
        shader_cache: Option<(&Path, &str)>,
    ) -> Result<LiveUsbRestoreSummary, LiveUsbError> {
        let mut scalars = RestoredScalars {
            wifi_psk: None,
            timezone: None,
            last_bt_mac: None,
            shader_cache: ShaderCacheOutcome::Empty,
        };
        let mut used_vault_cache_fallback = false;

        let vault_outcomes = self.with_mounted(
            platform,
            false,
            DEFAULT_USB_LOCK_TIMEOUT,
            |root, root_dev| {
                let data_dir = root.join(DATA_SUBDIR_NAME);
                let data_exists = check_data_dir_exists(&data_dir, root_dev)?;

                let outcomes = if data_exists {
                    let (outs, restored) =
                        restore_from_data_dir(&data_dir, root_dev, vaults, shader_cache)?;
                    scalars = restored;
                    outs
                } else {
                    vaults
                        .iter()
                        .map(|b| VaultRestoreOutcome::NoPersistedVault {
                            vault: b.kind.clone(),
                        })
                        .collect()
                };

                // Fallback to `<root>/mzd-vault.bin` (or legacy `greenlight-vault.bin`) ONLY if
                // `greenlight-data/` had no vaults or lacked scalar fields (never overrides an
                // intentionally cleared empty `.vault`).
                if (!data_exists || scalars.wifi_psk.is_none())
                    && let Some(vault_cache_path) = resolve_existing_vault_cache_path(root)
                    && let Ok(Some(raw)) =
                        read_regular_bounded(&vault_cache_path, GLV1_MAX_HANDOFF_BYTES as u64)
                    && let Ok(dec) = decode_glv1_bytes(&raw)
                {
                    if scalars.wifi_psk.is_none()
                        || scalars.timezone.is_none()
                        || scalars.last_bt_mac.is_none()
                    {
                        extract_scalar_fields_from_glv1(
                            &dec,
                            &mut scalars.wifi_psk,
                            &mut scalars.timezone,
                            &mut scalars.last_bt_mac,
                        );
                    }
                    if !data_exists && restore_vault_files_from_glv1(&dec, vaults)? {
                        used_vault_cache_fallback = true;
                    }
                }

                Ok(outcomes)
            },
        )?;

        let wifi_psk_restored =
            if let (Some(out_path), Some(mut psk)) = (wifi_psk_out, scalars.wifi_psk) {
                let ok = write_ram_file_atomic(out_path, psk.as_bytes(), 0o600).is_ok();
                zeroize_string(&mut psk);
                ok
            } else {
                false
            };
        if let (Some(out_path), Some(tz)) = (timezone_out, &scalars.timezone) {
            let _ = write_ram_file_atomic(out_path, format!("{tz}\n").as_bytes(), 0o644);
        }
        if let (Some(out_path), Some(mac)) = (last_bt_mac_out, &scalars.last_bt_mac) {
            let _ = write_ram_file_atomic(out_path, format!("{mac}\n").as_bytes(), 0o644);
        }

        Ok(LiveUsbRestoreSummary {
            vault_outcomes,
            wifi_psk_restored,
            timezone_restored: scalars.timezone,
            last_bt_mac_restored: scalars.last_bt_mac,
            used_vault_cache_fallback,
            shader_cache: scalars.shader_cache,
        })
    }
}
