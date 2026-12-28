// SPDX-License-Identifier: GPL-3.0-or-later
//! Offline `--dump-png` preview renderer for `mzd-boot menu`.

#![forbid(unsafe_code)]

use crate::menu_args::{DumpPngArgs, MenuCliArgs};
use crate::menu_cmd::ResolvedMenuContext;
use crate::{version_badge, CmdResult};
use mzd_boot_menu::png::write_xrgb8888_png;
use mzd_boot_menu::render::{render_menu, Canvas, SCREEN_H, SCREEN_W};
use mzd_boot_menu::state::{
    sanitize_os_label, sanitize_os_version, CompleteKind, ErrorScreenKind, MenuState, ProgressKind,
    ReturnScreen, Screen, UsbBundleInfo, DEFAULT_COMPLETE_AUTO_RESTART_S, DEFAULT_USB_NAME,
};
use std::path::{Path, PathBuf};

fn progress_dump_screen(kind: ProgressKind, dump: &DumpPngArgs) -> Screen {
    Screen::Progress {
        kind,
        step_idx: dump.step,
        pct_override: dump.pct,
        eta_secs_override: dump.eta_secs,
    }
}

fn resolve_dump_screen(
    parsed: &MenuCliArgs,
    dummy_usb: UsbBundleInfo,
) -> Result<(Screen, Option<UsbBundleInfo>), String> {
    let dump = &parsed.dump;
    let rec = &parsed.recovery;
    let res = match dump.screen.as_str() {
        "main" => (Screen::Main { focus: dump.focus }, None),
        "recovery" => (
            Screen::Recovery {
                focus: dump.focus,
                countdown_s: rec.countdown_s,
                paused: rec.paused,
            },
            None,
        ),
        "usb" => (Screen::MainWithUsb { focus: dump.focus }, Some(dummy_usb)),
        "confirm-uninstall" => (
            Screen::ConfirmUninstall {
                focus: dump.focus,
                return_to: ReturnScreen::Main,
            },
            None,
        ),
        "confirm-install" => (
            Screen::ConfirmInstall {
                focus: dump.focus,
                return_to: ReturnScreen::MainWithUsb,
            },
            Some(dummy_usb),
        ),
        "popup" => (Screen::ParkedPopup { focus: dump.focus }, Some(dummy_usb)),
        "first-install" => (
            progress_dump_screen(ProgressKind::FirstTimeInstall, dump),
            Some(dummy_usb),
        ),
        "installing" => (
            progress_dump_screen(ProgressKind::Installing, dump),
            Some(dummy_usb),
        ),
        "upgrading" => (
            progress_dump_screen(ProgressKind::Upgrading, dump),
            Some(dummy_usb),
        ),
        "uninstalling" => (progress_dump_screen(ProgressKind::Uninstalling, dump), None),
        "complete-install" => (
            Screen::ActionComplete {
                kind: CompleteKind::Install,
                media_removed: dump.media_removed,
                auto_restart_s: Some(DEFAULT_COMPLETE_AUTO_RESTART_S),
            },
            None,
        ),
        "complete-update" => (
            Screen::ActionComplete {
                kind: CompleteKind::Update,
                media_removed: dump.media_removed,
                auto_restart_s: Some(DEFAULT_COMPLETE_AUTO_RESTART_S),
            },
            None,
        ),
        "complete-restore" => (
            Screen::ActionComplete {
                kind: CompleteKind::Restore,
                media_removed: dump.media_removed,
                auto_restart_s: None,
            },
            None,
        ),
        "error-install" => (
            Screen::Error {
                kind: ErrorScreenKind::InstallFailedPreWrite,
                can_return_to_menu: true,
            },
            None,
        ),
        "error-update" => (
            Screen::Error {
                kind: ErrorScreenKind::UpdateFailedPreWrite,
                can_return_to_menu: true,
            },
            None,
        ),
        "error-restore" => (
            Screen::Error {
                kind: ErrorScreenKind::RestoreFailedPreWrite,
                can_return_to_menu: true,
            },
            None,
        ),
        "error-recovery" => (
            Screen::Error {
                kind: ErrorScreenKind::RecoverySafeToResume,
                can_return_to_menu: false,
            },
            None,
        ),
        other => {
            return Err(format!(
                "unknown --screen '{other}' (expected main, recovery, usb, confirm-uninstall, confirm-install, popup, first-install, installing, upgrading, uninstalling, complete-install, complete-update, complete-restore, error-install, error-update, error-restore, or error-recovery)"
            ));
        }
    };
    Ok(res)
}

pub(crate) fn run_menu_dump_png(
    parsed: &MenuCliArgs,
    ctx: ResolvedMenuContext,
    png_path: &Path,
) -> Result<CmdResult, String> {
    let usb_name = sanitize_os_label(parsed.usb.name.as_deref(), DEFAULT_USB_NAME);
    let usb_ver = sanitize_os_version(parsed.usb.version.as_deref());
    let dummy_usb = UsbBundleInfo {
        bundle_dir: PathBuf::from("/mnt/usb"),
        id: parsed.usb.id.clone(),
        name: usb_name,
        version: usb_ver,
        kernel_path: PathBuf::from("/mnt/usb/boot/zImage"),
        kernel_sha256: "00".repeat(32),
        dtb_path: PathBuf::from("/mnt/usb/boot/imx6q-mazda-cmu.dtb"),
        dtb_sha256: "22".repeat(32),
        initramfs_path: None,
        initramfs_sha256: None,
        two_stage: None,
        rootfs_tar_sha256: parsed.usb.rootfs_sha256.clone(),
        cmdline: None,
        bundled_mzd_boot_sha256: parsed.usb.boot_sha256.clone(),
        bundled_mzd_boot_version: sanitize_os_version(parsed.usb.boot_version.as_deref()),
        install_tips: Vec::new(),
    };
    let (screen, usb) = resolve_dump_screen(parsed, dummy_usb)?;
    let state = MenuState {
        version: version_badge(),
        installed_id: ctx.installed_id,
        installed_name: ctx.installed_name,
        installed_version: ctx.installed_version,
        installed_rootfs_sha256: ctx.installed_rootfs_sha256,
        installed_mzd_boot_sha256: ctx.installed_mzd_boot_sha256,
        is_first_time_install: parsed.installed.first_install,
        cancel_exits_to_stock: false,
        default_os: ctx.initial_default_os,
        require_scratch_for_uninstall: ctx.require_scratch_for_uninstall,
        scratch_media: ctx.initial_scratch,
        scratch_issue: parsed.scratch_issue_override,
        status_notice: parsed.status_notice_override.clone(),
        install_policy: ctx.install_policy,
        allow_uninstall: ctx.allow_uninstall,
        usb,
        screen,
    };
    let mut canvas = Canvas::new();
    render_menu(&state, &mut canvas);
    write_xrgb8888_png(png_path, &canvas.pixels, SCREEN_W as u32, SCREEN_H as u32)
        .map_err(|e| format!("write PNG {}: {e}", png_path.display()))?;
    Ok(CmdResult::ok(format!(
        "DUMP_PNG_OK: screen={} path={}",
        parsed.dump.screen,
        png_path.display()
    )))
}
