// SPDX-License-Identifier: GPL-3.0-or-later
//! Coalesced read-write Live-USB burst commit operations for [`LiveUsbStore`].

use super::glv1::{most_recent_bt_mac, read_small_plain_text, validate_posix_tz_for_vault};
use super::glv1_refresh::refresh_glv1_vault_cache_on_dev;
use super::lock::ensure_data_subdir;
use super::shader::{
    PreencodedShader, check_existing_live_usb_shader_match, save_live_usb_shader_cache_on_dev,
};
use super::{
    LIVE_USB_LAST_BT_MAC_FILENAME, LIVE_USB_TIMEZONE_FILENAME, LIVE_USB_WIFI_PSK_FILENAME,
    LiveUsbBurstOutcome, LiveUsbBurstRequest, LiveUsbError, LiveUsbStore, LiveUsbVaultCacheOutcome,
};
use crate::integrity::{
    DoubleBufferLoad, DoubleBufferSpec, atomic_write_file_on_dev, load_double_buffered_validated,
    open_dir_nofollow, save_double_buffered_on_dev,
};
use crate::manager::{
    CARPLAY_PAIRINGS_FILENAME, CARPLAY_PAIRINGS_SPEC, MAX_PAIRINGS_BYTES, MAX_SETTINGS_BYTES,
    SETTINGS_FILENAME,
};
use crate::schema::{
    CARPLAY_PAIRINGS_SCHEMA_V1, CarPlayPairingRegistry, SETTINGS_SCHEMA_V1, UserSettings,
    generate_wpa2_passphrase, validate_wpa2_passphrase,
};
use crate::shader_archive::{
    GLM1_MAX_PAYLOAD_CAP, ShaderCacheOutcome, encode_shader_cache_dir, shader_build_id_hash,
};
use crate::storage::{DATA_SUBDIR_NAME, StoragePlatform};
use crate::vault::{clear_vault_on_disk_on_dev, sync_vault_to_disk_on_dev};
use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};

const LIVE_USB_SETTINGS_SPEC: DoubleBufferSpec<'static> = DoubleBufferSpec {
    filename: SETTINGS_FILENAME,
    schema: SETTINGS_SCHEMA_V1,
    mode: 0o600,
    max_bytes: MAX_SETTINGS_BYTES,
};

fn commit_settings_to_data_dir(
    data_dir: &Path,
    root_dev: u64,
    mut settings: UserSettings,
    base_gen: u64,
) -> Result<u64, LiveUsbError> {
    settings.sanitize();
    let disk_gen = load_current_gen::<UserSettings>(
        data_dir,
        SETTINGS_FILENAME,
        SETTINGS_SCHEMA_V1,
        MAX_SETTINGS_BYTES,
    );
    let next_gen = base_gen.max(disk_gen).saturating_add(1);
    let hdr = save_double_buffered_on_dev(
        data_dir,
        LIVE_USB_SETTINGS_SPEC,
        next_gen,
        &settings,
        Some(root_dev),
    )?;
    if let Some(tz) = validate_posix_tz_for_vault(&settings.display.timezone) {
        atomic_write_file_on_dev(
            data_dir,
            LIVE_USB_TIMEZONE_FILENAME,
            format!("{tz}\n").as_bytes(),
            0o644,
            Some(root_dev),
        )?;
    }
    Ok(hdr.generation)
}

struct PairingsBurstResult {
    pairings_gen: Option<u64>,
    wifi_psk: Option<String>,
    wifi_psk_generated: bool,
}

fn commit_pairings_and_psk_to_data_dir(
    data_dir: &Path,
    root_dev: u64,
    req_pairings: Option<&(CarPlayPairingRegistry, u64)>,
    ensure_wifi_psk: bool,
) -> Result<PairingsBurstResult, LiveUsbError> {
    let (disk_reg, disk_gen) = load_pairings_on_disk(data_dir);
    let disk_plain_psk = read_small_plain_text(&data_dir.join(LIVE_USB_WIFI_PSK_FILENAME), 128)
        .filter(|p| validate_wpa2_passphrase(p).is_ok());
    let existing_disk_psk = disk_reg
        .wifi_wpa2_passphrase
        .clone()
        .filter(|p| validate_wpa2_passphrase(p).is_ok())
        .or(disk_plain_psk);

    let (mut reg, base_gen, mut needs_write) = match req_pairings.cloned() {
        Some((mut p, bgen)) => {
            p.normalize();
            if p.wifi_wpa2_passphrase.is_none() {
                p.wifi_wpa2_passphrase = existing_disk_psk.clone();
            }
            (p, bgen, true)
        }
        None => (disk_reg, disk_gen, false),
    };

    let mut wifi_psk_generated = false;
    let wifi_psk = if ensure_wifi_psk {
        if let Some(existing) = reg
            .wifi_wpa2_passphrase
            .clone()
            .filter(|p| validate_wpa2_passphrase(p).is_ok())
            .or(existing_disk_psk)
        {
            if reg.wifi_wpa2_passphrase.as_deref() != Some(existing.as_str()) {
                reg.wifi_wpa2_passphrase = Some(existing.clone());
                needs_write = true;
            }
            Some(existing)
        } else {
            let fresh = generate_wpa2_passphrase().map_err(LiveUsbError::Validation)?;
            reg.wifi_wpa2_passphrase = Some(fresh.clone());
            wifi_psk_generated = true;
            needs_write = true;
            Some(fresh)
        }
    } else {
        reg.wifi_wpa2_passphrase.clone()
    };

    if let Some(ref psk) = wifi_psk {
        let plain_path = data_dir.join(LIVE_USB_WIFI_PSK_FILENAME);
        let plain_matches =
            read_small_plain_text(&plain_path, 128).as_deref() == Some(psk.as_str());
        if !plain_matches {
            atomic_write_file_on_dev(
                data_dir,
                LIVE_USB_WIFI_PSK_FILENAME,
                format!("{psk}\n").as_bytes(),
                0o600,
                Some(root_dev),
            )?;
        }
    }

    let mut pairings_gen = None;
    if needs_write {
        reg.validate().map_err(LiveUsbError::Validation)?;
        let next_gen = base_gen.max(disk_gen).saturating_add(1);
        let hdr = save_double_buffered_on_dev(
            data_dir,
            CARPLAY_PAIRINGS_SPEC,
            next_gen,
            &reg,
            Some(root_dev),
        )?;
        pairings_gen = Some(hdr.generation);

        let mac_path = data_dir.join(LIVE_USB_LAST_BT_MAC_FILENAME);
        if let Some(mac) = most_recent_bt_mac(&reg) {
            atomic_write_file_on_dev(
                data_dir,
                LIVE_USB_LAST_BT_MAC_FILENAME,
                format!("{mac}\n").as_bytes(),
                0o644,
                Some(root_dev),
            )?;
        } else if let Ok(meta) = fs::symlink_metadata(&mac_path)
            && meta.file_type().is_file()
        {
            let _ = fs::remove_file(&mac_path);
        }
    }

    Ok(PairingsBurstResult {
        pairings_gen,
        wifi_psk,
        wifi_psk_generated,
    })
}

fn shader_only_outcome(shader_cache: ShaderCacheOutcome) -> LiveUsbBurstOutcome {
    LiveUsbBurstOutcome {
        settings_gen: None,
        pairings_gen: None,
        wifi_psk: None,
        wifi_psk_generated: false,
        cleared_vaults: Vec::new(),
        synced_vaults: Vec::new(),
        vault_cache: LiveUsbVaultCacheOutcome::Unchanged {
            bytes: 0,
            entries: 0,
        },
        shader_cache,
    }
}

fn preencode_requested_shader(
    shader_req: Option<&(PathBuf, String)>,
) -> Result<Option<PreencodedShader>, LiveUsbError> {
    let Some((sdir, build_id)) = shader_req else {
        return Ok(None);
    };
    match encode_shader_cache_dir(sdir, GLM1_MAX_PAYLOAD_CAP) {
        Ok((archive, file_count, truncated)) if file_count > 0 => Ok(Some(PreencodedShader {
            archive,
            file_count,
            truncated,
            build_id_hash: shader_build_id_hash(build_id),
        })),
        Ok(_) => Ok(None),
        Err(e) => Err(LiveUsbError::Validation(format!(
            "shader cache encode failed: {e}"
        ))),
    }
}

fn load_current_gen<T: serde::de::DeserializeOwned>(
    data_dir: &Path,
    filename: &str,
    schema: u32,
    max_bytes: u64,
) -> u64 {
    match load_double_buffered_validated::<T, _>(data_dir, filename, schema, max_bytes, |_| Ok(()))
    {
        Ok(DoubleBufferLoad::Primary { header, .. })
        | Ok(DoubleBufferLoad::RecoveredFromBackup { header, .. }) => header.generation,
        _ => 0,
    }
}

fn load_pairings_on_disk(data_dir: &Path) -> (CarPlayPairingRegistry, u64) {
    match load_double_buffered_validated::<CarPlayPairingRegistry, _>(
        data_dir,
        CARPLAY_PAIRINGS_FILENAME,
        CARPLAY_PAIRINGS_SCHEMA_V1,
        MAX_PAIRINGS_BYTES,
        |r| r.validate(),
    ) {
        Ok(DoubleBufferLoad::Primary { header, mut value })
        | Ok(DoubleBufferLoad::RecoveredFromBackup {
            header, mut value, ..
        }) => {
            value.normalize();
            (value, header.generation)
        }
        _ => (CarPlayPairingRegistry::default(), 0),
    }
}

impl LiveUsbStore {
    /// Execute a single coalesced on-demand RW burst:
    /// `flock` -> verify removable `vfat` + boot markers -> mount `rw,sync` -> atomic CRC32 A/B
    /// writes under `greenlight-data/` -> atomic `mzd-vault.bin` refresh -> `syncfs` ->
    /// `remount,ro` -> `umount` -> release `flock`.
    pub fn commit_burst_rw(
        &self,
        platform: &mut dyn StoragePlatform,
        req: &LiveUsbBurstRequest,
    ) -> Result<LiveUsbBurstOutcome, LiveUsbError> {
        let preencoded_shader = preencode_requested_shader(req.shader_cache.as_ref())?;
        let is_shader_only = req.shader_cache.is_some()
            && req.settings.is_none()
            && req.pairings.is_none()
            && !req.ensure_wifi_psk
            && req.vaults_to_clear.is_empty()
            && req.vaults_to_sync.is_empty();

        if is_shader_only {
            let Some(ref pre) = preencoded_shader else {
                return Ok(shader_only_outcome(ShaderCacheOutcome::Empty));
            };
            // Fast RO probe: skip RW mount & FAT32 dirty bit completely when shader cache is unchanged.
            let ro_unchanged =
                self.with_mounted(platform, false, req.lock_timeout, |root, root_dev| {
                    let data_dir = root.join(DATA_SUBDIR_NAME);
                    match fs::symlink_metadata(&data_dir) {
                        Ok(m) if m.file_type().is_dir() => {
                            let _ = open_dir_nofollow(&data_dir, Some(root_dev))?;
                            Ok(check_existing_live_usb_shader_match(&data_dir, pre))
                        }
                        _ => Ok(None),
                    }
                })?;
            if let Some(seq) = ro_unchanged {
                return Ok(shader_only_outcome(ShaderCacheOutcome::Unchanged {
                    seq,
                    archive_bytes: pre.archive.len(),
                }));
            }
        }

        self.with_mounted(platform, true, req.lock_timeout, |root, root_dev| {
            let data_dir = ensure_data_subdir(root, root_dev)?;

            let settings_gen = if let Some((settings, base_gen)) = req.settings.clone() {
                Some(commit_settings_to_data_dir(
                    &data_dir, root_dev, settings, base_gen,
                )?)
            } else {
                None
            };

            let pairings_res = if req.pairings.is_some() || req.ensure_wifi_psk {
                commit_pairings_and_psk_to_data_dir(
                    &data_dir,
                    root_dev,
                    req.pairings.as_ref(),
                    req.ensure_wifi_psk,
                )?
            } else {
                PairingsBurstResult {
                    pairings_gen: None,
                    wifi_psk: None,
                    wifi_psk_generated: false,
                }
            };

            let mut cleared_set = BTreeSet::new();
            let mut cleared_vaults = Vec::new();
            for kind in &req.vaults_to_clear {
                let _ = clear_vault_on_disk_on_dev(&data_dir, kind, Some(root_dev))?;
                cleared_set.insert(kind.clone());
                cleared_vaults.push(kind.clone());
            }

            let mut synced_vaults = Vec::new();
            for binding in &req.vaults_to_sync {
                if cleared_set.contains(&binding.kind) {
                    continue;
                }
                synced_vaults.push(sync_vault_to_disk_on_dev(
                    &data_dir,
                    binding,
                    Some(root_dev),
                )?);
            }

            let shader_cache = if let Some(ref pre) = preencoded_shader {
                save_live_usb_shader_cache_on_dev(&data_dir, root_dev, pre)?
            } else {
                ShaderCacheOutcome::Empty
            };

            let vault_cache = if is_shader_only {
                LiveUsbVaultCacheOutcome::Unchanged {
                    bytes: 0,
                    entries: 0,
                }
            } else {
                let allow_shrink = req.allow_vault_shrink || !cleared_vaults.is_empty();
                refresh_glv1_vault_cache_on_dev(root, &data_dir, root_dev, allow_shrink)?
            };

            Ok(LiveUsbBurstOutcome {
                settings_gen,
                pairings_gen: pairings_res.pairings_gen,
                wifi_psk: pairings_res.wifi_psk,
                wifi_psk_generated: pairings_res.wifi_psk_generated,
                cleared_vaults,
                synced_vaults,
                vault_cache,
                shader_cache,
            })
        })
    }
}
