// SPDX-License-Identifier: GPL-3.0-or-later
//! Read-only SPI-NOR/MBR preflight, Two-Stage dry-run eMMC layout planner, and factory revert verifier.

#![forbid(unsafe_code)]

use crate::{parse_u64_flag, print_usage, require_str, CmdResult};
use mzd_boot_kexec::toob::{
    parse_mbr_sector0, read_ro_prefix_exact, verify_bootloader_preflight_ro,
    BootloaderPreflightReport, TOOB_SECTOR_SIZE,
};
use mzd_boot_layout::two_stage_mbr::{
    plan_two_stage_factory_revert, plan_two_stage_install, TwoStageInstallPlan, TwoStageRevertPlan,
};
use mzd_boot_layout::{
    FactoryMbrLayout, RegionProfile, ShrinkPolicy, HARDWARE_EMMC_TOTAL_SECTORS, MIB, SECTOR_SIZE,
};
use std::path::PathBuf;

fn format_plan_json(label: &str, plan: &TwoStageInstallPlan) -> String {
    let orig_p1_mib = plan.factory.p1.size_mib(SECTOR_SIZE).unwrap_or(0);
    let new_p1_mib = plan.installed.p1.size_mib(SECTOR_SIZE).unwrap_or(0);
    let p2_mib = plan.installed.p2.size_mib(SECTOR_SIZE).unwrap_or(0);
    let p3_mib = plan.installed.p3.size_mib(SECTOR_SIZE).unwrap_or(0);
    let p4_mib = plan.installed.p4.size_mib(SECTOR_SIZE).unwrap_or(0);
    format!(
        "{{\n\
         \x20 \"mode\": \"dry_run\",\n\
         \x20 \"layout\": \"two_stage_4part\",\n\
         \x20 \"profile\": \"{label}\",\n\
         \x20 \"used_p1_bytes\": {},\n\
         \x20 \"required_p1_bytes\": {},\n\
         \x20 \"factory_p1\": {{\"start_sector\": {}, \"sectors\": {}, \"mib\": {}}},\n\
         \x20 \"shrunk_p1\": {{\"start_sector\": {}, \"sectors\": {}, \"mib\": {}, \"headroom_mib\": {}}},\n\
         \x20 \"preserved_p2\": {{\"start_sector\": {}, \"sectors\": {}, \"mib\": {}, \"untouched\": true}},\n\
         \x20 \"carved_p3\": {{\"start_sector\": {}, \"sectors\": {}, \"mib\": {}, \"type\": \"0x83\", \"role\": \"stage2_ro\"}},\n\
         \x20 \"carved_p4\": {{\"start_sector\": {}, \"sectors\": {}, \"mib\": {}, \"type\": \"0x83\", \"role\": \"os_sandbox\"}},\n\
         \x20 \"slots\": {{\"usable_mib\": {}, \"slot_a_mib\": {}, \"slot_b_mib\": {}, \"persist_mib\": {}, \"ext4_overhead_mib\": {}, \"slack_mib\": {}}}\n\
         }}",
        plan.used_p1_bytes,
        plan.required_p1_bytes,
        plan.factory.p1.start_sector,
        plan.factory.p1.sector_count,
        orig_p1_mib,
        plan.installed.p1.start_sector,
        plan.installed.p1.sector_count,
        new_p1_mib,
        plan.p1_headroom_bytes / MIB,
        plan.installed.p2.start_sector,
        plan.installed.p2.sector_count,
        p2_mib,
        plan.installed.p3.start_sector,
        plan.installed.p3.sector_count,
        p3_mib,
        plan.installed.p4.start_sector,
        plan.installed.p4.sector_count,
        p4_mib,
        plan.slot_budget.usable_mib,
        plan.slot_budget.slot_a_mib,
        plan.slot_budget.slot_b_mib,
        plan.slot_budget.persist_mib,
        plan.slot_budget.ext4_overhead_mib,
        plan.slot_budget.unallocated_slack_mib,
    )
}

fn format_plan_human(label: &str, plan: &TwoStageInstallPlan) -> String {
    let orig_p1_mib = plan.factory.p1.size_mib(SECTOR_SIZE).unwrap_or(0);
    let new_p1_mib = plan.installed.p1.size_mib(SECTOR_SIZE).unwrap_or(0);
    let p2_mib = plan.installed.p2.size_mib(SECTOR_SIZE).unwrap_or(0);
    let p3_mib = plan.installed.p3.size_mib(SECTOR_SIZE).unwrap_or(0);
    let p4_mib = plan.installed.p4.size_mib(SECTOR_SIZE).unwrap_or(0);
    format!(
        "mzd-boot DRY-RUN PLAN (4-part Two-Stage, profile={label}, ZERO writes performed)\n\
         --------------------------------------------------------------------------------\n\
         Factory mmcblk0p1 : start={:<9} sectors={:<9} ({orig_p1_mib} MiB)\n\
         Live p1 used      : {:.2} MiB ({} B)\n\
         Shrunk  mmcblk0p1 : start={:<9} sectors={:<9} ({new_p1_mib} MiB, +{} MiB RelFS headroom)\n\
         Untouched mmcblk0p2: start={:<9} sectors={:<9} ({p2_mib} MiB, BIT-IDENTICAL)\n\
         Carved  mmcblk0p3 : start={:<9} sectors={:<9} ({p3_mib} MiB, Stage 2 RO ext4 0x83)\n\
         Carved  mmcblk0p4 : start={:<9} sectors={:<9} ({p4_mib} MiB, OS sandbox ext4 0x83)\n\
         p4 Slot Budget    : Slot A={} MiB | Slot B={} MiB | Persist={} MiB | ext4 overhead={} MiB",
        plan.factory.p1.start_sector,
        plan.factory.p1.sector_count,
        (plan.used_p1_bytes as f64) / (MIB as f64),
        plan.used_p1_bytes,
        plan.installed.p1.start_sector,
        plan.installed.p1.sector_count,
        plan.p1_headroom_bytes / MIB,
        plan.installed.p2.start_sector,
        plan.installed.p2.sector_count,
        plan.installed.p3.start_sector,
        plan.installed.p3.sector_count,
        plan.installed.p4.start_sector,
        plan.installed.p4.sector_count,
        plan.slot_budget.slot_a_mib,
        plan.slot_budget.slot_b_mib,
        plan.slot_budget.persist_mib,
        plan.slot_budget.ext4_overhead_mib,
    )
}

fn format_revert_output(label: &str, revert: &TwoStageRevertPlan, json: bool) -> String {
    let p1_mib = revert.restored.p1.size_mib(SECTOR_SIZE).unwrap_or(0);
    let p2_mib = revert.restored.p2.size_mib(SECTOR_SIZE).unwrap_or(0);
    if json {
        format!(
            "{{\n\
             \x20 \"mode\": \"dry_run_verify_revert\",\n\
             \x20 \"layout\": \"two_stage_4part\",\n\
             \x20 \"profile\": \"{label}\",\n\
             \x20 \"factory_mbr_bit_exact\": true,\n\
             \x20 \"restored_p1_mib\": {p1_mib},\n\
             \x20 \"preserved_p2_mib\": {p2_mib},\n\
             \x20 \"reclaimed_p3_sectors\": {},\n\
             \x20 \"reclaimed_p4_sectors\": {}\n\
             }}",
            revert.reclaimed_p3_sectors, revert.reclaimed_p4_sectors,
        )
    } else {
        format!(
            "REVERT_VERIFY_OK (profile={label}): factory MBR restored bit-for-bit (p1={p1_mib} MiB, p2={p2_mib} MiB untouched, removed p3={} + p4={} sectors)",
            revert.reclaimed_p3_sectors,
            revert.reclaimed_p4_sectors,
        )
    }
}

fn build_factory(p1_mib_override: Option<u64>) -> Result<FactoryMbrLayout, String> {
    let mut factory = FactoryMbrLayout::hardware_factory();
    if let Some(p1_mib) = p1_mib_override {
        let p1_sectors = p1_mib
            .checked_mul(mzd_boot_layout::SECTORS_PER_MIB)
            .ok_or_else(|| "p1_mib overflow".to_string())?;
        let p1_end = factory
            .p1
            .start_sector
            .checked_add(p1_sectors)
            .ok_or_else(|| "p1_end overflow".to_string())?;
        factory.p1.sector_count = p1_sectors;
        if factory.disk.total_sectors < p1_end {
            factory.disk.total_sectors = p1_end;
        }
    }
    Ok(factory)
}

pub(crate) fn run_plan_or_revert(subcmd: &str, args: &[String]) -> Result<CmdResult, String> {
    let mut region = RegionProfile::Na;
    let mut used_mib_override = None;
    let mut p1_mib_override = None;
    let mut min_p3_mib_override = None;
    let mut json = false;

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--region" => {
                let raw = require_str("--region", args.get(i + 1))?;
                region = RegionProfile::parse(raw)
                    .ok_or_else(|| format!("unknown region '{raw}' (expected na, 4a, or eu)"))?;
                i += 2;
            }
            "--used-mib" => {
                used_mib_override = Some(parse_u64_flag("--used-mib", args.get(i + 1))?);
                i += 2;
            }
            "--p1-mib" => {
                p1_mib_override = Some(parse_u64_flag("--p1-mib", args.get(i + 1))?);
                i += 2;
            }
            "--min-p3-mib" | "--min-p4-mib" => {
                min_p3_mib_override = Some(parse_u64_flag(&args[i], args.get(i + 1))?);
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

    let factory = build_factory(p1_mib_override)?;
    let mut policy = if used_mib_override.is_some() {
        ShrinkPolicy::default()
    } else {
        ShrinkPolicy::for_region(region)
    };
    if let Some(min_p3) = min_p3_mib_override {
        policy.min_p3_mib = min_p3;
    }

    let (label, used_bytes) = match used_mib_override {
        Some(mib) => (
            format!("custom-{mib}mib"),
            mib.checked_mul(MIB)
                .ok_or_else(|| "used_mib overflow".to_string())?,
        ),
        None => (
            region.as_str().to_string(),
            region.typical_resources_used_bytes(),
        ),
    };

    let plan = plan_two_stage_install(&factory, used_bytes, &policy).map_err(|e| e.to_string())?;
    let out = if subcmd == "verify-revert" {
        let revert =
            plan_two_stage_factory_revert(&factory, &plan.installed).map_err(|e| e.to_string())?;
        format_revert_output(&label, &revert, json)
    } else if json {
        format_plan_json(&label, &plan)
    } else {
        format_plan_human(&label, &plan)
    };
    Ok(CmdResult::ok(out))
}

struct PreflightArgs {
    mtd0: PathBuf,
    mtd1: PathBuf,
    mtd2: PathBuf,
    mtd3: PathBuf,
    mbr_path: Option<PathBuf>,
    total_sectors: u64,
    json: bool,
    show_help: bool,
}

fn parse_preflight_args(args: &[String]) -> Result<PreflightArgs, String> {
    let mut parsed = PreflightArgs {
        mtd0: PathBuf::from("/dev/mtd0"),
        mtd1: PathBuf::from("/dev/mtd1"),
        mtd2: PathBuf::from("/dev/mtd2"),
        mtd3: PathBuf::from("/dev/mtd3"),
        mbr_path: None,
        total_sectors: HARDWARE_EMMC_TOTAL_SECTORS,
        json: false,
        show_help: false,
    };
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--mtd0" => {
                parsed.mtd0 = PathBuf::from(require_str("--mtd0", args.get(i + 1))?);
                i += 2;
            }
            "--mtd1" => {
                parsed.mtd1 = PathBuf::from(require_str("--mtd1", args.get(i + 1))?);
                i += 2;
            }
            "--mtd2" => {
                parsed.mtd2 = PathBuf::from(require_str("--mtd2", args.get(i + 1))?);
                i += 2;
            }
            "--mtd3" => {
                parsed.mtd3 = PathBuf::from(require_str("--mtd3", args.get(i + 1))?);
                i += 2;
            }
            "--mbr" => {
                parsed.mbr_path = Some(PathBuf::from(require_str("--mbr", args.get(i + 1))?));
                i += 2;
            }
            "--total-sectors" => {
                parsed.total_sectors = parse_u64_flag("--total-sectors", args.get(i + 1))?;
                i += 2;
            }
            "--json" => {
                parsed.json = true;
                i += 1;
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

fn format_preflight_json(
    report: &BootloaderPreflightReport,
    mbr_layout: Option<&FactoryMbrLayout>,
    all_ok: bool,
) -> String {
    let mbr_json = match mbr_layout {
        Some(m) => format!(
            "{{\"valid\": true, \"p1_start\": {}, \"p1_sectors\": {}, \"p2_start\": {}, \"p2_sectors\": {}}}",
            m.p1.start_sector, m.p1.sector_count, m.p2.start_sector, m.p2.sector_count
        ),
        None => "null".to_string(),
    };
    format!(
        "{{\n\
         \x20 \"mode\": \"preflight_ro\",\n\
         \x20 \"allowlisted\": {all_ok},\n\
         \x20 \"mtd0\": {{\"sha256\": \"{}\", \"allowlisted\": {}}},\n\
         \x20 \"mtd1\": {{\"first_byte\": \"0x{:02x}\", \"normal_boot\": {}}},\n\
         \x20 \"mtd2\": {{\"sha256\": \"{}\", \"allowlisted\": {}}},\n\
         \x20 \"mtd3\": {{\"sha256\": \"{}\", \"allowlisted\": {}}},\n\
         \x20 \"mbr\": {mbr_json}\n\
         }}",
        report.mtd0.sha256,
        report.mtd0.allowlisted,
        report.mtd1_first_byte,
        report.mtd1_normal_boot(),
        report.mtd2.sha256,
        report.mtd2.allowlisted,
        report.mtd3.sha256,
        report.mtd3.allowlisted
    )
}

fn format_preflight_human(
    report: &BootloaderPreflightReport,
    mbr_layout: Option<&FactoryMbrLayout>,
    all_ok: bool,
) -> String {
    let tag = |ok: bool| if ok { "ALLOWLISTED" } else { "UNRECOGNIZED" };
    let mut lines = vec![
        format!(
            "mzd-boot PREFLIGHT (read-only): {}",
            if all_ok { "PASS" } else { "FAIL" }
        ),
        format!(
            "  mtd0 (IBS) : {} [{}]",
            report.mtd0.sha256,
            tag(report.mtd0.allowlisted)
        ),
        format!(
            "  mtd1 (SEL) : 0x{:02x} [{}]",
            report.mtd1_first_byte,
            if report.mtd1_normal_boot() {
                "NORMAL"
            } else {
                "RECOVERY_MODE"
            }
        ),
        format!(
            "  mtd2 (IBC1): {} [{}]",
            report.mtd2.sha256,
            tag(report.mtd2.allowlisted)
        ),
        format!(
            "  mtd3 (IBC2): {} [{}]",
            report.mtd3.sha256,
            tag(report.mtd3.allowlisted)
        ),
    ];
    if let Some(m) = mbr_layout {
        lines.push(format!(
            "  mmcblk0 MBR: VALID factory layout (p1={}..+{}, p2={}..+{})",
            m.p1.start_sector, m.p1.sector_count, m.p2.start_sector, m.p2.sector_count
        ));
    }
    lines.join("\n")
}

pub(crate) fn run_preflight(args: &[String]) -> Result<CmdResult, String> {
    let parsed = parse_preflight_args(args)?;
    if parsed.show_help {
        print_usage();
        return Ok(CmdResult::ok(String::new()));
    }

    let report =
        verify_bootloader_preflight_ro(&parsed.mtd0, &parsed.mtd1, &parsed.mtd2, &parsed.mtd3)
            .map_err(|e| e.to_string())?;
    let mbr_layout = match parsed.mbr_path {
        Some(ref p) => {
            let s0 = read_ro_prefix_exact(p, TOOB_SECTOR_SIZE).map_err(|e| e.to_string())?;
            Some(parse_mbr_sector0(&s0, parsed.total_sectors).map_err(|e| e.to_string())?)
        }
        None => None,
    };

    let all_ok = report.all_allowlisted();
    let out = if parsed.json {
        format_preflight_json(&report, mbr_layout.as_ref(), all_ok)
    } else {
        format_preflight_human(&report, mbr_layout.as_ref(), all_ok)
    };

    if !all_ok {
        let reason = report
            .mismatch_summary()
            .unwrap_or_else(|| "unrecognized SPI-NOR bootloader".to_string());
        return Err(format!("bootloader preflight rejected ({reason})\n{out}"));
    }
    Ok(CmdResult::ok(out))
}
