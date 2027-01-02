// SPDX-License-Identifier: GPL-3.0-or-later
//! `mzd-boot` CLI: read-only preflight, dry-run eMMC layout planner, factory revert
//! verifier, Fast USB Live-CD Dev Boot override, and Stock Mazda 3.0.35 escape.
//!
//! Strictly `#![forbid(unsafe_code)]`; performs ZERO internal flash writes.

#![forbid(unsafe_code)]

mod bundle_kexec;
mod menu_dump;
mod mzb1_cmd;
mod plan;
mod usb_prompt;

#[cfg(test)]
mod tests;

use mzd_boot_kexec::kexec::DEFAULT_STOCK_TOOB_PATH;
use mzd_boot_menu::state::{
    sanitize_os_label, sanitize_os_version, split_os_name_version, DEFAULT_INSTALLED_NAME,
};
use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

/// Exit code matching FMVSS 111 Reverse-gear kexec deferral.
pub(crate) const EXIT_DEFERRED_ON_REVERSE: u8 = 13;

pub(crate) const POST_SWITCH_ROOT_STOCK_TOOB_PATH: &str = "/run/mzd-boot/ffx00-stock.bin";

pub(crate) fn print_usage() {
    eprintln!(
        "mzd-boot {} (ZERO internal flash writes)\n\
         \n\
         Usage:\n\
           mzd-boot preflight [--mtd0 <PATH>] [--mtd1 <PATH>] [--mtd2 <PATH>] [--mtd3 <PATH>] [--mbr <PATH>] [--total-sectors <N>] [--json]\n\
           mzd-boot plan [--region na|4a|eu | --used-mib <MiB>] [--p1-mib <MiB>] [--min-p3-mib <MiB>] [--json]\n\
           mzd-boot verify-revert [--region na|4a|eu | --used-mib <MiB>] [--p1-mib <MiB>] [--json]\n\
           mzd-boot verify-bundle --bundle <FILE.mzd> [--json]\n\
           mzd-boot mzb1 <read|settle|set-next-action|set-default> [--boot1 <PATH>] [--allow-regular-file]\n\
                         [--action none|boot-menu|boot-stock|boot-custom-once|install-complete] [--default custom|stock] [--dry-run] [--json]\n\
           mzd-boot menu --dump-png <PATH> --screen <main|recovery|usb|usb-picker|confirm-uninstall|confirm-install|popup|first-install|installing|upgrading|uninstalling|complete-install|complete-update|complete-restore|error-install|error-update|error-restore|error-recovery|error-battery>\n\
                         [--os-meta <PATH>] [--installed-id <ID>] [--installed-name <NAME>] [--installed-version <VER>]\n\
                         [--installed-rootfs-sha256 <HEX>] [--installed-boot-sha256 <HEX>] [--first-install]\n\
                         [--usb-id <ID>] [--usb-name <NAME>] [--usb-version <VER>] [--usb-rootfs-sha256 <HEX>]\n\
                         [--usb-boot-sha256 <HEX>] [--usb-boot-version <VER>] [--default-os <custom|stock>]\n\
                         [--scratch-ready <none|usb|sd>] [--scratch-issue <exfat-sd|ntfs-sd|unformatted-sd|low-space-sd|ro-sd>]\n\
                         [--status-notice <TEXT>] [--error-code <CODE>] [--error-detail <TEXT>]\n\
                         [--focus <N>] [--step <N>] [--pct <N>] [--eta-secs <N>] [--countdown <S>] [--paused] [--media-removed]\n\
           mzd-boot usb-prompt --stdin-keys --no-hw-io --bundle <FILE.mzd> [--os-name <NAME>] [--os-version <VER>]\n\
                               [--installed-name <NAME>] [--installed-version <VER>] [--stock-toob <PATH>] [--drm-device <PATH>]\n\
                               [--allow-install | --no-install] [--headless] [--dump-png <PATH>]\n\
           mzd-boot live-usb-boot (--bundle <FILE.mzd> | --usb-dir <DIR> | --scan-dev) [--poll-ms <MS>] [--cmdline-file <PATH>]\n\
                                  [--stock-toob <PATH>] [--reverse-gpio <PATH>] [--reverse-active-low|--reverse-active-high]\n\
                                  [--escape-flag <PATH>] [--no-evdev] [--dry-run] [--load-only] [--json]\n\
           mzd-boot reboot-stock [--stock-toob <PATH>] [--dry-run] [--load-only] [--json]\n\
           mzd-boot --help",
        env!("CARGO_PKG_VERSION")
    );
}

pub(crate) struct CmdResult {
    pub(crate) code: ExitCode,
    pub(crate) output: String,
}

impl CmdResult {
    pub(crate) fn ok(output: String) -> Self {
        Self {
            code: ExitCode::SUCCESS,
            output,
        }
    }
}

pub(crate) fn parse_u64_flag(flag: &str, val: Option<&String>) -> Result<u64, String> {
    let raw = val.ok_or_else(|| format!("{flag} requires a numeric argument"))?;
    raw.parse::<u64>()
        .map_err(|_| format!("invalid integer for {flag}: {raw}"))
}

pub(crate) fn require_str<'a>(flag: &str, val: Option<&'a String>) -> Result<&'a str, String> {
    val.map(String::as_str)
        .ok_or_else(|| format!("{flag} requires an argument"))
}

pub(crate) fn json_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c => out.push(c),
        }
    }
    out
}

pub(crate) fn resolve_stock_toob_default(configured: &Path) -> PathBuf {
    if configured == Path::new(DEFAULT_STOCK_TOOB_PATH) && !configured.exists() {
        let post_sr = Path::new(POST_SWITCH_ROOT_STOCK_TOOB_PATH);
        if post_sr.exists() {
            return post_sr.to_path_buf();
        }
    }
    configured.to_path_buf()
}

pub(crate) fn read_installed_os_name_and_version(
    explicit_name: Option<&str>,
    explicit_ver: Option<&str>,
) -> (String, Option<String>) {
    if let Some(name) = explicit_name {
        let clean = sanitize_os_label(Some(name), DEFAULT_INSTALLED_NAME);
        if let Some(ver) = sanitize_os_version(explicit_ver) {
            return (clean, Some(ver));
        }
        let (base, ver) = split_os_name_version(&clean);
        return (base.to_string(), ver.map(ToString::to_string));
    }
    let from_name = fs::read_to_string("/etc/mzd/os-name").ok();
    let from_ver = if explicit_ver.is_some() {
        None
    } else {
        fs::read_to_string("/etc/mzd/os-version").ok()
    };
    let clean = sanitize_os_label(from_name.as_deref(), DEFAULT_INSTALLED_NAME);
    if let Some(ver) = sanitize_os_version(explicit_ver.or(from_ver.as_deref())) {
        return (clean, Some(ver));
    }
    let (base, ver) = split_os_name_version(&clean);
    (base.to_string(), ver.map(ToString::to_string))
}

pub(crate) fn version_badge() -> String {
    format!("v{}", env!("CARGO_PKG_VERSION"))
}

pub(crate) fn run(args: &[String]) -> Result<CmdResult, String> {
    if args.len() < 2 {
        print_usage();
        return Ok(CmdResult::ok(String::new()));
    }
    match args[1].as_str() {
        "-h" | "--help" | "help" => {
            print_usage();
            Ok(CmdResult::ok(String::new()))
        }
        "plan" | "verify-revert" => plan::run_plan_or_revert(&args[1], &args[2..]),
        "verify-bundle" => bundle_kexec::run_verify_bundle(&args[2..]),
        "mzb1" => mzb1_cmd::run_mzb1(&args[2..]),
        "menu" => menu_dump::run_menu_dump_png_cli(&args[2..]),
        "usb-prompt" => usb_prompt::run_usb_prompt(&args[2..]),
        "preflight" => plan::run_preflight(&args[2..]),
        "live-usb-boot" => bundle_kexec::run_live_usb_boot(&args[2..]),
        "reboot-stock" => bundle_kexec::run_reboot_stock(&args[2..]),
        other => Err(format!(
            "unknown subcommand '{other}' (expected preflight, plan, verify-revert, verify-bundle, mzb1, menu, usb-prompt, live-usb-boot, or reboot-stock)"
        )),
    }
}

fn main() -> ExitCode {
    let args: Vec<String> = env::args().collect();
    match run(&args) {
        Ok(res) => {
            if !res.output.is_empty() {
                println!("{}", res.output);
            }
            res.code
        }
        Err(err) => {
            eprintln!("ERROR: {err}");
            ExitCode::FAILURE
        }
    }
}
