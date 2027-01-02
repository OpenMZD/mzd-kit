// SPDX-License-Identifier: GPL-3.0-or-later
//! Interactive Stage 2 `mzd-boot` state-machine runner and hardware abstraction trait.

use super::error_report::{ERR_BOOT_STOCK, ERR_TRY_USB, ERR_UPD_RESUME, ERR_UPD_STAGED_MISSING};
use super::session_actions::{
    enter_stage2_error, handle_apply_staged_update, handle_boot_installed, handle_install_usb,
    handle_reexec_resume, handle_uninstall_stock,
};
use super::{
    BootControlStore, OsUpdateSource, SelfReexecError, SelfReexecRequest, Stage2ActionOutcome,
    Stage2BootIntent, Stage2ExitReason, Stage2InitialScreen, Stage2MenuRunResult,
    Stage2SessionConfig, default_os_to_choice,
};
use crate::fb_progress::FbProgressKind;
use crate::path_a::PathAProgressPhase;
use crate::pid1_helper::ReexecResumePlan;
use mzd_boot_layout::classifier::CmuStorageState;
use mzd_boot_layout::os_meta::OsMeta;
use mzd_boot_menu::state::{
    DefaultOsChoice, ErrorScreenKind, InitialScreen, MenuAction, MenuState, Screen, UsbBundleInfo,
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
    ) -> Stage2ActionOutcome;

    fn execute_os_update(
        &mut self,
        bundle: &UsbBundleInfo,
        usb_dev: Option<&Path>,
        source: OsUpdateSource,
        store: &mut dyn BootControlStore,
    ) -> Stage2ActionOutcome;

    fn execute_restore_factory(
        &mut self,
        os_name: &str,
        usb_dev: Option<&Path>,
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

    /// Persist durable `last-boot-error.txt` (when `p4` is mounted RW) and perform an immediate
    /// blocking diagnostic log flush BEFORE Stage 2 paints `Screen::Error`.
    fn on_stage2_error(
        &mut self,
        _code: &'static str,
        _detail: &str,
        _store: &dyn BootControlStore,
    ) {
    }

    /// Take any one-shot [`ReexecResumePlan`] consumed from `/run/mzd-boot-resume.toml` on
    /// startup after an event-driven Stage 2 PID-1 self-reexec.
    fn take_reexec_resume(&mut self) -> Option<ReexecResumePlan> {
        None
    }

    /// Event-driven self-reexec hook invoked when the user confirms a verified USB Install/Upgrade
    /// or when `next-action = apply-staged-update` prepares a verified staged bundle.
    fn maybe_reexec_from_bundle(
        &mut self,
        _req: &SelfReexecRequest<'_>,
    ) -> Result<(), SelfReexecError> {
        Ok(())
    }

    /// Locate and SHA-256-verify `p4:/mzd-boot/staged-update/` (or `.../boot`) for
    /// `next-action = apply-staged-update`.
    fn prepare_staged_update_bundle(&mut self) -> Result<UsbBundleInfo, (&'static str, String)> {
        Err((
            ERR_UPD_STAGED_MISSING,
            "staged-update bundle loader not supported by this backend".to_string(),
        ))
    }

    /// Mount strictly RO and SHA-256-verify the USB bundle described in `plan` immediately after
    /// an event-driven USB self-reexec.
    fn prepare_resumed_usb_bundle(
        &mut self,
        _plan: &ReexecResumePlan,
    ) -> Result<(UsbBundleInfo, PathBuf), (&'static str, String)> {
        Err((
            ERR_UPD_RESUME,
            "USB reexec resume loader not supported by this backend".to_string(),
        ))
    }
}

/// Construct the initial [`MenuState`] from persisted [`BootControlStore`] metadata and session
/// configuration (entering Recovery automatically when `trial_pending && boot_attempts >= max_attempts`).
pub fn build_initial_menu_state(
    store: &dyn BootControlStore,
    cfg: &Stage2SessionConfig,
) -> MenuState {
    build_initial_menu_state_for_storage(store, cfg, &CmuStorageState::BoneStockClean)
}

/// Construct the initial [`MenuState`] incorporating the upfront read-only Guard #3
/// [`CmuStorageState`] classification so `IncompleteRecovery` units (interrupted Install or
/// interrupted Restore Factory) always keep `Restore Factory` reachable via
/// `ConfirmInstall -> Back -> MainWithUsb`.
pub fn build_initial_menu_state_for_storage(
    store: &dyn BootControlStore,
    cfg: &Stage2SessionConfig,
    storage_state: &CmuStorageState,
) -> MenuState {
    let loaded = match store.load() {
        Ok(opt) => opt,
        Err(e) => {
            eprintln!("STAGE2_OS_META_LOAD_WARN: {e}");
            None
        }
    };

    let (
        installed_meta,
        is_installed_two_stage,
        default_os,
        mzd_boot_sha,
        failed_boot_loop,
        ffx00_is_factory_stock,
    ) = match loaded {
        Some(ref snap) => (
            snap.os_meta.clone(),
            snap.is_installed_two_stage(),
            default_os_to_choice(snap.default_os),
            snap.mzd_boot_sha256.clone(),
            snap.is_boot_loop_exhausted(),
            snap.ffx00_is_factory_stock,
        ),
        None => (None, false, DefaultOsChoice::Custom, None, false, false),
    };

    let installed_name_opt = installed_meta.as_ref().map(|m| m.name.as_str());
    let installed_id = installed_meta.as_ref().and_then(|m| m.id.clone());
    let installed_version = installed_meta.as_ref().and_then(|m| m.version.clone());
    let installed_rootfs_sha256 = installed_meta
        .as_ref()
        .and_then(|m| m.rootfs_tar_sha256.clone());
    let has_valid_mzb1 = store.has_valid_mzb1();
    let is_first_time = !is_installed_two_stage || !has_valid_mzb1;
    let is_incomplete_recovery =
        matches!(storage_state, CmuStorageState::IncompleteRecovery { .. });
    let allow_uninstall =
        cfg.allow_uninstall && (!is_first_time || has_valid_mzb1 || is_incomplete_recovery);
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
            allow_uninstall,
        )
    } else {
        MenuState::new_main(
            &effective_version,
            installed_name_opt,
            None,
            cfg.allow_install,
            allow_uninstall,
        )
    };

    state.installed_id = installed_id;
    state.installed_version = installed_version;
    state.installed_rootfs_sha256 = installed_rootfs_sha256;
    state.installed_mzd_boot_sha256 = mzd_boot_sha;
    state.is_first_time_install = is_first_time;
    state.default_os = default_os;
    state.cancel_exits_to_stock =
        cfg.cancel_exits_to_stock || is_first_time || ffx00_is_factory_stock;
    state.confirm_return_to = if (ffx00_is_factory_stock && (!is_first_time || allow_uninstall))
        || (is_incomplete_recovery && allow_uninstall)
    {
        mzd_boot_menu::state::ReturnScreen::MainWithUsb
    } else {
        mzd_boot_menu::state::ReturnScreen::ExitToCaller
    };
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
        state.is_first_time_install = !store.has_valid_mzb1();
        if snap.ffx00_is_factory_stock {
            state.cancel_exits_to_stock = true;
        }
        state.allow_uninstall = true;
    }
}

fn run_storage_refusal_screen<S: BootControlStore, H: Stage2HardwareOps>(
    version: &str,
    code: &'static str,
    reason: &str,
    store: &mut S,
    hw: &mut H,
) -> Result<Stage2ExitReason, String> {
    hw.on_stage2_error(code, reason, store);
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

enum UpfrontStorageGuard {
    Proceed(CmuStorageState),
    Refused(Stage2ExitReason),
}

/// Guard #3: Strictly read-only upfront CMU storage classification BEFORE consuming any
/// boot-control intent or allowing Install / Restore / Update actions. Any unrecognized,
/// incompatible, or unsafe storage layout renders a calm refusal screen with zero writes!
fn check_upfront_storage_guard<S: BootControlStore, H: Stage2HardwareOps>(
    cfg: &Stage2SessionConfig,
    store: &mut S,
    hw: &mut H,
) -> Result<UpfrontStorageGuard, String> {
    let storage = hw.classify_storage();
    match storage {
        CmuStorageState::UnsupportedStorage(ref reason) => {
            let code = reason.code();
            let detail = reason.to_string();
            mzd_boot_menu::diag_log::log_stderr(&format!(
                "STAGE2_STORAGE_REFUSED: code={code} reason={detail}"
            ));
            run_storage_refusal_screen(&cfg.version, code, &detail, store, hw)
                .map(UpfrontStorageGuard::Refused)
        }
        CmuStorageState::IncompleteRecovery { ref detail } => {
            mzd_boot_menu::diag_log::log_stdout(&format!(
                "STAGE2_STORAGE_CLASS: IncompleteRecovery detail={detail}"
            ));
            Ok(UpfrontStorageGuard::Proceed(storage))
        }
        other => {
            mzd_boot_menu::diag_log::log_stdout(&format!(
                "STAGE2_STORAGE_CLASS: {}",
                other.as_str()
            ));
            Ok(UpfrontStorageGuard::Proceed(other))
        }
    }
}

enum BootPreambleOutcome {
    Exited(Stage2ExitReason),
    EnterLoop {
        state: Box<MenuState>,
        effective_initial: Stage2InitialScreen,
        watch_removed_dev: Option<PathBuf>,
    },
}

fn run_stage2_boot_preamble<S: BootControlStore, H: Stage2HardwareOps>(
    cfg: &Stage2SessionConfig,
    storage_state: &CmuStorageState,
    store: &mut S,
    hw: &mut H,
) -> BootPreambleOutcome {
    let mut effective_initial = cfg.initial_screen;
    let mut watch_removed_dev: Option<PathBuf> = None;

    // Check event-driven self-reexec resume BEFORE consuming `next-action` (the pre-reexec PID 1
    // already consumed any `next-action` before staging `/run/mzd-boot-resume.toml`).
    let state = if let Some(plan) = hw.take_reexec_resume() {
        let mut st = build_initial_menu_state_for_storage(store, cfg, storage_state);
        handle_reexec_resume(&plan, &mut st, &mut watch_removed_dev, store, hw);
        st
    } else if let Some(intent) = store.consume_next_action() {
        mzd_boot_menu::diag_log::log_stdout(&format!("STAGE2_NEXT_ACTION: {intent:?}"));
        match intent {
            Stage2BootIntent::BootStock => match hw.boot_stock_mazda_connect(store) {
                Ok(()) => return BootPreambleOutcome::Exited(Stage2ExitReason::BootedStock),
                Err(e) => {
                    mzd_boot_menu::diag_log::log_stderr(&format!(
                        "STAGE2_NEXT_ACTION_BOOT_STOCK_FAIL: {e}"
                    ));
                    effective_initial = Stage2InitialScreen::Menu;
                    let mut st = build_initial_menu_state_for_storage(store, cfg, storage_state);
                    enter_stage2_error(
                        &mut st,
                        &mut watch_removed_dev,
                        ErrorScreenKind::RestoreFailedPreWrite {
                            code: ERR_BOOT_STOCK,
                            detail: e,
                        },
                        true,
                        store,
                        hw,
                    );
                    st
                }
            },
            Stage2BootIntent::ApplyStagedUpdate => {
                let mut st = build_initial_menu_state_for_storage(store, cfg, storage_state);
                handle_apply_staged_update(&mut st, &mut watch_removed_dev, store, hw);
                st
            }
            Stage2BootIntent::Menu
            | Stage2BootIntent::ConfirmInstall
            | Stage2BootIntent::ConfirmRestore => {
                effective_initial = match intent {
                    Stage2BootIntent::Menu => Stage2InitialScreen::Menu,
                    Stage2BootIntent::ConfirmInstall => Stage2InitialScreen::ConfirmInstall,
                    Stage2BootIntent::ConfirmRestore => Stage2InitialScreen::ConfirmRestore,
                    _ => unreachable!(),
                };
                let mut eff_cfg = cfg.clone();
                eff_cfg.initial_screen = effective_initial;
                build_initial_menu_state_for_storage(store, &eff_cfg, storage_state)
            }
        }
    } else {
        build_initial_menu_state_for_storage(store, cfg, storage_state)
    };

    BootPreambleOutcome::EnterLoop {
        state: Box::new(state),
        effective_initial,
        watch_removed_dev,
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
    let storage_state = match check_upfront_storage_guard(cfg, store, hw)? {
        UpfrontStorageGuard::Proceed(st) => st,
        UpfrontStorageGuard::Refused(refusal_exit) => return Ok(refusal_exit),
    };

    let (mut state, effective_initial, mut watch_removed_dev) =
        match run_stage2_boot_preamble(cfg, &storage_state, store, hw) {
            BootPreambleOutcome::Exited(reason) => return Ok(reason),
            BootPreambleOutcome::EnterLoop {
                state,
                effective_initial,
                watch_removed_dev,
            } => (*state, effective_initial, watch_removed_dev),
        };

    let mut first_entry = !matches!(
        state.screen,
        Screen::ActionComplete { .. } | Screen::Error { .. }
    );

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
                    enter_stage2_error(
                        &mut state,
                        &mut watch_removed_dev,
                        ErrorScreenKind::RestoreFailedPreWrite {
                            code: ERR_BOOT_STOCK,
                            detail: e,
                        },
                        true,
                        store,
                        hw,
                    );
                }
            },
            MenuAction::TryUsb(bundle) => {
                let os_name = bundle.name.clone();
                match hw.try_usb_bundle(&bundle, res.usb_dev.as_deref()) {
                    Ok(()) => return Ok(Stage2ExitReason::TriedUsb { os_name }),
                    Err(e) => {
                        mzd_boot_menu::diag_log::log_stderr(&format!("STAGE2_TRY_USB_FAIL: {e}"));
                        enter_stage2_error(
                            &mut state,
                            &mut watch_removed_dev,
                            ErrorScreenKind::InstallFailedPreWrite {
                                code: ERR_TRY_USB,
                                detail: e,
                            },
                            true,
                            store,
                            hw,
                        );
                    }
                }
            }
            MenuAction::InstallUsb(ref bundle) => {
                handle_install_usb(bundle, &res, &mut state, &mut watch_removed_dev, store, hw);
            }
            MenuAction::UninstallStock => {
                handle_uninstall_stock(&res, &mut state, &mut watch_removed_dev, store, hw);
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
