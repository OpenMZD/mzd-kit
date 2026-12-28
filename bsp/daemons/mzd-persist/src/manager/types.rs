// SPDX-License-Identifier: GPL-3.0-or-later
//! Types, constants, error definitions, and configuration structs for [`PersistManager`].

use crate::integrity::{DoubleBufferLoad, DoubleBufferSpec, IntegrityError};
use crate::schema::{CARPLAY_PAIRINGS_SCHEMA_V1, SETTINGS_SCHEMA_V1};
use crate::storage::{AccessMode, DiscoveryConfig, StorageError, StoragePolicy};
use crate::vault::{VaultBinding, VaultError, VaultKind};
use std::fmt;
use std::path::PathBuf;
use std::time::Duration;

/// Filename for double-buffered user settings (`settings.glp` + `settings.glp.bak`).
pub const SETTINGS_FILENAME: &str = "settings.glp";

/// Filename for double-buffered CarPlay/HomeKit pairings (`carplay_pairings.glp` + `.bak`).
pub const CARPLAY_PAIRINGS_FILENAME: &str = "carplay_pairings.glp";

/// Maximum file size accepted for `settings.glp` (256 KiB).
pub const MAX_SETTINGS_BYTES: u64 = 256 * 1024;

/// Maximum file size accepted for `carplay_pairings.glp` (512 KiB).
pub const MAX_PAIRINGS_BYTES: u64 = 512 * 1024;

/// Measured Mazda Gen-1 switched-ACC USB hub / SD card power-cut window (Issue #4).
pub const ACC_OFF_USB_POWER_CUT_WINDOW: Duration = Duration::from_millis(410);

/// Default quiesce flush budget leaving ~160 ms safety margin before rail collapse at 410 ms.
pub const DEFAULT_ACC_OFF_QUIESCE_BUDGET: Duration = Duration::from_millis(250);

/// Explicit headroom reserved at the tail of `budget` for `syncfs` + `MS_REMOUNT | MS_RDONLY`
/// so starting a late multi-fsync write never starves final filesystem quiesce.
pub const QUIESCE_SYNC_REMOUNT_HEADROOM: Duration = Duration::from_millis(60);

pub(crate) const SETTINGS_SPEC: DoubleBufferSpec<'static> = DoubleBufferSpec {
    filename: SETTINGS_FILENAME,
    schema: SETTINGS_SCHEMA_V1,
    mode: 0o644,
    max_bytes: MAX_SETTINGS_BYTES,
};

pub(crate) const CARPLAY_PAIRINGS_SPEC: DoubleBufferSpec<'static> = DoubleBufferSpec {
    filename: CARPLAY_PAIRINGS_FILENAME,
    schema: CARPLAY_PAIRINGS_SCHEMA_V1,
    mode: 0o600,
    max_bytes: MAX_PAIRINGS_BYTES,
};

/// How an initial state file was loaded on startup.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LoadStatus {
    /// Loaded cleanly from primary file.
    LoadedPrimary { generation: u64 },
    /// Primary was corrupt/missing/invalid; recovered automatically from `.bak`.
    RecoveredFromBackup {
        generation: u64,
        primary_error: String,
    },
    /// No file existed yet; initialized clean defaults.
    FreshDefaults,
    /// Primary and backup were both unreadable/corrupt; fell back cleanly to safe defaults.
    FallbackToDefaults { reason: String },
    /// Store opened in pure InMemory mode (no removable storage mounted).
    InMemoryDefaults,
}

/// Normalized result of opening a double-buffered state file (primary, `.bak`, or safe defaults).
pub(crate) struct LoadedDoubleBuffer<T> {
    pub(crate) value: T,
    pub(crate) generation: u64,
    pub(crate) status: LoadStatus,
}

impl<T: Default> LoadedDoubleBuffer<T> {
    pub(crate) fn in_memory_defaults() -> Self {
        Self {
            value: T::default(),
            generation: 0,
            status: LoadStatus::InMemoryDefaults,
        }
    }
}

pub(crate) fn unwrap_double_buffer_load<T: Default>(
    res: Result<DoubleBufferLoad<T>, IntegrityError>,
) -> LoadedDoubleBuffer<T> {
    match res {
        Ok(DoubleBufferLoad::Primary { header, value }) => LoadedDoubleBuffer {
            value,
            generation: header.generation,
            status: LoadStatus::LoadedPrimary {
                generation: header.generation,
            },
        },
        Ok(DoubleBufferLoad::RecoveredFromBackup {
            header,
            value,
            primary_error,
        }) => LoadedDoubleBuffer {
            value,
            generation: header.generation,
            status: LoadStatus::RecoveredFromBackup {
                generation: header.generation,
                primary_error,
            },
        },
        Ok(DoubleBufferLoad::NotFound) => LoadedDoubleBuffer {
            value: T::default(),
            generation: 0,
            status: LoadStatus::FreshDefaults,
        },
        Err(e) => LoadedDoubleBuffer {
            value: T::default(),
            generation: 0,
            status: LoadStatus::FallbackToDefaults {
                reason: e.to_string(),
            },
        },
    }
}

/// Write lifecycle status for ACC-OFF power-cut protection.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QuiesceState {
    /// Normal ACC-ON driving operation; writes to removable storage allowed.
    Active,
    /// ACC-OFF quiesce in progress; new writes deferred to RAM.
    Quiescing,
    /// Quiesce ran, but `syncfs` and/or `remount_read_only` failed (e.g. `EBUSY`);
    /// new writes remain blocked in RAM, and a retry of `quiesce_for_power_loss` will
    /// re-attempt whichever step(s) have not yet succeeded.
    QuiescedPartial {
        filesystem_synced: bool,
        remounted_read_only: bool,
    },
    /// Removable storage fully flushed and remounted RO (or InMemory/no mountpoint);
    /// reads/mutations continue in RAM safely.
    ReadOnlyQuiesced,
}

/// Result of saving settings or pairings.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WriteOutcome {
    /// Atomically committed + fsync'd to removable storage.
    Persisted { generation: u64 },
    /// Updated in memory only (no removable storage mounted — bench/sim fallback).
    InMemoryOnly,
    /// Updated in memory only because storage is quiesced read-only for ACC-OFF.
    DeferredQuiesced,
}

/// Final storage synchronization / read-only remount state reached during ACC-OFF quiesce.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QuiesceStorageStatus {
    /// No persistent removable storage was mounted (pure in-memory fallback).
    InMemory,
    /// Persistent storage completed (or partially completed) `syncfs` + read-only remount.
    Persistent {
        filesystem_synced: bool,
        remounted_read_only: bool,
    },
}

/// Summary produced by [`super::PersistManager::quiesce_for_power_loss`] or
/// [`super::PersistManager::quiesce_mounted_only`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QuiesceReport {
    pub elapsed: Duration,
    pub storage: QuiesceStorageStatus,
    pub flushed_settings: bool,
    pub flushed_pairings: bool,
    pub synced_vaults: Vec<VaultKind>,
    pub skipped_due_to_budget: bool,
    pub warnings: Vec<String>,
}

impl QuiesceReport {
    pub(super) fn no_writes(
        elapsed: Duration,
        storage: QuiesceStorageStatus,
        warnings: Vec<String>,
    ) -> Self {
        Self {
            elapsed,
            storage,
            flushed_settings: false,
            flushed_pairings: false,
            synced_vaults: Vec::new(),
            skipped_due_to_budget: false,
            warnings,
        }
    }

    /// True if total quiesce duration finished inside Mazda's 410 ms ACC-OFF power-cut window.
    pub fn within_power_cut_window(&self) -> bool {
        self.elapsed <= ACC_OFF_USB_POWER_CUT_WINDOW
    }

    pub fn storage_was_persistent(&self) -> bool {
        matches!(self.storage, QuiesceStorageStatus::Persistent { .. })
    }

    pub fn filesystem_synced(&self) -> bool {
        matches!(
            self.storage,
            QuiesceStorageStatus::Persistent {
                filesystem_synced: true,
                ..
            }
        )
    }

    pub fn remounted_read_only(&self) -> bool {
        matches!(
            self.storage,
            QuiesceStorageStatus::Persistent {
                remounted_read_only: true,
                ..
            }
        )
    }
}

/// Top-level persistence errors.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PersistError {
    Validation(String),
    Integrity(IntegrityError),
    Storage(StorageError),
    Vault(VaultError),
}

impl fmt::Display for PersistError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Validation(s) => write!(f, "validation error: {s}"),
            Self::Integrity(e) => write!(f, "{e}"),
            Self::Storage(e) => write!(f, "{e}"),
            Self::Vault(e) => write!(f, "{e}"),
        }
    }
}

impl std::error::Error for PersistError {}

impl From<IntegrityError> for PersistError {
    fn from(e: IntegrityError) -> Self {
        Self::Integrity(e)
    }
}

impl From<StorageError> for PersistError {
    fn from(e: StorageError) -> Self {
        Self::Storage(e)
    }
}

impl From<VaultError> for PersistError {
    fn from(e: VaultError) -> Self {
        Self::Vault(e)
    }
}

/// Configuration for opening a [`super::PersistManager`].
#[derive(Debug, Clone, Default)]
pub struct PersistConfig {
    pub discovery: DiscoveryConfig,
    pub vaults: Vec<VaultBinding>,
}

impl PersistConfig {
    /// Configure for an explicit directory (ideal for desktop, simulator, and tests).
    pub fn for_explicit_dir(dir: impl Into<PathBuf>) -> Self {
        Self {
            discovery: DiscoveryConfig {
                policy: StoragePolicy::ExplicitDirectory,
                access_mode: AccessMode::ReadWrite,
                explicit_dir: Some(dir.into()),
                allow_auto_mount: false,
                ..DiscoveryConfig::default()
            },
            vaults: Vec::new(),
        }
    }

    /// Configure for read-only inspection/restore of an explicit directory (zero disk writes).
    pub fn for_explicit_dir_read_only(dir: impl Into<PathBuf>) -> Self {
        Self {
            discovery: DiscoveryConfig {
                policy: StoragePolicy::ExplicitDirectory,
                access_mode: AccessMode::ReadOnly,
                explicit_dir: Some(dir.into()),
                allow_auto_mount: false,
                ..DiscoveryConfig::default()
            },
            vaults: Vec::new(),
        }
    }

    /// Configure for pure in-memory operation (zero disk I/O).
    pub fn in_memory() -> Self {
        Self {
            discovery: DiscoveryConfig {
                policy: StoragePolicy::RemovableOnly,
                access_mode: AccessMode::ReadWrite,
                explicit_dir: None,
                candidate_mounts: Vec::new(),
                allow_auto_mount: false,
            },
            vaults: Vec::new(),
        }
    }

    pub fn with_vault(mut self, binding: VaultBinding) -> Self {
        self.vaults.push(binding);
        self
    }
}
