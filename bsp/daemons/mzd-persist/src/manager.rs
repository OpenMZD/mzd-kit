// SPDX-License-Identifier: GPL-3.0-or-later
//! Top-level persistent state store & 0.41 s ACC-OFF power-loss quiesce controller.
//!
//! Coordinates:
//! - Versioned, CRC32-framed, double-buffered `UserSettings` (`settings.glp` + `.bak`)
//! - Versioned, `0600` CRC32-framed `CarPlayPairingRegistry` (`carplay_pairings.glp` + `.bak`)
//! - Atomic snapshot vaults for BlueZ BT pairings & CarPlay/HomeKit key directories
//! - Clean in-memory fallback when no safe removable SD/USB partition is mounted (bench/sim)
//! - Bounded ACC-OFF quiesce (`quiesce_for_power_loss` and `quiesce_mounted_only`) engineered for
//!   Mazda Gen-1's measured **0.41 s** switched-ACC USB/SD power-cut window (#4) without ever
//!   stalling `DO_WDI` or FMVSS 111 Reverse.

mod quiesce;
mod types;

pub use types::{
    ACC_OFF_USB_POWER_CUT_WINDOW, CARPLAY_PAIRINGS_FILENAME, DEFAULT_ACC_OFF_QUIESCE_BUDGET,
    LoadStatus, MAX_PAIRINGS_BYTES, MAX_SETTINGS_BYTES, PersistConfig, PersistError,
    QUIESCE_SYNC_REMOUNT_HEADROOM, QuiesceReport, QuiesceState, QuiesceStorageStatus,
    SETTINGS_FILENAME, WriteOutcome,
};
pub(crate) use types::{
    CARPLAY_PAIRINGS_SPEC, LoadedDoubleBuffer, SETTINGS_SPEC, unwrap_double_buffer_load,
};

use crate::integrity::{
    DoubleBufferLoad, load_double_buffered, load_double_buffered_validated, open_dir_nofollow,
    save_double_buffered_on_dev,
};
use crate::schema::{
    CARPLAY_PAIRINGS_SCHEMA_V1, CarPlayPairingRegistry, SETTINGS_SCHEMA_V1, UserSettings,
    generate_wpa2_passphrase, validate_wpa2_passphrase,
};
use crate::storage::{StorageError, StorageMode, StoragePlatform, discover_storage};
use crate::vault::{
    VaultBinding, VaultKind, VaultRestoreOutcome, VaultSyncOutcome, clear_vault_on_disk_on_dev,
    restore_vault_from_disk_on_dev, sync_vault_to_disk_on_dev,
};
use std::path::PathBuf;

/// Crash-safe persistent state store for Greenlight OS.
pub struct PersistManager {
    platform: Box<dyn StoragePlatform>,
    mode: StorageMode,
    quiesce_state: QuiesceState,
    settings: UserSettings,
    settings_gen: u64,
    settings_dirty: bool,
    settings_load_status: LoadStatus,
    pairings: CarPlayPairingRegistry,
    pairings_gen: u64,
    pairings_dirty: bool,
    pairings_load_status: LoadStatus,
    vaults: Vec<VaultBinding>,
}

impl PersistManager {
    /// Open the persistence manager using `cfg` and `platform`.
    ///
    /// Never fails on missing storage or corrupted files: missing removable storage
    /// gracefully activates `StorageMode::InMemory`, and corrupted or semantically invalid
    /// primary files fall back to `.bak` or safe defaults while recording [`LoadStatus`].
    pub fn open(cfg: PersistConfig, mut platform: Box<dyn StoragePlatform>) -> Self {
        let mode = discover_storage(&cfg.discovery, platform.as_mut());

        let mut settings_loaded = match mode.data_dir() {
            None => LoadedDoubleBuffer::in_memory_defaults(),
            Some(dir) => unwrap_double_buffer_load(load_double_buffered::<UserSettings>(
                dir,
                SETTINGS_FILENAME,
                SETTINGS_SCHEMA_V1,
                MAX_SETTINGS_BYTES,
            )),
        };
        settings_loaded.value.sanitize();

        // Validate semantically inside double-buffer loader so a primary that passes CRC32
        // + JSON but fails `CarPlayPairingRegistry::validate()` cleanly recovers from `.bak`.
        let mut pairings_loaded = match mode.data_dir() {
            None => LoadedDoubleBuffer::in_memory_defaults(),
            Some(dir) => unwrap_double_buffer_load(load_double_buffered_validated::<
                CarPlayPairingRegistry,
                _,
            >(
                dir,
                CARPLAY_PAIRINGS_FILENAME,
                CARPLAY_PAIRINGS_SCHEMA_V1,
                MAX_PAIRINGS_BYTES,
                |reg| reg.validate(),
            )),
        };
        pairings_loaded.value.normalize();

        Self {
            platform,
            mode,
            quiesce_state: QuiesceState::Active,
            settings: settings_loaded.value,
            settings_gen: settings_loaded.generation,
            settings_dirty: false,
            settings_load_status: settings_loaded.status,
            pairings: pairings_loaded.value,
            pairings_gen: pairings_loaded.generation,
            pairings_dirty: false,
            pairings_load_status: pairings_loaded.status,
            vaults: cfg.vaults,
        }
    }

    pub fn storage_mode(&self) -> &StorageMode {
        &self.mode
    }

    pub fn quiesce_state(&self) -> QuiesceState {
        self.quiesce_state
    }

    pub fn settings(&self) -> &UserSettings {
        &self.settings
    }

    pub fn settings_generation(&self) -> u64 {
        self.settings_gen
    }

    pub fn settings_dirty(&self) -> bool {
        self.settings_dirty
    }

    pub fn settings_load_status(&self) -> &LoadStatus {
        &self.settings_load_status
    }

    pub fn carplay_pairings(&self) -> &CarPlayPairingRegistry {
        &self.pairings
    }

    pub fn pairings_generation(&self) -> u64 {
        self.pairings_gen
    }

    pub fn pairings_load_status(&self) -> &LoadStatus {
        &self.pairings_load_status
    }

    pub fn vaults(&self) -> &[VaultBinding] {
        &self.vaults
    }

    /// Mutate user settings in memory (sanitized immediately) without hitting disk yet.
    ///
    /// Use this for high-frequency knob scrubs (volume / Night Trim brightness), then call
    /// [`Self::flush_settings`] after debounce or automatically during [`Self::quiesce_for_power_loss`].
    pub fn mutate_settings_deferred<F: FnOnce(&mut UserSettings)>(&mut self, f: F) {
        f(&mut self.settings);
        self.settings.sanitize();
        self.settings_dirty = true;
    }

    /// Mutate user settings and immediately commit atomically to removable storage.
    pub fn update_settings<F: FnOnce(&mut UserSettings)>(
        &mut self,
        f: F,
    ) -> Result<WriteOutcome, PersistError> {
        self.mutate_settings_deferred(f);
        self.flush_settings()
    }

    /// Reset user settings to clean defaults and persist immediately.
    pub fn reset_settings(&mut self) -> Result<WriteOutcome, PersistError> {
        self.settings = UserSettings::default();
        self.settings_dirty = true;
        self.flush_settings()
    }

    /// Flush dirty user settings atomically (`tmp -> fsync -> rename -> fsync(dir)` with `.bak`).
    pub fn flush_settings(&mut self) -> Result<WriteOutcome, PersistError> {
        if self.quiesce_state != QuiesceState::Active {
            return Ok(WriteOutcome::DeferredQuiesced);
        }
        if self.mode.is_read_only() {
            return Err(PersistError::Storage(StorageError::MountFailed(
                "cannot persist settings: storage opened read-only".to_string(),
            )));
        }
        let Some(dir) = self.mode.data_dir().map(PathBuf::from) else {
            self.settings_dirty = false;
            return Ok(WriteOutcome::InMemoryOnly);
        };
        if !self.settings_dirty && self.settings_gen > 0 {
            return Ok(WriteOutcome::Persisted {
                generation: self.settings_gen,
            });
        }
        let next_gen = self.settings_gen.saturating_add(1);
        let hdr = save_double_buffered_on_dev(
            &dir,
            SETTINGS_SPEC,
            next_gen,
            &self.settings,
            self.mode.expected_st_dev(),
        )?;
        self.settings_gen = hdr.generation;
        self.settings_dirty = false;
        Ok(WriteOutcome::Persisted {
            generation: hdr.generation,
        })
    }

    /// Mutate structured CarPlay/HomeKit pairings, validate keys, normalize hex casing, and commit atomically (`0600`).
    pub fn update_carplay_pairings<F>(&mut self, f: F) -> Result<WriteOutcome, PersistError>
    where
        F: FnOnce(&mut CarPlayPairingRegistry) -> Result<(), String>,
    {
        let mut candidate = self.pairings.clone();
        f(&mut candidate).map_err(PersistError::Validation)?;
        candidate.validate().map_err(PersistError::Validation)?;
        candidate.normalize();
        self.pairings = candidate;
        self.pairings_dirty = true;
        self.flush_carplay_pairings()
    }

    /// Ensure a valid per-car CSPRNG CarPlay Wi-Fi WPA2-PSK passphrase exists in
    /// `CarPlayPairingRegistry`, generating and atomically persisting (`0600`) one on first boot
    /// (replacing hardcoded `greenlight2026`). On read-only or `InMemory` mounts, returns any
    /// already-persisted passphrase or generates a fresh ephemeral CSPRNG passphrase in memory.
    ///
    /// On writable persistent mounts, serializes first-boot creation across processes (`/init`'s
    /// `greenlight-persist wifi-psk` vs `greenlightd`) via an exclusive advisory `flock` on
    /// `<data_dir>/.wifi-psk.lock` and re-reads `carplay_pairings.glp` under the lock so both
    /// processes always converge on the exact same passphrase.
    pub fn ensure_carplay_wifi_passphrase(
        &mut self,
    ) -> Result<(String, WriteOutcome), PersistError> {
        if let Some(ref existing) = self.pairings.wifi_wpa2_passphrase
            && validate_wpa2_passphrase(existing).is_ok()
        {
            let outcome = if self.mode.is_persistent() {
                WriteOutcome::Persisted {
                    generation: self.pairings_gen,
                }
            } else {
                WriteOutcome::InMemoryOnly
            };
            return Ok((existing.clone(), outcome));
        }

        let _lock = match self.mode.data_dir() {
            Some(dir)
                if !self.mode.is_read_only() && self.quiesce_state == QuiesceState::Active =>
            {
                acquire_wifi_psk_lock(dir, self.mode.expected_st_dev())
            }
            _ => None,
        };

        if let Some(dir) = self.mode.data_dir() {
            let reloaded = load_double_buffered_validated::<CarPlayPairingRegistry, _>(
                dir,
                CARPLAY_PAIRINGS_FILENAME,
                CARPLAY_PAIRINGS_SCHEMA_V1,
                MAX_PAIRINGS_BYTES,
                |reg| reg.validate(),
            );
            if let Ok(
                DoubleBufferLoad::Primary { header, value }
                | DoubleBufferLoad::RecoveredFromBackup { header, value, .. },
            ) = reloaded
            {
                let mut disk_reg = value;
                disk_reg.normalize();
                if let Some(disk_psk) = disk_reg.wifi_wpa2_passphrase.clone()
                    && validate_wpa2_passphrase(&disk_psk).is_ok()
                {
                    if !self.pairings_dirty && header.generation >= self.pairings_gen {
                        self.pairings = disk_reg;
                        self.pairings_gen = header.generation;
                    } else {
                        self.pairings.wifi_wpa2_passphrase = Some(disk_psk.clone());
                        self.pairings_gen = self.pairings_gen.max(header.generation);
                    }
                    return Ok((
                        disk_psk,
                        WriteOutcome::Persisted {
                            generation: self.pairings_gen,
                        },
                    ));
                }
            }
        }

        let fresh = generate_wpa2_passphrase().map_err(PersistError::Validation)?;
        self.pairings.wifi_wpa2_passphrase = Some(fresh.clone());
        self.pairings_dirty = true;
        if self.mode.is_read_only() {
            return Ok((fresh, WriteOutcome::InMemoryOnly));
        }
        let outcome = self.flush_carplay_pairings()?;
        Ok((fresh, outcome))
    }

    /// Flush dirty CarPlay/HomeKit pairings atomically (`0600` + `.bak`).
    pub fn flush_carplay_pairings(&mut self) -> Result<WriteOutcome, PersistError> {
        if self.quiesce_state != QuiesceState::Active {
            return Ok(WriteOutcome::DeferredQuiesced);
        }
        if self.mode.is_read_only() {
            return Err(PersistError::Storage(StorageError::MountFailed(
                "cannot persist pairings: storage opened read-only".to_string(),
            )));
        }
        let Some(dir) = self.mode.data_dir().map(PathBuf::from) else {
            self.pairings_dirty = false;
            return Ok(WriteOutcome::InMemoryOnly);
        };
        if !self.pairings_dirty && self.pairings_gen > 0 {
            return Ok(WriteOutcome::Persisted {
                generation: self.pairings_gen,
            });
        }
        let next_gen = self.pairings_gen.saturating_add(1);
        let hdr = save_double_buffered_on_dev(
            &dir,
            CARPLAY_PAIRINGS_SPEC,
            next_gen,
            &self.pairings,
            self.mode.expected_st_dev(),
        )?;
        self.pairings_gen = hdr.generation;
        self.pairings_dirty = false;
        Ok(WriteOutcome::Persisted {
            generation: hdr.generation,
        })
    }

    /// Register a runtime key/pairing vault binding (e.g. BlueZ or CarPlay/HomeKit).
    pub fn register_vault(&mut self, binding: VaultBinding) {
        if let Some(existing) = self.vaults.iter_mut().find(|v| v.kind == binding.kind) {
            *existing = binding;
        } else {
            self.vaults.push(binding);
        }
    }

    /// Restore all registered key vaults from removable storage into volatile runtime dirs.
    ///
    /// Intended to be invoked during early boot BEFORE `bluetoothd` and CarPlay start.
    /// Works cleanly even on read-only removable mounts (zero writes to SD/USB).
    /// In `InMemory` mode, returns `NoPersistedVault` cleanly without touching disk.
    pub fn restore_all_vaults(&self) -> Result<Vec<VaultRestoreOutcome>, PersistError> {
        let Some(dir) = self.mode.data_dir() else {
            return Ok(self
                .vaults
                .iter()
                .map(|b| VaultRestoreOutcome::NoPersistedVault {
                    vault: b.kind.clone(),
                })
                .collect());
        };
        let expected_dev = self.mode.expected_st_dev();
        let mut results = Vec::with_capacity(self.vaults.len());
        for b in &self.vaults {
            results.push(restore_vault_from_disk_on_dev(dir, b, expected_dev)?);
        }
        Ok(results)
    }

    /// Atomically sync all registered runtime key vaults to removable storage.
    pub fn sync_all_vaults(&self) -> Result<Vec<VaultSyncOutcome>, PersistError> {
        if self.quiesce_state != QuiesceState::Active {
            return Ok(Vec::new());
        }
        if self.mode.is_read_only() {
            return Err(PersistError::Storage(StorageError::MountFailed(
                "cannot sync vaults: storage opened read-only".to_string(),
            )));
        }
        let Some(dir) = self.mode.data_dir() else {
            return Ok(Vec::new());
        };
        let expected_dev = self.mode.expected_st_dev();
        let mut results = Vec::with_capacity(self.vaults.len());
        for b in &self.vaults {
            results.push(sync_vault_to_disk_on_dev(dir, b, expected_dev)?);
        }
        Ok(results)
    }

    /// Explicitly persist an intentional empty vault snapshot (e.g. after unpairing the last
    /// Bluetooth or CarPlay device) so removed pairings are never resurrected on next boot.
    pub fn clear_vault(&mut self, kind: &VaultKind) -> Result<VaultSyncOutcome, PersistError> {
        kind.validate()?;
        if self.quiesce_state != QuiesceState::Active {
            return Ok(VaultSyncOutcome::RuntimeEmpty {
                vault: kind.clone(),
            });
        }
        if self.mode.is_read_only() {
            return Err(PersistError::Storage(StorageError::MountFailed(
                "cannot clear vault: storage opened read-only".to_string(),
            )));
        }
        let Some(dir) = self.mode.data_dir().map(PathBuf::from) else {
            return Ok(VaultSyncOutcome::Cleared {
                vault: kind.clone(),
                generation: 0,
            });
        };
        Ok(clear_vault_on_disk_on_dev(
            &dir,
            kind,
            self.mode.expected_st_dev(),
        )?)
    }

    /// Access underlying platform (useful in tests to inspect recorded storage ops).
    pub fn platform(&self) -> &dyn StoragePlatform {
        self.platform.as_ref()
    }
}

/// Exclusive advisory `flock` guard on `<data_dir>/.wifi-psk.lock` used to serialize
/// first-boot CSPRNG CarPlay Wi-Fi WPA2-PSK generation across `/init` and `greenlightd`.
struct FileLockGuard {
    fd: libc::c_int,
}

impl Drop for FileLockGuard {
    fn drop(&mut self) {
        unsafe {
            let _ = libc::flock(self.fd, libc::LOCK_UN);
            let _ = libc::close(self.fd);
        }
    }
}

fn acquire_wifi_psk_lock(
    dir: &std::path::Path,
    expected_dev: Option<u64>,
) -> Option<FileLockGuard> {
    use std::os::unix::io::AsRawFd;

    let (dir_file, actual_dev) = open_dir_nofollow(dir, expected_dev).ok()?;
    let lock_name = b".wifi-psk.lock\0";
    let fd = unsafe {
        libc::openat(
            dir_file.as_raw_fd(),
            lock_name.as_ptr().cast::<libc::c_char>(),
            libc::O_CREAT | libc::O_RDWR | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            0o600 as libc::c_uint,
        )
    };
    if fd < 0 {
        return None;
    }
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    let stat_ok = unsafe { libc::fstat(fd, &mut st) } == 0
        && (st.st_mode & libc::S_IFMT) == libc::S_IFREG
        && (st.st_dev as u64) == actual_dev;
    if !stat_ok {
        unsafe {
            let _ = libc::close(fd);
        }
        return None;
    }
    loop {
        let rc = unsafe { libc::flock(fd, libc::LOCK_EX) };
        if rc == 0 {
            return Some(FileLockGuard { fd });
        }
        if std::io::Error::last_os_error().raw_os_error() == Some(libc::EINTR) {
            continue;
        }
        unsafe {
            let _ = libc::close(fd);
        }
        return None;
    }
}
