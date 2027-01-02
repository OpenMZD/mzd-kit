// SPDX-License-Identifier: GPL-3.0-or-later
//! Offline `--dump-png` preview renderer for `mzd-boot menu`.
//!
//! Interactive Linux 7 `mzd-boot menu` is retired: all live boot-menu, install, update, and
//! factory-restore flows run exclusively inside Pure-Stock-`3.0.35` Stage 2 `/mzd-boot`.

#![forbid(unsafe_code)]

use crate::{
    parse_u64_flag, print_usage, read_installed_os_name_and_version, require_str, version_badge,
    CmdResult,
};
use mzd_boot_layout::os_meta::load_os_meta;
use mzd_boot_menu::png::write_xrgb8888_png;
use mzd_boot_menu::render::{render_menu, Canvas, SCREEN_H, SCREEN_W};
use mzd_boot_menu::state::{
    sanitize_os_label, sanitize_os_version, CompleteKind, DefaultOsChoice, ErrorScreenKind,
    MenuState, ProgressKind, ReturnScreen, ScratchIssue, ScratchMedia, Screen, UsbBundleInfo,
    UsbPickerIntent, DEFAULT_COMPLETE_AUTO_RESTART_S, DEFAULT_INSTALLED_NAME,
    DEFAULT_RECOVERY_COUNTDOWN_S, DEFAULT_USB_NAME,
};
use std::path::{Path, PathBuf};

struct DumpDisplayOpts {
    media_removed: bool,
    paused: bool,
    first_install: bool,
}

struct MenuDumpArgs {
    dump_png: Option<PathBuf>,
    screen: String,
    focus: usize,
    step: usize,
    pct: Option<u8>,
    eta_secs: Option<u16>,
    countdown_s: u8,
    display: DumpDisplayOpts,
    os_meta_path: Option<PathBuf>,
    installed_id: Option<String>,
    installed_name: Option<String>,
    installed_version: Option<String>,
    installed_rootfs_sha256: Option<String>,
    installed_boot_sha256: Option<String>,
    usb_id: Option<String>,
    usb_name: Option<String>,
    usb_version: Option<String>,
    usb_rootfs_sha256: Option<String>,
    usb_boot_sha256: Option<String>,
    usb_boot_version: Option<String>,
    default_os: DefaultOsChoice,
    scratch_media: Option<ScratchMedia>,
    scratch_issue: Option<ScratchIssue>,
    status_notice: Option<String>,
    error_code: Option<String>,
    error_detail: Option<String>,
    allow_install: bool,
    allow_uninstall: bool,
    show_help: bool,
}

impl Default for MenuDumpArgs {
    fn default() -> Self {
        Self {
            dump_png: None,
            screen: String::from("main"),
            focus: 0,
            step: 1,
            pct: None,
            eta_secs: None,
            countdown_s: DEFAULT_RECOVERY_COUNTDOWN_S,
            display: DumpDisplayOpts {
                media_removed: false,
                paused: false,
                first_install: false,
            },
            os_meta_path: None,
            installed_id: None,
            installed_name: None,
            installed_version: None,
            installed_rootfs_sha256: None,
            installed_boot_sha256: None,
            usb_id: None,
            usb_name: None,
            usb_version: None,
            usb_rootfs_sha256: None,
            usb_boot_sha256: None,
            usb_boot_version: None,
            default_os: DefaultOsChoice::Custom,
            scratch_media: None,
            scratch_issue: None,
            status_notice: None,
            error_code: None,
            error_detail: None,
            allow_install: true,
            allow_uninstall: true,
            show_help: false,
        }
    }
}

fn parse_identity_flag(
    parsed: &mut MenuDumpArgs,
    flag: &str,
    next: Option<&String>,
) -> Result<Option<usize>, String> {
    match flag {
        "--os-meta" => {
            parsed.os_meta_path = Some(PathBuf::from(require_str(flag, next)?));
            Ok(Some(2))
        }
        "--installed-id" => {
            parsed.installed_id = Some(require_str(flag, next)?.to_string());
            Ok(Some(2))
        }
        "--installed-name" => {
            parsed.installed_name = Some(require_str(flag, next)?.to_string());
            Ok(Some(2))
        }
        "--installed-version" => {
            parsed.installed_version = Some(require_str(flag, next)?.to_string());
            Ok(Some(2))
        }
        "--installed-rootfs-sha256" => {
            parsed.installed_rootfs_sha256 = Some(require_str(flag, next)?.to_string());
            Ok(Some(2))
        }
        "--installed-boot-sha256" => {
            parsed.installed_boot_sha256 = Some(require_str(flag, next)?.to_string());
            Ok(Some(2))
        }
        "--first-install" => {
            parsed.display.first_install = true;
            Ok(Some(1))
        }
        "--usb-id" => {
            parsed.usb_id = Some(require_str(flag, next)?.to_string());
            Ok(Some(2))
        }
        "--usb-name" => {
            parsed.usb_name = Some(require_str(flag, next)?.to_string());
            Ok(Some(2))
        }
        "--usb-version" => {
            parsed.usb_version = Some(require_str(flag, next)?.to_string());
            Ok(Some(2))
        }
        "--usb-rootfs-sha256" => {
            parsed.usb_rootfs_sha256 = Some(require_str(flag, next)?.to_string());
            Ok(Some(2))
        }
        "--usb-boot-sha256" => {
            parsed.usb_boot_sha256 = Some(require_str(flag, next)?.to_string());
            Ok(Some(2))
        }
        "--usb-boot-version" => {
            parsed.usb_boot_version = Some(require_str(flag, next)?.to_string());
            Ok(Some(2))
        }
        _ => Ok(None),
    }
}

fn parse_policy_flag(
    parsed: &mut MenuDumpArgs,
    flag: &str,
    next: Option<&String>,
) -> Result<Option<usize>, String> {
    match flag {
        "--default-os" => {
            let raw = require_str(flag, next)?;
            parsed.default_os = match raw {
                "custom" => DefaultOsChoice::Custom,
                "stock" => DefaultOsChoice::Stock,
                other => {
                    return Err(format!(
                        "invalid --default-os '{other}' (expected custom or stock)"
                    ));
                }
            };
            Ok(Some(2))
        }
        "--scratch-ready" => {
            let raw = require_str(flag, next)?;
            parsed.scratch_media = match raw {
                "none" => None,
                "usb" => Some(ScratchMedia::UsbDrive),
                "sd" => Some(ScratchMedia::SdCard),
                other => {
                    return Err(format!(
                        "invalid --scratch-ready '{other}' (expected none, usb, or sd)"
                    ));
                }
            };
            Ok(Some(2))
        }
        "--scratch-issue" => {
            let raw = require_str(flag, next)?;
            parsed.scratch_issue = Some(match raw {
                "exfat-sd" => ScratchIssue::ExfatSd,
                "ntfs-sd" => ScratchIssue::NtfsSd,
                "unformatted-sd" => ScratchIssue::UnformattedSd,
                "low-space-sd" => ScratchIssue::InsufficientSpaceSd,
                "ro-sd" => ScratchIssue::ReadOnlySd,
                other => {
                    return Err(format!(
                        "invalid --scratch-issue '{other}' (expected exfat-sd, ntfs-sd, unformatted-sd, low-space-sd, or ro-sd)"
                    ));
                }
            });
            Ok(Some(2))
        }
        "--status-notice" => {
            parsed.status_notice = Some(require_str(flag, next)?.to_string());
            Ok(Some(2))
        }
        "--error-code" => {
            parsed.error_code = Some(require_str(flag, next)?.to_string());
            Ok(Some(2))
        }
        "--error-detail" => {
            parsed.error_detail = Some(require_str(flag, next)?.to_string());
            Ok(Some(2))
        }
        "--allow-install" => {
            parsed.allow_install = true;
            Ok(Some(1))
        }
        "--no-install" => {
            parsed.allow_install = false;
            Ok(Some(1))
        }
        "--no-uninstall" => {
            parsed.allow_uninstall = false;
            Ok(Some(1))
        }
        _ => Ok(None),
    }
}

fn parse_menu_dump_args(args: &[String]) -> Result<MenuDumpArgs, String> {
    let mut parsed = MenuDumpArgs::default();
    let mut i = 0;
    while i < args.len() {
        let flag = args[i].as_str();
        let next = args.get(i + 1);
        match flag {
            "--dump-png" => {
                parsed.dump_png = Some(PathBuf::from(require_str(flag, next)?));
                i += 2;
            }
            "--screen" => {
                parsed.screen = require_str(flag, next)?.to_string();
                i += 2;
            }
            "--focus" => {
                parsed.focus = parse_u64_flag(flag, next)? as usize;
                i += 2;
            }
            "--step" => {
                parsed.step = parse_u64_flag(flag, next)? as usize;
                i += 2;
            }
            "--pct" => {
                parsed.pct = Some(parse_u64_flag(flag, next)?.min(100) as u8);
                i += 2;
            }
            "--eta-secs" => {
                parsed.eta_secs = Some(parse_u64_flag(flag, next)?.min(u16::MAX as u64) as u16);
                i += 2;
            }
            "--countdown" => {
                parsed.countdown_s = parse_u64_flag(flag, next)?.clamp(1, 99) as u8;
                i += 2;
            }
            "--paused" => {
                parsed.display.paused = true;
                i += 1;
            }
            "--media-removed" => {
                parsed.display.media_removed = true;
                i += 1;
            }
            "-h" | "--help" => {
                parsed.show_help = true;
                return Ok(parsed);
            }
            _ => {
                if let Some(step) = parse_identity_flag(&mut parsed, flag, next)? {
                    i += step;
                } else if let Some(step) = parse_policy_flag(&mut parsed, flag, next)? {
                    i += step;
                } else {
                    return Err(format!("unknown flag '{flag}'"));
                }
            }
        }
    }
    Ok(parsed)
}

fn preview_error_code(raw: Option<&str>, fallback: &'static str) -> &'static str {
    match raw.map(str::trim) {
        Some("E-INS-SCRATCH") => "E-INS-SCRATCH",
        Some("E-INS-TWOS") => "E-INS-TWOS",
        Some("E-INS-VIP") => "E-INS-VIP",
        Some("E-INS-PREFLIGHT") => "E-INS-PREFLIGHT",
        Some("E-INS-ROOTFS") => "E-INS-ROOTFS",
        Some("E-INS-MOUNT") => "E-INS-MOUNT",
        Some("E-INS-EXEC") => "E-INS-EXEC",
        Some("E-UPD-ROOTFS") => "E-UPD-ROOTFS",
        Some("E-UPD-VIP") => "E-UPD-VIP",
        Some("E-UPD-MZB1") => "E-UPD-MZB1",
        Some("E-UPD-P3RW") => "E-UPD-P3RW",
        Some("E-UPD-VERIFY") => "E-UPD-VERIFY",
        Some("E-UPD-EXTRACT") => "E-UPD-EXTRACT",
        Some("E-UPD-STAGE") => "E-UPD-STAGE",
        Some("E-UPD-STAGED-MISSING") => "E-UPD-STAGED-MISSING",
        Some("E-UPD-RESUME") => "E-UPD-RESUME",
        Some("E-RST-SCRATCH") => "E-RST-SCRATCH",
        Some("E-RST-VIP") => "E-RST-VIP",
        Some("E-RST-MOUNT") => "E-RST-MOUNT",
        Some("E-RST-EXEC") => "E-RST-EXEC",
        Some("E-BOOT-OS") => "E-BOOT-OS",
        Some("E-BOOT-STOCK") => "E-BOOT-STOCK",
        Some("E-TRY-USB") => "E-TRY-USB",
        Some("E-BATT-LOW") => "E-BATT-LOW",
        _ => fallback,
    }
}

fn progress_dump_screen(kind: ProgressKind, parsed: &MenuDumpArgs) -> Screen {
    Screen::Progress {
        kind,
        step_idx: parsed.step,
        pct_override: parsed.pct,
        eta_secs_override: parsed.eta_secs,
    }
}

fn resolve_error_dump_screen(parsed: &MenuDumpArgs) -> Option<Screen> {
    let detail = parsed.error_detail.clone().unwrap_or_default();
    let code = |fb| preview_error_code(parsed.error_code.as_deref(), fb);
    let (kind, can_return_to_menu) = match parsed.screen.as_str() {
        "error-install" => (
            ErrorScreenKind::InstallFailedPreWrite {
                code: code("E-INS-PREFLIGHT"),
                detail,
            },
            true,
        ),
        "error-update" => (
            ErrorScreenKind::UpdateFailedPreWrite {
                code: code("E-UPD-ROOTFS"),
                detail,
            },
            true,
        ),
        "error-restore" => (
            ErrorScreenKind::RestoreFailedPreWrite {
                code: code("E-RST-SCRATCH"),
                detail,
            },
            true,
        ),
        "error-recovery" => (
            ErrorScreenKind::RecoverySafeToResume {
                code: code("E-UPD-STAGE"),
                detail,
            },
            false,
        ),
        "error-battery" => (
            ErrorScreenKind::LowBatteryPreWrite {
                code: code("E-BATT-LOW"),
                detail,
            },
            true,
        ),
        _ => return None,
    };
    Some(Screen::Error {
        kind,
        can_return_to_menu,
    })
}

fn sample_picker_bundles(primary: UsbBundleInfo) -> Vec<UsbBundleInfo> {
    let second = UsbBundleInfo {
        bundle_path: PathBuf::from("/mnt/usb/openlinux-1.2.0.mzd"),
        id: Some("openlinux".to_string()),
        name: "OpenLinux".to_string(),
        version: Some("1.2.0".to_string()),
        kernel_sha256: "11".repeat(32),
        dtb_sha256: "33".repeat(32),
        initramfs_sha256: Some("44".repeat(32)),
        two_stage: None,
        cmdline: None,
        bundled_mzd_boot_sha256: None,
        bundled_mzd_boot_version: None,
        install_tips: Vec::new(),
        rootfs_install_error: None,
    };
    let third = UsbBundleInfo {
        bundle_path: PathBuf::from("/mnt/usb/diagos-0.9.0.mzd"),
        id: Some("diagos".to_string()),
        name: "DiagOS".to_string(),
        version: Some("0.9.0".to_string()),
        kernel_sha256: "55".repeat(32),
        dtb_sha256: "66".repeat(32),
        initramfs_sha256: Some("77".repeat(32)),
        two_stage: None,
        cmdline: None,
        bundled_mzd_boot_sha256: None,
        bundled_mzd_boot_version: None,
        install_tips: Vec::new(),
        rootfs_install_error: None,
    };
    vec![primary, second, third]
}

fn resolve_dump_screen(
    parsed: &MenuDumpArgs,
    dummy_usb: UsbBundleInfo,
) -> Result<(Screen, Vec<UsbBundleInfo>), String> {
    if let Some(err_screen) = resolve_error_dump_screen(parsed) {
        return Ok((err_screen, Vec::new()));
    }
    let f = parsed.focus;
    let mr = parsed.display.media_removed;
    let res = match parsed.screen.as_str() {
        "main" => (Screen::Main { focus: f }, Vec::new()),
        "recovery" => (
            Screen::Recovery {
                focus: f,
                countdown_s: parsed.countdown_s,
                paused: parsed.display.paused,
            },
            Vec::new(),
        ),
        "usb" => (Screen::MainWithUsb { focus: f }, vec![dummy_usb]),
        "usb-picker" => (
            Screen::UsbPicker {
                focus: f,
                intent: UsbPickerIntent::Install,
                return_to: ReturnScreen::MainWithUsb,
            },
            sample_picker_bundles(dummy_usb),
        ),
        "confirm-uninstall" => (
            Screen::ConfirmUninstall {
                focus: f,
                return_to: ReturnScreen::Main,
            },
            Vec::new(),
        ),
        "confirm-install" => (
            Screen::ConfirmInstall {
                focus: f,
                return_to: ReturnScreen::MainWithUsb,
            },
            vec![dummy_usb],
        ),
        "popup" => (Screen::ParkedPopup { focus: f }, vec![dummy_usb]),
        "first-install" => (
            progress_dump_screen(ProgressKind::FirstTimeInstall, parsed),
            vec![dummy_usb],
        ),
        "installing" => (
            progress_dump_screen(ProgressKind::Installing, parsed),
            vec![dummy_usb],
        ),
        "upgrading" => (
            progress_dump_screen(ProgressKind::Upgrading, parsed),
            vec![dummy_usb],
        ),
        "uninstalling" => (
            progress_dump_screen(ProgressKind::Uninstalling, parsed),
            Vec::new(),
        ),
        "complete-install" => (
            Screen::ActionComplete {
                kind: CompleteKind::Install,
                media_removed: mr,
                auto_restart_s: Some(DEFAULT_COMPLETE_AUTO_RESTART_S),
            },
            Vec::new(),
        ),
        "complete-update" => (
            Screen::ActionComplete {
                kind: CompleteKind::Update,
                media_removed: mr,
                auto_restart_s: Some(DEFAULT_COMPLETE_AUTO_RESTART_S),
            },
            Vec::new(),
        ),
        "complete-restore" => (
            Screen::ActionComplete {
                kind: CompleteKind::Restore,
                media_removed: mr,
                auto_restart_s: None,
            },
            Vec::new(),
        ),
        other => {
            return Err(format!(
                "unknown --screen '{other}' (expected main, recovery, usb, usb-picker, confirm-uninstall, confirm-install, popup, first-install, installing, upgrading, uninstalling, complete-install, complete-update, complete-restore, error-install, error-update, error-restore, error-recovery, or error-battery)"
            ));
        }
    };
    Ok(res)
}

fn render_dump_png(parsed: &MenuDumpArgs, png_path: &Path) -> Result<CmdResult, String> {
    let loaded_os_meta = parsed
        .os_meta_path
        .as_deref()
        .and_then(|p| load_os_meta(p).ok());
    let installed_id = parsed
        .installed_id
        .clone()
        .or_else(|| loaded_os_meta.as_ref().and_then(|m| m.id.clone()));
    let installed_rootfs_sha256 = parsed.installed_rootfs_sha256.clone().or_else(|| {
        loaded_os_meta
            .as_ref()
            .and_then(|m| m.rootfs_tar_sha256.clone())
    });
    let (installed_name, installed_version) = if parsed.installed_name.is_some() {
        read_installed_os_name_and_version(
            parsed.installed_name.as_deref(),
            parsed.installed_version.as_deref(),
        )
    } else if let Some(ref meta) = loaded_os_meta {
        let base = sanitize_os_label(Some(&meta.name), DEFAULT_INSTALLED_NAME);
        let ver = sanitize_os_version(
            parsed
                .installed_version
                .as_deref()
                .or(meta.version.as_deref()),
        );
        (base, ver)
    } else {
        read_installed_os_name_and_version(None, parsed.installed_version.as_deref())
    };

    let usb_name = sanitize_os_label(parsed.usb_name.as_deref(), DEFAULT_USB_NAME);
    let usb_ver = sanitize_os_version(parsed.usb_version.as_deref());
    let dummy_usb = UsbBundleInfo {
        bundle_path: PathBuf::from("/mnt/usb/myos.mzd"),
        id: parsed.usb_id.clone(),
        name: usb_name,
        version: usb_ver,
        kernel_sha256: "00".repeat(32),
        dtb_sha256: "22".repeat(32),
        initramfs_sha256: parsed.usb_rootfs_sha256.clone(),
        two_stage: None,
        cmdline: None,
        bundled_mzd_boot_sha256: parsed.usb_boot_sha256.clone(),
        bundled_mzd_boot_version: sanitize_os_version(parsed.usb_boot_version.as_deref()),
        install_tips: Vec::new(),
        rootfs_install_error: None,
    };
    let (screen, usb_bundles) = resolve_dump_screen(parsed, dummy_usb)?;
    let mut state = MenuState::new_main(
        version_badge(),
        Some(&installed_name),
        None,
        parsed.allow_install,
        parsed.allow_uninstall,
    );
    state.set_usb_bundles(usb_bundles);
    state.installed_id = installed_id;
    state.installed_version = installed_version;
    state.installed_rootfs_sha256 = installed_rootfs_sha256;
    state.installed_mzd_boot_sha256 = parsed.installed_boot_sha256.clone();
    state.is_first_time_install = parsed.display.first_install;
    state.default_os = parsed.default_os;
    state.require_scratch_for_uninstall = true;
    state.scratch_media = parsed.scratch_media;
    state.scratch_issue = parsed.scratch_issue;
    state.status_notice = parsed.status_notice.clone();
    state.screen = screen;
    let mut canvas = Canvas::new();
    render_menu(&state, &mut canvas);
    write_xrgb8888_png(png_path, &canvas.pixels, SCREEN_W as u32, SCREEN_H as u32)
        .map_err(|e| format!("write PNG {}: {e}", png_path.display()))?;
    Ok(CmdResult::ok(format!(
        "DUMP_PNG_OK: screen={} path={}",
        parsed.screen,
        png_path.display()
    )))
}

pub(crate) fn run_menu_dump_png_cli(args: &[String]) -> Result<CmdResult, String> {
    let parsed = parse_menu_dump_args(args)?;
    if parsed.show_help {
        print_usage();
        return Ok(CmdResult::ok(String::new()));
    }
    let Some(ref png_path) = parsed.dump_png else {
        return Err(
            "interactive Linux 7 'mzd-boot menu' is retired; live boot menu runs in Stage 2 /mzd-boot (pass --dump-png <PATH> for offline preview)"
                .to_string(),
        );
    };
    render_dump_png(&parsed, png_path)
}
