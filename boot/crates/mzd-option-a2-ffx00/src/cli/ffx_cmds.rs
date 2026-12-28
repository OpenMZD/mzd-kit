// SPDX-License-Identifier: GPL-3.0-or-later
//! `/dev/ffx00` inspect, preflight, backup-stock, install-stage1, and revert CLI subcommands.

use super::next_val;
use option_a2_ffx00::mzf1::{
    FactorySector0Source, Mzf1AnchorOutcome, resolve_factory_sector0_with_fallback,
};
use option_a2_ffx00::preflight::{
    Boot1CanvasState, DEFAULT_GREENLIGHT_BOOT1_MAGICS, verify_bootloader_allowlist,
    verify_clean_canvas,
};
use option_a2_ffx00::sha256::Digest;
use option_a2_ffx00::{
    DEFAULT_STAGE1_CMDLINE, RevertOptions, SECTOR_SIZE, Stage1InstallOptions, WriteSafetyAuth,
    extract_stock_toob_image, inspect_target, install_stage1_toob, read_bounded_regular,
    revert_to_factory, revert_to_factory_from_bytes, write_atomic_regular_backup,
};
use std::path::PathBuf;

pub(crate) fn cmd_inspect(args: &[String]) -> i32 {
    let mut target: Option<PathBuf> = None;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--target" => match next_val(args, &mut i, "--target") {
                Ok(v) => target = Some(PathBuf::from(v)),
                Err(e) => {
                    eprintln!("INSPECT_FAIL: {e}");
                    return 1;
                }
            },
            other => {
                eprintln!("INSPECT_FAIL: unknown argument `{other}`");
                return 1;
            }
        }
        i += 1;
    }
    let Some(target) = target else {
        eprintln!("INSPECT_FAIL: `--target <PATH>` is required");
        return 1;
    };

    match inspect_target(&target) {
        Ok(rep) => {
            println!(
                "INSPECT_OK: bytes={} sectors={} block_dev={} sector0_sha256={} stock_1_7788_sha256={} tail_erased_fe={} ibc_sim_ok={}",
                rep.size_bytes,
                rep.total_sectors,
                usize::from(rep.is_block_device),
                rep.sector0_sha256,
                rep.stock_protected_sha256,
                usize::from(rep.tail_is_erased_fe),
                usize::from(rep.ibc_sim_all_ok),
            );
            if let Some(tbl) = rep.toob {
                for (idx, e) in tbl.entries.iter().enumerate() {
                    println!(
                        "  entry[{idx}]: type={} payload_bytes={} start_sector={} num_sectors={} end_excl={}",
                        e.kind,
                        e.payload_bytes,
                        e.start_sector,
                        e.num_sectors,
                        e.start_sector + e.num_sectors
                    );
                }
            } else if let Some(err) = rep.toob_error {
                println!("  toob_status: INVALID ({err})");
            }
            0
        }
        Err(e) => {
            eprintln!("INSPECT_FAIL: {e}");
            2
        }
    }
}

pub(crate) fn cmd_preflight(args: &[String]) -> i32 {
    let mut target: Option<PathBuf> = None;
    let mut boot1: Option<PathBuf> = None;
    let mut mtd0: Option<PathBuf> = None;
    let mut mtd1: Option<PathBuf> = None;
    let mut mtd2: Option<PathBuf> = None;
    let mut allow_mtd0: Vec<Digest> = Vec::new();
    let mut allow_mtd2: Vec<Digest> = Vec::new();
    let mut allow_upgrade = false;

    let mut i = 0;
    while i < args.len() {
        let step: Result<(), String> = (|| {
            match args[i].as_str() {
                "--target" => target = Some(PathBuf::from(next_val(args, &mut i, "--target")?)),
                "--boot1" => boot1 = Some(PathBuf::from(next_val(args, &mut i, "--boot1")?)),
                "--mtd0" => mtd0 = Some(PathBuf::from(next_val(args, &mut i, "--mtd0")?)),
                "--mtd1" => mtd1 = Some(PathBuf::from(next_val(args, &mut i, "--mtd1")?)),
                "--mtd2" => mtd2 = Some(PathBuf::from(next_val(args, &mut i, "--mtd2")?)),
                "--allow-mtd0-sha256" => {
                    allow_mtd0.push(Digest::from_hex(&next_val(
                        args,
                        &mut i,
                        "--allow-mtd0-sha256",
                    )?)?);
                }
                "--allow-mtd2-sha256" => {
                    allow_mtd2.push(Digest::from_hex(&next_val(
                        args,
                        &mut i,
                        "--allow-mtd2-sha256",
                    )?)?);
                }
                "--allow-upgrade" => allow_upgrade = true,
                other => return Err(format!("unknown argument `{other}`")),
            }
            Ok(())
        })();
        if let Err(e) = step {
            eprintln!("PREFLIGHT_FAIL: {e}");
            return 1;
        }
        i += 1;
    }

    let Some(target) = target else {
        eprintln!("PREFLIGHT_FAIL: `--target <PATH>` is required");
        return 1;
    };

    let mut bl_info = String::from("bootloader_checked=0");
    if mtd0.is_some() || mtd1.is_some() || mtd2.is_some() {
        let (Some(m0), Some(m1), Some(m2)) = (mtd0, mtd1, mtd2) else {
            eprintln!(
                "PREFLIGHT_FAIL: `--mtd0`, `--mtd1`, and `--mtd2` must all be supplied together"
            );
            return 1;
        };
        match verify_bootloader_allowlist(&m0, &m1, &m2, &allow_mtd0, &allow_mtd2) {
            Ok(bl) => {
                bl_info = format!(
                    "bootloader_checked=1 mtd0_sha256={} mtd1_b0=0x{:02x} mtd2_sha256={}",
                    bl.mtd0_sha256, bl.mtd1_first_byte, bl.mtd2_sha256
                );
            }
            Err(e) => {
                eprintln!("PREFLIGHT_FAIL: {e}");
                return 2;
            }
        }
    }

    match verify_clean_canvas(
        &target,
        boot1.as_deref(),
        allow_upgrade,
        DEFAULT_GREENLIGHT_BOOT1_MAGICS,
    ) {
        Ok(cc) => {
            let b1_str = match cc.boot1_state {
                None => "unchecked".to_string(),
                Some(Boot1CanvasState::BlankZero) => "blank_00".to_string(),
                Some(Boot1CanvasState::BlankFf) => "blank_ff".to_string(),
                Some(Boot1CanvasState::ExistingGreenlight(m)) => {
                    format!("greenlight_{}", String::from_utf8_lossy(&m))
                }
            };
            println!(
                "PREFLIGHT_OK: {bl_info} ffx00_tail_erased_fe={} ffx00_existing_a2={} boot1_bytes={} boot1_state={b1_str}",
                usize::from(cc.ffx00_tail_erased_fe),
                usize::from(cc.ffx00_is_existing_option_a2),
                cc.boot1_bytes.unwrap_or(0),
            );
            0
        }
        Err(e) => {
            eprintln!("PREFLIGHT_FAIL: {e}");
            2
        }
    }
}

pub(crate) fn cmd_backup_stock(args: &[String]) -> i32 {
    let mut target: Option<PathBuf> = None;
    let mut factory_s0: Option<PathBuf> = None;
    let mut out_path: Option<PathBuf> = None;

    let mut i = 0;
    while i < args.len() {
        let step: Result<(), String> = (|| {
            match args[i].as_str() {
                "--target" => target = Some(PathBuf::from(next_val(args, &mut i, "--target")?)),
                "--factory-sector0" => {
                    factory_s0 = Some(PathBuf::from(next_val(args, &mut i, "--factory-sector0")?))
                }
                "--out" => out_path = Some(PathBuf::from(next_val(args, &mut i, "--out")?)),
                other => return Err(format!("unknown argument `{other}`")),
            }
            Ok(())
        })();
        if let Err(e) = step {
            eprintln!("BACKUP_STOCK_FAIL: {e}");
            return 1;
        }
        i += 1;
    }

    let (Some(target), Some(factory_s0), Some(out_path)) = (target, factory_s0, out_path) else {
        eprintln!("BACKUP_STOCK_FAIL: `--target`, `--factory-sector0`, and `--out` are required");
        return 1;
    };

    match extract_stock_toob_image(&target, &factory_s0) {
        Ok((bytes, stock_1_7788_sha)) => {
            let stock_0_7783_sha = match write_atomic_regular_backup(&out_path, &bytes) {
                Ok(d) => d,
                Err(e) => {
                    eprintln!("BACKUP_STOCK_FAIL: {e}");
                    return 2;
                }
            };
            println!(
                "BACKUP_STOCK_OK: bytes={} stock_0_7783_sha256={} stock_1_7788_sha256={}",
                bytes.len(),
                stock_0_7783_sha,
                stock_1_7788_sha
            );
            0
        }
        Err(e) => {
            eprintln!("BACKUP_STOCK_FAIL: {e}");
            2
        }
    }
}

pub(crate) fn cmd_install_stage1(args: &[String]) -> i32 {
    let mut target: Option<PathBuf> = None;
    let mut stage1_bin: Option<PathBuf> = None;
    let mut factory_s0: Option<PathBuf> = None;
    let mut opts = Stage1InstallOptions {
        cmdline: DEFAULT_STAGE1_CMDLINE.to_string(),
        dry_run: false,
        ..Stage1InstallOptions::default()
    };

    let mut i = 0;
    while i < args.len() {
        let step: Result<(), String> = (|| {
            match args[i].as_str() {
                "--target" => target = Some(PathBuf::from(next_val(args, &mut i, "--target")?)),
                "--stage1-bin" => {
                    stage1_bin = Some(PathBuf::from(next_val(args, &mut i, "--stage1-bin")?))
                }
                "--factory-sector0" => {
                    factory_s0 = Some(PathBuf::from(next_val(args, &mut i, "--factory-sector0")?))
                }
                "--boot1" => {
                    opts.boot1_path = Some(PathBuf::from(next_val(args, &mut i, "--boot1")?))
                }
                "--cmdline" => opts.cmdline = next_val(args, &mut i, "--cmdline")?,
                "--expected-stock-sha256" => {
                    let h = next_val(args, &mut i, "--expected-stock-sha256")?;
                    opts.expected_stock_sha256 = Some(Digest::from_hex(&h)?);
                }
                "--expected-stage1-sha256" => {
                    let h = next_val(args, &mut i, "--expected-stage1-sha256")?;
                    opts.expected_stage1_sha256 = Some(Digest::from_hex(&h)?);
                }
                "--skip-clean-canvas" => opts.require_clean_canvas = false,
                "--no-upgrade" => opts.allow_upgrade_from_option_a2 = false,
                "--dry-run" => opts.dry_run = true,
                "--allow-regular-file" => opts.auth.allow_regular_file = true,
                "--i-have-human-signoff-and-backup" => opts.auth.human_signoff_and_backup = true,
                "--confirm-device-size" => {
                    let raw = next_val(args, &mut i, "--confirm-device-size")?;
                    let v = raw
                        .parse::<u64>()
                        .map_err(|_| format!("invalid --confirm-device-size `{raw}`"))?;
                    opts.auth.confirmed_device_size = Some(v);
                }
                other => return Err(format!("unknown argument `{other}`")),
            }
            Ok(())
        })();
        if let Err(e) = step {
            eprintln!("STAGE1_INSTALL_FAIL: {e}");
            return 1;
        }
        i += 1;
    }

    let (Some(target), Some(stage1_bin), Some(factory_s0_path)) = (target, stage1_bin, factory_s0)
    else {
        eprintln!(
            "STAGE1_INSTALL_FAIL: `--target`, `--stage1-bin`, and `--factory-sector0` are all required"
        );
        return 1;
    };

    let s0_bytes = match read_bounded_regular(&factory_s0_path, SECTOR_SIZE as u64) {
        Ok(b) if b.len() == SECTOR_SIZE => {
            let mut arr = [0u8; SECTOR_SIZE];
            arr.copy_from_slice(&b);
            arr
        }
        Ok(b) => {
            eprintln!(
                "STAGE1_INSTALL_FAIL: factory-sector0 must be exactly {SECTOR_SIZE} bytes (got {})",
                b.len()
            );
            return 1;
        }
        Err(e) => {
            eprintln!("STAGE1_INSTALL_FAIL: {e}");
            return 1;
        }
    };

    match install_stage1_toob(&target, &stage1_bin, &s0_bytes, &opts) {
        Ok(rep) => {
            let mzf1_tag = match rep.mzf1_outcome {
                None => "none".to_string(),
                Some(Mzf1AnchorOutcome::WrittenFresh { boot1_factory_fill }) => {
                    format!("written_fill_0x{boot1_factory_fill:02x}")
                }
                Some(Mzf1AnchorOutcome::Preserved {
                    boot1_factory_fill,
                    healed_slot,
                }) => format!(
                    "preserved_fill_0x{boot1_factory_fill:02x}_healed_{}",
                    usize::from(healed_slot)
                ),
                Some(Mzf1AnchorOutcome::DryRun {
                    already_present,
                    boot1_factory_fill,
                }) => format!(
                    "dryrun_present_{}_fill_0x{boot1_factory_fill:02x}",
                    usize::from(already_present)
                ),
            };
            println!(
                "STAGE1_INSTALL_OK: dry_run={} sector0_flipped={} stage0_reverted_stock={} stage1_ver={} stage1_bytes={} stage1_sectors={} tail_margin_sectors={} mzf1={mzf1_tag} stage1_sha256={} stock_1_7788_sha256={} new_sector0_sha256={}",
                usize::from(rep.dry_run),
                usize::from(rep.sector0_flipped),
                usize::from(rep.stage0_reverted_stock),
                rep.stage1_header.semver_string(),
                rep.stage1_bytes,
                rep.stage1_sectors,
                rep.tail_margin_sectors,
                rep.stage1_sha256,
                rep.stock_protected_sha256,
                rep.new_sector0_sha256,
            );
            0
        }
        Err(e) => {
            eprintln!("STAGE1_INSTALL_FAIL: {e}");
            2
        }
    }
}

pub(crate) fn cmd_revert(args: &[String]) -> i32 {
    let mut target: Option<PathBuf> = None;
    let mut factory_s0: Option<PathBuf> = None;
    let mut stock_toob_fallback: Option<PathBuf> = None;
    let mut opts = RevertOptions {
        dry_run: false,
        auth: WriteSafetyAuth::default(),
        ..RevertOptions::default()
    };

    let mut i = 0;
    while i < args.len() {
        let step: Result<(), String> = (|| {
            match args[i].as_str() {
                "--target" => target = Some(PathBuf::from(next_val(args, &mut i, "--target")?)),
                "--factory-sector0" => {
                    factory_s0 = Some(PathBuf::from(next_val(args, &mut i, "--factory-sector0")?))
                }
                "--boot1" => {
                    opts.boot1_path = Some(PathBuf::from(next_val(args, &mut i, "--boot1")?))
                }
                "--stock-toob-fallback" => {
                    stock_toob_fallback = Some(PathBuf::from(next_val(
                        args,
                        &mut i,
                        "--stock-toob-fallback",
                    )?))
                }
                "--expected-stock-sha256" => {
                    let h = next_val(args, &mut i, "--expected-stock-sha256")?;
                    opts.expected_stock_sha256 = Some(Digest::from_hex(&h)?);
                }
                "--restore-erased-fill" => opts.restore_erased_fill = true,
                "--scrub-boot1" => opts.scrub_boot1 = true,
                "--dry-run" => opts.dry_run = true,
                "--allow-regular-file" => opts.auth.allow_regular_file = true,
                "--i-have-human-signoff-and-backup" => opts.auth.human_signoff_and_backup = true,
                "--confirm-device-size" => {
                    let raw = next_val(args, &mut i, "--confirm-device-size")?;
                    let v = raw
                        .parse::<u64>()
                        .map_err(|_| format!("invalid --confirm-device-size `{raw}`"))?;
                    opts.auth.confirmed_device_size = Some(v);
                }
                other => return Err(format!("unknown argument `{other}`")),
            }
            Ok(())
        })();
        if let Err(e) = step {
            eprintln!("REVERT_FAIL: {e}");
            return 1;
        }
        i += 1;
    }

    let Some(target) = target else {
        eprintln!("REVERT_FAIL: `--target` is required");
        return 1;
    };

    let (res, s0_src) = if let Some(ref f_s0) = factory_s0 {
        (revert_to_factory(&target, f_s0, &opts), "file")
    } else if opts.boot1_path.is_some() || stock_toob_fallback.is_some() {
        match resolve_factory_sector0_with_fallback(
            opts.boot1_path.as_deref(),
            stock_toob_fallback.as_deref(),
        ) {
            Ok(resolved) => {
                if opts.expected_stock_sha256.is_none() {
                    opts.expected_stock_sha256 = resolved.stock_protected_sha256;
                }
                let src_label = match resolved.source {
                    FactorySector0Source::Boot1Mzf1 { .. } => "boot1_mzf1",
                    FactorySector0Source::StockToobFallback => "stock_toob_fallback",
                };
                (
                    revert_to_factory_from_bytes(&target, &resolved.factory_sector0, &opts),
                    src_label,
                )
            }
            Err(e) => {
                eprintln!("REVERT_FAIL: {e}");
                return 2;
            }
        }
    } else {
        eprintln!(
            "REVERT_FAIL: provide `--factory-sector0 <FILE>` or `--boot1 <PATH>` / `--stock-toob-fallback <FILE>`"
        );
        return 1;
    };

    match res {
        Ok(rep) => {
            let boot1_str = match rep.boot1_scrub {
                Some(ref s) => format!(
                    " boot1_scrubbed=1 boot1_fill=0x{:02x} boot1_sha256={}",
                    s.fill_byte, s.full_boot1_sha256
                ),
                None => String::from(" boot1_scrubbed=0"),
            };
            println!(
                "REVERT_OK: dry_run={} restored_erased_fill={} sector0_source={s0_src} factory_sector0_sha256={} stock_1_7788_sha256={} full_image_sha256={}{boot1_str}",
                usize::from(rep.dry_run),
                usize::from(rep.restored_erased_fill),
                rep.factory_sector0_sha256,
                rep.stock_protected_sha256,
                rep.full_image_sha256,
            );
            0
        }
        Err(e) => {
            eprintln!("REVERT_FAIL: {e}");
            2
        }
    }
}
