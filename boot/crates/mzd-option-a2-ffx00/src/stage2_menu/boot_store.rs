// SPDX-License-Identifier: GPL-3.0-or-later
//! Stage 2 boot-control persistence: abstract [`BootControlStore`] trait and concrete
//! [`Mzb1BootControlStore`] bridging atomic `mmcblk0boot1` `MZB1 v2` sectors `1`/`5` with
//! `p4:/mzd-boot/os/meta.toml` and one-shot `next-action` files.

use super::{MAX_NEXT_ACTION_BYTES, NEXT_ACTION_REL_PATH, Stage2BootIntent, choice_to_default_os};
use mzd_boot_layout::mzb1::{Mzb1Arbitration, Mzb1ControlBlock, Mzb1NextAction};
use mzd_boot_layout::mzb1_io::{
    read_legacy_v1_mzb1_from_boot1, read_mzb1_from_boot1, update_mzb1_atomic_on_boot1,
    write_mzb1_atomic_to_boot1,
};
use mzd_boot_layout::os_meta::{DefaultOs, OS_META_REL_PATH, OsMeta, load_os_meta};
use mzd_boot_menu::state::DefaultOsChoice;
use std::fs;
use std::path::{Path, PathBuf};

/// Snapshot of single-slot OS metadata (`p4:/mzd-boot/os/meta.toml`) paired with live Stage 1
/// boot-control policy from `MZB1 v2` (`/dev/mmcblk0boot1` sectors `1` & `5`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Stage2BootSnapshot {
    pub os_meta: Option<OsMeta>,
    pub default_os: DefaultOs,
    pub trial_pending: bool,
    pub boot_attempts: u8,
    pub max_attempts: u8,
    pub mzd_boot_sha256: Option<String>,
    /// True when `/dev/mmcblk0boot1` holds a valid retired legacy `MZB1 v1` block (`schema_ver=1`)
    /// awaiting a seamless single-slot `v1 -> v2` in-place upgrade in Stage 2.
    pub has_legacy_v1_mzb1: bool,
}

impl Stage2BootSnapshot {
    /// True when this vehicle already has a Two-Stage installation (either current single-slot
    /// `os/meta.toml` or a legacy `MZB1 v1` installation ready for in-place `v1 -> v2` upgrade).
    pub const fn is_installed_two_stage(&self) -> bool {
        self.os_meta.is_some() || self.has_legacy_v1_mzb1
    }

    /// True when a 3-strike trial exhausted `max_attempts` and should open Recovery.
    pub const fn is_boot_loop_exhausted(&self) -> bool {
        self.os_meta.is_some()
            && self.trial_pending
            && self.max_attempts > 0
            && self.boot_attempts >= self.max_attempts
    }
}

/// Abstract boot-control persistence store for Stage 2 `mzd-boot`.
///
/// Implemented by [`Mzb1BootControlStore`] (`mmcblk0boot1` atomic alternating `MZB1 v2` sectors
/// `1`/`5` paired with immutable `p4:/mzd-boot/os/meta.toml` metadata).
pub trait BootControlStore {
    /// Load the current [`Stage2BootSnapshot`] (`Ok(None)` on a Bone-Stock car with neither
    /// `os/meta.toml` nor `MZB1` on `boot1`).
    fn load(&self) -> Result<Option<Stage2BootSnapshot>, String>;

    /// Persist a `★` Favorites power-on default toggle (`Custom` vs `Stock`) atomically.
    /// Must fail loudly (`Err`) if persistence cannot be durably committed so the UI reverts the
    /// star and shows `"Could not save default."`.
    fn save_default_os(&mut self, choice: DefaultOsChoice) -> Result<(), String>;

    /// Atomically read & remove any one-shot `next-action` boot intent before acting on it.
    fn consume_next_action(&mut self) -> Option<Stage2BootIntent>;

    /// Optional live installed Stage 1 `MZD1` version string (e.g. `"2.0.0"`) read from `/dev/ffx00`.
    fn installed_mzd_boot_version(&self) -> Option<String> {
        None
    }

    /// Return `true` when a valid Stage 1 `MZB1 v2` control block is present in `mmcblk0boot1`.
    fn has_valid_mzb1(&self) -> bool {
        false
    }

    /// Return `true` when either valid `MZB1 v2` OR a valid legacy `MZB1 v1` block (upgradeable
    /// in-place to `v2`) is present in `mmcblk0boot1`.
    fn has_valid_or_legacy_v1_mzb1(&self) -> bool {
        self.has_valid_mzb1()
    }

    /// Arm Stage 1 `MZB1 v2` to cold-boot the installed single-slot OS once (clearing
    /// `boot_attempts = 0` while preserving `trial_pending` so Recovery `Retry <OS>` keeps full
    /// 3-strike protection). Returns `Ok(true)` if `MZB1 v2` was updated, `Ok(false)` when absent.
    fn prepare_stage1_boot_custom(&mut self) -> Result<bool, String> {
        Ok(false)
    }

    /// Arm Stage 1 `MZB1 v2` to cold-boot factory Stock Mazda Connect once (`Mzb1NextAction::BootStock`).
    /// Returns `Ok(true)` if `MZB1 v2` was updated, `Ok(false)` when absent.
    fn prepare_stage1_boot_stock(&mut self) -> Result<bool, String> {
        Ok(false)
    }
}

/// Atomic `#38` Stage 1 `MZB1 v2` (`mmcblk0boot1` sectors `1` & `5`) + immutable
/// `p4:/mzd-boot/os/meta.toml` implementation of [`BootControlStore`].
#[derive(Debug, Clone)]
pub struct Mzb1BootControlStore {
    data_root: PathBuf,
    boot1_path: Option<PathBuf>,
    ffx00_path: Option<PathBuf>,
    allow_regular_boot1: bool,
    sync_on_write: bool,
}

impl Mzb1BootControlStore {
    pub fn new(
        data_root: impl Into<PathBuf>,
        boot1_path: Option<PathBuf>,
        ffx00_path: Option<PathBuf>,
        allow_regular_boot1: bool,
        sync_on_write: bool,
    ) -> Self {
        Self {
            data_root: data_root.into(),
            boot1_path,
            ffx00_path,
            allow_regular_boot1,
            sync_on_write,
        }
    }

    pub fn data_root(&self) -> &Path {
        &self.data_root
    }

    pub fn os_meta_path(&self) -> PathBuf {
        self.data_root.join(OS_META_REL_PATH)
    }

    pub fn next_action_path(&self) -> PathBuf {
        self.data_root.join(NEXT_ACTION_REL_PATH)
    }

    pub fn boot1_path(&self) -> Option<&Path> {
        self.boot1_path.as_deref()
    }

    fn load_os_meta_opt(&self) -> Result<Option<OsMeta>, String> {
        let p = self.os_meta_path();
        match fs::symlink_metadata(&p) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(format!("lstat {}: {e}", p.display())),
            Ok(meta) => {
                if meta.file_type().is_symlink() || !meta.file_type().is_file() {
                    return Err(format!("refusing non-regular os meta file {}", p.display()));
                }
                load_os_meta(&p)
                    .map(Some)
                    .map_err(|e| format!("load {}: {e}", p.display()))
            }
        }
    }

    fn consume_next_action_file(&self) -> Option<Stage2BootIntent> {
        let p = self.next_action_path();
        let meta = fs::symlink_metadata(&p).ok()?;
        let parsed = if !meta.file_type().is_symlink()
            && meta.file_type().is_file()
            && meta.len() <= MAX_NEXT_ACTION_BYTES
        {
            fs::read_to_string(&p)
                .ok()
                .and_then(|raw| Stage2BootIntent::parse(&raw))
        } else {
            None
        };
        // Unlink unconditionally BEFORE acting so a power cut can never boot-loop!
        if let Err(e) = fs::remove_file(&p)
            && e.kind() != std::io::ErrorKind::NotFound
        {
            eprintln!(
                "STAGE2_NEXT_ACTION_UNLINK_WARN: failed to remove {}: {e}",
                p.display()
            );
        }
        if self.sync_on_write {
            mzd_boot_menu::hw_linux::sync_filesystems();
        }
        parsed
    }

    pub fn read_mzb1(&self) -> Result<Option<Mzb1Arbitration>, String> {
        let Some(ref boot1) = self.boot1_path else {
            return Ok(None);
        };
        if !boot1.exists() {
            return Ok(None);
        }
        read_mzb1_from_boot1(boot1, self.allow_regular_boot1).map_err(|e| e.to_string())
    }

    pub fn read_legacy_v1_mzb1(&self) -> Result<Option<Mzb1ControlBlock>, String> {
        let Some(ref boot1) = self.boot1_path else {
            return Ok(None);
        };
        if !boot1.exists() {
            return Ok(None);
        }
        read_legacy_v1_mzb1_from_boot1(boot1, self.allow_regular_boot1)
    }

    pub fn write_mzb1_block(
        &mut self,
        block: &Mzb1ControlBlock,
    ) -> Result<Mzb1Arbitration, String> {
        let boot1 = self
            .boot1_path
            .as_deref()
            .ok_or_else(|| "boot1 path not configured for MZB1 write".to_string())?;
        let out = write_mzb1_atomic_to_boot1(boot1, block, self.allow_regular_boot1)?;
        if self.sync_on_write {
            mzd_boot_menu::hw_linux::sync_filesystems();
        }
        Ok(out)
    }

    pub fn set_mzb1_next_action(&mut self, action: Mzb1NextAction) -> Result<bool, String> {
        let Some(ref boot1) = self.boot1_path else {
            return Ok(false);
        };
        if self.read_mzb1()?.is_none() {
            return Ok(false);
        }
        update_mzb1_atomic_on_boot1(boot1, self.allow_regular_boot1, |cur| {
            let mut next = cur.clone();
            next.next_action = action;
            next.last_stage1_rc = 0;
            Ok(next)
        })?;
        if self.sync_on_write {
            mzd_boot_menu::hw_linux::sync_filesystems();
        }
        Ok(true)
    }

    pub fn inspect_installed_stage1(&self) -> Option<crate::InstalledStage1Info> {
        let ffx00 = self.ffx00_path.as_deref()?;
        crate::inspect_installed_stage1_mzd1(ffx00).ok().flatten()
    }
}

impl BootControlStore for Mzb1BootControlStore {
    fn load(&self) -> Result<Option<Stage2BootSnapshot>, String> {
        let os_meta = self.load_os_meta_opt()?;
        let mzb_v2 = match self.read_mzb1() {
            Ok(opt) => opt,
            Err(e) => {
                eprintln!("STAGE2_MZB1_READ_WARN: {e}");
                None
            }
        };
        let legacy_v1 = if mzb_v2.is_none() {
            match self.read_legacy_v1_mzb1() {
                Ok(opt) => opt,
                Err(e) => {
                    eprintln!("STAGE2_MZB1_V1_READ_WARN: {e}");
                    None
                }
            }
        } else {
            None
        };
        if os_meta.is_none() && mzb_v2.is_none() && legacy_v1.is_none() {
            return Ok(None);
        }
        let mzd_boot_sha256 = self
            .inspect_installed_stage1()
            .map(|info| info.sha256.to_string());
        if let Some(arb) = mzb_v2 {
            Ok(Some(Stage2BootSnapshot {
                os_meta,
                default_os: arb.block.default_os,
                trial_pending: arb.block.trial_pending,
                boot_attempts: arb.block.boot_attempts,
                max_attempts: arb.block.max_attempts.max(1),
                mzd_boot_sha256,
                has_legacy_v1_mzb1: false,
            }))
        } else if let Some(v1_blk) = legacy_v1 {
            Ok(Some(Stage2BootSnapshot {
                os_meta,
                default_os: v1_blk.default_os,
                trial_pending: false,
                boot_attempts: 0,
                max_attempts: v1_blk.max_attempts.max(1),
                mzd_boot_sha256,
                has_legacy_v1_mzb1: true,
            }))
        } else {
            Ok(Some(Stage2BootSnapshot {
                os_meta,
                default_os: DefaultOs::Custom,
                trial_pending: false,
                boot_attempts: 0,
                max_attempts: mzd_boot_layout::mzb1::MZB1_DEFAULT_MAX_ATTEMPTS,
                mzd_boot_sha256,
                has_legacy_v1_mzb1: false,
            }))
        }
    }

    fn save_default_os(&mut self, choice: DefaultOsChoice) -> Result<(), String> {
        if self.read_mzb1()?.is_none() {
            return Err("no valid MZB1 v2 control block to persist default_os".to_string());
        }
        let boot1 = self
            .boot1_path
            .as_deref()
            .ok_or_else(|| "boot1 path missing for MZB1 default_os update".to_string())?;
        update_mzb1_atomic_on_boot1(boot1, self.allow_regular_boot1, |cur| {
            let mut next = cur.clone();
            next.default_os = choice_to_default_os(choice);
            Ok(next)
        })
        .map_err(|e| format!("persist MZB1 default_os: {e}"))?;
        if self.sync_on_write {
            mzd_boot_menu::hw_linux::sync_filesystems();
        }
        Ok(())
    }

    fn consume_next_action(&mut self) -> Option<Stage2BootIntent> {
        let file_intent = self.consume_next_action_file();
        let mut mzb_intent = None;
        if let Ok(Some(arb)) = self.read_mzb1() {
            match arb.block.next_action {
                Mzb1NextAction::BootStock => {
                    mzb_intent = Some(Stage2BootIntent::BootStock);
                    if let Err(e) = self.set_mzb1_next_action(Mzb1NextAction::None) {
                        eprintln!("STAGE2_MZB1_CLEAR_ACTION_WARN: {e}");
                    }
                }
                Mzb1NextAction::BootMenu => {
                    mzb_intent = Some(Stage2BootIntent::Menu);
                    if let Err(e) = self.set_mzb1_next_action(Mzb1NextAction::None) {
                        eprintln!("STAGE2_MZB1_CLEAR_ACTION_WARN: {e}");
                    }
                }
                Mzb1NextAction::None
                | Mzb1NextAction::BootCustomOnce
                | Mzb1NextAction::InstallComplete => {}
            }
        }
        match file_intent {
            Some(Stage2BootIntent::ConfirmInstall | Stage2BootIntent::ConfirmRestore) => {
                file_intent
            }
            _ => mzb_intent.or(file_intent),
        }
    }

    fn installed_mzd_boot_version(&self) -> Option<String> {
        self.inspect_installed_stage1()
            .map(|info| info.header.semver_string())
    }

    fn has_valid_mzb1(&self) -> bool {
        matches!(self.read_mzb1(), Ok(Some(_)))
    }

    fn has_valid_or_legacy_v1_mzb1(&self) -> bool {
        matches!(self.read_mzb1(), Ok(Some(_))) || matches!(self.read_legacy_v1_mzb1(), Ok(Some(_)))
    }

    fn prepare_stage1_boot_custom(&mut self) -> Result<bool, String> {
        let Some(ref boot1) = self.boot1_path else {
            return Ok(false);
        };
        if self.read_mzb1()?.is_none() {
            return Ok(false);
        }
        update_mzb1_atomic_on_boot1(boot1, self.allow_regular_boot1, |cur| {
            let mut next = cur.clone();
            // Preserve `trial_pending` so retrying an unsettled OS from Recovery keeps full
            // 3-strike rollback protection, while resetting `boot_attempts = 0` for a fresh retry!
            next.boot_attempts = 0;
            next.next_action = Mzb1NextAction::BootCustomOnce;
            next.last_stage1_rc = 0;
            Ok(next)
        })
        .map_err(|e| format!("arm MZB1 BootCustomOnce: {e}"))?;
        if self.sync_on_write {
            mzd_boot_menu::hw_linux::sync_filesystems();
        }
        Ok(true)
    }

    fn prepare_stage1_boot_stock(&mut self) -> Result<bool, String> {
        self.set_mzb1_next_action(Mzb1NextAction::BootStock)
    }
}
