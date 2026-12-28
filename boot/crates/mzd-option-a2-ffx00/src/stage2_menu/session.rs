// SPDX-License-Identifier: GPL-3.0-or-later
//! Interactive Stage 2 `mzd-boot` state-machine runner and hardware abstraction trait.

use super::{
    BootControlStore, Stage2ActionOutcome, Stage2BootIntent, Stage2ExitReason, Stage2InitialScreen,
    Stage2MenuRunResult, Stage2SessionConfig, check_stage2_battery_mv, default_os_to_choice,
};
use crate::fb_progress::FbProgressKind;
use crate::path_a::PathAProgressPhase;
use mzd_boot_layout::classifier::CmuStorageState;
use mzd_boot_layout::os_meta::OsMeta;
use mzd_boot_layout::recovery::{
    RECOVERY_DIR_NAME, RECOVERY_JOURNAL_FILE, RecoveryOperation, load_recovery_journal,
};
use mzd_boot_menu::state::{
    CompleteKind, DEFAULT_COMPLETE_AUTO_RESTART_S, DefaultOsChoice, ErrorScreenKind, InitialScreen,
    MenuAction, MenuState, Screen, UsbBundleInfo,
};
use std::path::{Path, PathBuf};

/// Hardware / execution backend for [`run_stage2_session`], enabling 100% deterministic
/// cross-platform tests of every Stage 2 screen transition and live Stock `3.0.35` `/dev/fb0`
/// execution with zero duplicated state-machine logic.
pub trait Stage2HardwareOps {
    /// Strictly read-only upfront classification of Mazda CMU internal storage (`Guard #3`).
    fn classify_storage(&mut self) -> CmuStorageState;

    fn run_menu_step(
        &mut self,
        state: &mut MenuState,
        initial_screen: InitialScreen,
        skip_initial_screen_override: bool,
        watch_removed_dev: Option<&Path>,
        store: &mut dyn BootControlStore,
    ) -> Result<Stage2MenuRunResult, String>;

    fn execute_first_time_install(
        &mut self,
        bundle: &UsbBundleInfo,
        usb_dev: Option<&Path>,
        scratch_dev: Option<&Path>,
        recovered_stock_toob: Option<&Path>,
    ) -> Stage2ActionOutcome;

    fn execute_os_update(
        &mut self,
        bundle: &UsbBundleInfo,
        usb_dev: Option<&Path>,
        store: &mut dyn BootControlStore,
    ) -> Stage2ActionOutcome;

    fn execute_restore_factory(
        &mut self,
        os_name: &str,
        scratch_dev: Option<&Path>,
    ) -> Stage2ActionOutcome;

    fn boot_installed_os(
        &mut self,
        meta: &OsMeta,
        store: &mut dyn BootControlStore,
    ) -> Result<(), String>;

    fn boot_stock_mazda_connect(&mut self, store: &mut dyn BootControlStore) -> Result<(), String>;

    fn try_usb_bundle(
        &mut self,
        bundle: &UsbBundleInfo,
        usb_dev: Option<&Path>,
    ) -> Result<(), String>;

    fn is_media_removed(&self, dev: &Path) -> bool;

    fn reboot_system(&mut self) -> Result<(), String>;
}

/// Construct the initial [`MenuState`] from persisted [`BootControlStore`] metadata and session
/// configuration (entering Recovery automatically when `trial_pending && boot_attempts >= max_attempts`).
pub fn build_initial_menu_state(
    store: &dyn BootControlStore,
    cfg: &Stage2SessionConfig,
) -> MenuState {
    let loaded = match store.load() {
        Ok(opt) => opt,
        Err(e) => {
            eprintln!("STAGE2_OS_META_LOAD_WARN: {e}");
            None
        }
    };

    let (installed_meta, is_installed_two_stage, default_os, mzd_boot_sha, failed_boot_loop) =
        match loaded {
            Some(ref snap) => (
                snap.os_meta.clone(),
                snap.is_installed_two_stage(),
                default_os_to_choice(snap.default_os),
                snap.mzd_boot_sha256.clone(),
                snap.is_boot_loop_exhausted(),
            ),
            None => (None, false, DefaultOsChoice::Custom, None, false),
        };

    let installed_name_opt = installed_meta.as_ref().map(|m| m.name.as_str());
    let installed_id = installed_meta.as_ref().and_then(|m| m.id.clone());
    let installed_version = installed_meta.as_ref().and_then(|m| m.version.clone());
    let installed_rootfs_sha256 = installed_meta
        .as_ref()
        .and_then(|m| m.rootfs_tar_sha256.clone());
    let is_first_time = !is_installed_two_stage;
    let effective_version = store
        .installed_mzd_boot_version()
        .map(|v| format!("v{v}"))
        .unwrap_or_else(|| cfg.version.clone());

    let mut state = if cfg.initial_screen == Stage2InitialScreen::Recovery || failed_boot_loop {
        MenuState::new_recovery(
            &effective_version,
            installed_name_opt,
            cfg.recovery_countdown_s,
            cfg.allow_install,
            cfg.allow_uninstall && !is_first_time,
        )
    } else {
        MenuState::new_main(
            &effective_version,
            installed_name_opt,
            None,
            cfg.allow_install,
            cfg.allow_uninstall && !is_first_time,
        )
    };

    state.installed_id = installed_id;
    state.installed_version = installed_version;
    state.installed_rootfs_sha256 = installed_rootfs_sha256;
    state.installed_mzd_boot_sha256 = mzd_boot_sha;
    state.is_first_time_install = is_first_time;
    state.default_os = default_os;
    state.require_scratch_for_uninstall = true;
    state.cancel_exits_to_stock = cfg.cancel_exits_to_stock || is_first_time;
    state
}

/// Resolve the Stage-2 OS update progress presentation (`FbProgressKind::Upgrading` + optional
/// `(old8, new8)` short-SHA transition for same-OS upgrades vs `FbProgressKind::Installing` for
/// different-OS swaps or unknown legacy metadata).
pub fn resolve_os_update_progress(
    installed: Option<&OsMeta>,
    bundle: &UsbBundleInfo,
) -> (FbProgressKind, Option<(String, String)>) {
    let Some(meta) = installed else {
        return (FbProgressKind::Installing, None);
    };
    let mut probe = MenuState::new_main("", Some(&meta.name), Some(bundle.clone()), true, true);
    probe.installed_id = meta.id.clone();
    probe.installed_version = meta.version.clone();
    probe.installed_rootfs_sha256 = meta.rootfs_tar_sha256.clone();
    if probe.is_same_os_upgrade() {
        (FbProgressKind::Upgrading, probe.upgrade_sha_transition())
    } else {
        (FbProgressKind::Installing, None)
    }
}

/// Map a [`PathAProgressPhase`] to the driver-facing step label for an OS update/install progress
/// screen (`"Upgrading"` on same-OS upgrades, `"Installing"` on fresh installs / OS swaps).
pub const fn update_phase_label(kind: FbProgressKind, phase: PathAProgressPhase) -> &'static str {
    match (kind, phase) {
        (FbProgressKind::Upgrading, PathAProgressPhase::InstallingOs) => "Upgrading",
        (_, p) => p.label(),
    }
}

pub(super) fn refresh_menu_state_from_store(state: &mut MenuState, store: &dyn BootControlStore) {
    if let Ok(Some(snap)) = store.load()
        && let Some(meta) = snap.os_meta
    {
        state.installed_id = meta.id;
        state.installed_name = mzd_boot_menu::state::sanitize_os_label(
            Some(&meta.name),
            mzd_boot_menu::state::DEFAULT_INSTALLED_NAME,
        );
        state.installed_version = meta.version;
        state.installed_rootfs_sha256 = meta.rootfs_tar_sha256;
        state.installed_mzd_boot_sha256 = snap.mzd_boot_sha256;
        state.default_os = default_os_to_choice(snap.default_os);
        state.is_first_time_install = false;
        state.allow_uninstall = true;
    }
}

fn usb_bundle_has_install_resume_journal(bundle_dir: &Path) -> bool {
    let jpath = bundle_dir
        .join(RECOVERY_DIR_NAME)
        .join(RECOVERY_JOURNAL_FILE);
    std::fs::symlink_metadata(&jpath)
        .map(|m| m.file_type().is_file())
        .unwrap_or(false)
        && load_recovery_journal(&jpath).is_ok_and(|j| j.operation == RecoveryOperation::Install)
}

fn run_storage_refusal_screen<S: BootControlStore, H: Stage2HardwareOps>(
    version: &str,
    code: &'static str,
    store: &mut S,
    hw: &mut H,
) -> Result<Stage2ExitReason, String> {
    let mut refusal_state =
        MenuState::new_error(version, ErrorScreenKind::UnsupportedStorage { code }, false);
    let res = hw.run_menu_step(&mut refusal_state, InitialScreen::Menu, true, None, store)?;
    match res.action {
        MenuAction::Preempted => Ok(Stage2ExitReason::Preempted),
        MenuAction::Dismiss => Ok(Stage2ExitReason::Dismissed),
        _ => {
            hw.reboot_system()?;
            Ok(Stage2ExitReason::UnsupportedStorageRefused { code })
        }
    }
}

/// Guard #3: Strictly read-only upfront CMU storage classification BEFORE consuming any
/// boot-control intent or allowing Install / Restore / Update actions. Any unrecognized,
/// incompatible, or unsafe storage layout renders a calm refusal screen with zero writes!
fn check_upfront_storage_guard<S: BootControlStore, H: Stage2HardwareOps>(
    cfg: &Stage2SessionConfig,
    store: &mut S,
    hw: &mut H,
) -> Result<Option<Stage2ExitReason>, String> {
    match hw.classify_storage() {
        CmuStorageState::UnsupportedStorage(reason) => {
            let code = reason.code();
            mzd_boot_menu::diag_log::log_stderr(&format!(
                "STAGE2_STORAGE_REFUSED: code={code} reason={reason}"
            ));
            run_storage_refusal_screen(&cfg.version, code, store, hw).map(Some)
        }
        CmuStorageState::LegacyThreePartInstalled => {
            let code = "CMU-LEG-01";
            mzd_boot_menu::diag_log::log_stderr(&format!(
                "STAGE2_STORAGE_REFUSED: code={code} reason=legacy 3-partition Split-TOOB layout is retired; restore factory Mazda Connect with a legacy recovery build before reinstalling Two-Stage"
            ));
            run_storage_refusal_screen(&cfg.version, code, store, hw).map(Some)
        }
        CmuStorageState::IncompleteRecovery { ref detail } => {
            mzd_boot_menu::diag_log::log_stdout(&format!(
                "STAGE2_STORAGE_CLASS: IncompleteRecovery detail={detail}"
            ));
            Ok(None)
        }
        other => {
            mzd_boot_menu::diag_log::log_stdout(&format!(
                "STAGE2_STORAGE_CLASS: {}",
                other.as_str()
            ));
            Ok(None)
        }
    }
}

fn handle_boot_installed<S: BootControlStore, H: Stage2HardwareOps>(
    state: &mut MenuState,
    watch_removed_dev: &mut Option<PathBuf>,
    store: &mut S,
    hw: &mut H,
) -> Option<Stage2ExitReason> {
    let target = match store.load() {
        Ok(Some(snap)) => match snap.os_meta {
            Some(meta) => Ok(meta),
            None if snap.has_legacy_v1_mzb1 => Err(
                "legacy MZB1 v1 install detected; plug in an OS USB drive to upgrade to single-slot MZB1 v2"
                    .to_string(),
            ),
            None => Err("no installed OS found in /mzd-boot/os/meta.toml".to_string()),
        },
        Ok(None) => Err("no installed OS found in /mzd-boot/os/meta.toml".to_string()),
        Err(e) => Err(e),
    };
    match target.and_then(|meta| hw.boot_installed_os(&meta, store)) {
        Ok(()) => Some(Stage2ExitReason::BootedInstalled),
        Err(e) => {
            mzd_boot_menu::diag_log::log_stderr(&format!("STAGE2_BOOT_INSTALLED_FAIL: {e}"));
            *watch_removed_dev = None;
            state.screen = Screen::Error {
                kind: ErrorScreenKind::InstallFailedPreWrite,
                can_return_to_menu: true,
            };
            None
        }
    }
}

fn handle_install_usb<S: BootControlStore, H: Stage2HardwareOps>(
    bundle: &UsbBundleInfo,
    res: &Stage2MenuRunResult,
    state: &mut MenuState,
    watch_removed_dev: &mut Option<PathBuf>,
    store: &mut S,
    hw: &mut H,
) {
    if let Err(mv) = check_stage2_battery_mv(res.last_battery_mv) {
        mzd_boot_menu::diag_log::log_stderr(&format!(
            "STAGE2_LOW_BATTERY_REFUSED: action=install battery_mv={mv} min_mv={}",
            mzd_boot_layout::MIN_SAFE_BATTERY_MV
        ));
        *watch_removed_dev = None;
        state.screen = Screen::Error {
            kind: ErrorScreenKind::LowBatteryPreWrite,
            can_return_to_menu: !state.is_first_time_install,
        };
        return;
    }
    let is_first_time =
        state.is_first_time_install || usb_bundle_has_install_resume_journal(&bundle.bundle_dir);
    mzd_boot_menu::diag_log::log_stdout(&format!(
        "STAGE2_INSTALL_START: mode={} os={} ver={}",
        if is_first_time {
            "first_time"
        } else {
            "update"
        },
        bundle.name,
        bundle.version.as_deref().unwrap_or("")
    ));
    let is_same_os_upgrade = !is_first_time && state.is_same_os_upgrade();
    let outcome = if is_first_time {
        hw.execute_first_time_install(
            bundle,
            res.usb_dev.as_deref(),
            res.scratch_dev.as_deref(),
            res.recovered_stock_toob.as_deref(),
        )
    } else {
        hw.execute_os_update(bundle, res.usb_dev.as_deref(), store)
    };
    match outcome {
        Stage2ActionOutcome::Succeeded { watched_dev: _ } => {
            mzd_boot_menu::diag_log::log_stdout(&format!(
                "STAGE2_INSTALL_OK: mode={}",
                if is_first_time {
                    "first_time"
                } else {
                    "update"
                }
            ));
            refresh_menu_state_from_store(state, store);
            // Both First-Time Install and OS Update commit `MZB1_ACTION_INSTALL_COMPLETE`
            // which boots directly into the installed custom OS (NOT Stock Mazda Connect),
            // and `mzdd` suppresses identical-bundle USB prompts — so we auto-restart in
            // 3 s (with immediate OK override) without forcing USB unplug!
            *watch_removed_dev = None;
            state.screen = Screen::ActionComplete {
                kind: if is_same_os_upgrade {
                    CompleteKind::Update
                } else {
                    CompleteKind::Install
                },
                media_removed: true,
                auto_restart_s: Some(DEFAULT_COMPLETE_AUTO_RESTART_S),
            };
        }
        Stage2ActionOutcome::Failed {
            err,
            recovery_in_progress,
        } => {
            mzd_boot_menu::diag_log::log_stderr(&format!(
                "STAGE2_INSTALL_FAIL: recovery={recovery_in_progress} {err}"
            ));
            *watch_removed_dev = None;
            state.screen = Screen::Error {
                kind: if recovery_in_progress {
                    ErrorScreenKind::RecoverySafeToResume
                } else if is_same_os_upgrade {
                    ErrorScreenKind::UpdateFailedPreWrite
                } else {
                    ErrorScreenKind::InstallFailedPreWrite
                },
                can_return_to_menu: !recovery_in_progress,
            };
        }
    }
}

fn handle_uninstall_stock<H: Stage2HardwareOps>(
    res: &Stage2MenuRunResult,
    state: &mut MenuState,
    watch_removed_dev: &mut Option<PathBuf>,
    hw: &mut H,
) {
    if let Err(mv) = check_stage2_battery_mv(res.last_battery_mv) {
        mzd_boot_menu::diag_log::log_stderr(&format!(
            "STAGE2_LOW_BATTERY_REFUSED: action=restore battery_mv={mv} min_mv={}",
            mzd_boot_layout::MIN_SAFE_BATTERY_MV
        ));
        *watch_removed_dev = None;
        state.screen = Screen::Error {
            kind: ErrorScreenKind::LowBatteryPreWrite,
            can_return_to_menu: !state.is_first_time_install,
        };
        return;
    }
    let os_name = state.installed_name.clone();
    mzd_boot_menu::diag_log::log_stdout(&format!("STAGE2_RESTORE_START: os={os_name}"));
    match hw.execute_restore_factory(&os_name, res.scratch_dev.as_deref()) {
        Stage2ActionOutcome::Succeeded { watched_dev } => {
            mzd_boot_menu::diag_log::log_stdout("STAGE2_RESTORE_OK");
            state.is_first_time_install = true;
            state.allow_uninstall = false;
            state.installed_id = None;
            state.installed_version = None;
            state.installed_rootfs_sha256 = None;
            state.installed_mzd_boot_sha256 = None;
            // No-deadlock fallback: if no removable device handle is available to watch,
            // initialize media_removed = true so Restart is immediately active.
            let removed = watched_dev
                .as_deref()
                .is_none_or(|d| hw.is_media_removed(d));
            *watch_removed_dev = watched_dev;
            state.screen = Screen::ActionComplete {
                kind: CompleteKind::Restore,
                media_removed: removed,
                auto_restart_s: None,
            };
        }
        Stage2ActionOutcome::Failed {
            err,
            recovery_in_progress,
        } => {
            mzd_boot_menu::diag_log::log_stderr(&format!(
                "STAGE2_RESTORE_FAIL: recovery={recovery_in_progress} {err}"
            ));
            *watch_removed_dev = None;
            state.screen = Screen::Error {
                kind: if recovery_in_progress {
                    ErrorScreenKind::RecoverySafeToResume
                } else {
                    ErrorScreenKind::RestoreFailedPreWrite
                },
                can_return_to_menu: !recovery_in_progress,
            };
        }
    }
}

/// Drive the full interactive Pure-Stock-`3.0.35` Stage 2 `mzd-boot` session across all screens
/// (`ConfirmInstall`, `MainMenu`, `MainWithUsb`, `ConfirmUninstall`, `Progress`, `ActionComplete`,
/// `Recovery`, `Error`) in ONE continuous `/dev/fb0` session.
pub fn run_stage2_session<S: BootControlStore, H: Stage2HardwareOps>(
    cfg: &Stage2SessionConfig,
    store: &mut S,
    hw: &mut H,
) -> Result<Stage2ExitReason, String> {
    if let Some(refusal_exit) = check_upfront_storage_guard(cfg, store, hw)? {
        return Ok(refusal_exit);
    }

    let mut effective_initial = cfg.initial_screen;
    if let Some(intent) = store.consume_next_action() {
        mzd_boot_menu::diag_log::log_stdout(&format!("STAGE2_NEXT_ACTION: {intent:?}"));
        match intent {
            Stage2BootIntent::BootStock => match hw.boot_stock_mazda_connect(store) {
                Ok(()) => return Ok(Stage2ExitReason::BootedStock),
                Err(e) => {
                    mzd_boot_menu::diag_log::log_stderr(&format!(
                        "STAGE2_NEXT_ACTION_BOOT_STOCK_FAIL: {e}"
                    ));
                    effective_initial = Stage2InitialScreen::Menu;
                }
            },
            Stage2BootIntent::Menu => effective_initial = Stage2InitialScreen::Menu,
            Stage2BootIntent::ConfirmInstall => {
                effective_initial = Stage2InitialScreen::ConfirmInstall;
            }
            Stage2BootIntent::ConfirmRestore => {
                effective_initial = Stage2InitialScreen::ConfirmRestore;
            }
        }
    }

    let mut eff_cfg = cfg.clone();
    eff_cfg.initial_screen = effective_initial;
    let mut state = build_initial_menu_state(store, &eff_cfg);
    let mut first_entry = true;
    let mut watch_removed_dev: Option<PathBuf> = None;

    loop {
        let skip_override = !first_entry || matches!(state.screen, Screen::Recovery { .. });
        let init_screen = if first_entry {
            effective_initial.to_menu_initial_screen()
        } else {
            InitialScreen::Menu
        };
        first_entry = false;

        let res = hw.run_menu_step(
            &mut state,
            init_screen,
            skip_override,
            watch_removed_dev.as_deref(),
            store,
        )?;

        match res.action {
            MenuAction::BootInstalled => {
                if let Some(exit) =
                    handle_boot_installed(&mut state, &mut watch_removed_dev, store, hw)
                {
                    return Ok(exit);
                }
            }
            MenuAction::BootStock => match hw.boot_stock_mazda_connect(store) {
                Ok(()) => return Ok(Stage2ExitReason::BootedStock),
                Err(e) => {
                    mzd_boot_menu::diag_log::log_stderr(&format!("STAGE2_BOOT_STOCK_FAIL: {e}"));
                    watch_removed_dev = None;
                    state.screen = Screen::Error {
                        kind: ErrorScreenKind::RestoreFailedPreWrite,
                        can_return_to_menu: true,
                    };
                }
            },
            MenuAction::TryUsb(bundle) => {
                let os_name = bundle.name.clone();
                match hw.try_usb_bundle(&bundle, res.usb_dev.as_deref()) {
                    Ok(()) => return Ok(Stage2ExitReason::TriedUsb { os_name }),
                    Err(e) => {
                        mzd_boot_menu::diag_log::log_stderr(&format!("STAGE2_TRY_USB_FAIL: {e}"));
                        watch_removed_dev = None;
                        state.screen = Screen::Error {
                            kind: ErrorScreenKind::InstallFailedPreWrite,
                            can_return_to_menu: true,
                        };
                    }
                }
            }
            MenuAction::InstallUsb(ref bundle) => {
                handle_install_usb(bundle, &res, &mut state, &mut watch_removed_dev, store, hw);
            }
            MenuAction::UninstallStock => {
                handle_uninstall_stock(&res, &mut state, &mut watch_removed_dev, hw);
            }
            MenuAction::Restart => {
                hw.reboot_system()?;
                return Ok(Stage2ExitReason::RestartRequested);
            }
            MenuAction::Preempted => return Ok(Stage2ExitReason::Preempted),
            MenuAction::Dismiss => return Ok(Stage2ExitReason::Dismissed),
            MenuAction::None | MenuAction::PersistDefaultOs(_) => {}
        }
    }
}
