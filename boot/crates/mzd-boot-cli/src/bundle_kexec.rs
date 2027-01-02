// SPDX-License-Identifier: GPL-3.0-or-later
//! OS bundle verification, Live-USB kexec override, and Stock Mazda 3.0.35 kexec subcommands.

#![forbid(unsafe_code)]

use crate::{
    json_escape, parse_u64_flag, print_usage, require_str, resolve_stock_toob_default, CmdResult,
    EXIT_DEFERRED_ON_REVERSE,
};
use mzd_boot_kexec::kexec::{
    execute_kexec_plan, native_kexec_transport, plan_stock_kexec_from_toob_file,
    run_live_usb_override, verify_mzd_bundle, KexecPlan, LiveUsbOptions, LiveUsbOutcome,
    VerifiedBundleReport, DEFAULT_STOCK_TOOB_PATH,
};
use std::path::PathBuf;
use std::process::ExitCode;

fn format_kexec_plan(tag: &str, plan: &KexecPlan, json: bool) -> String {
    if json {
        let segs: Vec<String> = plan
            .segments
            .iter()
            .map(|s| {
                format!(
                    "{{\"name\": \"{}\", \"phys\": \"0x{:08x}\", \"bytes\": {}, \"memsz\": {}}}",
                    s.name,
                    s.phys_addr,
                    s.data.len(),
                    s.mem_size
                )
            })
            .collect();
        format!(
            "{{\n\
             \x20 \"status\": \"{}\",\n\
             \x20 \"entry_phys\": \"0x{:08x}\",\n\
             \x20 \"mach_type\": \"0x{:08x}\",\n\
             \x20 \"arg_phys\": \"0x{:08x}\",\n\
             \x20 \"kernel_phys\": \"0x{:08x}\",\n\
             \x20 \"kernel_sha256\": \"{}\",\n\
             \x20 \"segments\": [{}]\n\
             }}",
            json_escape(tag),
            plan.entry_phys,
            plan.mach_type,
            plan.arg_phys,
            plan.kernel_phys,
            plan.kernel_sha256,
            segs.join(", ")
        )
    } else {
        let mut lines = vec![format!(
            "{tag}: entry=0x{:08x} mach=0x{:08x} arg=0x{:08x} kernel=0x{:08x} segments={}",
            plan.entry_phys,
            plan.mach_type,
            plan.arg_phys,
            plan.kernel_phys,
            plan.segments.len()
        )];
        for seg in &plan.segments {
            lines.push(format!(
                "  - {:<16} phys=0x{:08x} bytes={:<10} memsz={}",
                seg.name,
                seg.phys_addr,
                seg.data.len(),
                seg.mem_size
            ));
        }
        lines.join("\n")
    }
}

fn format_opt_str_json(val: Option<&str>) -> String {
    match val {
        Some(s) => format!("\"{}\"", json_escape(s)),
        None => "null".to_string(),
    }
}

fn format_opt_artifact_json<D: std::fmt::Display>(
    path: Option<&PathBuf>,
    bytes: Option<usize>,
    sha: Option<&D>,
) -> String {
    match (path, bytes, sha) {
        (Some(p), Some(b), Some(s)) => format!(
            "{{\"path\": \"{}\", \"bytes\": {b}, \"sha256\": \"{s}\"}}",
            json_escape(&p.display().to_string())
        ),
        _ => "null".to_string(),
    }
}

fn format_bundle_report_json(report: &VerifiedBundleReport) -> String {
    let kexec_module_json = format_opt_artifact_json(
        report.kexec_module_path.as_ref(),
        report.kexec_module_bytes,
        report.kexec_module_sha256.as_ref(),
    );
    let initramfs_json = format_opt_artifact_json(
        report.initramfs_path.as_ref(),
        report.initramfs_bytes,
        report.initramfs_sha256.as_ref(),
    );
    let stage2_overlay_json = format_opt_artifact_json(
        report.stage2_overlay_path.as_ref(),
        report.stage2_overlay_bytes,
        report.stage2_overlay_sha256.as_ref(),
    );
    let slot_initramfs_json = format_opt_artifact_json(
        report.slot_initramfs_path.as_ref(),
        report.slot_initramfs_bytes,
        report.slot_initramfs_sha256.as_ref(),
    );
    let stage1_bin_json = match (
        &report.stage1_bin_path,
        report.stage1_bin_bytes,
        &report.stage1_bin_sha256,
    ) {
        (Some(p), Some(bytes), Some(sha)) => {
            let ver = format_opt_str_json(report.stage1_version.as_deref());
            format!(
                "{{\"path\": \"{}\", \"bytes\": {bytes}, \"sha256\": \"{sha}\", \"version\": {ver}}}",
                json_escape(&p.display().to_string())
            )
        }
        _ => "null".to_string(),
    };
    let dtb_bootargs_json = format_opt_str_json(report.dtb_bootargs.as_deref());
    let cmdline_json = format_opt_str_json(report.cmdline.as_deref());
    let id_json = format_opt_str_json(report.id.as_deref());
    let version_json = format_opt_str_json(report.version.as_deref());
    let rootfs_tar_sha_json = format_opt_str_json(report.rootfs_tar_sha256.as_deref());
    let initramfs_install_error_json =
        format_opt_str_json(report.initramfs_install_error.as_deref());

    format!(
        "{{\n\
         \x20 \"status\": \"BUNDLE_VERIFY_OK\",\n\
         \x20 \"schema\": {},\n\
         \x20 \"id\": {id_json},\n\
         \x20 \"name\": \"{}\",\n\
         \x20 \"version\": {version_json},\n\
         \x20 \"display_name\": \"{}\",\n\
         \x20 \"board\": \"{}\",\n\
         \x20 \"kexec_module\": {kexec_module_json},\n\
         \x20 \"kernel\": {{\"path\": \"{}\", \"bytes\": {}, \"sha256\": \"{}\"}},\n\
         \x20 \"dtb\": {{\"path\": \"{}\", \"bytes\": {}, \"sha256\": \"{}\", \"bootargs\": {dtb_bootargs_json}}},\n\
         \x20 \"initramfs\": {initramfs_json},\n\
         \x20 \"initramfs_install_error\": {initramfs_install_error_json},\n\
         \x20 \"stage1_bin\": {stage1_bin_json},\n\
         \x20 \"stage2_overlay\": {stage2_overlay_json},\n\
         \x20 \"slot_initramfs\": {slot_initramfs_json},\n\
         \x20 \"rootfs_tar_sha256\": {rootfs_tar_sha_json},\n\
         \x20 \"cmdline\": {cmdline_json},\n\
         \x20 \"safety\": {{\"max_unsettled_boots\": {}, \"defer_on_reverse\": {}, \"escape_hatch\": \"{}\"}}\n\
         }}",
        report.schema,
        json_escape(&report.name),
        json_escape(&report.display_name),
        json_escape(&report.board),
        json_escape(&report.kernel_path.display().to_string()),
        report.kernel_bytes,
        report.kernel_sha256,
        json_escape(&report.dtb_path.display().to_string()),
        report.dtb_bytes,
        report.dtb_sha256,
        report.max_unsettled_boots,
        report.defer_on_reverse,
        json_escape(&report.escape_hatch),
    )
}

fn format_bundle_report_human(report: &VerifiedBundleReport) -> String {
    let mut lines = vec![format!(
        "BUNDLE_VERIFY_OK: name=\"{}\" board={} schema={}",
        report.display_name, report.board, report.schema
    )];
    if let Some(ref id) = report.id {
        lines.push(format!("  id        : {id}"));
    }
    if let (Some(p), Some(bytes), Some(sha)) = (
        &report.kexec_module_path,
        report.kexec_module_bytes,
        &report.kexec_module_sha256,
    ) {
        lines.push(format!(
            "  kexec_mod : {} ({bytes} B, sha256={sha})",
            p.display()
        ));
    }
    lines.push(format!(
        "  kernel    : {} ({} B, sha256={})",
        report.kernel_path.display(),
        report.kernel_bytes,
        report.kernel_sha256
    ));
    lines.push(format!(
        "  dtb       : {} ({} B, sha256={})",
        report.dtb_path.display(),
        report.dtb_bytes,
        report.dtb_sha256
    ));
    if let (Some(p), Some(bytes), Some(sha)) = (
        &report.initramfs_path,
        report.initramfs_bytes,
        &report.initramfs_sha256,
    ) {
        lines.push(format!(
            "  initramfs : {} ({bytes} B, sha256={sha})",
            p.display()
        ));
    } else {
        lines.push("  initramfs : none (kernel-embedded or omitted)".to_string());
    }
    if let Some(ref err) = report.initramfs_install_error {
        lines.push(format!("  install_err: {err}"));
    }
    if let (Some(p), Some(bytes), Some(sha)) = (
        &report.stage1_bin_path,
        report.stage1_bin_bytes,
        &report.stage1_bin_sha256,
    ) {
        let ver = report.stage1_version.as_deref().unwrap_or("unknown");
        lines.push(format!(
            "  stage1    : {} ({bytes} B, v{ver}, sha256={sha})",
            p.display()
        ));
    }
    if let (Some(p), Some(bytes), Some(sha)) = (
        &report.stage2_overlay_path,
        report.stage2_overlay_bytes,
        &report.stage2_overlay_sha256,
    ) {
        lines.push(format!(
            "  stage2_ov : {} ({bytes} B, sha256={sha})",
            p.display()
        ));
    }
    if let (Some(p), Some(bytes), Some(sha)) = (
        &report.slot_initramfs_path,
        report.slot_initramfs_bytes,
        &report.slot_initramfs_sha256,
    ) {
        lines.push(format!(
            "  slot_ir   : {} ({bytes} B, sha256={sha})",
            p.display()
        ));
    }
    if let Some(ref rf_sha) = report.rootfs_tar_sha256 {
        lines.push(format!("  rootfs.tar: sha256={rf_sha}"));
    }
    lines.push(format!(
        "  safety    : max_unsettled_boots={} defer_on_reverse={} escape_hatch={}",
        report.max_unsettled_boots, report.defer_on_reverse, report.escape_hatch
    ));
    lines.join("\n")
}

pub(crate) fn run_verify_bundle(args: &[String]) -> Result<CmdResult, String> {
    let mut bundle: Option<PathBuf> = None;
    let mut json = false;

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--bundle" => {
                bundle = Some(PathBuf::from(require_str("--bundle", args.get(i + 1))?));
                i += 2;
            }
            "--json" => {
                json = true;
                i += 1;
            }
            "-h" | "--help" => {
                print_usage();
                return Ok(CmdResult::ok(String::new()));
            }
            other => return Err(format!("unknown flag '{other}'")),
        }
    }

    let bundle_path =
        bundle.ok_or_else(|| "verify-bundle requires --bundle <FILE.mzd>".to_string())?;
    let report = verify_mzd_bundle(&bundle_path).map_err(|e| e.to_string())?;
    let out = if json {
        format_bundle_report_json(&report)
    } else {
        format_bundle_report_human(&report)
    };
    Ok(CmdResult::ok(out))
}

struct LiveUsbCliArgs {
    opts: LiveUsbOptions,
    json: bool,
    show_help: bool,
}

fn parse_live_usb_args(args: &[String]) -> Result<LiveUsbCliArgs, String> {
    let mut opts = LiveUsbOptions::default();
    let mut json = false;

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--bundle" => {
                opts.bundle = Some(PathBuf::from(require_str("--bundle", args.get(i + 1))?));
                i += 2;
            }
            "--usb-dir" => {
                opts.usb_dir = Some(PathBuf::from(require_str("--usb-dir", args.get(i + 1))?));
                i += 2;
            }
            "--scan-dev" => {
                opts.scan_dev = true;
                i += 1;
            }
            "--poll-ms" => {
                opts.poll_ms = parse_u64_flag("--poll-ms", args.get(i + 1))?;
                i += 2;
            }
            "--cmdline-file" => {
                opts.cmdline_path = PathBuf::from(require_str("--cmdline-file", args.get(i + 1))?);
                i += 2;
            }
            "--stock-toob" => {
                opts.stock_toob_path = PathBuf::from(require_str("--stock-toob", args.get(i + 1))?);
                i += 2;
            }
            "--reverse-gpio" => {
                opts.reverse_gpio_path = Some(PathBuf::from(require_str(
                    "--reverse-gpio",
                    args.get(i + 1),
                )?));
                i += 2;
            }
            "--reverse-active-low" => {
                opts.reverse_active_low = Some(true);
                i += 1;
            }
            "--reverse-active-high" => {
                opts.reverse_active_low = Some(false);
                i += 1;
            }
            "--escape-flag" => {
                opts.extra_escape_flags.push(PathBuf::from(require_str(
                    "--escape-flag",
                    args.get(i + 1),
                )?));
                i += 2;
            }
            "--no-evdev" => {
                opts.probe_evdev = false;
                i += 1;
            }
            "--dry-run" => {
                opts.dry_run = true;
                i += 1;
            }
            "--load-only" => {
                opts.load_only = true;
                i += 1;
            }
            "--json" => {
                json = true;
                i += 1;
            }
            "-h" | "--help" => {
                return Ok(LiveUsbCliArgs {
                    opts,
                    json,
                    show_help: true,
                });
            }
            other => return Err(format!("unknown flag '{other}'")),
        }
    }
    Ok(LiveUsbCliArgs {
        opts,
        json,
        show_help: false,
    })
}

fn format_live_usb_outcome(
    outcome: LiveUsbOutcome,
    opts: &LiveUsbOptions,
    json: bool,
) -> CmdResult {
    match outcome {
        LiveUsbOutcome::AlreadyLiveUsb => CmdResult::ok(if json {
            "{\"status\": \"already_live_usb\"}".to_string()
        } else {
            "LIVE_USB_ALREADY_ACTIVE (mzd_boot.live_usb=1 set; skipping re-kexec)".to_string()
        }),
        LiveUsbOutcome::NoUsbFound => CmdResult::ok(if json {
            "{\"status\": \"no_live_usb\"}".to_string()
        } else {
            "NO_LIVE_USB_FOUND (continuing normal internal boot)".to_string()
        }),
        LiveUsbOutcome::SkippedOnce { source } => CmdResult::ok(if json {
            format!(
                "{{\"status\": \"skipped_once\", \"source\": \"{}\"}}",
                json_escape(&source)
            )
        } else {
            format!("LIVE_USB_SKIPPED_ONCE ({source})")
        }),
        LiveUsbOutcome::DeferredOnReverse { source } => CmdResult {
            code: ExitCode::from(EXIT_DEFERRED_ON_REVERSE),
            output: if json {
                format!(
                    "{{\"status\": \"deferred_on_reverse\", \"source\": \"{}\"}}",
                    json_escape(&source)
                )
            } else {
                format!(
                    "LIVE_USB_DEFERRED_ON_REVERSE ({source}: FMVSS 111 camera active; refusing kexec)"
                )
            },
        },
        LiveUsbOutcome::EscapeWithoutStock { reason } => CmdResult::ok(if json {
            format!(
                "{{\"status\": \"escape_without_stock\", \"reason\": \"{}\"}}",
                json_escape(&reason)
            )
        } else {
            format!("ESCAPE_TRIGGERED_NO_STOCK ({reason})")
        }),
        LiveUsbOutcome::StockEscape { reason, plan } => CmdResult::ok(format_kexec_plan(
            &format!("STOCK_ESCAPE ({reason})"),
            &plan,
            json,
        )),
        LiveUsbOutcome::LiveUsbReady {
            source,
            manifest,
            plan,
        } => {
            let tag = if opts.dry_run {
                format!("LIVE_USB_DRY_RUN_OK ({} from {source})", manifest.name)
            } else if opts.load_only {
                format!("LIVE_USB_LOADED ({} from {source})", manifest.name)
            } else {
                format!("LIVE_USB_KEXEC ({} from {source})", manifest.name)
            };
            CmdResult::ok(format_kexec_plan(&tag, &plan, json))
        }
    }
}

pub(crate) fn run_live_usb_boot(args: &[String]) -> Result<CmdResult, String> {
    let mut parsed = parse_live_usb_args(args)?;
    if parsed.show_help {
        print_usage();
        return Ok(CmdResult::ok(String::new()));
    }
    parsed.opts.stock_toob_path = resolve_stock_toob_default(&parsed.opts.stock_toob_path);
    let mut transport = native_kexec_transport();
    let outcome =
        run_live_usb_override(&parsed.opts, transport.as_mut()).map_err(|e| e.to_string())?;
    Ok(format_live_usb_outcome(outcome, &parsed.opts, parsed.json))
}

pub(crate) fn run_reboot_stock(args: &[String]) -> Result<CmdResult, String> {
    let mut stock_toob = PathBuf::from(DEFAULT_STOCK_TOOB_PATH);
    let mut dry_run = false;
    let mut load_only = false;
    let mut json = false;

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--stock-toob" => {
                stock_toob = PathBuf::from(require_str("--stock-toob", args.get(i + 1))?);
                i += 2;
            }
            "--dry-run" => {
                dry_run = true;
                i += 1;
            }
            "--load-only" => {
                load_only = true;
                i += 1;
            }
            "--json" => {
                json = true;
                i += 1;
            }
            "-h" | "--help" => {
                print_usage();
                return Ok(CmdResult::ok(String::new()));
            }
            other => return Err(format!("unknown flag '{other}'")),
        }
    }

    let stock_toob = resolve_stock_toob_default(&stock_toob);
    let plan = plan_stock_kexec_from_toob_file(&stock_toob).map_err(|e| e.to_string())?;
    if !dry_run {
        let mut transport = native_kexec_transport();
        execute_kexec_plan(&plan, transport.as_mut(), load_only).map_err(|e| e.to_string())?;
    }
    let tag = if dry_run {
        "REBOOT_STOCK_DRY_RUN_OK"
    } else if load_only {
        "REBOOT_STOCK_LOADED"
    } else {
        "REBOOT_STOCK_KEXEC"
    };
    Ok(CmdResult::ok(format_kexec_plan(tag, &plan, json)))
}
