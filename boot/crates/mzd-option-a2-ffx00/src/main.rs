// SPDX-License-Identifier: GPL-3.0-or-later
//! CLI and Stock `3.0.35` PID-1 entry point for `option-a2-ffx00` (`#37/#38`).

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
        "revert" => cli::cmd_revert(&args[1..]),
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
option-a2-ffx00 — Two-Stage /dev/ffx00 Inspect, Revert & Stage 2 PID-1 Tool (#37/#38)

USAGE:
  option-a2-ffx00 inspect --target <PATH>
  option-a2-ffx00 revert  --target <PATH> [--factory-sector0 <FILE>] [--boot1 <PATH>] [--stock-toob-fallback <FILE>]
                          [--expected-stock-sha256 <HEX>] [--restore-erased-fill] [--scrub-boot1] [--dry-run]
                          [--allow-regular-file | --i-have-human-signoff-and-backup --confirm-device-size {FFX00_TOTAL_BYTES}]"
    );
}
