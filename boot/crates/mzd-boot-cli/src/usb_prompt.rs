// SPDX-License-Identifier: GPL-3.0-or-later
//! Hosted `mzd-boot usb-prompt` (`--stdin-keys --no-hw-io`) subcommand.

#![forbid(unsafe_code)]

use crate::{
    print_usage, read_installed_os_name_and_version, require_str, resolve_stock_toob_default,
    version_badge, CmdResult,
};
use mzd_boot_kexec::kexec::{verify_os_bundle, VerifiedBundleReport, DEFAULT_STOCK_TOOB_PATH};
use mzd_boot_menu::hw_linux::{
    load_optional_install_tips, run_hosted_usb_prompt, HostedPromptConfig,
};
use mzd_boot_menu::png::write_xrgb8888_png;
use mzd_boot_menu::render::{render_menu, Canvas, SCREEN_H, SCREEN_W};
use mzd_boot_menu::state::{
    sanitize_os_label, sanitize_os_version, MenuState, TwoStageBundleInfo, UsbBundleInfo,
    DEFAULT_USB_NAME,
};
use std::path::{Path, PathBuf};
use std::process::ExitCode;

struct UsbPromptCliArgs {
    bundle_dir: Option<PathBuf>,
    stdin_keys: bool,
    no_hw_io: bool,
    headless: bool,
    os_name_arg: Option<String>,
    os_ver_arg: Option<String>,
    installed_name_arg: Option<String>,
    installed_ver_arg: Option<String>,
    stock_toob: PathBuf,
    drm_device: Option<PathBuf>,
    allow_install_override: Option<bool>,
    dump_png: Option<PathBuf>,
    show_help: bool,
}

fn parse_usb_prompt_args(args: &[String]) -> Result<UsbPromptCliArgs, String> {
    let mut parsed = UsbPromptCliArgs {
        bundle_dir: None,
        stdin_keys: false,
        no_hw_io: false,
        headless: false,
        os_name_arg: None,
        os_ver_arg: None,
        installed_name_arg: None,
        installed_ver_arg: None,
        stock_toob: PathBuf::from(DEFAULT_STOCK_TOOB_PATH),
        drm_device: None,
        allow_install_override: None,
        dump_png: None,
        show_help: false,
    };

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--bundle-dir" => {
                parsed.bundle_dir =
                    Some(PathBuf::from(require_str("--bundle-dir", args.get(i + 1))?));
                i += 2;
            }
            "--stdin-keys" => {
                parsed.stdin_keys = true;
                i += 1;
            }
            "--no-hw-io" => {
                parsed.no_hw_io = true;
                i += 1;
            }
            "--headless" => {
                parsed.headless = true;
                i += 1;
            }
            "--os-name" => {
                parsed.os_name_arg = Some(require_str("--os-name", args.get(i + 1))?.to_string());
                i += 2;
            }
            "--os-version" => {
                parsed.os_ver_arg = Some(require_str("--os-version", args.get(i + 1))?.to_string());
                i += 2;
            }
            "--installed-name" => {
                parsed.installed_name_arg =
                    Some(require_str("--installed-name", args.get(i + 1))?.to_string());
                i += 2;
            }
            "--installed-version" => {
                parsed.installed_ver_arg =
                    Some(require_str("--installed-version", args.get(i + 1))?.to_string());
                i += 2;
            }
            "--stock-toob" => {
                parsed.stock_toob = PathBuf::from(require_str("--stock-toob", args.get(i + 1))?);
                i += 2;
            }
            "--drm-device" => {
                parsed.drm_device =
                    Some(PathBuf::from(require_str("--drm-device", args.get(i + 1))?));
                i += 2;
            }
            "--allow-install" => {
                parsed.allow_install_override = Some(true);
                i += 1;
            }
            "--no-install" => {
                parsed.allow_install_override = Some(false);
                i += 1;
            }
            "--dump-png" => {
                parsed.dump_png = Some(PathBuf::from(require_str("--dump-png", args.get(i + 1))?));
                i += 2;
            }
            "-h" | "--help" => {
                parsed.show_help = true;
                return Ok(parsed);
            }
            other => return Err(format!("unknown flag '{other}'")),
        }
    }
    Ok(parsed)
}

fn build_usb_bundle_from_report(
    dir: &Path,
    report: VerifiedBundleReport,
    os_name_arg: Option<&str>,
    os_ver_arg: Option<&str>,
) -> UsbBundleInfo {
    let usb_name = sanitize_os_label(os_name_arg.or(Some(report.name.as_str())), DEFAULT_USB_NAME);
    let usb_ver = sanitize_os_version(os_ver_arg.or(report.version.as_deref()));
    let two_stage = match (
        report.stage1_bin_path,
        report.stage1_bin_sha256,
        report.stage1_version,
        report.stage2_overlay_path,
        report.stage2_overlay_sha256,
    ) {
        (Some(s1_rel), Some(s1_sha), Some(s1_ver), Some(s2_rel), Some(s2_sha)) => {
            Some(TwoStageBundleInfo {
                stage1_bin_path: dir.join(s1_rel),
                stage1_bin_sha256: s1_sha,
                stage1_version: s1_ver,
                stage2_overlay_path: dir.join(s2_rel),
                stage2_overlay_sha256: s2_sha,
                slot_initramfs_path: report.slot_initramfs_path.map(|p| dir.join(p)),
                slot_initramfs_sha256: report.slot_initramfs_sha256,
            })
        }
        _ => None,
    };
    UsbBundleInfo {
        bundle_dir: dir.to_path_buf(),
        id: report.id,
        name: usb_name,
        version: usb_ver,
        kernel_path: dir.join(&report.kernel_path),
        kernel_sha256: report.kernel_sha256.to_string(),
        dtb_path: dir.join(&report.dtb_path),
        dtb_sha256: report.dtb_sha256.to_string(),
        initramfs_path: report.initramfs_path.map(|p| dir.join(p)),
        initramfs_sha256: report.initramfs_sha256.map(|d| d.to_string()),
        two_stage,
        rootfs_tar_sha256: report.rootfs_tar_sha256,
        cmdline: report.cmdline,
        bundled_mzd_boot_sha256: report.mzd_boot_payload_sha256,
        bundled_mzd_boot_version: report.mzd_boot_version,
        install_tips: load_optional_install_tips(dir),
    }
}

pub(crate) fn run_usb_prompt(args: &[String]) -> Result<CmdResult, String> {
    let parsed = parse_usb_prompt_args(args)?;
    if parsed.show_help {
        print_usage();
        return Ok(CmdResult::ok(String::new()));
    }

    let dir = parsed
        .bundle_dir
        .ok_or_else(|| "usb-prompt requires --bundle-dir <DIR>".to_string())?;
    let report = verify_os_bundle(&dir).map_err(|e| e.to_string())?;
    let (installed_name, installed_version) = read_installed_os_name_and_version(
        parsed.installed_name_arg.as_deref(),
        parsed.installed_ver_arg.as_deref(),
    );
    let stock_toob = resolve_stock_toob_default(&parsed.stock_toob);
    let allow_install = parsed
        .allow_install_override
        .unwrap_or_else(|| stock_toob.is_file());
    let usb = build_usb_bundle_from_report(
        &dir,
        report,
        parsed.os_name_arg.as_deref(),
        parsed.os_ver_arg.as_deref(),
    );

    let mut state =
        MenuState::new_parked_popup(version_badge(), Some(&installed_name), usb, allow_install);
    state.installed_version = installed_version;

    if let Some(png_path) = parsed.dump_png {
        let mut canvas = Canvas::new();
        render_menu(&state, &mut canvas);
        write_xrgb8888_png(&png_path, &canvas.pixels, SCREEN_W as u32, SCREEN_H as u32)
            .map_err(|e| format!("write PNG {}: {e}", png_path.display()))?;
        return Ok(CmdResult::ok(format!(
            "DUMP_PNG_OK: screen=popup path={}",
            png_path.display()
        )));
    }

    if !parsed.stdin_keys || !parsed.no_hw_io {
        return Err(
            "usb-prompt requires `--stdin-keys --no-hw-io` (hosted mode leaves SPI/WDI/LVDS exclusively to the caller)".to_string(),
        );
    }

    let code = run_hosted_usb_prompt(
        &mut state,
        &HostedPromptConfig {
            drm_device: parsed.drm_device,
            headless: parsed.headless,
        },
    )?;
    Ok(CmdResult {
        code: ExitCode::from(code),
        output: String::new(),
    })
}
