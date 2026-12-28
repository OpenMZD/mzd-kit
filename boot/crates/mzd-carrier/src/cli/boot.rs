// SPDX-License-Identifier: GPL-3.0-or-later
//! Core chainload & watchdog CLI commands (`verify`, `dry-run`, `boot`, `settle`, `skip-once`,
//! `wdog-reset`).

use super::next_val;
use mzd_carrier::manifest::{BootManifest, DEFAULT_MANIFEST_FILENAME};
use mzd_carrier::platform::{
    PlatformConfig, ReversePolarity, native_platform, trigger_imx6q_wdog1_warm_reset,
};
use mzd_carrier::stager::{GLKX_FLAG_IBC_COLD_GPIO, GLKX_FLAG_IBC_EMU, IbcEmuMode};
use mzd_carrier::{
    BootOutcome, DryRunOutcome, dry_run, execute_boot, load_state, request_skip_once, settle_boot,
    verify_all_streaming,
};
use std::path::{Path, PathBuf};

struct CommonBootArgs {
    boot_dir: PathBuf,
    manifest_path: PathBuf,
    platform_cfg: PlatformConfig,
    module_params: String,
}

fn parse_common_boot_args(
    args: &[String],
    allow_platform: bool,
    allow_params: bool,
) -> Result<CommonBootArgs, String> {
    let mut boot_dir: Option<PathBuf> = None;
    let mut manifest_path: Option<PathBuf> = None;
    let mut platform_cfg = PlatformConfig::default();
    let mut module_params = String::new();

    if let Ok(p) = std::env::var("MZD_CARRIER_REVERSE_GPIO_PATH")
        .or_else(|_| std::env::var("GREENLIGHT_BOOT_REVERSE_GPIO_PATH"))
        && !p.is_empty()
    {
        platform_cfg.reverse_gpio_paths = vec![PathBuf::from(p)];
        platform_cfg.explicit_reverse_gpio = true;
        platform_cfg.reverse_gpio_export_num = None;
    }
    if std::env::var("MZD_CARRIER_REVERSE_ACTIVE_HIGH").as_deref() == Ok("1")
        || std::env::var("GREENLIGHT_BOOT_REVERSE_ACTIVE_HIGH").as_deref() == Ok("1")
    {
        platform_cfg.reverse_polarity = ReversePolarity::ActiveHigh;
    }

    let mut ibc_emu = false;
    let mut ibc_cold_gpio = false;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--boot-dir" => {
                boot_dir = Some(PathBuf::from(next_val(args, &mut i, "--boot-dir")?));
            }
            "--manifest" => {
                manifest_path = Some(PathBuf::from(next_val(args, &mut i, "--manifest")?));
            }
            "--reverse-gpio" if allow_platform => {
                let p = PathBuf::from(next_val(args, &mut i, "--reverse-gpio")?);
                platform_cfg.reverse_gpio_paths = vec![p];
                platform_cfg.explicit_reverse_gpio = true;
                platform_cfg.reverse_gpio_export_num = None;
            }
            "--reverse-active-high" if allow_platform => {
                platform_cfg.reverse_polarity = ReversePolarity::ActiveHigh;
            }
            "--reverse-active-low" if allow_platform => {
                platform_cfg.reverse_polarity = ReversePolarity::ActiveLow;
            }
            "--escape-flag" if allow_platform => {
                let p = PathBuf::from(next_val(args, &mut i, "--escape-flag")?);
                platform_cfg.escape_flag_paths.insert(0, p);
            }
            "--quiesce-mount" if allow_platform => {
                let p = PathBuf::from(next_val(args, &mut i, "--quiesce-mount")?);
                platform_cfg.quiesce_mount_path = p;
            }
            "--vault-file" if allow_platform => {
                let p = PathBuf::from(next_val(args, &mut i, "--vault-file")?);
                platform_cfg.vault_file = Some(p);
            }
            "--vault-dir" if allow_platform => {
                let p = PathBuf::from(next_val(args, &mut i, "--vault-dir")?);
                platform_cfg.vault_dir = Some(p);
            }
            "--ibc-emu" if allow_platform => {
                ibc_emu = true;
            }
            "--ibc-cold-gpio" if allow_platform => {
                ibc_cold_gpio = true;
            }
            "--extra-cmdline" if allow_platform => {
                let extra = next_val(args, &mut i, "--extra-cmdline")?;
                if extra.is_empty()
                    || extra.len() > 256
                    || extra.bytes().any(|b| !(0x20..=0x7e).contains(&b))
                {
                    return Err(
                        "`--extra-cmdline` must be 1..=256 printable ASCII bytes".to_string()
                    );
                }
                platform_cfg.extra_cmdline = Some(extra);
            }
            "--no-bootloop-track" if allow_platform => {
                platform_cfg.skip_bootloop_tracking = true;
            }
            "--module-params" if allow_params => {
                module_params = next_val(args, &mut i, "--module-params")?;
            }
            other => return Err(format!("unknown argument `{other}`")),
        }
        i += 1;
    }

    if ibc_cold_gpio && !ibc_emu {
        return Err("`--ibc-cold-gpio` requires `--ibc-emu`".to_string());
    }
    platform_cfg.ibc_emu_mode = match (ibc_emu, ibc_cold_gpio) {
        (false, false) => IbcEmuMode::Disabled,
        (true, false) => IbcEmuMode::Standard,
        (true, true) => IbcEmuMode::ColdGpio,
        (false, true) => unreachable!(),
    };

    let (boot_dir, manifest_path) = resolve_boot_and_manifest(boot_dir, manifest_path);
    if allow_platform {
        platform_cfg.boot_mount_path = Some(boot_dir.clone());
    }
    Ok(CommonBootArgs {
        boot_dir,
        manifest_path,
        platform_cfg,
        module_params,
    })
}

fn resolve_boot_and_manifest(
    boot_dir: Option<PathBuf>,
    manifest_path: Option<PathBuf>,
) -> (PathBuf, PathBuf) {
    match (boot_dir, manifest_path) {
        (Some(d), Some(m)) => (d, m),
        (Some(d), None) => {
            let m = d.join(DEFAULT_MANIFEST_FILENAME);
            (d, m)
        }
        (None, Some(m)) => {
            let d = m
                .parent()
                .filter(|p| !p.as_os_str().is_empty())
                .map(Path::to_path_buf)
                .unwrap_or_else(|| PathBuf::from("."));
            (d, m)
        }
        (None, None) => {
            let d = PathBuf::from(".");
            let m = d.join(DEFAULT_MANIFEST_FILENAME);
            (d, m)
        }
    }
}

pub(crate) fn cmd_verify(args: &[String]) -> i32 {
    let parsed = match parse_common_boot_args(args, false, false) {
        Ok(v) => v,
        Err(e) => {
            eprintln!("error: {e}");
            return 1;
        }
    };

    let manifest = match BootManifest::from_file(&parsed.manifest_path) {
        Ok(m) => m,
        Err(e) => {
            eprintln!("VERIFY_FAIL [MANIFEST_INVALID]: {e}");
            return 10;
        }
    };

    let report = match verify_all_streaming(&parsed.boot_dir, &manifest) {
        Ok(r) => r,
        Err(e) => {
            eprintln!("VERIFY_FAIL [INTEGRITY_FAILED]: {e}");
            return 11;
        }
    };

    println!(
        "VERIFY_OK: name={:?} board={:?} schema={} kexec_mode={} total_bytes={}",
        manifest.name, manifest.board, manifest.schema, manifest.kexec_mode, report.total_bytes
    );
    for p in &report.payloads {
        println!(
            "  [{:12}] {} ({} bytes) sha256={}",
            p.kind.as_key(),
            p.rel_path,
            p.size_bytes,
            p.sha256
        );
    }
    println!(
        "  safety: max_unsettled_boots={} defer_on_reverse={} escape_hatch={}",
        manifest.safety.max_unsettled_boots,
        manifest.safety.defer_on_reverse,
        manifest.safety.escape_hatch
    );
    match load_state(&parsed.boot_dir) {
        Ok(Some(st)) => println!(
            "  state: status={} remaining={}/{} boot_count={} skip_next_boot={}",
            st.status, st.remaining_attempts, st.max_attempts, st.boot_count, st.skip_next_boot
        ),
        Ok(None) => println!("  state: fresh (no cmu-boot.state yet)"),
        Err(e) => println!("  state: WARNING ({e})"),
    }
    0
}

pub(crate) fn cmd_dry_run(args: &[String]) -> i32 {
    let parsed = match parse_common_boot_args(args, true, false) {
        Ok(v) => v,
        Err(e) => {
            eprintln!("error: {e}");
            return 1;
        }
    };

    let mut platform = native_platform(parsed.platform_cfg);
    match dry_run(&parsed.boot_dir, &parsed.manifest_path, platform.as_mut()) {
        DryRunOutcome::WouldChainload {
            manifest,
            report,
            existing_state,
            planned_state,
            reset_for_new_manifest,
        } => {
            println!(
                "DRY_RUN: WOULD_CHAINLOAD name={:?} board={:?} kexec_mode={} total_bytes={}",
                manifest.name, manifest.board, manifest.kexec_mode, report.total_bytes
            );
            for p in &report.payloads {
                println!(
                    "  verified {:12} {} ({} bytes) sha256={}",
                    p.kind.as_key(),
                    p.rel_path,
                    p.size_bytes,
                    p.sha256
                );
            }
            println!(
                "  attempt_plan: next_status={} next_remaining={}/{} next_boot_count={} reset_for_new_manifest={} had_prior_state={}",
                planned_state.status,
                planned_state.remaining_attempts,
                planned_state.max_attempts,
                planned_state.boot_count,
                reset_for_new_manifest,
                existing_state.is_some()
            );
            0
        }
        DryRunOutcome::WouldFallthrough { reason, .. } => {
            eprintln!(
                "DRY_RUN: WOULD_FALLTHROUGH_TO_STOCK [{}]: {reason}",
                reason.code_label()
            );
            reason.exit_code()
        }
    }
}

pub(crate) fn cmd_boot(args: &[String]) -> i32 {
    let parsed = match parse_common_boot_args(args, true, true) {
        Ok(v) => v,
        Err(e) => {
            eprintln!("error: {e}");
            return 1;
        }
    };

    let mut platform = native_platform(parsed.platform_cfg);
    match execute_boot(
        &parsed.boot_dir,
        &parsed.manifest_path,
        &parsed.module_params,
        platform.as_mut(),
    ) {
        BootOutcome::Chainloaded {
            manifest,
            persisted_state,
            staged_summary,
            ..
        } => {
            if let Some(st) = staged_summary {
                println!(
                    "BOOT_HANDOFF_COMPLETE: name={:?} kexec_mode={} staged_phys=0x{:08x} staged_bytes={} fnv1a=0x{:08x} cached_v2={} inplace={} ibc_emu={} ibc_cold_gpio={} remaining={}/{} boot_count={}",
                    manifest.name,
                    manifest.kexec_mode,
                    st.phys_addr,
                    st.payload_bytes,
                    st.fnv1a,
                    usize::from(st.cached_v2),
                    usize::from(st.in_place_boot),
                    usize::from((st.flags & GLKX_FLAG_IBC_EMU) != 0),
                    usize::from((st.flags & GLKX_FLAG_IBC_COLD_GPIO) != 0),
                    persisted_state.remaining_attempts,
                    persisted_state.max_attempts,
                    persisted_state.boot_count
                );
            } else {
                println!(
                    "BOOT_HANDOFF_COMPLETE: name={:?} kexec_mode={} remaining={}/{} boot_count={}",
                    manifest.name,
                    manifest.kexec_mode,
                    persisted_state.remaining_attempts,
                    persisted_state.max_attempts,
                    persisted_state.boot_count
                );
            }
            0
        }
        BootOutcome::FallthroughToStock { reason } => {
            eprintln!("FALLTHROUGH_TO_STOCK [{}]: {reason}", reason.code_label());
            reason.exit_code()
        }
    }
}

pub(crate) fn cmd_settle(args: &[String]) -> i32 {
    let parsed = match parse_common_boot_args(args, false, false) {
        Ok(v) => v,
        Err(e) => {
            eprintln!("error: {e}");
            return 1;
        }
    };

    let manifest = match BootManifest::from_file(&parsed.manifest_path) {
        Ok(m) => m,
        Err(e) => {
            eprintln!("SETTLE_FAIL [MANIFEST_INVALID]: {e}");
            return 10;
        }
    };

    match settle_boot(&parsed.boot_dir, &manifest) {
        Ok(st) => {
            println!(
                "SETTLE_OK: status={} remaining={}/{} boot_count={}",
                st.status, st.remaining_attempts, st.max_attempts, st.boot_count
            );
            0
        }
        Err(e) => {
            eprintln!("SETTLE_FAIL: {e}");
            15
        }
    }
}

pub(crate) fn cmd_skip_once(args: &[String]) -> i32 {
    let parsed = match parse_common_boot_args(args, false, false) {
        Ok(v) => v,
        Err(e) => {
            eprintln!("error: {e}");
            return 1;
        }
    };

    let manifest = match BootManifest::from_file(&parsed.manifest_path) {
        Ok(m) => m,
        Err(e) => {
            eprintln!("SKIP_ONCE_FAIL [MANIFEST_INVALID]: {e}");
            return 10;
        }
    };

    match request_skip_once(&parsed.boot_dir, &manifest) {
        Ok(st) => {
            println!(
                "SKIP_ONCE_OK: skip_next_boot={} status={} remaining={}/{} boot_count={}",
                st.skip_next_boot, st.status, st.remaining_attempts, st.max_attempts, st.boot_count
            );
            0
        }
        Err(e) => {
            eprintln!("SKIP_ONCE_FAIL: {e}");
            15
        }
    }
}

pub(crate) fn cmd_wdog_reset(args: &[String]) -> i32 {
    let mut confirm = false;
    let mut dry_run = false;
    let mut dev_mem: Option<PathBuf> = None;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--confirm-wdog1-warm-reset" => confirm = true,
            "--dry-run" => dry_run = true,
            "--dev-mem" => match next_val(args, &mut i, "--dev-mem") {
                Ok(v) => dev_mem = Some(PathBuf::from(v)),
                Err(e) => {
                    eprintln!("error: {e}");
                    return 1;
                }
            },
            other => {
                eprintln!("error: unknown argument `{other}` for wdog-reset");
                return 1;
            }
        }
        i += 1;
    }
    if !confirm && !dry_run {
        eprintln!(
            "WDOG1_WARM_RESET_FAIL: explicit --confirm-wdog1-warm-reset or --dry-run is required"
        );
        return 1;
    }
    match trigger_imx6q_wdog1_warm_reset(dev_mem.as_deref(), dry_run) {
        Ok(msg) => {
            println!("{msg}");
            0
        }
        Err(e) => {
            eprintln!("WDOG1_WARM_RESET_FAIL: {e}");
            15
        }
    }
}
