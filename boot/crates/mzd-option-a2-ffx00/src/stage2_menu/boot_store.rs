// SPDX-License-Identifier: GPL-3.0-or-later
//! Stage 2 boot-control persistence: abstract [`BootControlStore`] trait and concrete
//! [`Mzb1BootControlStore`] bridging atomic `mmcblk0boot1` `MZB1 v2` sectors `1`/`5` with
//! `p4:/mzd-boot/os/meta.toml` and one-shot `next-action` files.

use super::{MAX_NEXT_ACTION_BYTES, NEXT_ACTION_REL_PATH, Stage2BootIntent, choice_to_default_os};
use crate::mzf1::{read_mzb1_guarded, update_mzb1_guarded, write_mzb1_guarded};
use mzd_boot_layout::mzb1::{Mzb1Arbitration, Mzb1ControlBlock, Mzb1NextAction};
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
    /// True iff live `/dev/ffx00` Sector 0 is currently a valid `FactoryStock` `TOOB`
    /// (e.g. Bone-Stock CMU OR an official Mazda `.up` update superseded Stage 1 over `p3`/`p4`).
    pub ffx00_is_factory_stock: bool,
}

impl Stage2BootSnapshot {
    /// True when this vehicle already has a Two-Stage installation (`os/meta.toml` present).
    pub const fn is_installed_two_stage(&self) -> bool {
        self.os_meta.is_some()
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
        read_mzb1_guarded(boot1, self.allow_regular_boot1).map_err(|e| e.to_string())
    }

    pub fn write_mzb1_block(
        &mut self,
        block: &Mzb1ControlBlock,
    ) -> Result<Mzb1Arbitration, String> {
        let boot1 = self
            .boot1_path
            .as_deref()
            .ok_or_else(|| "boot1 path not configured for MZB1 write".to_string())?;
        let out = write_mzb1_guarded(boot1, block, self.allow_regular_boot1)
            .map_err(|e| e.to_string())?;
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
        update_mzb1_guarded(boot1, self.allow_regular_boot1, |cur| {
            let mut next = cur.clone();
            next.next_action = action;
            next.last_stage1_rc = 0;
            Ok(next)
        })
        .map_err(|e| e.to_string())?;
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
        if os_meta.is_none() && mzb_v2.is_none() {
            return Ok(None);
        }
        let mzd_boot_sha256 = self
            .inspect_installed_stage1()
            .map(|info| info.sha256.to_string());
        let ffx00_is_factory_stock = match self.ffx00_path.as_deref() {
            Some(path) => match crate::probe_live_factory_stock_sector0(path) {
                Ok(opt) => opt.is_some(),
                Err(e) => {
                    eprintln!("STAGE2_FFX00_PROBE_WARN: {}: {e}", path.display());
                    false
                }
            },
            None => false,
        };
        if let Some(arb) = mzb_v2 {
            Ok(Some(Stage2BootSnapshot {
                os_meta,
                default_os: arb.block.default_os,
                trial_pending: arb.block.trial_pending,
                boot_attempts: arb.block.boot_attempts,
                max_attempts: arb.block.max_attempts.max(1),
                mzd_boot_sha256,
                ffx00_is_factory_stock,
            }))
        } else {
            Ok(Some(Stage2BootSnapshot {
                os_meta,
                default_os: DefaultOs::Custom,
                trial_pending: false,
                boot_attempts: 0,
                max_attempts: mzd_boot_layout::mzb1::MZB1_DEFAULT_MAX_ATTEMPTS,
                mzd_boot_sha256,
                ffx00_is_factory_stock,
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
        update_mzb1_guarded(boot1, self.allow_regular_boot1, |cur| {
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
            Some(
                Stage2BootIntent::ConfirmInstall
                | Stage2BootIntent::ConfirmRestore
                | Stage2BootIntent::ApplyStagedUpdate,
            ) => file_intent,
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

    fn prepare_stage1_boot_custom(&mut self) -> Result<bool, String> {
        let Some(ref boot1) = self.boot1_path else {
            return Ok(false);
        };
        if self.read_mzb1()?.is_none() {
            return Ok(false);
        }
        update_mzb1_guarded(boot1, self.allow_regular_boot1, |cur| {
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

/// Decision returned by [`resolve_boot_stock_transition`] for Stage 2's `Boot Mazda Connect`.
#[cfg(any(target_os = "linux", test))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum BootStockTransition {
    /// Clean cold reboot directly into native Stock Mazda Connect (live `/dev/ffx00` is already
    /// `FactoryStock` with zero `boot1` writes, Stage 1 `MZB1` was armed with `BootStock`, or
    /// Bone-Stock fallback when `/dev/ffx00` could not be probed and neither `p3` nor `p4` exists).
    RebootToStock,
    /// Stage 1 `MZB1` is absent; kexec verified `p3:/mzd-boot/factory/stock-{zimage,initrd}`.
    KexecP3Stock,
}

/// Resolve how Stage 2 should transition to Stock Mazda Connect without arming a self-rearming
/// `Mzb1NextAction::BootStock` lockout when `/dev/ffx00` already holds live `FactoryStock`
/// (Bone-Stock, post-`.up`, interrupted Install, or interrupted Restore after Step 1).
#[cfg(any(target_os = "linux", test))]
pub(crate) fn resolve_boot_stock_transition(
    ffx00_path: &Path,
    store: &mut dyn BootControlStore,
    zimg: &Path,
    initrd: &Path,
    has_p3_or_p4: bool,
) -> Result<BootStockTransition, String> {
    // 1. Inspect live `/dev/ffx00` Sector 0 strictly BEFORE touching `MZB1` on `boot1`:
    //    if `/dev/ffx00` already holds valid `FactoryStock`, IBC cold-boots native Stock directly
    //    with zero `boot1` writes. Arming `Mzb1NextAction::BootStock` here would never be cleared
    //    by Stage 1 and would permanently lock out subsequent USB Stage 2 launches.
    let ffx00_probe_err = match crate::probe_live_factory_stock_sector0(ffx00_path) {
        Ok(Some(_)) => return Ok(BootStockTransition::RebootToStock),
        Ok(None) => None,
        Err(e) => {
            mzd_boot_menu::diag_log::log_stderr(&format!(
                "STAGE2_BOOT_STOCK_FFX00_PROBE_WARN: {}: {e}",
                ffx00_path.display()
            ));
            Some(e)
        }
    };

    // 2. `/dev/ffx00` is non-FactoryStock (or probe errored): when Stage 1 `MZB1` is active,
    //    prefer clean 150 ms Stage 1 cold-boot into Stock via `Mzb1NextAction::BootStock`.
    if store.prepare_stage1_boot_stock()? {
        return Ok(BootStockTransition::RebootToStock);
    }

    // 3. Fallback when `MZB1` is absent: kexec verified `p3:/mzd-boot/factory/stock-{zimage,initrd}`.
    if zimg.is_file() && initrd.is_file() {
        return Ok(BootStockTransition::KexecP3Stock);
    }

    // 4. Bone-Stock fallback ONLY when `/dev/ffx00` could not be probed AND neither `p3` nor `p4`
    //    exists. When `/dev/ffx00` was proven non-FactoryStock (`ffx00_probe_err.is_none()`), fail
    //    closed rather than blindly rebooting into non-Stock `/dev/ffx00`.
    if let Some(probe_err) = ffx00_probe_err {
        if !has_p3_or_p4 {
            return Ok(BootStockTransition::RebootToStock);
        }
        return Err(format!(
            "Stage 2 factory Stock images missing ({}, {}); {} probe failed: {probe_err}",
            zimg.display(),
            initrd.display(),
            ffx00_path.display()
        ));
    }

    Err(format!(
        "Stage 2 factory Stock images missing ({}, {})",
        zimg.display(),
        initrd.display()
    ))
}

/// Validate live `/dev/ffx00` and installed OS boot files strictly BEFORE arming
/// `Mzb1NextAction::BootCustomOnce` on `boot1`.
///
/// On a post-`.up` CMU (or interrupted Restore after Step 1) where `/dev/ffx00` holds live
/// `FactoryStock`, arming `BootCustomOnce` would leave a stale `MZB1` action on `boot1` while IBC
/// boots straight back into Stock Mazda Connect; fail closed with zero `boot1` writes instead!
#[cfg(any(target_os = "linux", test))]
pub(crate) fn prepare_installed_os_boot_transition(
    ffx00_path: &Path,
    stage1_boot_dir: &Path,
    store: &mut dyn BootControlStore,
) -> Result<(), String> {
    let ffx00_probe_err = match crate::probe_live_factory_stock_sector0(ffx00_path) {
        Ok(Some(_)) => {
            return Err(
                "Mazda Connect replaced the mzd-boot Stage 1 bootloader in /dev/ffx00 — choose Install or Upgrade from USB to reinstall mzd-boot"
                    .to_string(),
            );
        }
        Ok(None) => None,
        Err(e) => {
            mzd_boot_menu::diag_log::log_stderr(&format!(
                "STAGE2_BOOT_OS_FFX00_PROBE_WARN: {}: {e}",
                ffx00_path.display()
            ));
            Some(e)
        }
    };

    let has_stage1_os_boot =
        stage1_boot_dir.join("zImage").is_file() && stage1_boot_dir.join("board.dtb").is_file();
    if store.has_valid_mzb1() && has_stage1_os_boot && store.prepare_stage1_boot_custom()? {
        return Ok(());
    }

    if let Some(probe_err) = ffx00_probe_err {
        return Err(format!(
            "installed OS boot files missing or bootloader state invalid under {}; {} probe failed: {probe_err}",
            stage1_boot_dir.display(),
            ffx00_path.display()
        ));
    }
    Err(format!(
        "installed OS boot files missing or bootloader state invalid under {}",
        stage1_boot_dir.display()
    ))
}
