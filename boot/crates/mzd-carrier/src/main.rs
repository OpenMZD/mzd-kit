// SPDX-License-Identifier: GPL-3.0-or-later
//! `mzd-carrier` CLI — Zero-Brick `.mzd` OS Bundle Chainloader for Mazda Connect Gen-1 CMUs.
//!
//! Subcommands:
//!   verify       - Validate `.mzd` OS bundle manifest and stream-verify SHA-256 of all payloads
//!   dry-run      - Run full preflight (`.mzd` + interlocks + SHA-256) with zero writes
//!   boot         - Execute the chainload contract (interlocks -> verify -> quiesce -> kexec)
//!   bt-addr      - Native AF_BLUETOOTH MGMT BD_ADDR + radio config (replaces btmgmt)
//!   kexec-stock  - Pure-Rust Stock 3.0.35 kexec / `oc_kexec_jump.ko` Stock PID-1 handoff
//!   wdog-reset   - Immediate i.MX6Q WDOG1 warm reset

mod cli;

use std::process::ExitCode;

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.is_empty() || matches!(args[0].as_str(), "-h" | "--help" | "help") {
        print_usage();
        return ExitCode::SUCCESS;
    }
    if matches!(args[0].as_str(), "-V" | "--version") {
        println!("mzd-carrier {}", env!("CARGO_PKG_VERSION"));
        return ExitCode::SUCCESS;
    }

    let code = match args[0].as_str() {
        "verify" => cli::boot::cmd_verify(&args[1..]),
        "dry-run" => cli::boot::cmd_dry_run(&args[1..]),
        "boot" => cli::boot::cmd_boot(&args[1..]),
        "bt-addr" => cli::bt_addr::cmd_bt_addr(&args[1..]),
        "kexec-stock" => cli::kexec_stock::cmd_kexec_stock(&args[1..]),
        "wdog-reset" => cli::boot::cmd_wdog_reset(&args[1..]),
        other => {
            eprintln!("error: unknown subcommand `{other}`\n");
            print_usage();
            1
        }
    };

    ExitCode::from(code as u8)
}

fn print_usage() {
    println!(
        "\
mzd-carrier {} — Zero-Brick `.mzd` OS Bundle Chainloader

USAGE:
  mzd-carrier verify    --bundle <FILE.mzd>
  mzd-carrier dry-run   --bundle <FILE.mzd> [PLATFORM OPTIONS]
  mzd-carrier boot      --bundle <FILE.mzd> [PLATFORM OPTIONS] [--module-params <STR>]
  mzd-carrier bt-addr      [--index 0] [--timeout-ms 3000] [--info | [--set] <XX:XX:XX:XX:XX:XX>] [--power on|off] [--connectable on|off] [--fast-conn on|off]
  mzd-carrier kexec-stock  (--ffx00-image <FILE> | --zimage <FILE> [--initrd <FILE>]) [--cmdline <STR> | --cmdline-file <FILE>] [--zimage-sha256 <HEX>] [--initrd-sha256 <HEX>] [--mach-type 0x0efd] [--revision 0x63000] [--mem-size-mib 1024] [--via-kexec-module <oc_kexec_jump.ko>] [--stage2-overlay <FILE> [--expected-stage2-overlay-sha256 <HEX>] [--stage2-action <stage2-menu|path-a-uninstall>] [--initial-screen <menu|confirm-install|confirm-restore|recovery>] [--os-name <STR>] [--scratch-dev <DEV>] [--expected-stock-sha256 <HEX>] [--stock-cmdline <STR>] [--bench-stdin]] [--dry-run | --load-only]
  mzd-carrier wdog-reset   (--confirm-wdog1-warm-reset | --dry-run) [--dev-mem <PATH>]

PLATFORM OPTIONS (dry-run / boot):
  --reverse-gpio <PATH>     Override sysfs Reverse GPIO path (default: /sys/class/gpio/Reverse/value)
  --reverse-active-high     Treat GPIO '1' as Reverse engaged (default: active-low, '0' = Reverse)
  --reverse-active-low      Treat GPIO '0' as Reverse engaged (Mazda Gen-1 default)
  --escape-flag <PATH>      Additional flag file path that triggers `hold-back` escape hatch
  --quiesce-mount <PATH>    Mountpoint to remount RO before kexec (default: /tmp/mnt/data_persist)
  --ibc-emu                 Gate 2A RAM emulation: emulate IBC 1.68.21 @ 0x10008000 + ATAGS + SCTLR
  --ibc-cold-gpio           Gate 2A: with --ibc-emu, also reset Stock-vs-IBC diff GPIOs before jump
  --extra-cmdline <STR>     Append extra bootargs token(s) to staged DTB /chosen/bootargs in RAM

FALLTHROUGH EXIT CODES (boot / dry-run):
  0   Success (or WOULD_CHAINLOAD for dry-run)
  1   CLI usage or general error
  10  OS bundle missing or manifest/ZIP validation failed
  11  Payload missing, invalid magic, or SHA-256 mismatch
  13  Deferred: Reverse gear GPIO asserted or unreadable (FMVSS 111)
  14  Skipped: Escape hatch (`hold-back`) asserted
  15  Pre-kexec storage quiesce or SYS_init_module failed",
        env!("CARGO_PKG_VERSION")
    );
}
