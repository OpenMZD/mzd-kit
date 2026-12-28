// SPDX-License-Identifier: GPL-3.0-or-later
//! CLI for isolated opt-in Option A2 / Split-TOOB `/dev/ffx00` tool (Gate 2A/2B, #46/#53).

mod cli;

use option_a2_ffx00::FFX00_TOTAL_BYTES;
use option_a2_ffx00::pid1_helper::should_auto_run_pid1;
use std::process::ExitCode;

fn main() -> ExitCode {
    let argv0 = std::env::args().next();
    if should_auto_run_pid1(argv0.as_deref()) {
        #[cfg(target_os = "linux")]
        option_a2_ffx00::pid1_helper::run_as_pid1();
    }

    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.is_empty() || matches!(args[0].as_str(), "-h" | "--help" | "help") {
        print_usage();
        return ExitCode::SUCCESS;
    }

    let code = match args[0].as_str() {
        "inspect" => cli::cmd_inspect(&args[1..]),
        "preflight" => cli::cmd_preflight(&args[1..]),
        "backup-stock" => cli::cmd_backup_stock(&args[1..]),
        "install-stage1" => cli::cmd_install_stage1(&args[1..]),
        "revert" => cli::cmd_revert(&args[1..]),
        "flash-helper-exec" => cli::cmd_flash_helper_exec(&args[1..]),
        "path-a-uninstall" => cli::cmd_path_a_uninstall(&args[1..]),
        "stage2-menu" => cli::cmd_stage2_menu(&args[1..]),
        other => {
            eprintln!("error: unknown subcommand `{other}`");
            print_usage();
            1
        }
    };
    ExitCode::from(code as u8)
}

fn print_usage() {
    println!(
        "\
option-a2-ffx00 — Isolated Opt-In Two-Stage /dev/ffx00 & Stage 2 Tool (#37/#38)

USAGE:
  option-a2-ffx00 inspect   --target <PATH>
  option-a2-ffx00 preflight --target <PATH> [--boot1 <PATH>] [--allow-upgrade]
                            [--mtd0 <PATH> --mtd1 <PATH> --mtd2 <PATH>
                             --allow-mtd0-sha256 <HEX> --allow-mtd2-sha256 <HEX>]
  option-a2-ffx00 backup-stock --target <PATH> --factory-sector0 <FILE> --out <FILE>
  option-a2-ffx00 install-stage1 --target <PATH> --stage1-bin <FILE> --factory-sector0 <FILE>
                            [--boot1 <PATH>] [--cmdline <STR>] [--expected-stock-sha256 <HEX>]
                            [--expected-stage1-sha256 <HEX>] [--skip-clean-canvas] [--dry-run]
                            [--allow-regular-file | --i-have-human-signoff-and-backup --confirm-device-size {FFX00_TOTAL_BYTES}]
  option-a2-ffx00 revert    --target <PATH> [--factory-sector0 <FILE>] [--boot1 <PATH>] [--stock-toob-fallback <FILE>]
                            [--expected-stock-sha256 <HEX>] [--restore-erased-fill] [--scrub-boot1] [--dry-run]
                            [--allow-regular-file | --i-have-human-signoff-and-backup --confirm-device-size {FFX00_TOTAL_BYTES}]
  option-a2-ffx00 flash-helper-exec --target <PATH> [--action-env <FILE>]
                            [--allow-regular-file | --i-have-human-signoff-and-backup --confirm-device-size {FFX00_TOTAL_BYTES}]
  option-a2-ffx00 path-a-uninstall --target <FFX00> --mbr-dev <MMCBLK0> --p1-dev <P1_DEV> --p1-dir <DIR>
                            --p3-dir <DIR> --scratch-dir <DIR> --os-name <NAME> [--boot1 <PATH>]
                            [--stock-toob-fallback <FILE>] [--min-scratch-bytes <N>] [--progress-file <PATH>]
                            [--allow-regular-file | --i-have-human-signoff-and-backup --confirm-device-size {FFX00_TOTAL_BYTES}]
  option-a2-ffx00 stage2-menu [--initial-screen menu|confirm-install|confirm-restore|recovery]
                            [--p3-dir <DIR>] [--data-dir <DIR>] [--target <FFX00>] [--boot1 <PATH>]
                            [--carrier-bin <PATH>] [--kexec-module <PATH>] [--bench-stdin] [--dry-run]"
    );
}
