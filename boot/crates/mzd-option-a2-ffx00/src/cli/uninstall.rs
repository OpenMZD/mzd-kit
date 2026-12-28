// SPDX-License-Identifier: GPL-3.0-or-later
//! `path-a-uninstall` CLI subcommand argument parsing and execution.

use super::next_val;
use super::stock_ops::{
    StockPathAOps, ensure_unmounted, is_path_mounted, mount_ext4_partition,
    uninstall_needs_p3_mount,
};
use mzd_boot_layout::recovery::{RECOVERY_DIR_NAME, RECOVERY_JOURNAL_FILE};
use option_a2_ffx00::WriteSafetyAuth;
use option_a2_ffx00::path_a::{
    PathAUninstallOptions, ProgressEmitThrottle, execute_path_a_uninstall_or_resume,
};
use option_a2_ffx00::scratch::{MIN_SCRATCH_FREE_BYTES, ScratchMediaKind};
use std::path::PathBuf;
use std::process::Command;

struct PathAUninstallCliArgs {
    ffx00_path: PathBuf,
    mbr_dev: PathBuf,
    p1_dev: PathBuf,
    p1_dir: PathBuf,
    p3_dir: PathBuf,
    scratch_dir: PathBuf,
    os_name: String,
    boot1: Option<PathBuf>,
    stock_toob_fallback: Option<PathBuf>,
    min_scratch_bytes: u64,
    progress_file: Option<PathBuf>,
    auth: WriteSafetyAuth,
}

fn parse_path_a_uninstall_args(args: &[String]) -> Result<PathAUninstallCliArgs, String> {
    let mut target: Option<PathBuf> = None;
    let mut mbr_dev = PathBuf::from("/dev/mmcblk0");
    let mut p1_dev = PathBuf::from("/dev/mmcblk0p1");
    let mut p1_dir = PathBuf::from("/tmp/mnt/resources");
    let mut p3_dir = PathBuf::from("/tmp/mzd-p3");
    let mut scratch_dir: Option<PathBuf> = None;
    let mut _os_id: Option<String> = None;
    let mut os_name = String::from("<unnamed>");
    let mut boot1: Option<PathBuf> = None;
    let mut stock_toob_fallback: Option<PathBuf> = None;
    let mut min_scratch_bytes = MIN_SCRATCH_FREE_BYTES;
    let mut progress_file: Option<PathBuf> = None;
    let mut auth = WriteSafetyAuth::default();

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--target" => target = Some(PathBuf::from(next_val(args, &mut i, "--target")?)),
            "--mbr-dev" => mbr_dev = PathBuf::from(next_val(args, &mut i, "--mbr-dev")?),
            "--p1-dev" => p1_dev = PathBuf::from(next_val(args, &mut i, "--p1-dev")?),
            "--p1-dir" => p1_dir = PathBuf::from(next_val(args, &mut i, "--p1-dir")?),
            "--p3-dir" => p3_dir = PathBuf::from(next_val(args, &mut i, "--p3-dir")?),
            "--scratch-dir" => {
                scratch_dir = Some(PathBuf::from(next_val(args, &mut i, "--scratch-dir")?))
            }
            "--os-id" => {
                let raw = next_val(args, &mut i, "--os-id")?;
                if !mzd_boot_layout::os_meta::is_valid_os_id(&raw) {
                    return Err(format!("invalid --os-id `{raw}`"));
                }
                _os_id = Some(raw);
            }
            "--os-name" => os_name = next_val(args, &mut i, "--os-name")?,
            "--boot1" => boot1 = Some(PathBuf::from(next_val(args, &mut i, "--boot1")?)),
            "--stock-toob-fallback" => {
                stock_toob_fallback = Some(PathBuf::from(next_val(
                    args,
                    &mut i,
                    "--stock-toob-fallback",
                )?))
            }
            "--min-scratch-bytes" => {
                let raw = next_val(args, &mut i, "--min-scratch-bytes")?;
                min_scratch_bytes = raw
                    .parse::<u64>()
                    .map_err(|_| format!("invalid --min-scratch-bytes `{raw}`"))?;
            }
            "--progress-file" => {
                progress_file = Some(PathBuf::from(next_val(args, &mut i, "--progress-file")?))
            }
            "--allow-regular-file" => auth.allow_regular_file = true,
            "--i-have-human-signoff-and-backup" => auth.human_signoff_and_backup = true,
            "--confirm-device-size" => {
                let raw = next_val(args, &mut i, "--confirm-device-size")?;
                auth.confirmed_device_size = Some(
                    raw.parse::<u64>()
                        .map_err(|_| format!("invalid --confirm-device-size `{raw}`"))?,
                );
            }
            other => return Err(format!("unknown argument `{other}`")),
        }
        i += 1;
    }

    let (Some(ffx00_path), Some(scratch_dir)) = (target, scratch_dir) else {
        return Err("--target and --scratch-dir are required".to_string());
    };

    Ok(PathAUninstallCliArgs {
        ffx00_path,
        mbr_dev,
        p1_dev,
        p1_dir,
        p3_dir,
        scratch_dir,
        os_name,
        boot1,
        stock_toob_fallback,
        min_scratch_bytes,
        progress_file,
        auth,
    })
}

pub(crate) fn cmd_path_a_uninstall(args: &[String]) -> i32 {
    let parsed = match parse_path_a_uninstall_args(args) {
        Ok(p) => p,
        Err(e) => {
            eprintln!("PATH_A_UNINSTALL_FAIL: {e}");
            return 1;
        }
    };

    let auth = parsed.auth;
    let mut ops = StockPathAOps {
        scratch_dir: parsed.scratch_dir.clone(),
        mbr_dev: parsed.mbr_dev,
        p1_dev: parsed.p1_dev,
        p1_dir: parsed.p1_dir,
        p3_dev: PathBuf::from("/dev/mmcblk0p3"),
        p3_dir: parsed.p3_dir,
        ffx00_path: parsed.ffx00_path,
        boot1_path: parsed.boot1,
        auth,
        progress_file: parsed.progress_file,
        progress_throttle: ProgressEmitThrottle::new(),
    };
    let opts = PathAUninstallOptions {
        scratch_dir: parsed.scratch_dir,
        scratch_kind: ScratchMediaKind::UsbDrive,
        min_scratch_free_bytes: parsed.min_scratch_bytes,
        os_name: parsed.os_name,
        expected_stock_sha256: None,
        stock_toob_fallback: parsed.stock_toob_fallback,
        stop_after_stage_for_test: None,
    };

    if !auth.allow_regular_file {
        let jpath = opts
            .scratch_dir
            .join(RECOVERY_DIR_NAME)
            .join(RECOVERY_JOURNAL_FILE);
        if uninstall_needs_p3_mount(&jpath)
            && !is_path_mounted(&ops.p3_dir)
            && ops.p3_dev.exists()
            && let Err(e) =
                mount_ext4_partition(&ops.p3_dev, &ops.p3_dir, true, "pre-uninstall-mount-p3-ro")
        {
            eprintln!("PATH_A_UNINSTALL_FAIL: {e}");
            return 2;
        }
    }

    match execute_path_a_uninstall_or_resume(&mut ops, &opts) {
        Ok(rep) => {
            if !auth.allow_regular_file {
                let _ = Command::new("sync").status();
                let _ = ensure_unmounted(&ops.p3_dir, "post-uninstall-p3-umount");
            }
            println!(
                "PATH_A_UNINSTALL_OK: resumed={} p1_tree_sha256={} mbr_sha256={} sector0_sha256={} boot1_scrubbed={} recovery_cleaned={}",
                rep.resumed_from.map(|s| s.as_str()).unwrap_or("none"),
                rep.restored_p1_tree_sha256,
                rep.restored_mbr_sha256,
                rep.restored_sector0_sha256,
                usize::from(rep.boot1_scrubbed),
                usize::from(rep.recovery_cleaned),
            );
            0
        }
        Err(e) => {
            if !auth.allow_regular_file {
                let _ = Command::new("sync").status();
                let _ = ensure_unmounted(&ops.p3_dir, "err-uninstall-p3-umount");
            }
            eprintln!("PATH_A_UNINSTALL_FAIL: {e}");
            2
        }
    }
}
