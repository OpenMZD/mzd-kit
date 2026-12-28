// SPDX-License-Identifier: GPL-3.0-or-later
//! `mzd-carrier` CLI — Generic Zero-Brick OS-Agnostic SD-Card Chainloader (schema v1).
//!
//! Subcommands:
//!   verify       - Validate `cmu-boot.toml` and stream-verify SHA-256 of all payloads
//!   dry-run      - Run full preflight (manifest + interlocks + state + SHA-256) with zero writes
//!   boot         - Execute the chainload contract (interlocks -> verify -> decrement+fsync -> quiesce -> kexec)
//!   settle       - Reset anti-bootloop attempt counter once the booted OS is healthy
//!   skip-once    - Arm one-shot skip_next_boot=true to reboot once into stock Mazda (#29)
//!   pack         - Pack a verified FAT32 `CMUBOOT` tree + `cmu-boot.toml` from build artifacts
//!   vault-pack   - Pack `<8 KiB` `GLV1` Wi-Fi/BlueZ/HomeKit/TZ RAM-handoff cache
//!   vault-unpack - Unpack + optional zero-scrub `GLV1` RAM vault from `0x37ff2000`
//!   bt-addr      - Native AF_BLUETOOTH MGMT BD_ADDR + radio config (replaces btmgmt)
//!   kexec-stock  - Pure-Rust Linux 7 -> Stock 3.0.35 kexec software undo (#46)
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
        "settle" => cli::boot::cmd_settle(&args[1..]),
        "skip-once" => cli::boot::cmd_skip_once(&args[1..]),
        "pack" => cli::pack::cmd_pack(&args[1..]),
        "vault-pack" => cli::vault_bt::cmd_vault_pack(&args[1..]),
        "vault-unpack" => cli::vault_bt::cmd_vault_unpack(&args[1..]),
        "bt-addr" => cli::vault_bt::cmd_bt_addr(&args[1..]),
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
mzd-carrier {} — Zero-Brick OS-Agnostic SD-Card Chainloader (schema v1)

USAGE:
  mzd-carrier verify   [--boot-dir <DIR>] [--manifest <PATH>]
  mzd-carrier dry-run  [--boot-dir <DIR>] [--manifest <PATH>] [PLATFORM OPTIONS]
  mzd-carrier boot     [--boot-dir <DIR>] [--manifest <PATH>] [PLATFORM OPTIONS] [--module-params <STR>]
  mzd-carrier settle    [--boot-dir <DIR>] [--manifest <PATH>]
  mzd-carrier skip-once [--boot-dir <DIR>] [--manifest <PATH>]
  mzd-carrier pack      --out-dir <DIR> [--artifact-dir <DIR>] [PAYLOAD & POLICY OPTIONS]
  mzd-carrier vault-pack   --out <FILE> [--data-dir <DIR>] [--wifi-psk <FILE>] [--bluez-dir <DIR>] [--carplay-dir <DIR>] [--allow-empty]
  mzd-carrier vault-unpack [--phys 0x37ff2000] [--dev <PATH>] [--scrub] [--run-dir <DIR>] [--bluez-dir <DIR>] [--carplay-dir <DIR>]
  mzd-carrier bt-addr      [--index 0] [--timeout-ms 3000] [--info | [--set] <XX:XX:XX:XX:XX:XX>] [--power on|off] [--connectable on|off] [--fast-conn on|off]
  mzd-carrier kexec-stock  (--ffx00-image <FILE> | --zimage <FILE> [--initrd <FILE>]) [--cmdline <STR> | --cmdline-file <FILE>] [--zimage-sha256 <HEX>] [--initrd-sha256 <HEX>] [--mach-type 0x0efd] [--revision 0x63000] [--mem-size-mib 1024] [--via-kexec-module <oc_kexec_jump.ko>] [--flash-helper-action <uninstall|update> [--restore-erased-fill] [--scrub-boot1] [--os-name <STR>] [--kernel <FILE> --expected-kernel-sha256 <HEX> [--initramfs <FILE> --expected-initramfs-sha256 <HEX>]] [--option-a2-bin <FILE>] [--expected-stock-sha256 <HEX>] [--stock-cmdline <STR>]] [--dry-run | --load-only]
  mzd-carrier wdog-reset   (--confirm-wdog1-warm-reset | --dry-run) [--dev-mem <PATH>]

PLATFORM OPTIONS (dry-run / boot):
  --reverse-gpio <PATH>     Override sysfs Reverse GPIO path (default: /sys/class/gpio/Reverse/value)
  --reverse-active-high     Treat GPIO '1' as Reverse engaged (default: active-low, '0' = Reverse)
  --reverse-active-low      Treat GPIO '0' as Reverse engaged (Mazda Gen-1 default)
  --escape-flag <PATH>      Additional flag file path that triggers `hold-back` escape hatch
  --quiesce-mount <PATH>    Mountpoint to remount RO before kexec (default: /tmp/mnt/data_persist)
  --vault-file <PATH>       Optional pre-packed <8 KiB GLV1 vault cache (default: <boot-dir>/mzd-vault.bin)
  --vault-dir <DIR>         Optional persist directory to pack into <8 KiB GLV1 RAM vault before kexec
  --ibc-emu                 Gate 2A RAM emulation: emulate IBC 1.68.21 @ 0x10008000 + ATAGS + SCTLR
  --ibc-cold-gpio           Gate 2A: with --ibc-emu, also reset Stock-vs-IBC diff GPIOs before jump
  --extra-cmdline <STR>     Append extra bootargs token(s) to staged DTB /chosen/bootargs in RAM
  --no-bootloop-track       Skip cmu-boot.state anti-bootloop checks/writes (interactive user clicks only)

PACK OPTIONS:
  --out-dir <DIR>                 Destination FAT32 CMUBOOT directory (required)
  --artifact-dir <DIR>            Auto-discover oc_kexec*.ko, zImage*, *.dtb, initramfs*.cpio{{,.gz,.xz,.lz4,.zst}}
  --kexec-mode <auto|staged>      Kexec handoff mode (default: staged GLK2 cached)
  --kexec-module <PATH>           Explicit path to oc_kexec*.ko
  --kernel <PATH>                 Explicit path to zImage*
  --dtb <PATH>                    Explicit path to *.dtb
  --initramfs <PATH>              Explicit path to initramfs*.cpio{{,.gz,.xz,.lz4,.zst}}
  --no-initramfs                  Omit standalone initramfs on CMUBOOT (staged mode only; initramfs embedded in zImage)
  --name <STR>                    Human-readable OS name (default: \"mzd-kit Linux\")
  --board <STR>                   Target board ID (default: \"mazda-gen1-imx6q\")
  --cmdline <STR>                 Optional kernel cmdline override
  --max-unsettled-boots <1..64>   Anti-bootloop budget (default: 2)
  --defer-on-reverse <true|false> Defer kexec when Reverse GPIO asserted (default: true)
  --escape-hatch <hold-back|none> Early-boot escape hatch policy (default: hold-back)
  --boot-subdir <DIR>             Subdirectory under --out-dir for payloads (default: boot)
  --in-place                      Hash payloads already located inside --out-dir without copying

FALLTHROUGH EXIT CODES (boot / dry-run):
  0   Success (or WOULD_CHAINLOAD for dry-run)
  1   CLI usage or general error
  10  Manifest missing or schema/path validation failed
  11  Payload missing, symlink rejected, or SHA-256 mismatch
  12  Anti-bootloop attempts exhausted or corrupt state file
  13  Deferred: Reverse gear GPIO asserted or unreadable (FMVSS 111)
  14  Skipped: Escape hatch (`hold-back`) or one-shot `skip-once` asserted
  15  Pre-kexec state persist, storage quiesce, or SYS_init_module failed",
        env!("CARGO_PKG_VERSION")
    );
}
