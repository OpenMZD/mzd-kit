// SPDX-License-Identifier: GPL-3.0-or-later
//! Typed argument groups and parser for `mzd-boot menu`.

#![forbid(unsafe_code)]

use crate::{parse_u64_flag, require_str};
use mzd_boot_kexec::kexec::DEFAULT_STOCK_TOOB_PATH;
use mzd_boot_layout::mzb1_io::DEFAULT_BOOT1_DEV;
use mzd_boot_menu::hw_linux::DEFAULT_USB_SETTLE_MS;
use mzd_boot_menu::state::{
    DefaultOsChoice, InitialScreen, ScratchIssue, ScratchMedia, DEFAULT_RECOVERY_COUNTDOWN_S,
};
use std::path::PathBuf;

pub(crate) struct RecoveryCliArgs {
    pub(crate) enabled: bool,
    pub(crate) countdown_s: u8,
    pub(crate) paused: bool,
}

pub(crate) struct InstalledOsOverrides {
    pub(crate) id: Option<String>,
    pub(crate) name: Option<String>,
    pub(crate) version: Option<String>,
    pub(crate) rootfs_sha256: Option<String>,
    pub(crate) boot_sha256: Option<String>,
    pub(crate) first_install: bool,
}

pub(crate) struct UsbOsOverrides {
    pub(crate) id: Option<String>,
    pub(crate) name: Option<String>,
    pub(crate) version: Option<String>,
    pub(crate) rootfs_sha256: Option<String>,
    pub(crate) boot_sha256: Option<String>,
    pub(crate) boot_version: Option<String>,
}

pub(crate) struct MenuStoragePaths {
    pub(crate) os_meta_path: Option<PathBuf>,
    pub(crate) boot1_path: PathBuf,
    pub(crate) allow_regular_boot1: bool,
    pub(crate) no_scratch_gate: bool,
    pub(crate) stock_toob: PathBuf,
    pub(crate) carrier_bin: PathBuf,
    pub(crate) option_a2_bin: PathBuf,
    pub(crate) drm_device: Option<PathBuf>,
}

pub(crate) struct DumpPngArgs {
    pub(crate) path: Option<PathBuf>,
    pub(crate) screen: String,
    pub(crate) focus: usize,
    pub(crate) step: usize,
    pub(crate) pct: Option<u8>,
    pub(crate) eta_secs: Option<u16>,
    pub(crate) media_removed: bool,
}

pub(crate) struct MenuCliArgs {
    pub(crate) check_trigger: bool,
    pub(crate) probe_ms: u64,
    pub(crate) initial_screen: InitialScreen,
    pub(crate) usb_settle_ms: u64,
    pub(crate) bench_stdin: bool,
    pub(crate) show_help: bool,
    pub(crate) recovery: RecoveryCliArgs,
    pub(crate) installed: InstalledOsOverrides,
    pub(crate) usb: UsbOsOverrides,
    pub(crate) storage: MenuStoragePaths,
    pub(crate) dump: DumpPngArgs,
    pub(crate) default_os_override: Option<DefaultOsChoice>,
    pub(crate) scratch_ready_override: Option<Option<ScratchMedia>>,
    pub(crate) scratch_issue_override: Option<ScratchIssue>,
    pub(crate) status_notice_override: Option<String>,
    pub(crate) allow_install_override: Option<bool>,
    pub(crate) allow_uninstall_override: Option<bool>,
}

impl Default for MenuCliArgs {
    fn default() -> Self {
        Self {
            check_trigger: false,
            probe_ms: 0,
            initial_screen: InitialScreen::Menu,
            usb_settle_ms: DEFAULT_USB_SETTLE_MS,
            bench_stdin: false,
            show_help: false,
            recovery: RecoveryCliArgs {
                enabled: false,
                countdown_s: DEFAULT_RECOVERY_COUNTDOWN_S,
                paused: false,
            },
            installed: InstalledOsOverrides {
                id: None,
                name: None,
                version: None,
                rootfs_sha256: None,
                boot_sha256: None,
                first_install: false,
            },
            usb: UsbOsOverrides {
                id: None,
                name: None,
                version: None,
                rootfs_sha256: None,
                boot_sha256: None,
                boot_version: None,
            },
            storage: MenuStoragePaths {
                os_meta_path: None,
                boot1_path: PathBuf::from(DEFAULT_BOOT1_DEV),
                allow_regular_boot1: false,
                no_scratch_gate: false,
                stock_toob: PathBuf::from(DEFAULT_STOCK_TOOB_PATH),
                carrier_bin: PathBuf::from("/bin/mzd-carrier"),
                option_a2_bin: PathBuf::from("/bin/option-a2-ffx00"),
                drm_device: None,
            },
            dump: DumpPngArgs {
                path: None,
                screen: String::from("main"),
                focus: 0,
                step: 1,
                pct: None,
                eta_secs: None,
                media_removed: false,
            },
            default_os_override: None,
            scratch_ready_override: None,
            scratch_issue_override: None,
            status_notice_override: None,
            allow_install_override: None,
            allow_uninstall_override: None,
        }
    }
}

fn parse_identity_flag(
    parsed: &mut MenuCliArgs,
    flag: &str,
    next: Option<&String>,
) -> Result<Option<usize>, String> {
    match flag {
        "--installed-id" => {
            parsed.installed.id = Some(require_str(flag, next)?.to_string());
            Ok(Some(2))
        }
        "--installed-name" => {
            parsed.installed.name = Some(require_str(flag, next)?.to_string());
            Ok(Some(2))
        }
        "--installed-version" => {
            parsed.installed.version = Some(require_str(flag, next)?.to_string());
            Ok(Some(2))
        }
        "--installed-rootfs-sha256" => {
            parsed.installed.rootfs_sha256 = Some(require_str(flag, next)?.to_string());
            Ok(Some(2))
        }
        "--installed-boot-sha256" => {
            parsed.installed.boot_sha256 = Some(require_str(flag, next)?.to_string());
            Ok(Some(2))
        }
        "--first-install" => {
            parsed.installed.first_install = true;
            Ok(Some(1))
        }
        "--usb-id" => {
            parsed.usb.id = Some(require_str(flag, next)?.to_string());
            Ok(Some(2))
        }
        "--usb-name" => {
            parsed.usb.name = Some(require_str(flag, next)?.to_string());
            Ok(Some(2))
        }
        "--usb-version" => {
            parsed.usb.version = Some(require_str(flag, next)?.to_string());
            Ok(Some(2))
        }
        "--usb-rootfs-sha256" => {
            parsed.usb.rootfs_sha256 = Some(require_str(flag, next)?.to_string());
            Ok(Some(2))
        }
        "--usb-boot-sha256" => {
            parsed.usb.boot_sha256 = Some(require_str(flag, next)?.to_string());
            Ok(Some(2))
        }
        "--usb-boot-version" => {
            parsed.usb.boot_version = Some(require_str(flag, next)?.to_string());
            Ok(Some(2))
        }
        _ => Ok(None),
    }
}

fn parse_storage_and_dump_flag(
    parsed: &mut MenuCliArgs,
    flag: &str,
    next: Option<&String>,
) -> Result<Option<usize>, String> {
    match flag {
        "--os-meta" => {
            parsed.storage.os_meta_path = Some(PathBuf::from(require_str(flag, next)?));
            Ok(Some(2))
        }
        "--boot1" => {
            parsed.storage.boot1_path = PathBuf::from(require_str(flag, next)?);
            Ok(Some(2))
        }
        "--allow-regular-boot1" => {
            parsed.storage.allow_regular_boot1 = true;
            Ok(Some(1))
        }
        "--boot-state" => Err(
            "--boot-state is retired in MZB1 v2 single-slot layout; use --os-meta <PATH>"
                .to_string(),
        ),
        "--no-scratch-gate" => {
            parsed.storage.no_scratch_gate = true;
            Ok(Some(1))
        }
        "--stock-toob" => {
            parsed.storage.stock_toob = PathBuf::from(require_str(flag, next)?);
            Ok(Some(2))
        }
        "--carrier-bin" => {
            parsed.storage.carrier_bin = PathBuf::from(require_str(flag, next)?);
            Ok(Some(2))
        }
        "--option-a2-bin" => {
            parsed.storage.option_a2_bin = PathBuf::from(require_str(flag, next)?);
            Ok(Some(2))
        }
        "--drm-device" => {
            parsed.storage.drm_device = Some(PathBuf::from(require_str(flag, next)?));
            Ok(Some(2))
        }
        "--dump-png" => {
            parsed.dump.path = Some(PathBuf::from(require_str(flag, next)?));
            Ok(Some(2))
        }
        "--screen" => {
            parsed.dump.screen = require_str(flag, next)?.to_string();
            Ok(Some(2))
        }
        "--focus" => {
            parsed.dump.focus = parse_u64_flag(flag, next)? as usize;
            Ok(Some(2))
        }
        "--step" => {
            parsed.dump.step = parse_u64_flag(flag, next)? as usize;
            Ok(Some(2))
        }
        "--pct" => {
            parsed.dump.pct = Some(parse_u64_flag(flag, next)?.min(100) as u8);
            Ok(Some(2))
        }
        "--eta-secs" => {
            parsed.dump.eta_secs = Some(parse_u64_flag(flag, next)?.min(u16::MAX as u64) as u16);
            Ok(Some(2))
        }
        "--media-removed" => {
            parsed.dump.media_removed = true;
            Ok(Some(1))
        }
        _ => Ok(None),
    }
}

fn parse_policy_flag(
    parsed: &mut MenuCliArgs,
    flag: &str,
    next: Option<&String>,
) -> Result<Option<usize>, String> {
    match flag {
        "--default-os" => {
            let raw = require_str(flag, next)?;
            parsed.default_os_override = Some(match raw {
                "custom" => DefaultOsChoice::Custom,
                "stock" => DefaultOsChoice::Stock,
                other => {
                    return Err(format!(
                        "invalid --default-os '{other}' (expected custom or stock)"
                    ));
                }
            });
            Ok(Some(2))
        }
        "--scratch-ready" => {
            let raw = require_str(flag, next)?;
            parsed.scratch_ready_override = Some(match raw {
                "none" => None,
                "usb" => Some(ScratchMedia::UsbDrive),
                "sd" => Some(ScratchMedia::SdCard),
                other => {
                    return Err(format!(
                        "invalid --scratch-ready '{other}' (expected none, usb, or sd)"
                    ));
                }
            });
            Ok(Some(2))
        }
        "--scratch-issue" => {
            let raw = require_str(flag, next)?;
            parsed.scratch_issue_override = Some(match raw {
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
            parsed.status_notice_override = Some(require_str(flag, next)?.to_string());
            Ok(Some(2))
        }
        "--allow-install" => {
            parsed.allow_install_override = Some(true);
            Ok(Some(1))
        }
        "--no-install" => {
            parsed.allow_install_override = Some(false);
            Ok(Some(1))
        }
        "--no-uninstall" => {
            parsed.allow_uninstall_override = Some(false);
            Ok(Some(1))
        }
        _ => Ok(None),
    }
}

pub(crate) fn parse_menu_args(args: &[String]) -> Result<MenuCliArgs, String> {
    let mut parsed = MenuCliArgs::default();
    let mut i = 0;
    while i < args.len() {
        let flag = args[i].as_str();
        let next = args.get(i + 1);
        match flag {
            "--check-trigger" => {
                parsed.check_trigger = true;
                i += 1;
            }
            "--probe-ms" => {
                parsed.probe_ms = parse_u64_flag(flag, next)?;
                i += 2;
            }
            "--initial-screen" => {
                let raw = require_str(flag, next)?;
                parsed.initial_screen = InitialScreen::parse(raw).ok_or_else(|| {
                    format!(
                        "invalid --initial-screen '{raw}' (expected menu, confirm-install, or confirm-restore)"
                    )
                })?;
                i += 2;
            }
            "--usb-settle-ms" => {
                parsed.usb_settle_ms = parse_u64_flag(flag, next)?.min(5_000);
                i += 2;
            }
            "--bench-stdin" => {
                parsed.bench_stdin = true;
                i += 1;
            }
            "--recovery" => {
                parsed.recovery.enabled = true;
                i += 1;
            }
            "--countdown" => {
                parsed.recovery.countdown_s = parse_u64_flag(flag, next)?.clamp(1, 99) as u8;
                i += 2;
            }
            "--paused" => {
                parsed.recovery.paused = true;
                i += 1;
            }
            "-h" | "--help" => {
                parsed.show_help = true;
                return Ok(parsed);
            }
            _ => {
                if let Some(step) = parse_identity_flag(&mut parsed, flag, next)? {
                    i += step;
                } else if let Some(step) = parse_storage_and_dump_flag(&mut parsed, flag, next)? {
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
