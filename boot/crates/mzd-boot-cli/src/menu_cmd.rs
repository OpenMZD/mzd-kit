// SPDX-License-Identifier: GPL-3.0-or-later
//! Interactive standalone `mzd-boot menu`, offline `--dump-png` preview renderer, and
//! menu action execution (`BootStock`, `TryUsb`, `UninstallStock`, `Restart`).

#![forbid(unsafe_code)]

use crate::menu_args::{parse_menu_args, MenuCliArgs};
use crate::menu_dump::run_menu_dump_png;
use crate::mzb1_cmd::persist_default_os_to_mzb1;
use crate::{
    print_usage, read_installed_os_name_and_version, resolve_stock_toob_default, version_badge,
    CmdResult, EXIT_DEFERRED_ON_REVERSE, POST_SWITCH_ROOT_STOCK_TOOB_PATH,
};
use mzd_boot_kexec::kexec::{
    execute_kexec_plan, native_kexec_transport, plan_stock_kexec_from_toob_file,
    run_live_usb_override, LiveUsbOptions, LiveUsbOutcome,
};
use mzd_boot_layout::mzb1_io::read_mzb1_from_boot1;
use mzd_boot_layout::os_meta::{load_os_meta, DefaultOs};
use mzd_boot_menu::hw_linux::{
    check_early_boot_trigger, run_standalone_menu, sync_filesystems, StandaloneMenuConfig,
};
use mzd_boot_menu::state::{
    sanitize_os_label, sanitize_os_version, DefaultOsChoice, ErrorScreenKind, InitialScreen,
    InstallPolicy, MenuAction, MenuState, ScratchMedia, Screen, DEFAULT_INSTALLED_NAME,
};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};

/// Gate USB `<usb>/MZD_RECOVERY/stock-ffx00.bin` fallback staging strictly to explicit Stock
/// `mzd_boot.confirm_install=1` handoffs so `Try` / `Hold Back` on Car B can never pick up a
/// stale snapshot left on a USB stick from Car A (P1-1).
pub(crate) fn resolve_usb_stock_toob_fallback_dst(
    has_stock: bool,
    is_confirm_install_cmdline: bool,
) -> Option<PathBuf> {
    (!has_stock && is_confirm_install_cmdline)
        .then(|| PathBuf::from(POST_SWITCH_ROOT_STOCK_TOOB_PATH))
}

/// Direct-entry confirm screens launched from Stock (`mzd_boot.confirm_install=1`) or on a
/// Bone-Stock first-time install MUST return to Stock Mazda Connect on `Cancel`/`Back`, whereas
/// `next-action=confirm-install|confirm-restore` from a running Path A OS returns straight to
/// the installed Path A OS via `switch_root` (P1-2).
pub(crate) const fn should_cancel_exit_to_stock(
    is_first_time_install: bool,
    is_confirm_install_cmdline: bool,
) -> bool {
    is_first_time_install || is_confirm_install_cmdline
}

pub(crate) struct ResolvedMenuContext {
    pub(crate) installed_id: Option<String>,
    pub(crate) installed_name: String,
    pub(crate) installed_version: Option<String>,
    pub(crate) installed_rootfs_sha256: Option<String>,
    pub(crate) installed_mzd_boot_sha256: Option<String>,
    pub(crate) loaded_os_meta_present: bool,
    pub(crate) initial_default_os: DefaultOsChoice,
    pub(crate) initial_scratch: Option<ScratchMedia>,
    pub(crate) require_scratch_for_uninstall: bool,
    pub(crate) stock_toob: PathBuf,
    pub(crate) has_stock: bool,
    pub(crate) install_policy: InstallPolicy,
    pub(crate) allow_uninstall: bool,
}

fn resolve_menu_context(parsed: &MenuCliArgs) -> ResolvedMenuContext {
    let loaded_os_meta = parsed
        .storage
        .os_meta_path
        .as_deref()
        .and_then(|p| load_os_meta(p).ok());
    let installed_id = parsed
        .installed
        .id
        .clone()
        .or_else(|| loaded_os_meta.as_ref().and_then(|m| m.id.clone()));
    let installed_rootfs_sha256 = parsed.installed.rootfs_sha256.clone().or_else(|| {
        loaded_os_meta
            .as_ref()
            .and_then(|m| m.rootfs_tar_sha256.clone())
    });
    let (installed_name, installed_version) = if parsed.installed.name.is_some() {
        read_installed_os_name_and_version(
            parsed.installed.name.as_deref(),
            parsed.installed.version.as_deref(),
        )
    } else if let Some(ref meta) = loaded_os_meta {
        let base = sanitize_os_label(Some(&meta.name), DEFAULT_INSTALLED_NAME);
        let ver = sanitize_os_version(
            parsed
                .installed
                .version
                .as_deref()
                .or(meta.version.as_deref()),
        );
        (base, ver)
    } else {
        read_installed_os_name_and_version(None, parsed.installed.version.as_deref())
    };
    let initial_default_os = parsed.default_os_override.unwrap_or_else(|| {
        read_mzb1_from_boot1(
            &parsed.storage.boot1_path,
            parsed.storage.allow_regular_boot1,
        )
        .ok()
        .flatten()
        .map(|arb| match arb.block.default_os {
            DefaultOs::Custom => DefaultOsChoice::Custom,
            DefaultOs::Stock => DefaultOsChoice::Stock,
        })
        .unwrap_or(DefaultOsChoice::Custom)
    });
    let initial_scratch = parsed.scratch_ready_override.unwrap_or(None);
    // Option 2A 3 GB USB/SD scratch gate applies to Two-Stage 4-partition installs (`mmcblk0p4`).
    let require_scratch_for_uninstall = !parsed.storage.no_scratch_gate
        && (parsed.storage.os_meta_path.is_some()
            || Path::new("/dev/mmcblk0p4").exists()
            || parsed.scratch_ready_override.is_some()
            || parsed.dump.path.is_some());
    let stock_toob = resolve_stock_toob_default(&parsed.storage.stock_toob);
    let has_stock = stock_toob.is_file();
    let dump_mode = parsed.dump.path.is_some();
    let allow_install = parsed
        .allow_install_override
        .unwrap_or(has_stock || dump_mode);
    let allow_uninstall = parsed
        .allow_uninstall_override
        .unwrap_or(has_stock || dump_mode);

    ResolvedMenuContext {
        installed_id,
        installed_name,
        installed_version,
        installed_rootfs_sha256,
        installed_mzd_boot_sha256: parsed.installed.boot_sha256.clone(),
        loaded_os_meta_present: loaded_os_meta.is_some(),
        initial_default_os,
        initial_scratch,
        require_scratch_for_uninstall,
        stock_toob,
        has_stock,
        install_policy: InstallPolicy::from_allowed(allow_install),
        allow_uninstall,
    }
}

fn build_live_menu_state(
    parsed: &MenuCliArgs,
    ctx: &ResolvedMenuContext,
) -> (MenuState, StandaloneMenuConfig) {
    let path_a_p4_present = Path::new("/dev/mmcblk0p4").exists();
    let cmdline_raw = fs::read_to_string("/proc/cmdline").unwrap_or_default();
    let is_live_usb = cmdline_raw
        .split_whitespace()
        .any(|t| t == "mzd_boot.live_usb=1");
    let is_confirm_install_cmdline = cmdline_raw
        .split_whitespace()
        .any(|t| t == "mzd_boot.confirm_install=1");
    let is_first_time_install = parsed.installed.first_install
        || (!path_a_p4_present
            && !ctx.loaded_os_meta_present
            && (is_live_usb
                || is_confirm_install_cmdline
                || parsed.initial_screen == InitialScreen::ConfirmInstall));
    let effective_allow_uninstall = parsed
        .allow_uninstall_override
        .unwrap_or(ctx.allow_uninstall && !is_first_time_install);
    let effective_default_os = if is_first_time_install && parsed.default_os_override.is_none() {
        DefaultOsChoice::Stock
    } else {
        ctx.initial_default_os
    };

    let mut state = if parsed.recovery.enabled {
        MenuState::new_recovery(
            version_badge(),
            Some(&ctx.installed_name),
            parsed.recovery.countdown_s,
            ctx.install_policy.is_allowed(),
            effective_allow_uninstall,
        )
    } else {
        MenuState::new_main(
            version_badge(),
            Some(&ctx.installed_name),
            None,
            ctx.install_policy.is_allowed(),
            effective_allow_uninstall,
        )
    };
    state.installed_id = ctx.installed_id.clone();
    state.installed_version = ctx.installed_version.clone();
    state.installed_rootfs_sha256 = ctx.installed_rootfs_sha256.clone();
    state.installed_mzd_boot_sha256 = ctx.installed_mzd_boot_sha256.clone();
    state.is_first_time_install = is_first_time_install;
    state.cancel_exits_to_stock =
        should_cancel_exit_to_stock(is_first_time_install, is_confirm_install_cmdline);
    state.default_os = effective_default_os;
    state.require_scratch_for_uninstall = ctx.require_scratch_for_uninstall;
    state.scratch_media = ctx.initial_scratch;
    state.scratch_issue = parsed.scratch_issue_override;

    let stock_toob_fallback_dst =
        resolve_usb_stock_toob_fallback_dst(ctx.has_stock, is_confirm_install_cmdline);
    let cfg = StandaloneMenuConfig {
        drm_device: parsed.storage.drm_device.clone(),
        probe_ms: parsed.probe_ms,
        skip_hw_probe: false,
        initial_screen: if parsed.recovery.enabled {
            InitialScreen::Menu
        } else {
            parsed.initial_screen
        },
        usb_settle_ms: parsed.usb_settle_ms,
        stock_toob_fallback_dst,
        bench_stdin: parsed.bench_stdin,
        watch_removed_dev: None,
        skip_initial_screen_override: false,
        ..StandaloneMenuConfig::default()
    };
    (state, cfg)
}

pub(crate) fn run_menu(args: &[String]) -> Result<CmdResult, String> {
    let parsed = parse_menu_args(args)?;
    if parsed.show_help {
        print_usage();
        return Ok(CmdResult::ok(String::new()));
    }

    if parsed.check_trigger {
        let (triggered, usb_opt) = check_early_boot_trigger(parsed.probe_ms)?;
        return if triggered {
            let reason = match usb_opt {
                Some(u) => format!("MENU_TRIGGERED: usb={}", u.name),
                None => "MENU_TRIGGERED: back_held".to_string(),
            };
            Ok(CmdResult::ok(reason))
        } else {
            Ok(CmdResult {
                code: ExitCode::from(1),
                output: String::new(),
            })
        };
    }

    let ctx = resolve_menu_context(&parsed);
    if let Some(ref png_path) = parsed.dump.path {
        return run_menu_dump_png(&parsed, ctx, png_path);
    }

    let (mut state, mut cfg) = build_live_menu_state(&parsed, &ctx);
    let stock_toob = ctx.stock_toob;
    loop {
        let boot1_for_cb = parsed.storage.boot1_path.clone();
        let allow_regular_boot1 = parsed.storage.allow_regular_boot1;
        // Keep `outcome` alive across `execute_standalone_menu_action` so any active USB mountpoint
        // (for TryUsb / InstallUsb) and progress DRM scanout stay intact until action execution ends!
        let outcome = run_standalone_menu(&mut state, &cfg, move |choice| {
            persist_default_os_to_mzb1(&boot1_for_cb, allow_regular_boot1, choice)
        })?;
        let action = outcome.action.clone();
        let effective_stock_toob = outcome
            .recovered_stock_toob
            .as_deref()
            .unwrap_or(&stock_toob)
            .to_path_buf();
        let installed_base_name = state.installed_base_name().to_string();
        let res = execute_standalone_menu_action(
            action.clone(),
            &installed_base_name,
            &effective_stock_toob,
            &parsed.storage.carrier_bin,
            &parsed.storage.option_a2_bin,
            outcome.scratch_dev.as_deref(),
        );
        match res {
            Ok(cmd_res) => return Ok(cmd_res),
            Err(err_msg) => {
                eprintln!("MZD_BOOT_ACTION_ERROR: {err_msg}");
                drop(outcome);
                let err_kind = match action {
                    MenuAction::UninstallStock => ErrorScreenKind::RestoreFailedPreWrite,
                    MenuAction::InstallUsb(_) if state.is_same_os_upgrade() => {
                        ErrorScreenKind::UpdateFailedPreWrite
                    }
                    _ => ErrorScreenKind::InstallFailedPreWrite,
                };
                state.screen = Screen::Error {
                    kind: err_kind,
                    can_return_to_menu: true,
                };
                cfg.skip_initial_screen_override = true;
            }
        }
    }
}

pub(crate) fn build_uninstall_carrier_args(
    stock_toob: &Path,
    option_a2_bin: &Path,
    installed_name: &str,
    scratch_dev: Option<&Path>,
) -> Vec<String> {
    let mut args = vec![
        "kexec-stock".to_string(),
        "--ffx00-image".to_string(),
        stock_toob.to_string_lossy().into_owned(),
        "--flash-helper-action".to_string(),
        "path-a-uninstall".to_string(),
        "--option-a2-bin".to_string(),
        option_a2_bin.to_string_lossy().into_owned(),
        "--os-name".to_string(),
        installed_name.to_string(),
    ];
    if let Some(dev) = scratch_dev {
        args.push("--scratch-dev".to_string());
        args.push(dev.to_string_lossy().into_owned());
    }
    args
}

fn try_force_reboot() -> bool {
    let _ = Command::new("sync").status();
    Command::new("/bin/busybox")
        .args(["reboot", "-f"])
        .status()
        .is_ok_and(|s| s.success())
        || Command::new("/sbin/reboot")
            .arg("-f")
            .status()
            .is_ok_and(|s| s.success())
}

fn execute_standalone_menu_action(
    action: MenuAction,
    installed_name: &str,
    stock_toob: &Path,
    carrier_bin: &Path,
    option_a2_bin: &Path,
    scratch_dev: Option<&Path>,
) -> Result<CmdResult, String> {
    match action {
        MenuAction::None
        | MenuAction::BootInstalled
        | MenuAction::Dismiss
        | MenuAction::PersistDefaultOs(_) => {
            Ok(CmdResult::ok("MENU_ACTION: boot_installed".to_string()))
        }
        MenuAction::Preempted => Ok(CmdResult {
            code: ExitCode::from(12),
            output: "MENU_ACTION: preempted".to_string(),
        }),
        MenuAction::Restart => {
            sync_filesystems();
            if try_force_reboot() {
                Ok(CmdResult::ok("MENU_ACTION: restart".to_string()))
            } else {
                Err("restart command failed".to_string())
            }
        }
        MenuAction::BootStock => {
            if !stock_toob.is_file() {
                if !Path::new("/dev/mmcblk0p4").exists() {
                    // Bone-Stock USB handoff canceled without a cached Stock TOOB snapshot: a clean
                    // hardware reboot boots Bone-Stock Mazda Connect directly from `/dev/ffx00`.
                    if try_force_reboot() {
                        return Ok(CmdResult::ok("MENU_ACTION: boot_stock_reboot".to_string()));
                    }
                } else {
                    // Two-Stage car missing stock TOOB snapshot: return cleanly rather than trapping.
                    return Ok(CmdResult::ok("MENU_ACTION: boot_installed".to_string()));
                }
            }
            let plan = plan_stock_kexec_from_toob_file(stock_toob).map_err(|e| e.to_string())?;
            let mut transport = native_kexec_transport();
            execute_kexec_plan(&plan, transport.as_mut(), false).map_err(|e| e.to_string())?;
            Ok(CmdResult::ok("MENU_ACTION: boot_stock".to_string()))
        }
        MenuAction::TryUsb(usb) => {
            let opts = LiveUsbOptions {
                usb_dir: Some(usb.bundle_dir),
                cmdline_path: PathBuf::from("/dev/null"),
                stock_toob_path: stock_toob.to_path_buf(),
                probe_evdev: false,
                ..LiveUsbOptions::default()
            };
            let mut transport = native_kexec_transport();
            let outcome =
                run_live_usb_override(&opts, transport.as_mut()).map_err(|e| e.to_string())?;
            if matches!(outcome, LiveUsbOutcome::DeferredOnReverse { .. }) {
                return Ok(CmdResult {
                    code: ExitCode::from(EXIT_DEFERRED_ON_REVERSE),
                    output: "MENU_ACTION: deferred_on_reverse".to_string(),
                });
            }
            Ok(CmdResult::ok("MENU_ACTION: try_usb".to_string()))
        }
        MenuAction::InstallUsb(_) => Err(
            "Install and update run exclusively from Stage 2 mzd-boot (Boot Options -> Install)"
                .to_string(),
        ),
        MenuAction::UninstallStock => {
            if !Path::new("/dev/mmcblk0p4").exists() {
                return Err(
                    "Refusing restore: Two-Stage /dev/mmcblk0p4 not present (legacy Split-TOOB retired)"
                        .to_string(),
                );
            }
            let args = build_uninstall_carrier_args(
                stock_toob,
                option_a2_bin,
                installed_name,
                scratch_dev,
            );
            let status = Command::new(carrier_bin)
                .args(&args)
                .status()
                .map_err(|e| format!("spawn {}: {e}", carrier_bin.display()))?;
            if !status.success() {
                return Err(format!(
                    "carrier uninstall kexec failed with status {status}"
                ));
            }
            Ok(CmdResult::ok("MENU_ACTION: uninstall_stock".to_string()))
        }
    }
}
