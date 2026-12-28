// SPDX-License-Identifier: GPL-3.0-or-later
//! Bounded ACC-OFF read-only quiesce sequence & resume-writable handling for [`PersistManager`].

use super::{
    CARPLAY_PAIRINGS_SPEC, LoadStatus, PersistConfig, PersistError, PersistManager,
    QUIESCE_SYNC_REMOUNT_HEADROOM, QuiesceReport, QuiesceState, QuiesceStorageStatus,
    SETTINGS_SPEC,
};
use crate::integrity::{save_double_buffered_on_dev, verify_dir_st_dev};
use crate::schema::{CarPlayPairingRegistry, UserSettings};
use crate::storage::{
    AccessMode, StorageError, StorageMode, StoragePlatform, discover_storage, find_mount_for_path,
    parse_proc_mounts,
};
use crate::vault::{VaultKind, VaultSyncOutcome, sync_vault_to_disk_on_dev};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

struct QuiesceFlushStats {
    flushed_settings: bool,
    flushed_pairings: bool,
    synced_vaults: Vec<VaultKind>,
    skipped_due_to_budget: bool,
}

impl PersistManager {
    /// Fast-path ACC-OFF quiesce for CLI/one-shot invocations (`greenlight-persist quiesce`):
    /// - Starts from caller-provided `started` timestamp (measured from process/command entry).
    /// - Uses `AccessMode::QuiesceFast` (ZERO auto-mount, ZERO `probe_writable`, ZERO JSON load,
    ///   ZERO directory creation).
    /// - Only quiesces an already-mounted RW removable partition (or existing explicit dir).
    /// - Reserves [`QUIESCE_SYNC_REMOUNT_HEADROOM`] before starting optional vault writes.
    pub fn quiesce_mounted_only(
        mut cfg: PersistConfig,
        mut platform: Box<dyn StoragePlatform>,
        started: Instant,
        budget: Duration,
    ) -> QuiesceReport {
        cfg.discovery.allow_auto_mount = false;
        cfg.discovery.access_mode = AccessMode::QuiesceFast;

        let mode = discover_storage(&cfg.discovery, platform.as_mut());
        let mut mgr = Self {
            platform,
            mode,
            quiesce_state: QuiesceState::Active,
            settings: UserSettings::default(),
            settings_gen: 0,
            settings_dirty: false,
            settings_load_status: LoadStatus::InMemoryDefaults,
            pairings: CarPlayPairingRegistry::default(),
            pairings_gen: 0,
            pairings_dirty: false,
            pairings_load_status: LoadStatus::InMemoryDefaults,
            vaults: cfg.vaults,
        };
        mgr.quiesce_with_start(started, budget)
    }

    /// Execute the bounded ACC-OFF read-only quiesce sequence for Mazda Gen-1's
    /// **0.41 s** switched-ACC USB/SD power-cut window (Issue #4).
    ///
    /// Order of operations:
    /// 1. Transition to `Quiescing` (blocks new disk writes).
    /// 2. While within `budget.saturating_sub(QUIESCE_SYNC_REMOUNT_HEADROOM)`: flush dirty
    ///    settings, dirty CarPlay pairings, and changed runtime vaults (BlueZ / CarPlay keys).
    /// 3. Verify `expected_st_dev` and call `sync_filesystem` (`syncfs`).
    /// 4. Call `remount_read_only(mount_point)` (`MS_REMOUNT | MS_RDONLY`) if mount-backed.
    /// 5. Transition to `ReadOnlyQuiesced` ONLY if all required sync/remount steps succeeded;
    ///    otherwise transition to `QuiescedPartial` so a subsequent retry re-attempts the failed step(s).
    pub fn quiesce_for_power_loss(&mut self, budget: Duration) -> QuiesceReport {
        self.quiesce_with_start(Instant::now(), budget)
    }

    fn quiesce_with_start(&mut self, started: Instant, budget: Duration) -> QuiesceReport {
        if self.quiesce_state == QuiesceState::ReadOnlyQuiesced {
            return self.already_quiesced_report(started);
        }

        let prev_partial = match self.quiesce_state {
            QuiesceState::QuiescedPartial {
                filesystem_synced,
                remounted_read_only,
            } => Some((filesystem_synced, remounted_read_only)),
            QuiesceState::Active | QuiesceState::Quiescing | QuiesceState::ReadOnlyQuiesced => None,
        };

        self.quiesce_state = QuiesceState::Quiescing;

        let Some(data_dir) = self.mode.data_dir().map(PathBuf::from) else {
            return self.finish_in_memory_quiesce(started);
        };

        if self.mode.is_read_only() {
            self.quiesce_state = QuiesceState::ReadOnlyQuiesced;
            return QuiesceReport::no_writes(
                started.elapsed(),
                QuiesceStorageStatus::Persistent {
                    filesystem_synced: false,
                    remounted_read_only: self.mode.mount_point().is_some(),
                },
                Vec::new(),
            );
        }

        let expected_dev = self.mode.expected_st_dev();
        let mount_point = self.mode.mount_point().map(PathBuf::from);
        let write_deadline = budget.saturating_sub(QUIESCE_SYNC_REMOUNT_HEADROOM);
        let mut warnings = Vec::new();

        // Only perform optional dirty/vault writes on the initial Active -> Quiescing transition;
        // on a QuiescedPartial retry, focus directly on completing syncfs + remount_ro.
        let flush = if prev_partial.is_none() {
            self.flush_dirty_within_budget(
                &data_dir,
                expected_dev,
                started,
                write_deadline,
                &mut warnings,
            )
        } else {
            QuiesceFlushStats {
                flushed_settings: false,
                flushed_pairings: false,
                synced_vaults: Vec::new(),
                skipped_due_to_budget: false,
            }
        };

        let filesystem_synced = self.sync_storage_if_needed(
            &data_dir,
            mount_point.as_deref(),
            expected_dev,
            prev_partial.is_some_and(|(synced, _)| synced),
            &mut warnings,
        );
        let remounted_read_only = self.remount_ro_if_needed(
            mount_point.as_deref(),
            prev_partial.is_some_and(|(_, ro)| ro),
            &mut warnings,
        );

        let fully_quiesced = filesystem_synced && (mount_point.is_none() || remounted_read_only);
        self.quiesce_state = if fully_quiesced {
            QuiesceState::ReadOnlyQuiesced
        } else {
            QuiesceState::QuiescedPartial {
                filesystem_synced,
                remounted_read_only,
            }
        };

        QuiesceReport {
            elapsed: started.elapsed(),
            storage: QuiesceStorageStatus::Persistent {
                filesystem_synced,
                remounted_read_only,
            },
            flushed_settings: flush.flushed_settings,
            flushed_pairings: flush.flushed_pairings,
            synced_vaults: flush.synced_vaults,
            skipped_due_to_budget: flush.skipped_due_to_budget,
            warnings,
        }
    }

    fn already_quiesced_report(&self, started: Instant) -> QuiesceReport {
        let storage = if self.mode.is_persistent() {
            QuiesceStorageStatus::Persistent {
                filesystem_synced: !self.mode.is_read_only(),
                remounted_read_only: self.mode.mount_point().is_some(),
            }
        } else {
            QuiesceStorageStatus::InMemory
        };
        QuiesceReport::no_writes(started.elapsed(), storage, Vec::new())
    }

    fn finish_in_memory_quiesce(&mut self, started: Instant) -> QuiesceReport {
        let mut warnings = Vec::new();
        // Surface candidate-mount disconnect/rejection diagnostics (e.g. ACC-fed USB/SD hub
        // collapsed and removed /sys/block/sd* before VIP 0x0044 arrived) without adding noise
        // to pure bench/simulator InMemory runs where no candidate mount was present.
        if let StorageMode::InMemory { ref reason } = self.mode
            && reason.starts_with("removable mount ")
        {
            warnings.push(reason.clone());
        }
        self.quiesce_state = QuiesceState::ReadOnlyQuiesced;
        QuiesceReport::no_writes(started.elapsed(), QuiesceStorageStatus::InMemory, warnings)
    }

    fn flush_dirty_within_budget(
        &mut self,
        data_dir: &Path,
        expected_dev: Option<u64>,
        started: Instant,
        write_deadline: Duration,
        warnings: &mut Vec<String>,
    ) -> QuiesceFlushStats {
        let mut stats = QuiesceFlushStats {
            flushed_settings: false,
            flushed_pairings: false,
            synced_vaults: Vec::new(),
            skipped_due_to_budget: false,
        };
        let data_dir_ready = expected_dev
            .map(|dev| verify_dir_st_dev(data_dir, dev).is_ok())
            .unwrap_or_else(|| data_dir.is_dir());
        if !data_dir_ready {
            return stats;
        }

        if self.settings_dirty {
            if started.elapsed() < write_deadline {
                let next_gen = self.settings_gen.saturating_add(1);
                match save_double_buffered_on_dev(
                    data_dir,
                    SETTINGS_SPEC,
                    next_gen,
                    &self.settings,
                    expected_dev,
                ) {
                    Ok(hdr) => {
                        self.settings_gen = hdr.generation;
                        self.settings_dirty = false;
                        stats.flushed_settings = true;
                    }
                    Err(e) => warnings.push(format!("settings flush failed: {e}")),
                }
            } else {
                stats.skipped_due_to_budget = true;
                warnings.push(
                    "skipped dirty settings flush: quiesce write headroom exhausted".to_string(),
                );
            }
        }

        if self.pairings_dirty {
            if started.elapsed() < write_deadline {
                let next_gen = self.pairings_gen.saturating_add(1);
                match save_double_buffered_on_dev(
                    data_dir,
                    CARPLAY_PAIRINGS_SPEC,
                    next_gen,
                    &self.pairings,
                    expected_dev,
                ) {
                    Ok(hdr) => {
                        self.pairings_gen = hdr.generation;
                        self.pairings_dirty = false;
                        stats.flushed_pairings = true;
                    }
                    Err(e) => warnings.push(format!("pairings flush failed: {e}")),
                }
            } else {
                stats.skipped_due_to_budget = true;
                warnings.push(
                    "skipped dirty pairings flush: quiesce write headroom exhausted".to_string(),
                );
            }
        }

        for binding in &self.vaults {
            if started.elapsed() >= write_deadline {
                stats.skipped_due_to_budget = true;
                warnings.push(format!(
                    "skipped vault `{}` sync: quiesce write headroom exhausted",
                    binding.kind
                ));
                continue;
            }
            match sync_vault_to_disk_on_dev(data_dir, binding, expected_dev) {
                Ok(VaultSyncOutcome::Synced { vault, .. }) => stats.synced_vaults.push(vault),
                Ok(VaultSyncOutcome::Unchanged { .. })
                | Ok(VaultSyncOutcome::RuntimeEmpty { .. })
                | Ok(VaultSyncOutcome::Cleared { .. }) => {}
                Err(e) => warnings.push(format!("vault `{}` sync failed: {e}", binding.kind)),
            }
        }

        stats
    }

    fn sync_storage_if_needed(
        &mut self,
        data_dir: &Path,
        mount_point: Option<&Path>,
        expected_dev: Option<u64>,
        already_synced: bool,
        warnings: &mut Vec<String>,
    ) -> bool {
        if already_synced {
            return true;
        }
        let sync_target = if data_dir.exists() {
            data_dir
        } else if let Some(mp) = mount_point {
            mp
        } else {
            data_dir
        };
        if let Some(dev) = expected_dev
            && let Err(e) = verify_dir_st_dev(sync_target, dev)
        {
            warnings.push(format!("refusing syncfs after mount boundary change: {e}"));
            return false;
        }
        match self.platform.sync_filesystem(sync_target) {
            Ok(()) => true,
            Err(e) => {
                warnings.push(format!("syncfs failed: {e}"));
                false
            }
        }
    }

    fn remount_ro_if_needed(
        &mut self,
        mount_point: Option<&Path>,
        already_ro: bool,
        warnings: &mut Vec<String>,
    ) -> bool {
        let Some(mp) = mount_point else {
            return false;
        };
        if already_ro {
            return true;
        }
        match self.platform.remount_read_only(mp) {
            Ok(()) => true,
            Err(e) => {
                warnings.push(format!("remount RO failed for {}: {e}", mp.display()));
                false
            }
        }
    }

    /// Re-enable writable persistence (e.g., if driver switches ACC back ON before VIP sleep).
    /// Also checks `/proc/mounts` so an externally-remounted RO mount can never be stranded `ro`.
    pub fn resume_writable(&mut self) -> Result<(), PersistError> {
        if self.mode.is_read_only() {
            return Err(PersistError::Storage(StorageError::MountFailed(
                "cannot resume writable: storage opened read-only".to_string(),
            )));
        }
        let mp_opt = self.mode.mount_point().map(PathBuf::from);
        let mount_currently_ro = mp_opt.as_ref().is_some_and(|mp| {
            self.platform
                .read_proc_mounts()
                .ok()
                .and_then(|raw| {
                    let mounts = parse_proc_mounts(&raw);
                    find_mount_for_path(&mounts, mp)
                        .filter(|e| e.mount_point == *mp)
                        .map(|e| e.read_only)
                })
                .unwrap_or(false)
        });
        if self.quiesce_state == QuiesceState::Active && !mount_currently_ro {
            return Ok(());
        }
        let was_remounted_ro = matches!(
            self.quiesce_state,
            QuiesceState::ReadOnlyQuiesced
                | QuiesceState::QuiescedPartial {
                    remounted_read_only: true,
                    ..
                }
        );
        if (was_remounted_ro || mount_currently_ro)
            && let Some(mp) = mp_opt
        {
            self.platform.remount_read_write(&mp)?;
        }
        self.quiesce_state = QuiesceState::Active;
        Ok(())
    }
}
