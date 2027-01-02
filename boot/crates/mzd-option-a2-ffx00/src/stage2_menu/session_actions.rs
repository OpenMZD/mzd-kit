// SPDX-License-Identifier: GPL-3.0-or-later
//! Stage 2 action handlers: Boot Installed, Install/Upgrade USB, Apply Staged Update,
//! Re-exec Resume, and Restore Factory with structured error codes and zero discarded failures.

use super::error_report::{ERR_BATT_LOW, ERR_BOOT_OS, ERR_INS_ROOTFS, ERR_UPD_ROOTFS};
use super::session::refresh_menu_state_from_store;
use super::{
    BootControlStore, OsUpdateSource, SelfReexecError, SelfReexecRequest, Stage2ActionOutcome,
    Stage2ExitReason, Stage2HardwareOps, Stage2MenuRunResult, bundle_ro_mount_root,
    check_stage2_battery_mv,
};
use crate::pid1_helper::{ReexecResumeAction, ReexecResumePlan, ReexecResumeSource};
use mzd_boot_layout::recovery::{
    RECOVERY_DIR_NAME, RECOVERY_JOURNAL_FILE, RecoveryOperation, load_recovery_journal,
};
use mzd_boot_menu::state::{
    CompleteKind, DEFAULT_COMPLETE_AUTO_RESTART_S, ErrorScreenKind, MenuAction, MenuState, Screen,
    UsbBundleInfo,
};
use std::path::{Path, PathBuf};

fn dir_has_install_resume_journal(dir: &Path) -> bool {
    let jpath = dir.join(RECOVERY_DIR_NAME).join(RECOVERY_JOURNAL_FILE);
    std::fs::symlink_metadata(&jpath)
        .map(|m| m.file_type().is_file())
        .unwrap_or(false)
        && load_recovery_journal(&jpath).is_ok_and(|j| j.operation == RecoveryOperation::Install)
}

fn usb_bundle_has_install_resume_journal(bundle_path: &Path) -> bool {
    let mount_root = bundle_ro_mount_root(bundle_path);
    dir_has_install_resume_journal(&mount_root)
}

pub(super) fn enter_stage2_error<S: BootControlStore, H: Stage2HardwareOps>(
    state: &mut MenuState,
    watch_removed_dev: &mut Option<PathBuf>,
    kind: ErrorScreenKind,
    can_return_to_menu: bool,
    store: &S,
    hw: &mut H,
) {
    let code = kind.diagnostic_code().unwrap_or("E-STAGE2");
    let detail = kind.diagnostic_detail().unwrap_or(kind.body()).to_string();
    hw.on_stage2_error(code, &detail, store);
    *watch_removed_dev = None;
    state.screen = Screen::Error {
        kind,
        can_return_to_menu,
    };
}

pub(super) fn handle_boot_installed<S: BootControlStore, H: Stage2HardwareOps>(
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
            enter_stage2_error(
                state,
                watch_removed_dev,
                ErrorScreenKind::InstallFailedPreWrite {
                    code: ERR_BOOT_OS,
                    detail: e,
                },
                true,
                store,
                hw,
            );
            None
        }
    }
}

pub(super) fn handle_install_usb<S: BootControlStore, H: Stage2HardwareOps>(
    bundle: &UsbBundleInfo,
    res: &Stage2MenuRunResult,
    state: &mut MenuState,
    watch_removed_dev: &mut Option<PathBuf>,
    store: &mut S,
    hw: &mut H,
) {
    handle_install_usb_with_action(bundle, res, None, state, watch_removed_dev, store, hw);
}

fn handle_install_usb_with_action<S: BootControlStore, H: Stage2HardwareOps>(
    bundle: &UsbBundleInfo,
    res: &Stage2MenuRunResult,
    forced_action: Option<ReexecResumeAction>,
    state: &mut MenuState,
    watch_removed_dev: &mut Option<PathBuf>,
    store: &mut S,
    hw: &mut H,
) {
    if let Err(mv) = check_stage2_battery_mv(res.last_battery_mv) {
        let detail = format!(
            "Battery {:.1} V is below {:.1} V minimum",
            f32::from(mv) / 1000.0,
            f32::from(mzd_boot_layout::MIN_SAFE_BATTERY_MV) / 1000.0
        );
        mzd_boot_menu::diag_log::log_stderr(&format!(
            "STAGE2_LOW_BATTERY_REFUSED: action=install battery_mv={mv} min_mv={}",
            mzd_boot_layout::MIN_SAFE_BATTERY_MV
        ));
        enter_stage2_error(
            state,
            watch_removed_dev,
            ErrorScreenKind::LowBatteryPreWrite {
                code: ERR_BATT_LOW,
                detail,
            },
            !state.is_first_time_install,
            store,
            hw,
        );
        return;
    }

    let is_first_time = match forced_action {
        Some(ReexecResumeAction::Install) => true,
        Some(ReexecResumeAction::Update) => false,
        None => {
            state.is_first_time_install
                || usb_bundle_has_install_resume_journal(&bundle.bundle_path)
        }
    };
    let is_same_os_upgrade = !is_first_time && state.is_same_os_upgrade();

    // Event-driven self-reexec: if the confirmed verified USB bundle ships a different `/mzd-boot`
    // inside `stage2-overlay.cpio.gz`, upgrade PID 1 in place right now (before running install/update
    // logic) and resume this exact confirmed action automatically without re-prompting.
    let reexec_req = SelfReexecRequest {
        source: ReexecResumeSource::Usb,
        bundle,
        usb_dev: res.usb_dev.as_deref(),
        scratch_dev: res.scratch_dev.as_deref(),
        action: if is_first_time {
            ReexecResumeAction::Install
        } else {
            ReexecResumeAction::Update
        },
    };
    match hw.maybe_reexec_from_bundle(&reexec_req) {
        Ok(()) => {}
        Err(SelfReexecError::Skipped(err)) => {
            mzd_boot_menu::diag_log::log_stderr(&format!(
                "STAGE2_SELF_REEXEC_WARN: usb reexec skipped: {err}"
            ));
        }
        Err(SelfReexecError::Fatal { code, detail }) => {
            mzd_boot_menu::diag_log::log_stderr(&format!(
                "STAGE2_SELF_REEXEC_FAIL: code={code} {detail}"
            ));
            let kind = if is_same_os_upgrade {
                ErrorScreenKind::UpdateFailedPreWrite { code, detail }
            } else {
                ErrorScreenKind::InstallFailedPreWrite { code, detail }
            };
            enter_stage2_error(state, watch_removed_dev, kind, true, store, hw);
            return;
        }
    }

    // Upfront rootfs extractability gate: fail loudly with E-UPD-ROOTFS / E-INS-ROOTFS instead of
    // dying mid-execution on a live-only gzip/lz4 stick or missing initramfs.
    if let Some(ref reason) = bundle.rootfs_install_error {
        let code = if is_first_time {
            ERR_INS_ROOTFS
        } else {
            ERR_UPD_ROOTFS
        };
        mzd_boot_menu::diag_log::log_stderr(&format!(
            "STAGE2_INSTALL_ROOTFS_REFUSED: code={code} reason={reason}"
        ));
        let kind = if is_same_os_upgrade {
            ErrorScreenKind::UpdateFailedPreWrite {
                code,
                detail: reason.clone(),
            }
        } else {
            ErrorScreenKind::InstallFailedPreWrite {
                code,
                detail: reason.clone(),
            }
        };
        enter_stage2_error(state, watch_removed_dev, kind, true, store, hw);
        return;
    }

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
    let outcome = if is_first_time {
        hw.execute_first_time_install(
            bundle,
            res.usb_dev.as_deref(),
            res.scratch_dev.as_deref(),
            res.recovered_stock_toob.as_deref(),
        )
    } else {
        hw.execute_os_update(bundle, res.usb_dev.as_deref(), OsUpdateSource::Usb, store)
    };
    finish_install_or_update_outcome(
        outcome,
        is_first_time,
        is_same_os_upgrade,
        state,
        watch_removed_dev,
        store,
        hw,
    );
}

pub(super) fn handle_apply_staged_update<S: BootControlStore, H: Stage2HardwareOps>(
    state: &mut MenuState,
    watch_removed_dev: &mut Option<PathBuf>,
    store: &mut S,
    hw: &mut H,
) {
    let bundle = match hw.prepare_staged_update_bundle() {
        Ok(b) => b,
        Err((code, detail)) => {
            mzd_boot_menu::diag_log::log_stderr(&format!(
                "STAGE2_STAGED_UPDATE_PREP_FAIL: code={code} {detail}"
            ));
            enter_stage2_error(
                state,
                watch_removed_dev,
                ErrorScreenKind::UpdateFailedPreWrite { code, detail },
                true,
                store,
                hw,
            );
            return;
        }
    };
    state.set_usb_bundles(vec![bundle.clone()]);
    let is_same_os_upgrade = !state.is_first_time_install && state.is_same_os_upgrade();

    // Event-driven self-reexec from staged-update.mzd boot/recovery.cpio.* (< 100 ms, zero USB!).
    let reexec_req = SelfReexecRequest {
        source: ReexecResumeSource::Staged,
        bundle: &bundle,
        usb_dev: None,
        scratch_dev: None,
        action: ReexecResumeAction::Update,
    };
    match hw.maybe_reexec_from_bundle(&reexec_req) {
        Ok(()) => {}
        Err(SelfReexecError::Skipped(err)) => {
            mzd_boot_menu::diag_log::log_stderr(&format!(
                "STAGE2_SELF_REEXEC_WARN: staged reexec skipped: {err}"
            ));
        }
        Err(SelfReexecError::Fatal { code, detail }) => {
            mzd_boot_menu::diag_log::log_stderr(&format!(
                "STAGE2_SELF_REEXEC_FAIL: code={code} {detail}"
            ));
            enter_stage2_error(
                state,
                watch_removed_dev,
                ErrorScreenKind::UpdateFailedPreWrite { code, detail },
                true,
                store,
                hw,
            );
            return;
        }
    }

    if let Some(ref reason) = bundle.rootfs_install_error {
        mzd_boot_menu::diag_log::log_stderr(&format!(
            "STAGE2_STAGED_UPDATE_ROOTFS_REFUSED: code={ERR_UPD_ROOTFS} reason={reason}"
        ));
        enter_stage2_error(
            state,
            watch_removed_dev,
            ErrorScreenKind::UpdateFailedPreWrite {
                code: ERR_UPD_ROOTFS,
                detail: reason.clone(),
            },
            true,
            store,
            hw,
        );
        return;
    }

    mzd_boot_menu::diag_log::log_stdout(&format!(
        "STAGE2_STAGED_UPDATE_START: os={} ver={}",
        bundle.name,
        bundle.version.as_deref().unwrap_or("")
    ));
    let outcome = hw.execute_os_update(&bundle, None, OsUpdateSource::Staged, store);
    finish_install_or_update_outcome(
        outcome,
        false,
        is_same_os_upgrade,
        state,
        watch_removed_dev,
        store,
        hw,
    );
}

pub(super) fn handle_reexec_resume<S: BootControlStore, H: Stage2HardwareOps>(
    plan: &ReexecResumePlan,
    state: &mut MenuState,
    watch_removed_dev: &mut Option<PathBuf>,
    store: &mut S,
    hw: &mut H,
) {
    mzd_boot_menu::diag_log::log_stdout(&format!(
        "STAGE2_REEXEC_RESUME: source={} action={} dev={:?} rel={}",
        plan.source.as_str(),
        plan.action.as_str(),
        plan.dev,
        plan.bundle_rel
    ));
    match plan.source {
        ReexecResumeSource::Staged => {
            handle_apply_staged_update(state, watch_removed_dev, store, hw);
        }
        ReexecResumeSource::Usb => match hw.prepare_resumed_usb_bundle(plan) {
            Ok((bundle, usb_dev)) => {
                state.set_usb_bundles(vec![bundle.clone()]);
                let synthetic = Stage2MenuRunResult {
                    action: MenuAction::InstallUsb(Box::new(bundle.clone())),
                    usb_dev: Some(usb_dev),
                    scratch_dev: plan.scratch_dev.as_deref().map(PathBuf::from),
                    recovered_stock_toob: None,
                    last_battery_mv: None,
                };
                handle_install_usb_with_action(
                    &bundle,
                    &synthetic,
                    Some(plan.action),
                    state,
                    watch_removed_dev,
                    store,
                    hw,
                );
            }
            Err((code, detail)) => {
                mzd_boot_menu::diag_log::log_stderr(&format!(
                    "STAGE2_USB_RESUME_FAIL: code={code} {detail}"
                ));
                let kind = if plan.action == ReexecResumeAction::Update {
                    ErrorScreenKind::UpdateFailedPreWrite { code, detail }
                } else {
                    ErrorScreenKind::InstallFailedPreWrite { code, detail }
                };
                enter_stage2_error(
                    state,
                    watch_removed_dev,
                    kind,
                    !state.is_first_time_install,
                    store,
                    hw,
                );
            }
        },
    }
}

fn finish_install_or_update_outcome<S: BootControlStore, H: Stage2HardwareOps>(
    outcome: Stage2ActionOutcome,
    is_first_time: bool,
    is_same_os_upgrade: bool,
    state: &mut MenuState,
    watch_removed_dev: &mut Option<PathBuf>,
    store: &mut S,
    hw: &mut H,
) {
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
            code,
            err,
            recovery_in_progress,
        } => {
            mzd_boot_menu::diag_log::log_stderr(&format!(
                "STAGE2_INSTALL_FAIL: code={code} recovery={recovery_in_progress} {err}"
            ));
            let kind = if recovery_in_progress {
                ErrorScreenKind::RecoverySafeToResume { code, detail: err }
            } else if is_same_os_upgrade {
                ErrorScreenKind::UpdateFailedPreWrite { code, detail: err }
            } else {
                ErrorScreenKind::InstallFailedPreWrite { code, detail: err }
            };
            enter_stage2_error(
                state,
                watch_removed_dev,
                kind,
                !recovery_in_progress,
                store,
                hw,
            );
        }
    }
}

pub(super) fn handle_uninstall_stock<S: BootControlStore, H: Stage2HardwareOps>(
    res: &Stage2MenuRunResult,
    state: &mut MenuState,
    watch_removed_dev: &mut Option<PathBuf>,
    store: &S,
    hw: &mut H,
) {
    if let Err(mv) = check_stage2_battery_mv(res.last_battery_mv) {
        let detail = format!(
            "Battery {:.1} V is below {:.1} V minimum",
            f32::from(mv) / 1000.0,
            f32::from(mzd_boot_layout::MIN_SAFE_BATTERY_MV) / 1000.0
        );
        mzd_boot_menu::diag_log::log_stderr(&format!(
            "STAGE2_LOW_BATTERY_REFUSED: action=restore battery_mv={mv} min_mv={}",
            mzd_boot_layout::MIN_SAFE_BATTERY_MV
        ));
        enter_stage2_error(
            state,
            watch_removed_dev,
            ErrorScreenKind::LowBatteryPreWrite {
                code: ERR_BATT_LOW,
                detail,
            },
            !state.is_first_time_install,
            store,
            hw,
        );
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
            code,
            err,
            recovery_in_progress,
        } => {
            mzd_boot_menu::diag_log::log_stderr(&format!(
                "STAGE2_RESTORE_FAIL: code={code} recovery={recovery_in_progress} {err}"
            ));
            let kind = if recovery_in_progress {
                ErrorScreenKind::RecoverySafeToResume { code, detail: err }
            } else {
                ErrorScreenKind::RestoreFailedPreWrite { code, detail: err }
            };
            enter_stage2_error(
                state,
                watch_removed_dev,
                kind,
                !recovery_in_progress,
                store,
                hw,
            );
        }
    }
}
