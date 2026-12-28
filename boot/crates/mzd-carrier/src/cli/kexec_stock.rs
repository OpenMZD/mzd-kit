// SPDX-License-Identifier: GPL-3.0-or-later
//! `mzd-carrier kexec-stock` CLI orchestration (TOOB extraction, Stage 2 / flash-helper overlays,
//! dry-run reporting, and `SYS_kexec_load` / `oc_kexec_jump.ko` execution).

use super::kexec_stock_args::{KexecExecMode, KexecStockArgs, parse_kexec_stock_args};
use mzd_carrier::flash_helper::{
    FlashHelperAction, FlashHelperBuildInputs, MAX_OPTION_A2_BIN_BYTES, MAX_STAGE2_OVERLAY_BYTES,
    Stage2OverlayAction, Stage2OverlayBuildInputs, build_flash_helper_initrd,
    build_stage2_overlay_initrd, patch_cmdline_for_flash_helper, patch_cmdline_for_stage2_menu,
};
use mzd_carrier::kexec_stock::{
    KexecStockPlan, MAX_STOCK_CMDLINE_BYTES, MAX_STOCK_INITRD_BYTES, MAX_STOCK_ZIMAGE_SOLO,
    StockKexecInputs, execute_stock_kexec, execute_stock_pid1_via_module,
    extract_stock_from_toob_image, native_kexec_transport, plan_stock_kexec, read_regular_bounded,
};
use mzd_carrier::platform::{PlatformConfig, native_platform};
use mzd_carrier::sha256::{Digest, Sha256};
use mzd_carrier::stager::{
    MAX_STAGED_JUMP_MODULE_BYTES, module_supports_glk2_cached, module_supports_stock_pid1,
    prepare_stock_pid1_stage_payload,
};
use mzd_carrier::vip_keepalive::VipHeartbeatGuard;
use std::path::Path;

struct LoadedStockPayloads {
    zimage: Vec<u8>,
    initrd: Option<Vec<u8>>,
    cmdline: String,
    factory_sector0: Option<[u8; 512]>,
}

struct Stage2Summary {
    action_label: String,
    action_overlay_bytes: usize,
    stage2_overlay_bytes: usize,
}

enum OverlaySummary {
    None,
    Stage2(Stage2Summary),
    FlashHelper {
        action: String,
        overlay_bytes: usize,
    },
}

pub(crate) fn cmd_kexec_stock(args: &[String]) -> i32 {
    let parsed = match parse_kexec_stock_args(args) {
        Ok(p) => p,
        Err(e) => {
            eprintln!("KEXEC_STOCK_FAIL: {e}");
            return 1;
        }
    };

    // Keep the Renesas VIP MCU active-mode ~7 s watchdog alive across TOOB extraction,
    // CPIO overlay packing, and SHA-256 verification during warm-Stock -> Linux 7 -> PID-1
    // handoffs (best-effort; skips if `--dry-run` or another process already owns /dev/spidev1.0).
    let vip_guard = if parsed.exec_mode == KexecExecMode::DryRun {
        None
    } else {
        VipHeartbeatGuard::start_best_effort()
    };

    if let Err(code) = check_reverse_interlock(&parsed) {
        return code;
    }

    let mut payloads = match load_base_payloads(&parsed) {
        Ok(p) => p,
        Err(msg) => {
            eprintln!("KEXEC_STOCK_FAIL: {msg}");
            return 11;
        }
    };
    let mut expected_initrd_sha256 = parsed.expected_initrd_sha256;

    let overlay_summary =
        match apply_requested_overlay(&parsed, &mut payloads, &mut expected_initrd_sha256) {
            Ok(s) => s,
            Err(msg) => {
                eprintln!("KEXEC_STOCK_FAIL: {msg}");
                return 11;
            }
        };

    let plan = match plan_stock_kexec(StockKexecInputs {
        zimage: payloads.zimage,
        initrd: payloads.initrd,
        cmdline: payloads.cmdline,
        mach_type: parsed.mach_type,
        revision: parsed.revision,
        mem_size_bytes: parsed.mem_size_bytes,
        expected_zimage_sha256: parsed.expected_zimage_sha256,
        expected_initrd_sha256,
    }) {
        Ok(p) => p,
        Err(e) => {
            eprintln!("KEXEC_STOCK_FAIL: {e}");
            return 11;
        }
    };

    let via_module_bytes = match load_via_kexec_module(&parsed) {
        Ok(b) => b,
        Err(msg) => {
            eprintln!("KEXEC_STOCK_FAIL: {msg}");
            return 11;
        }
    };

    if parsed.exec_mode == KexecExecMode::DryRun {
        return print_dry_run_plan(&plan, &overlay_summary, via_module_bytes.is_some());
    }

    // Strictly stop and join the VIP SPI keepalive thread (flushing a final `0x0030` heartbeat
    // and closing `/dev/spidev1.0`) BEFORE `SYS_kexec_load` / `SYS_init_module` jump.
    if let Some(guard) = vip_guard {
        let stats = guard.stop_and_join();
        println!(
            "KEXEC_STOCK_VIP_KEEPALIVE: transfers={} acks={} valid={} nacks={} hb={} wdi={} cs_change={}",
            stats.transfers,
            stats.rx_acks,
            stats.rx_valid,
            stats.rx_nacks,
            stats.hb_queued,
            stats.wdi_kicks,
            stats.cs_change
        );
    }

    if let Some(ref ko_bytes) = via_module_bytes {
        return execute_via_module(&parsed, &plan, ko_bytes, &overlay_summary);
    }
    execute_via_native(&parsed, &plan, &overlay_summary)
}

fn check_reverse_interlock(parsed: &KexecStockArgs) -> Result<(), i32> {
    let Some(ref rev_path) = parsed.reverse_gpio else {
        return Ok(());
    };
    let cfg = PlatformConfig {
        reverse_gpio_paths: vec![rev_path.clone()],
        explicit_reverse_gpio: true,
        reverse_gpio_export_num: None,
        reverse_polarity: parsed.reverse_polarity,
        ..PlatformConfig::default()
    };
    let mut plat = native_platform(cfg);
    match plat.is_reverse_engaged() {
        Ok(true) => {
            eprintln!("KEXEC_STOCK_DEFERRED [REVERSE_ENGAGED]: FMVSS 111 Reverse GPIO asserted");
            Err(13)
        }
        Ok(false) => Ok(()),
        Err(e) => {
            eprintln!("KEXEC_STOCK_DEFERRED [REVERSE_PROBE_FAILED]: {e}");
            Err(13)
        }
    }
}

fn load_base_payloads(parsed: &KexecStockArgs) -> Result<LoadedStockPayloads, String> {
    let (zimage, initrd, mut cmdline, factory_sector0) =
        if let Some(ref img_path) = parsed.ffx00_image {
            let ext = extract_stock_from_toob_image(img_path).map_err(|e| e.to_string())?;
            (
                ext.zimage,
                ext.initrd,
                ext.cmdline,
                Some(ext.factory_sector0),
            )
        } else {
            let zpath = parsed.zimage_path.as_ref().unwrap();
            let zbytes = read_regular_bounded(zpath, MAX_STOCK_ZIMAGE_SOLO as u64)
                .map_err(|e| e.to_string())?;
            let ibytes = match parsed.initrd_path {
                Some(ref ipath) => Some(
                    read_regular_bounded(ipath, MAX_STOCK_INITRD_BYTES as u64)
                        .map_err(|e| e.to_string())?,
                ),
                None => None,
            };
            (zbytes, ibytes, String::new(), None)
        };

    if parsed.flash_helper_action.is_none() && parsed.stage2_overlay_path.is_none() {
        if let Some(ref c) = parsed.cmdline_arg {
            cmdline = c.clone();
        }
    } else if let Some(ref c) = parsed.stock_cmdline_arg {
        cmdline = c.clone();
    }

    if let Some(ref cpath) = parsed.cmdline_file {
        let raw = read_regular_bounded(cpath, (MAX_STOCK_CMDLINE_BYTES + 512) as u64)
            .map_err(|e| e.to_string())?;
        let end = raw.iter().position(|&b| b == 0).unwrap_or(raw.len());
        let s =
            std::str::from_utf8(&raw[..end]).map_err(|e| format!("non-UTF-8 cmdline file: {e}"))?;
        cmdline = s.trim_end_matches(['\r', '\n']).to_string();
    }

    Ok(LoadedStockPayloads {
        zimage,
        initrd,
        cmdline,
        factory_sector0,
    })
}

fn apply_requested_overlay(
    parsed: &KexecStockArgs,
    payloads: &mut LoadedStockPayloads,
    expected_initrd_sha256: &mut Option<Digest>,
) -> Result<OverlaySummary, String> {
    if let Some(ref ov_path) = parsed.stage2_overlay_path {
        let stock_initrd = payloads.initrd.as_ref().ok_or_else(|| {
            "Stock TOOB image has no type=1 initrd for Stage 2 overlay".to_string()
        })?;
        verify_stock_initrd_digest(stock_initrd, *expected_initrd_sha256, "Stage 2 overlay")?;

        let ov_bytes = read_regular_bounded(ov_path, MAX_STAGE2_OVERLAY_BYTES)
            .map_err(|e| format!("read --stage2-overlay {}: {e}", ov_path.display()))?;
        if let Some(exp_ov_sha) = parsed.expected_stage2_overlay_sha256 {
            let got = Sha256::hash_bytes(&ov_bytes);
            if got != exp_ov_sha {
                return Err(format!(
                    "--stage2-overlay SHA-256 mismatch: got {got}, expected {exp_ov_sha}"
                ));
            }
        }

        let action_label = parsed
            .stage2_action
            .as_deref()
            .unwrap_or("stage2-menu")
            .to_string();
        let action = match action_label.as_str() {
            "stage2-menu" => Stage2OverlayAction::Menu {
                initial_screen: parsed
                    .stage2_initial_screen
                    .clone()
                    .unwrap_or_else(|| "menu".to_string()),
                bench_stdin: parsed.stage2_bench_stdin,
            },
            "path-a-uninstall" => Stage2OverlayAction::PathAUninstall {
                os_name: parsed.os_name.clone(),
                scratch_dev: parsed.scratch_dev.clone(),
            },
            _ => unreachable!(),
        };
        let s2_res = build_stage2_overlay_initrd(&Stage2OverlayBuildInputs {
            stock_initrd,
            factory_sector0: payloads.factory_sector0.as_ref().unwrap(),
            stage2_overlay: &ov_bytes,
            action,
            expected_stock_sha256: parsed.expected_stock_sha256,
        })
        .map_err(|e| e.to_string())?;

        *expected_initrd_sha256 = Some(s2_res.initrd_sha256);
        payloads.initrd = Some(s2_res.initrd);
        payloads.cmdline =
            patch_cmdline_for_stage2_menu(&payloads.cmdline, parsed.stage2_bench_stdin);
        return Ok(OverlaySummary::Stage2(Stage2Summary {
            action_label,
            action_overlay_bytes: s2_res.action_overlay_bytes,
            stage2_overlay_bytes: s2_res.stage2_overlay_bytes,
        }));
    }

    if let Some(ref action_name) = parsed.flash_helper_action {
        let stock_initrd = payloads
            .initrd
            .as_ref()
            .ok_or_else(|| "Stock TOOB image has no type=1 initrd for flash-helper".to_string())?;
        verify_stock_initrd_digest(
            stock_initrd,
            *expected_initrd_sha256,
            "flash-helper overlay",
        )?;

        let option_a2_bin =
            read_regular_bounded(&parsed.option_a2_bin_path, MAX_OPTION_A2_BIN_BYTES).map_err(
                |e| {
                    format!(
                        "read option-a2-ffx00 binary {}: {e}",
                        parsed.option_a2_bin_path.display()
                    )
                },
            )?;
        let action = match action_name.as_str() {
            "uninstall" => FlashHelperAction::Uninstall {
                restore_erased_fill: parsed.restore_erased_fill,
                scrub_boot1: parsed.scrub_boot1.unwrap_or(parsed.restore_erased_fill),
                os_name: parsed.os_name.clone(),
            },
            "path-a-uninstall" => FlashHelperAction::PathAUninstall {
                os_name: parsed.os_name.clone(),
                scratch_dev: parsed.scratch_dev.clone(),
            },
            _ => unreachable!(),
        };
        let helper_res = build_flash_helper_initrd(&FlashHelperBuildInputs {
            stock_initrd,
            factory_sector0: payloads.factory_sector0.as_ref().unwrap(),
            option_a2_bin: &option_a2_bin,
            action,
            expected_stock_sha256: parsed.expected_stock_sha256,
        })
        .map_err(|e| e.to_string())?;

        *expected_initrd_sha256 = Some(helper_res.initrd_sha256);
        payloads.initrd = Some(helper_res.initrd);
        payloads.cmdline = patch_cmdline_for_flash_helper(&payloads.cmdline);
        return Ok(OverlaySummary::FlashHelper {
            action: action_name.clone(),
            overlay_bytes: helper_res.overlay_bytes,
        });
    }

    Ok(OverlaySummary::None)
}

fn verify_stock_initrd_digest(
    stock_initrd: &[u8],
    expected: Option<Digest>,
    context: &str,
) -> Result<(), String> {
    if let Some(exp) = expected {
        let actual = Sha256::hash_bytes(stock_initrd);
        if actual != exp {
            return Err(format!(
                "Stock initrd SHA-256 mismatch before {context}: got {actual}, expected {exp}"
            ));
        }
    }
    Ok(())
}

fn load_via_kexec_module(parsed: &KexecStockArgs) -> Result<Option<Vec<u8>>, String> {
    let Some(ref ko_path) = parsed.via_kexec_module else {
        return Ok(None);
    };
    let bytes = read_regular_bounded(ko_path, MAX_STAGED_JUMP_MODULE_BYTES)
        .map_err(|e| format!("read --via-kexec-module {}: {e}", ko_path.display()))?;
    if !module_supports_glk2_cached(&bytes) || !module_supports_stock_pid1(&bytes) {
        return Err(format!(
            "{} lacks required glkx_abi=v2_cached / glkx_stock_pid1=1 ABI markers",
            ko_path.display()
        ));
    }
    Ok(Some(bytes))
}

fn print_dry_run_plan(
    plan: &KexecStockPlan,
    overlay: &OverlaySummary,
    has_via_module: bool,
) -> i32 {
    let sp1h_note = if has_via_module {
        match prepare_stock_pid1_stage_payload(plan) {
            Ok((sp_plan, sp_prep)) => format!(
                " via_kexec_module=glkx_stock_pid1 sp1h_payload_bytes={} sp1h_fnv1a=0x{:08x}",
                sp_plan.payload_aligned_bytes, sp_prep.fnv1a
            ),
            Err(e) => {
                eprintln!("KEXEC_STOCK_FAIL: prepare SP1H payload: {e}");
                return 11;
            }
        }
    } else {
        String::new()
    };

    let overlay_note = match overlay {
        OverlaySummary::None => String::new(),
        OverlaySummary::FlashHelper {
            action,
            overlay_bytes,
        } => format!(" flash_helper_action={action} overlay_bytes={overlay_bytes}"),
        OverlaySummary::Stage2(s) => format!(
            " stage2_action={} action_overlay_bytes={} stage2_overlay_bytes={}",
            s.action_label, s.action_overlay_bytes, s.stage2_overlay_bytes
        ),
    };

    println!(
        "KEXEC_STOCK_DRY_RUN: entry=0x{:08x} mach_type=0x{:04x} atags=0x{:08x} zimage=0x{:08x} segments={} zimage_sha256={}{}{}{}",
        plan.entry_phys,
        plan.mach_type,
        plan.atags_phys,
        plan.zimage_phys,
        plan.segments.len(),
        plan.zimage_sha256,
        plan.initrd_sha256
            .map(|d| format!(" initrd_sha256={d}"))
            .unwrap_or_default(),
        overlay_note,
        sp1h_note
    );
    for seg in &plan.segments {
        println!(
            "  segment {:14} phys=0x{:08x} bufsz={} memsz={}",
            seg.name,
            seg.phys_addr,
            seg.data.len(),
            seg.mem_size
        );
    }
    0
}

fn execute_via_module(
    parsed: &KexecStockArgs,
    plan: &KexecStockPlan,
    ko_bytes: &[u8],
    overlay: &OverlaySummary,
) -> i32 {
    let ko_path = parsed
        .via_kexec_module
        .as_deref()
        .unwrap_or_else(|| Path::new("oc_kexec_jump.ko"));
    let mut cfg = PlatformConfig::default();
    if let Some(ref qm) = parsed.quiesce_mount {
        cfg.quiesce_mount_path = qm.clone();
    }
    let mut plat = native_platform(cfg);
    match execute_stock_pid1_via_module(plan, ko_path, ko_bytes, plat.as_mut()) {
        Ok(summary) => {
            let overlay_note = match overlay {
                OverlaySummary::None => String::new(),
                OverlaySummary::FlashHelper { action, .. } => {
                    format!(" flash_helper_action={action}")
                }
                OverlaySummary::Stage2(s) => format!(" stage2_action={}", s.action_label),
            };
            println!(
                "KEXEC_STOCK_OK: mode=glkx_stock_pid1 mach_type=0x{:04x} payload_bytes={} fnv1a=0x{:08x} zimage_sha256={}{}",
                plan.mach_type,
                summary.payload_aligned_bytes,
                summary.fnv1a,
                plan.zimage_sha256,
                overlay_note,
            );
            0
        }
        Err(e) => {
            eprintln!("KEXEC_STOCK_FAIL: {e}");
            15
        }
    }
}

fn execute_via_native(
    parsed: &KexecStockArgs,
    plan: &KexecStockPlan,
    overlay: &OverlaySummary,
) -> i32 {
    let load_only = parsed.exec_mode == KexecExecMode::LoadOnly;
    let mut transport = native_kexec_transport();
    match execute_stock_kexec(plan, transport.as_mut(), load_only) {
        Ok(()) => {
            let fh_note = match overlay {
                OverlaySummary::FlashHelper { action, .. } => {
                    format!(" flash_helper_action={action}")
                }
                OverlaySummary::None | OverlaySummary::Stage2(_) => String::new(),
            };
            println!(
                "KEXEC_STOCK_OK: entry=0x{:08x} mach_type=0x{:04x} segments={} load_only={} zimage_sha256={}{}",
                plan.entry_phys,
                plan.mach_type,
                plan.segments.len(),
                usize::from(load_only),
                plan.zimage_sha256,
                fh_note,
            );
            0
        }
        Err(e) => {
            eprintln!("KEXEC_STOCK_FAIL: {e}");
            15
        }
    }
}
