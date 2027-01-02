// SPDX-License-Identifier: GPL-3.0-or-later
//! Two-Stage `p4` OTA staging preflight (`stage-preflight`) and Stage 2 boot-error
//! (`last-boot-error`) subcommands.

#![forbid(unsafe_code)]

use crate::{json_escape, parse_u64_flag, print_usage, require_str, CmdResult};
use mzd_boot_kexec::p4_ota::{
    clear_last_boot_error, read_last_boot_error, run_stage_preflight, StagePreflightOptions,
};
use mzd_boot_layout::ota_preflight::{StagePreflightReport, DEFAULT_P4_MOUNT};
use mzd_boot_layout::MIB;
use std::path::PathBuf;
use std::process::ExitCode;

fn format_stage_preflight_json(rep: &StagePreflightReport) -> String {
    let reason_json = match rep.reason.as_deref() {
        Some(r) => format!("\"{}\"", json_escape(r)),
        None => "null".to_string(),
    };
    format!(
        "{{\n\
         \x20 \"ok\": {},\n\
         \x20 \"bundle_bytes\": {},\n\
         \x20 \"required_bytes\": {},\n\
         \x20 \"available_bytes\": {},\n\
         \x20 \"fs_available_bytes\": {},\n\
         \x20 \"reclaimable_staged_bytes\": {},\n\
         \x20 \"shortfall_bytes\": {},\n\
         \x20 \"reason\": {reason_json}\n\
         }}",
        rep.ok,
        rep.bundle_bytes,
        rep.required_bytes,
        rep.available_bytes,
        rep.fs_available_bytes,
        rep.reclaimable_staged_bytes,
        rep.shortfall_bytes,
    )
}

fn format_stage_preflight_human(rep: &StagePreflightReport) -> String {
    if rep.ok {
        format!(
            "STAGE_PREFLIGHT_OK: available={} MiB (fs={} MiB + reclaimable={} MiB) >= required={} MiB (bundle={} MiB)",
            rep.available_bytes / MIB,
            rep.fs_available_bytes / MIB,
            rep.reclaimable_staged_bytes / MIB,
            rep.required_bytes.div_ceil(MIB),
            rep.bundle_bytes.div_ceil(MIB),
        )
    } else {
        let reason = rep.reason.as_deref().unwrap_or("preflight failed");
        format!(
            "STAGE_PREFLIGHT_FAIL: {reason} (available={} MiB, required={} MiB, shortfall={} MiB)",
            rep.available_bytes / MIB,
            rep.required_bytes.div_ceil(MIB),
            rep.shortfall_bytes.div_ceil(MIB),
        )
    }
}

pub(crate) fn run_stage_preflight_cli(args: &[String]) -> Result<CmdResult, String> {
    let mut bundle_bytes: Option<u64> = None;
    let mut p4_mount = PathBuf::from(DEFAULT_P4_MOUNT);
    let mut proc_mounts_override: Option<PathBuf> = None;
    let mut cmdline_override: Option<PathBuf> = None;
    let mut live_usb_flag_override: Option<PathBuf> = None;
    let mut json = false;

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--bytes" => {
                bundle_bytes = Some(parse_u64_flag("--bytes", args.get(i + 1))?);
                i += 2;
            }
            "--p4-mount" => {
                p4_mount = PathBuf::from(require_str("--p4-mount", args.get(i + 1))?);
                i += 2;
            }
            "--proc-mounts" => {
                proc_mounts_override = Some(PathBuf::from(require_str(
                    "--proc-mounts",
                    args.get(i + 1),
                )?));
                i += 2;
            }
            "--cmdline-file" => {
                cmdline_override = Some(PathBuf::from(require_str(
                    "--cmdline-file",
                    args.get(i + 1),
                )?));
                i += 2;
            }
            "--live-usb-flag" => {
                live_usb_flag_override = Some(PathBuf::from(require_str(
                    "--live-usb-flag",
                    args.get(i + 1),
                )?));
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
            other => return Err(format!("unknown flag '{other}' for stage-preflight")),
        }
    }

    let bytes = bundle_bytes.ok_or_else(|| "stage-preflight requires --bytes <N>".to_string())?;
    let mut opts = StagePreflightOptions::new(bytes, p4_mount);
    if let Some(pm) = proc_mounts_override {
        opts.proc_mounts_path = Some(pm);
    }
    if let Some(cl) = cmdline_override {
        opts.cmdline_path = cl;
    }
    if let Some(fl) = live_usb_flag_override {
        opts.live_usb_flag_path = fl;
    }

    let report = run_stage_preflight(&opts);
    let output = if json {
        format_stage_preflight_json(&report)
    } else {
        format_stage_preflight_human(&report)
    };
    Ok(CmdResult {
        code: if report.ok {
            ExitCode::SUCCESS
        } else {
            ExitCode::FAILURE
        },
        output,
    })
}

pub(crate) fn run_last_boot_error_cli(args: &[String]) -> Result<CmdResult, String> {
    if args.is_empty() || matches!(args[0].as_str(), "-h" | "--help") {
        print_usage();
        return Ok(CmdResult::ok(String::new()));
    }
    let sub = args[0].as_str();
    let mut p4_mount = PathBuf::from(DEFAULT_P4_MOUNT);
    let mut json = false;

    let mut i = 1;
    while i < args.len() {
        match args[i].as_str() {
            "--p4-mount" => {
                p4_mount = PathBuf::from(require_str("--p4-mount", args.get(i + 1))?);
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
            other => return Err(format!("unknown flag '{other}' for last-boot-error {sub}")),
        }
    }

    match sub {
        "read" => {
            let msg = read_last_boot_error(&p4_mount)?;
            let out = if json {
                match msg {
                    Some(ref text) => format!(
                        "{{\n\
                         \x20 \"status\": \"LAST_BOOT_ERROR_READ_OK\",\n\
                         \x20 \"present\": true,\n\
                         \x20 \"message\": \"{}\"\n\
                         }}",
                        json_escape(text)
                    ),
                    None => "{\n\
                         \x20 \"status\": \"LAST_BOOT_ERROR_READ_OK\",\n\
                         \x20 \"present\": false,\n\
                         \x20 \"message\": null\n\
                         }"
                    .to_string(),
                }
            } else {
                msg.unwrap_or_default()
            };
            Ok(CmdResult::ok(out))
        }
        "clear" => {
            let cleared = clear_last_boot_error(&p4_mount)?;
            let out = if json {
                format!(
                    "{{\n\
                     \x20 \"status\": \"LAST_BOOT_ERROR_CLEAR_OK\",\n\
                     \x20 \"cleared\": {cleared}\n\
                     }}"
                )
            } else if cleared {
                "LAST_BOOT_ERROR_CLEARED".to_string()
            } else {
                "LAST_BOOT_ERROR_ABSENT".to_string()
            };
            Ok(CmdResult::ok(out))
        }
        other => Err(format!(
            "unknown last-boot-error subcommand '{other}' (expected read or clear)"
        )),
    }
}
