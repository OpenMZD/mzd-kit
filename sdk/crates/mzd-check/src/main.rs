// SPDX-License-Identifier: GPL-3.0-or-later
//! `mzd-check` CLI — Static ABI/GLSL/manifest checker & live `PROTOCOL_V1` conformance suite.

mod package;

use mzd_check::elf::ELF_CHECK_RULES;
use mzd_check::{
    DEFAULT_MAX_SHM_NS, ElfCheckOptions, GlibcVersion, LiveCheckOptions,
    check_elf_file_with_options, check_glsl_file, run_live_checks,
};
use mzd_pack::manifest::parse_guest_manifest;
use package::{cmd_package, print_package_usage, read_toml_bounded};
use std::path::{Path, PathBuf};
use std::process::ExitCode;

fn print_usage() {
    println!(
        "\
mzd-check {} — ABI, GLSL ES 1.00 & Live PROTOCOL_V1 Conformance Checker

USAGE:
  mzd-check elf      <BINARY> [--max-glibc 2.34] [--layer1]
  mzd-check glsl     <FILE...>
  mzd-check manifest <mzd-guest.toml>
  mzd-check package  <mzd-guest.toml> [--binary <PATH>] [--lock <mzd-kit.lock>] [--max-glibc 2.34]
  mzd-check live     [--run-dir <DIR>] [--max-shm-ns {:.0}] [--require-healthy] [--test-sim-interlocks]

Run `mzd-check <subcommand> --help` for per-subcommand flags and enforced rules.
",
        env!("CARGO_PKG_VERSION"),
        DEFAULT_MAX_SHM_NS
    );
}

pub(crate) fn has_help_flag(args: &[String]) -> bool {
    args.iter().any(|a| matches!(a.as_str(), "-h" | "--help"))
}

fn print_elf_usage() {
    println!(
        "\
mzd-check elf — Static ARMv7-A hard-float ELF & ABI conformance check

USAGE:
  mzd-check elf <BINARY> [--max-glibc 2.34] [--layer1]

OPTIONS:
  --max-glibc <VER>   Maximum allowed GLIBC_* symbol version (default: 2.34)
  --layer1            Layer-1 daemon profile (allows VIP spidev1.0; still forbids spidev0.0, MTD, X11, card0)
  -h, --help          Show this help text

ENFORCED RULES:"
    );
    for r in ELF_CHECK_RULES {
        println!("  - {}: {}", r.rule, r.requirement);
    }
}

fn print_glsl_usage() {
    println!(
        "\
mzd-check glsl — Vivante GC2000 GLSL ES 1.00 shader hygiene & budget check

USAGE:
  mzd-check glsl <FILE...>

OPTIONS:
  -h, --help          Show this help text

CHECKS:
  Accepts raw shader files (.vert/.frag/.glsl) or Rust/C/C++ source files containing
  inline GLSL shader literals. Enforces GLSL ES 1.00 precision qualifiers, zero
  GLSL 3.00+ keywords/built-ins, Vivante GC2000 uniform/varying/attribute/instruction
  budgets, and cross-platform `#ifdef GL_ES` hygiene."
    );
}

fn print_manifest_usage() {
    println!(
        "\
mzd-check manifest — Standalone mzd-guest.toml schema & safety check

USAGE:
  mzd-check manifest <mzd-guest.toml>

OPTIONS:
  -h, --help          Show this help text

CHECKS:
  Validates schema version, guest ID slug, board target, entrypoint/binary paths,
  runtime watchdog/quiesce bounds, storage quota, and [[layers]] declarations."
    );
}

fn print_live_usage() {
    println!(
        "\
mzd-check live — Live /run/mzd/* binary PROTOCOL_V1 C-ABI conformance suite

USAGE:
  mzd-check live [--run-dir <DIR>] [--max-shm-ns {:.0}] [--require-healthy] [--test-sim-interlocks]

OPTIONS:
  --run-dir <DIR>       Runtime IPC directory (default: $MZD_RUN_DIR or /run/mzd)
  --max-shm-ns <NS>     Maximum allowed average state.shm seqlock read latency in ns (default: {:.0})
  --require-healthy     Fail if <run-dir>/healthy has not been created by mzdd yet
  --test-sim-interlocks Exercise simulator Reverse/DRM failover interlocks via CmdSimInject
  -h, --help            Show this help text",
        DEFAULT_MAX_SHM_NS, DEFAULT_MAX_SHM_NS
    );
}

pub(crate) fn parse_glibc_arg(raw: &str) -> Result<GlibcVersion, String> {
    let mut parts = raw.split('.');
    let major = parts
        .next()
        .ok_or_else(|| format!("invalid glibc version `{raw}`"))?
        .parse::<u32>()
        .map_err(|_| format!("invalid glibc version `{raw}`"))?;
    let minor = parts
        .next()
        .ok_or_else(|| format!("invalid glibc version `{raw}`"))?
        .parse::<u32>()
        .map_err(|_| format!("invalid glibc version `{raw}`"))?;
    let patch = match parts.next() {
        Some(p) => p
            .parse::<u32>()
            .map_err(|_| format!("invalid glibc version `{raw}`"))?,
        None => 0,
    };
    Ok(GlibcVersion(major, minor, patch))
}

fn cmd_elf(args: &[String]) -> i32 {
    if has_help_flag(args) {
        print_elf_usage();
        return 0;
    }
    let mut bin: Option<PathBuf> = None;
    let mut max_glibc = GlibcVersion(2, 34, 0);
    let mut layer1_daemon = false;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--max-glibc" => {
                i += 1;
                let Some(v) = args.get(i) else {
                    eprintln!("error: missing value for --max-glibc");
                    return 2;
                };
                match parse_glibc_arg(v) {
                    Ok(g) => max_glibc = g,
                    Err(e) => {
                        eprintln!("error: {e}");
                        return 2;
                    }
                }
            }
            "--layer1" => {
                layer1_daemon = true;
            }
            p if !p.starts_with('-') => bin = Some(PathBuf::from(p)),
            other => {
                eprintln!("error: unknown argument `{other}`");
                return 2;
            }
        }
        i += 1;
    }
    let Some(bin) = bin else {
        eprintln!("error: missing ELF binary path");
        return 2;
    };
    match check_elf_file_with_options(
        &bin,
        ElfCheckOptions {
            max_glibc,
            layer1_daemon,
        },
    ) {
        Ok(rep) => {
            if rep.is_ok() {
                println!(
                    "MZD_CHECK_ELF_OK: {} cpu={:?} max_glibc={:?} needed={}",
                    bin.display(),
                    rep.cpu_name,
                    rep.max_glibc_found.map(|g| g.to_string()),
                    rep.needed_libs.len()
                );
                0
            } else {
                for v in &rep.violations {
                    eprintln!("MZD_CHECK_ELF_FAIL: {v}");
                }
                1
            }
        }
        Err(e) => {
            eprintln!("MZD_CHECK_ELF_FAIL: {e}");
            1
        }
    }
}

fn cmd_glsl(args: &[String]) -> i32 {
    if has_help_flag(args) {
        print_glsl_usage();
        return 0;
    }
    if args.is_empty() {
        eprintln!("error: provide one or more shader/source paths");
        return 2;
    }
    let mut total_shaders = 0usize;
    let mut failures = 0usize;
    for p in args {
        match check_glsl_file(Path::new(p)) {
            Ok(rep) => {
                total_shaders += rep.shaders_checked;
                for v in &rep.violations {
                    eprintln!("MZD_CHECK_GLSL_FAIL: {v}");
                    failures += 1;
                }
            }
            Err(e) => {
                eprintln!("MZD_CHECK_GLSL_FAIL: {e}");
                failures += 1;
            }
        }
    }
    if failures == 0 {
        println!(
            "MZD_CHECK_GLSL_OK: shaders={total_shaders} files={}",
            args.len()
        );
        0
    } else {
        1
    }
}

fn cmd_manifest(args: &[String]) -> i32 {
    if has_help_flag(args) {
        print_manifest_usage();
        return 0;
    }
    let Some(path) = args.first() else {
        eprintln!("error: missing mzd-guest.toml path");
        return 2;
    };
    if let Some(extra) = args.get(1) {
        eprintln!("error: unexpected argument `{extra}`");
        return 2;
    }
    let text = match read_toml_bounded(Path::new(path)) {
        Ok(t) => t,
        Err(e) => {
            eprintln!("MZD_CHECK_MANIFEST_FAIL: {e}");
            return 1;
        }
    };
    match parse_guest_manifest(&text) {
        Ok(m) => {
            if let Some(ref bin) = m.binary {
                println!(
                    "MZD_CHECK_MANIFEST_OK: id={} name=\"{}\" board={} entrypoint={} binary={}",
                    m.id,
                    m.name,
                    m.board,
                    m.entrypoint.display(),
                    bin.display()
                );
            } else {
                println!(
                    "MZD_CHECK_MANIFEST_OK: id={} name=\"{}\" board={} entrypoint={}",
                    m.id,
                    m.name,
                    m.board,
                    m.entrypoint.display()
                );
            }
            0
        }
        Err(e) => {
            eprintln!("MZD_CHECK_MANIFEST_FAIL: {e}");
            1
        }
    }
}

fn cmd_live(args: &[String]) -> i32 {
    if has_help_flag(args) {
        print_live_usage();
        return 0;
    }
    let mut opts = LiveCheckOptions::default();
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--run-dir" => {
                i += 1;
                let Some(v) = args.get(i) else {
                    eprintln!("error: missing value for --run-dir");
                    return 2;
                };
                opts.run_dir = PathBuf::from(v);
            }
            "--max-shm-ns" => {
                i += 1;
                let Some(v) = args.get(i) else {
                    eprintln!("error: missing value for --max-shm-ns");
                    return 2;
                };
                match v.parse::<f64>() {
                    Ok(n) if n.is_finite() && n > 0.0 => opts.max_shm_ns = n,
                    _ => {
                        eprintln!("error: invalid --max-shm-ns `{v}`");
                        return 2;
                    }
                }
            }
            "--require-healthy" => opts.require_healthy = true,
            "--test-sim-interlocks" | "--interlocks" => opts.test_sim_interlocks = true,
            other => {
                eprintln!("error: unknown argument `{other}`");
                return 2;
            }
        }
        i += 1;
    }
    let rep = run_live_checks(&opts);
    for w in &rep.warnings {
        eprintln!("  [WARN] {w}");
    }
    for p in &rep.passed {
        println!("  [PASS] {p}");
    }
    for f in &rep.failures {
        eprintln!("  [FAIL] {f}");
    }
    if rep.is_ok() {
        println!(
            "MZD_CHECK_LIVE_OK: passed={} shm_ns={:.1}",
            rep.passed.len(),
            rep.shm_ns_per_read
        );
        0
    } else {
        eprintln!(
            "MZD_CHECK_LIVE_FAIL: failures={} shm_ns={:.1}",
            rep.failures.len(),
            rep.shm_ns_per_read
        );
        1
    }
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.is_empty() || matches!(args[0].as_str(), "-h" | "--help") {
        print_usage();
        return ExitCode::SUCCESS;
    }
    if args[0] == "help" {
        match args.get(1).map(String::as_str) {
            None => print_usage(),
            Some("elf") => print_elf_usage(),
            Some("glsl") => print_glsl_usage(),
            Some("manifest") => print_manifest_usage(),
            Some("package") => print_package_usage(),
            Some("live") => print_live_usage(),
            Some(other) => {
                eprintln!("error: unknown subcommand `{other}`");
                print_usage();
                return ExitCode::from(2);
            }
        }
        return ExitCode::SUCCESS;
    }
    if matches!(args[0].as_str(), "-V" | "--version") {
        println!("mzd-check {}", env!("CARGO_PKG_VERSION"));
        return ExitCode::SUCCESS;
    }
    let code = match args[0].as_str() {
        "elf" => cmd_elf(&args[1..]),
        "glsl" => cmd_glsl(&args[1..]),
        "manifest" => cmd_manifest(&args[1..]),
        "package" => cmd_package(&args[1..]),
        "live" => cmd_live(&args[1..]),
        other => {
            eprintln!("error: unknown subcommand `{other}`");
            print_usage();
            2
        }
    };
    ExitCode::from(code as u8)
}
