// SPDX-License-Identifier: GPL-3.0-or-later
//! `/dev/ffx00` `inspect` and `revert` CLI subcommands.

use super::next_val;
use option_a2_ffx00::mzf1::{FactorySector0Source, resolve_factory_sector0_with_fallback};
use option_a2_ffx00::sha256::Digest;
use option_a2_ffx00::{
    RevertOptions, WriteSafetyAuth, inspect_target, revert_to_factory, revert_to_factory_from_bytes,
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
