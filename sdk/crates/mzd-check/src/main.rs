// SPDX-License-Identifier: GPL-3.0-or-later
//! `mzd-check` CLI: Static ABI/GLSL/manifest checker & live `PROTOCOL_V1` conformance suite.

mod package;

use clap::{Args, Parser, Subcommand};
use mzd_check::{
    DEFAULT_MAX_SHM_NS, ElfCheckOptions, GlibcVersion, LiveCheckOptions, check_elf_file_abi_only,
    check_elf_file_with_options, check_glsl_file, check_static_arm32_elf_file, run_live_checks,
};
use mzd_pack::manifest::parse_guest_manifest;
use package::{PACKAGE_AFTER_HELP, read_toml_bounded, run_package};
use std::path::PathBuf;
use std::process::ExitCode;

#[derive(Parser)]
#[command(
    name = "mzd-check",
    version,
    about = "ABI, GLSL ES 1.00 & Live PROTOCOL_V1 Conformance Checker"
)]
struct Cli {
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Static ARMv7-A hard-float ELF & ABI conformance check
    Elf(ElfArgs),
    /// Vivante GC2000 GLSL ES 1.00 shader hygiene & budget check
    Glsl(GlslArgs),
    /// Standalone mzd-guest.toml schema & safety check
    Manifest(ManifestArgs),
    /// Manifest + compiled ARMv7 binary + lock compatibility check
    #[command(after_help = PACKAGE_AFTER_HELP)]
    Package(PackageArgs),
    /// Live /run/mzd/* binary PROTOCOL_V1 C-ABI conformance suite
    Live(LiveArgs),
}

#[derive(Args)]
struct ElfProfileFlags {
    /// Layer-1 daemon profile (allows VIP spidev1.0; still forbids spidev0.0, MTD, X11, card0)
    #[arg(long, conflicts_with_all = ["abi_only", "static_musl", "freestanding_slot_init"])]
    layer1: bool,
    /// ABI-only audit (ARMv7-A hf, GLIBC ceiling, 0 libatomic, 0 X11; skips raw-path string scan)
    #[arg(long, conflicts_with_all = ["layer1", "static_musl", "freestanding_slot_init"])]
    abi_only: bool,
    /// Static ARMv7-A musl ELF profile (0 PT_INTERP, 0 PT_DYNAMIC, 0 DT_NEEDED)
    #[arg(long, conflicts_with_all = ["layer1", "abi_only", "freestanding_slot_init"])]
    static_musl: bool,
}

#[derive(Args)]
struct ElfArgs {
    /// Path to ARMv7 ELF binary
    binary: PathBuf,
    /// Maximum allowed GLIBC_* symbol version (default: 2.34)
    #[arg(long, default_value = "2.34", value_parser = parse_glibc_arg)]
    max_glibc: GlibcVersion,
    #[command(flatten)]
    profile: ElfProfileFlags,
    /// Freestanding ARMv7 slot-init ELF profile (ET_EXEC, 0 PT_INTERP/PT_DYNAMIC, RW PT_GNU_STACK)
    #[arg(long, conflicts_with_all = ["layer1", "abi_only", "static_musl"])]
    freestanding_slot_init: bool,
    /// Optional maximum binary size in bytes (for --static-musl / --freestanding-slot-init)
    #[arg(long)]
    max_bytes: Option<usize>,
}

#[derive(Args)]
struct GlslArgs {
    /// One or more GLSL ES 1.00 shader or source files
    #[arg(required = true)]
    files: Vec<PathBuf>,
}

#[derive(Args)]
struct ManifestArgs {
    /// Path to mzd-guest.toml
    manifest: PathBuf,
}

#[derive(Args)]
struct PackageArgs {
    /// Path to mzd-guest.toml
    manifest: PathBuf,
    /// Override compiled Guest ELF path (highest precedence)
    #[arg(long)]
    binary: Option<PathBuf>,
    /// Explicit mzd-kit.lock path (auto-discovers sibling mzd-kit.lock if omitted)
    #[arg(long)]
    lock: Option<PathBuf>,
    /// Maximum allowed GLIBC_* symbol version (default: 2.34)
    #[arg(long, default_value = "2.34", value_parser = parse_glibc_arg)]
    max_glibc: GlibcVersion,
}

#[derive(Args)]
struct LiveArgs {
    /// Runtime IPC directory (default: $MZD_RUN_DIR or /run/mzd)
    #[arg(long)]
    run_dir: Option<PathBuf>,
    /// Maximum allowed average state.shm seqlock read latency in ns
    #[arg(long, default_value_t = DEFAULT_MAX_SHM_NS, value_parser = parse_positive_f64)]
    max_shm_ns: f64,
    /// Fail if <run-dir>/healthy has not been created by mzdd yet
    #[arg(long)]
    require_healthy: bool,
    /// Exercise simulator Reverse/DRM failover interlocks via CmdSimInject
    #[arg(long, alias = "interlocks")]
    test_sim_interlocks: bool,
}

fn parse_glibc_arg(raw: &str) -> Result<GlibcVersion, String> {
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
    if parts.next().is_some() {
        return Err(format!("invalid glibc version `{raw}`"));
    }
    Ok(GlibcVersion(major, minor, patch))
}

fn parse_positive_f64(raw: &str) -> Result<f64, String> {
    match raw.parse::<f64>() {
        Ok(n) if n.is_finite() && n > 0.0 => Ok(n),
        _ => Err(format!("invalid positive number `{raw}`")),
    }
}

fn cmd_elf(a: ElfArgs) -> i32 {
    let result = if a.freestanding_slot_init || a.profile.static_musl {
        check_static_arm32_elf_file(&a.binary, a.freestanding_slot_init, a.max_bytes)
    } else if a.profile.abi_only {
        check_elf_file_abi_only(&a.binary, a.max_glibc)
    } else {
        check_elf_file_with_options(
            &a.binary,
            ElfCheckOptions {
                max_glibc: a.max_glibc,
                layer1_daemon: a.profile.layer1,
            },
        )
    };
    match result {
        Ok(rep) if rep.is_ok() => {
            println!(
                "MZD_CHECK_ELF_OK: {} cpu={:?} max_glibc={:?} needed={}",
                a.binary.display(),
                rep.cpu_name,
                rep.max_glibc_found.map(|g| g.to_string()),
                rep.needed_libs.len()
            );
            0
        }
        Ok(rep) => {
            for v in &rep.violations {
                eprintln!("MZD_CHECK_ELF_FAIL: {v}");
            }
            1
        }
        Err(e) => {
            eprintln!("MZD_CHECK_ELF_FAIL: {e}");
            1
        }
    }
}

fn cmd_glsl(a: GlslArgs) -> i32 {
    let mut total_shaders = 0usize;
    let mut failures = 0usize;
    for p in &a.files {
        match check_glsl_file(p) {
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
            a.files.len()
        );
        0
    } else {
        1
    }
}

fn cmd_manifest(a: ManifestArgs) -> i32 {
    let text = match read_toml_bounded(&a.manifest) {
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

fn cmd_live(a: LiveArgs) -> i32 {
    let mut opts = LiveCheckOptions::default();
    if let Some(dir) = a.run_dir {
        opts.run_dir = dir;
    }
    opts.max_shm_ns = a.max_shm_ns;
    opts.require_healthy = a.require_healthy;
    opts.test_sim_interlocks = a.test_sim_interlocks;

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
    let cli = Cli::parse();
    let code = match cli.cmd {
        Cmd::Elf(a) => cmd_elf(a),
        Cmd::Glsl(a) => cmd_glsl(a),
        Cmd::Manifest(a) => cmd_manifest(a),
        Cmd::Package(a) => run_package(
            &a.manifest,
            a.binary.as_deref(),
            a.lock.as_deref(),
            a.max_glibc,
        ),
        Cmd::Live(a) => cmd_live(a),
    };
    ExitCode::from(code as u8)
}
