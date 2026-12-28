// SPDX-License-Identifier: GPL-3.0-or-later
//! `mzd-boot mzb1` (`mmcblk0boot1` dual-sector boot control block) and retired `boot-state` CLI.

#![forbid(unsafe_code)]

use crate::{print_usage, require_str, CmdResult};
use mzd_boot_layout::mzb1::{Mzb1Arbitration, Mzb1NextAction};
use mzd_boot_layout::mzb1_io::{
    read_mzb1_from_boot1, update_mzb1_atomic_on_boot1, DEFAULT_BOOT1_DEV,
};
use mzd_boot_layout::os_meta::DefaultOs;
use mzd_boot_menu::hw_linux::sync_filesystems;
use mzd_boot_menu::state::DefaultOsChoice;
use std::path::{Path, PathBuf};

/// Atomically persist `default_os` (`★` Favorites toggle) into the dual-sector `MZB1 v2` control
/// block on `/dev/mmcblk0boot1` (`sectors 1 & 5`). Fails loudly on any error.
pub(crate) fn persist_default_os_to_mzb1(
    boot1_path: &Path,
    allow_regular: bool,
    choice: DefaultOsChoice,
) -> Result<(), String> {
    let target = match choice {
        DefaultOsChoice::Custom => DefaultOs::Custom,
        DefaultOsChoice::Stock => DefaultOs::Stock,
    };
    update_mzb1_atomic_on_boot1(boot1_path, allow_regular, |cur| {
        let mut next = cur.clone();
        next.default_os = target;
        next.last_stage1_rc = 0;
        Ok(next)
    })?;
    sync_filesystems();
    Ok(())
}

pub(crate) fn run_boot_state(_args: &[String]) -> Result<CmdResult, String> {
    Err(
        "boot-state subcommand is retired in MZB1 v2 single-slot layout; use 'mzd-boot mzb1' \
         (mmcblk0boot1 boot control) and /mzd-boot/os/meta.toml"
            .to_string(),
    )
}

fn parse_mzb1_action_flag(raw: &str) -> Result<Mzb1NextAction, String> {
    match raw.trim() {
        "none" => Ok(Mzb1NextAction::None),
        "boot-menu" | "menu" => Ok(Mzb1NextAction::BootMenu),
        "boot-stock" => Ok(Mzb1NextAction::BootStock),
        "boot-custom-once" => Ok(Mzb1NextAction::BootCustomOnce),
        "install-complete" => Ok(Mzb1NextAction::InstallComplete),
        other => Err(format!(
            "invalid --action '{other}' (expected none, boot-menu, boot-stock, boot-custom-once, or install-complete)"
        )),
    }
}

fn mzb1_action_str(a: Mzb1NextAction) -> &'static str {
    match a {
        Mzb1NextAction::None => "none",
        Mzb1NextAction::BootMenu => "boot-menu",
        Mzb1NextAction::BootStock => "boot-stock",
        Mzb1NextAction::BootCustomOnce => "boot-custom-once",
        Mzb1NextAction::InstallComplete => "install-complete",
    }
}

fn format_mzb1_output(status: &str, arb: &Mzb1Arbitration, json: bool) -> String {
    let b = &arb.block;
    let action_s = mzb1_action_str(b.next_action);
    if json {
        format!(
            "{{\n\
             \x20 \"status\": \"{status}\",\n\
             \x20 \"schema_ver\": {},\n\
             \x20 \"seq\": {},\n\
             \x20 \"active_sector\": {},\n\
             \x20 \"next_write_sector\": {},\n\
             \x20 \"copy_a_valid\": {},\n\
             \x20 \"copy_b_valid\": {},\n\
             \x20 \"trial_pending\": {},\n\
             \x20 \"default_os\": \"{}\",\n\
             \x20 \"next_action\": \"{action_s}\",\n\
             \x20 \"boot_attempts\": {},\n\
             \x20 \"max_attempts\": {},\n\
             \x20 \"stage2_part_num\": {},\n\
             \x20 \"os_part_num\": {},\n\
             \x20 \"min_stage1_abi\": {},\n\
             \x20 \"p3_start_lba\": {},\n\
             \x20 \"p3_sectors\": {},\n\
             \x20 \"p4_start_lba\": {},\n\
             \x20 \"p4_sectors\": {},\n\
             \x20 \"last_stage1_rc\": {}\n\
             }}",
            b.schema_ver,
            b.seq,
            arb.active_sector,
            arb.next_write_sector,
            arb.copy_a_valid,
            arb.copy_b_valid,
            b.trial_pending,
            b.default_os.as_str(),
            b.boot_attempts,
            b.max_attempts,
            b.stage2_part_num,
            b.os_part_num,
            b.min_stage1_abi,
            b.p3_start_lba,
            b.p3_sectors,
            b.p4_start_lba,
            b.p4_sectors,
            b.last_stage1_rc,
        )
    } else {
        format!(
            "STATUS={status}\n\
             SCHEMA_VER={}\n\
             SEQ={}\n\
             ACTIVE_SECTOR={}\n\
             TRIAL_PENDING={}\n\
             DEFAULT_OS={}\n\
             NEXT_ACTION={action_s}\n\
             BOOT_ATTEMPTS={}\n\
             MAX_ATTEMPTS={}\n\
             STAGE2_PART={}\n\
             OS_PART={}\n\
             MIN_STAGE1_ABI={}\n\
             P3_START_LBA={}\n\
             P3_SECTORS={}\n\
             P4_START_LBA={}\n\
             P4_SECTORS={}\n\
             LAST_STAGE1_RC={}",
            b.schema_ver,
            b.seq,
            arb.active_sector,
            b.trial_pending,
            b.default_os.as_str(),
            b.boot_attempts,
            b.max_attempts,
            b.stage2_part_num,
            b.os_part_num,
            b.min_stage1_abi,
            b.p3_start_lba,
            b.p3_sectors,
            b.p4_start_lba,
            b.p4_sectors,
            b.last_stage1_rc,
        )
    }
}

struct Mzb1CliArgs {
    boot1_path: PathBuf,
    allow_regular: bool,
    action_opt: Option<Mzb1NextAction>,
    default_opt: Option<DefaultOs>,
    dry_run: bool,
    json: bool,
    show_help: bool,
}

fn parse_mzb1_args(sub: &str, args: &[String]) -> Result<Mzb1CliArgs, String> {
    let mut parsed = Mzb1CliArgs {
        boot1_path: PathBuf::from(DEFAULT_BOOT1_DEV),
        allow_regular: false,
        action_opt: None,
        default_opt: None,
        dry_run: false,
        json: false,
        show_help: false,
    };
    let mut i = 1;
    while i < args.len() {
        match args[i].as_str() {
            "--boot1" => {
                parsed.boot1_path = PathBuf::from(require_str("--boot1", args.get(i + 1))?);
                i += 2;
            }
            "--allow-regular-file" => {
                parsed.allow_regular = true;
                i += 1;
            }
            "--action" => {
                let raw = require_str("--action", args.get(i + 1))?;
                parsed.action_opt = Some(parse_mzb1_action_flag(raw)?);
                i += 2;
            }
            "--default" => {
                let raw = require_str("--default", args.get(i + 1))?;
                parsed.default_opt = Some(DefaultOs::parse(raw).ok_or_else(|| {
                    format!("invalid --default '{raw}' (expected custom or stock)")
                })?);
                i += 2;
            }
            "--dry-run" => {
                parsed.dry_run = true;
                i += 1;
            }
            "--json" => {
                parsed.json = true;
                i += 1;
            }
            "-h" | "--help" => {
                parsed.show_help = true;
                return Ok(parsed);
            }
            other => return Err(format!("unknown flag '{other}' for mzb1 {sub}")),
        }
    }
    Ok(parsed)
}

fn read_existing_mzb1(boot1_path: &Path, allow_regular: bool) -> Result<Mzb1Arbitration, String> {
    read_mzb1_from_boot1(boot1_path, allow_regular)?.ok_or_else(|| {
        format!(
            "no valid MZB1 v2 control block found on {}",
            boot1_path.display()
        )
    })
}

fn exec_mzb1_settle(opts: &Mzb1CliArgs) -> Result<CmdResult, String> {
    if opts.dry_run {
        let mut arb = read_existing_mzb1(&opts.boot1_path, opts.allow_regular)?;
        arb.block = arb.block.mark_boot_settled().map_err(|e| e.to_string())?;
        return Ok(CmdResult::ok(format_mzb1_output(
            "MZB1_SETTLE_DRY_RUN",
            &arb,
            opts.json,
        )));
    }
    // Steady-state fast-path: if MZB1 is already settled AND both redundant boot1
    // sectors are intact (no torn sibling to heal), skip the redundant ~160 ms
    // mmcblk0boot1 flash write and force_ro unlock completely.
    let current = read_existing_mzb1(&opts.boot1_path, opts.allow_regular)?;
    if current.block.is_settled() && !current.has_torn_sibling() {
        return Ok(CmdResult::ok(format_mzb1_output(
            "MZB1_SETTLED_OK",
            &current,
            opts.json,
        )));
    }
    let arb = update_mzb1_atomic_on_boot1(&opts.boot1_path, opts.allow_regular, |cur| {
        cur.mark_boot_settled().map_err(|e| e.to_string())
    })?;
    sync_filesystems();
    Ok(CmdResult::ok(format_mzb1_output(
        "MZB1_SETTLED_OK",
        &arb,
        opts.json,
    )))
}

fn exec_mzb1_set_next_action(opts: &Mzb1CliArgs) -> Result<CmdResult, String> {
    let target_action = opts.action_opt.ok_or_else(|| {
        "mzb1 set-next-action requires --action <none|boot-menu|boot-stock|boot-custom-once|install-complete>"
            .to_string()
    })?;
    if opts.dry_run {
        let mut arb = read_existing_mzb1(&opts.boot1_path, opts.allow_regular)?;
        arb.block.next_action = target_action;
        arb.block.last_stage1_rc = 0;
        return Ok(CmdResult::ok(format_mzb1_output(
            "MZB1_ACTION_DRY_RUN",
            &arb,
            opts.json,
        )));
    }
    let arb = update_mzb1_atomic_on_boot1(&opts.boot1_path, opts.allow_regular, |cur| {
        let mut next = cur.clone();
        next.next_action = target_action;
        next.last_stage1_rc = 0;
        Ok(next)
    })?;
    sync_filesystems();
    Ok(CmdResult::ok(format_mzb1_output(
        "MZB1_NEXT_ACTION_OK",
        &arb,
        opts.json,
    )))
}

fn exec_mzb1_set_default(opts: &Mzb1CliArgs) -> Result<CmdResult, String> {
    let target_default = opts
        .default_opt
        .ok_or_else(|| "mzb1 set-default requires --default <custom|stock>".to_string())?;
    if opts.dry_run {
        let mut arb = read_existing_mzb1(&opts.boot1_path, opts.allow_regular)?;
        arb.block.default_os = target_default;
        arb.block.last_stage1_rc = 0;
        return Ok(CmdResult::ok(format_mzb1_output(
            "MZB1_DEFAULT_DRY_RUN",
            &arb,
            opts.json,
        )));
    }
    let arb = update_mzb1_atomic_on_boot1(&opts.boot1_path, opts.allow_regular, |cur| {
        let mut next = cur.clone();
        next.default_os = target_default;
        next.last_stage1_rc = 0;
        Ok(next)
    })?;
    sync_filesystems();
    Ok(CmdResult::ok(format_mzb1_output(
        "MZB1_DEFAULT_OK",
        &arb,
        opts.json,
    )))
}

pub(crate) fn run_mzb1(args: &[String]) -> Result<CmdResult, String> {
    if args.is_empty() || matches!(args[0].as_str(), "-h" | "--help") {
        print_usage();
        return Ok(CmdResult::ok(String::new()));
    }
    let sub = args[0].as_str();
    let opts = parse_mzb1_args(sub, args)?;
    if opts.show_help {
        print_usage();
        return Ok(CmdResult::ok(String::new()));
    }

    match sub {
        "read" => {
            let arb = read_existing_mzb1(&opts.boot1_path, opts.allow_regular)?;
            Ok(CmdResult::ok(format_mzb1_output(
                "MZB1_READ_OK",
                &arb,
                opts.json,
            )))
        }
        "settle" => exec_mzb1_settle(&opts),
        "set-next-action" => exec_mzb1_set_next_action(&opts),
        "set-default" => exec_mzb1_set_default(&opts),
        other => Err(format!(
            "unknown mzb1 subcommand '{other}' (expected read, settle, set-next-action, or set-default)"
        )),
    }
}
