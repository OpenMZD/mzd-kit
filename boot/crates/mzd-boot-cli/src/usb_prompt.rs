// SPDX-License-Identifier: GPL-3.0-or-later
//! Hosted `mzd-boot usb-prompt` (`--stdin-keys --no-hw-io`) subcommand.

#![forbid(unsafe_code)]

use crate::{
    print_usage, read_installed_os_name_and_version, require_str, version_badge, CmdResult,
};
use mzd_boot_kexec::kexec::MzdBundleReader;
use mzd_boot_menu::hw_linux::{run_hosted_usb_prompt, HostedPromptConfig};
use mzd_boot_menu::png::write_xrgb8888_png;
use mzd_boot_menu::render::{render_menu, Canvas, SCREEN_H, SCREEN_W};
use mzd_boot_menu::state::{
    sanitize_os_label, sanitize_os_version, MenuState, UsbBundleInfo, DEFAULT_USB_NAME,
};
use std::path::PathBuf;
use std::process::ExitCode;

#[derive(Clone, Copy)]
enum InstallOption {
    Denied,
    Allowed,
}

struct UsbPromptCliArgs {
    bundle: Option<PathBuf>,
    stdin_keys: bool,
    no_hw_io: bool,
    headless: bool,
    os_name_arg: Option<String>,
    os_ver_arg: Option<String>,
    installed_name_arg: Option<String>,
    installed_ver_arg: Option<String>,
    drm_device: Option<PathBuf>,
    install_opt: InstallOption,
    dump_png: Option<PathBuf>,
    show_help: bool,
}

fn parse_usb_prompt_args(args: &[String]) -> Result<UsbPromptCliArgs, String> {
    let mut parsed = UsbPromptCliArgs {
        bundle: None,
        stdin_keys: false,
        no_hw_io: false,
        headless: false,
        os_name_arg: None,
        os_ver_arg: None,
        installed_name_arg: None,
        installed_ver_arg: None,
        drm_device: None,
        install_opt: InstallOption::Denied,
        dump_png: None,
        show_help: false,
    };

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--bundle" => {
                parsed.bundle = Some(PathBuf::from(require_str("--bundle", args.get(i + 1))?));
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
            "--drm-device" => {
                parsed.drm_device =
                    Some(PathBuf::from(require_str("--drm-device", args.get(i + 1))?));
                i += 2;
            }
            "--allow-install" => {
                parsed.install_opt = InstallOption::Allowed;
                i += 1;
            }
            "--no-install" => {
                parsed.install_opt = InstallOption::Denied;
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

pub(crate) fn run_usb_prompt(args: &[String]) -> Result<CmdResult, String> {
    let parsed = parse_usb_prompt_args(args)?;
    if parsed.show_help {
        print_usage();
        return Ok(CmdResult::ok(String::new()));
    }

    let bundle_path = parsed
        .bundle
        .ok_or_else(|| "usb-prompt requires --bundle <FILE.mzd>".to_string())?;
    // Open & validate `.mzd` ZIP structure + `manifest.toml` schema v2 in < 1 ms without
    // re-hashing 30–64 MiB of payload bytes over USB 2.0 (`mzdd` already ran `verify-bundle`
    // before spawning `usb-prompt`, and `live-usb-boot` / Stage 2 re-verify before execution).
    let reader = MzdBundleReader::open(&bundle_path).map_err(|e| e.to_string())?;
    let manifest = reader.manifest();
    let (installed_name, installed_version) = read_installed_os_name_and_version(
        parsed.installed_name_arg.as_deref(),
        parsed.installed_ver_arg.as_deref(),
    );
    let usb = UsbBundleInfo {
        bundle_path,
        id: manifest.id.clone(),
        name: parsed.os_name_arg.as_deref().map_or_else(
            || manifest.name.clone(),
            |name| sanitize_os_label(Some(name), DEFAULT_USB_NAME),
        ),
        version: parsed.os_ver_arg.as_deref().map_or_else(
            || manifest.version.clone(),
            |v| sanitize_os_version(Some(v)),
        ),
        kernel_sha256: manifest.sha256.kernel.to_hex(),
        dtb_sha256: manifest.sha256.dtb.to_hex(),
        initramfs_sha256: manifest.sha256.initramfs.map(|d| d.to_hex()),
        two_stage: None,
        cmdline: manifest.cmdline.clone(),
        bundled_mzd_boot_sha256: manifest.sha256.stage1_bin.map(|d| d.to_hex()),
        bundled_mzd_boot_version: manifest.mzd_boot_version.clone(),
        install_tips: manifest.install_tips.clone(),
        rootfs_install_error: None,
    };

    let mut state = MenuState::new_parked_popup(
        version_badge(),
        Some(&installed_name),
        usb,
        matches!(parsed.install_opt, InstallOption::Allowed),
    );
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
