// SPDX-License-Identifier: GPL-3.0-or-later
//! `cargo xtask build-armhf-bins`: reproducible ARMv7-A hard-float & static musl Layer-1 builder.

use crate::bsp::{
    ensure_rust_armhf_docker_env, ensure_safe_out_dir, run_rust_armhf_docker_and_cp, run_status,
    sha256_file,
};
use clap::Args;
use mzd_check::{
    check_elf_file_abi_only, check_elf_file_with_options, check_static_arm32_elf_file,
    ElfCheckOptions, GlibcVersion,
};
use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

const TRIPLE_GNUEABIHF: &str = "armv7-unknown-linux-gnueabihf";
const TRIPLE_MUSLEABIHF: &str = "armv7-unknown-linux-musleabihf";

#[derive(Clone, Copy)]
enum AuditKind {
    Layer1Dynamic,
    Layer1Static,
    AbiOnly,
    Standard,
}

#[derive(Clone, Copy)]
struct TargetSpec {
    bin: &'static str,
    pkg: &'static str,
    triple: &'static str,
    audit: AuditKind,
}

const TARGET_SPECS: &[TargetSpec] = &[
    TargetSpec {
        bin: "mzdd",
        pkg: "mzdd",
        triple: TRIPLE_GNUEABIHF,
        audit: AuditKind::Layer1Dynamic,
    },
    TargetSpec {
        bin: "mzdctl",
        pkg: "mzdctl",
        triple: TRIPLE_GNUEABIHF,
        audit: AuditKind::Standard,
    },
    TargetSpec {
        bin: "mzd-init",
        pkg: "mzd-init",
        triple: TRIPLE_GNUEABIHF,
        audit: AuditKind::Layer1Dynamic,
    },
    TargetSpec {
        bin: "mzd-net",
        pkg: "mzd-net",
        triple: TRIPLE_GNUEABIHF,
        audit: AuditKind::Layer1Dynamic,
    },
    TargetSpec {
        bin: "mzd-diag",
        pkg: "mzd-diag",
        triple: TRIPLE_GNUEABIHF,
        audit: AuditKind::Layer1Dynamic,
    },
    TargetSpec {
        bin: "mzd-check",
        pkg: "mzd-check",
        triple: TRIPLE_GNUEABIHF,
        audit: AuditKind::AbiOnly,
    },
    TargetSpec {
        bin: "mzd-boot",
        pkg: "mzd-boot-cli",
        triple: TRIPLE_MUSLEABIHF,
        audit: AuditKind::Layer1Static,
    },
    TargetSpec {
        bin: "mzd-bootstrap",
        pkg: "mzd-bootstrap",
        triple: TRIPLE_MUSLEABIHF,
        audit: AuditKind::Layer1Static,
    },
    TargetSpec {
        bin: "mzd-carrier",
        pkg: "mzd-carrier",
        triple: TRIPLE_MUSLEABIHF,
        audit: AuditKind::Layer1Static,
    },
    TargetSpec {
        bin: "option-a2-ffx00",
        pkg: "mzd-option-a2-ffx00",
        triple: TRIPLE_MUSLEABIHF,
        audit: AuditKind::Layer1Static,
    },
    TargetSpec {
        bin: "mzd-cam",
        pkg: "mzd-cam",
        triple: TRIPLE_GNUEABIHF,
        audit: AuditKind::Layer1Dynamic,
    },
    TargetSpec {
        bin: "mzd-vpu",
        pkg: "mzd-vpu",
        triple: TRIPLE_GNUEABIHF,
        audit: AuditKind::Layer1Dynamic,
    },
];

#[derive(Args, Clone)]
pub struct ArmhfModeFlags {
    /// Wipe cached ARMv7 target dir/volume before building
    #[arg(long)]
    pub clean: bool,
    /// Run 2 clean-target passes and verify bit-for-bit reproducibility
    #[arg(long)]
    pub repro: bool,
    /// Run ARMv7 workspace clippy (-D warnings)
    #[arg(long)]
    pub clippy: bool,
}

#[derive(Args, Clone)]
pub struct BuildArmhfArgs {
    /// Comma-separated targets or `all` (default: mzdd,mzdctl)
    #[arg(long, default_value = "mzdd,mzdctl")]
    pub targets: String,
    /// Output directory for stripped, ABI-verified binaries and SHA256SUMS
    #[arg(long)]
    pub out_dir: Option<PathBuf>,
    /// Maximum allowed GLIBC symbol version
    #[arg(long, default_value = "2.34")]
    pub max_glibc: String,
    /// Override Docker image tag (default: mzd-kit-armhf:<12-hex>)
    #[arg(long)]
    pub image: Option<String>,
    /// Pass --offline to Cargo commands
    #[arg(long)]
    pub offline: bool,
    /// Execute directly inside the Linux ARMv7 cross-builder container
    #[arg(long)]
    pub in_container: bool,
    #[command(flatten)]
    pub mode: ArmhfModeFlags,
}

fn find_target_spec(name: &str) -> Option<&'static TargetSpec> {
    TARGET_SPECS.iter().find(|s| s.bin == name)
}

fn parse_targets(raw: &str) -> Result<Vec<&'static TargetSpec>, String> {
    if raw == "all" {
        return Ok(TARGET_SPECS.iter().collect());
    }
    let names: Vec<&str> = raw
        .split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .collect();
    if names.is_empty() {
        return Err("empty --targets list".to_string());
    }
    let supported = TARGET_SPECS
        .iter()
        .map(|s| s.bin)
        .collect::<Vec<_>>()
        .join(",");
    names
        .into_iter()
        .map(|name| {
            find_target_spec(name)
                .ok_or_else(|| format!("unsupported target `{name}` (supported: {supported})"))
        })
        .collect()
}

fn audit_built_target(
    out_bin: &Path,
    spec: &TargetSpec,
    max_glibc: GlibcVersion,
) -> Result<(), String> {
    let rep = match spec.audit {
        AuditKind::Layer1Dynamic => check_elf_file_with_options(
            out_bin,
            ElfCheckOptions {
                max_glibc,
                layer1_daemon: true,
            },
        )?,
        AuditKind::Layer1Static => {
            let l1 = check_elf_file_with_options(
                out_bin,
                ElfCheckOptions {
                    max_glibc,
                    layer1_daemon: true,
                },
            )?;
            if !l1.is_ok() {
                return Err(format!(
                    "{} Layer-1 ELF check failed: {:?}",
                    spec.bin, l1.violations
                ));
            }
            check_static_arm32_elf_file(out_bin, false, None)?
        }
        AuditKind::AbiOnly => check_elf_file_abi_only(out_bin, max_glibc)?,
        AuditKind::Standard => check_elf_file_with_options(
            out_bin,
            ElfCheckOptions {
                max_glibc,
                layer1_daemon: false,
            },
        )?,
    };
    if !rep.is_ok() {
        return Err(format!(
            "{} ABI check failed: {:?}",
            spec.bin, rep.violations
        ));
    }
    println!(
        "MZD_CHECK_ELF_OK: {} cpu={:?} max_glibc={:?} needed={}",
        out_bin.display(),
        rep.cpu_name,
        rep.max_glibc_found.map(|g| g.to_string()),
        rep.needed_libs.len()
    );
    Ok(())
}

fn build_one_target_in_container(
    repo: &Path,
    out_root: &Path,
    target_dir: &Path,
    spec: &TargetSpec,
    offline: bool,
    max_glibc: GlibcVersion,
) -> Result<(), String> {
    let glibc_flags = format!(
        "-C target-cpu=cortex-a9 -C debuginfo=0 --remap-path-prefix={}={} --remap-path-prefix=/usr/local/cargo=/cargo --remap-path-prefix=/usr/local/rustup=/rustup",
        repo.display(),
        "/mzd-kit"
    );
    let musl_flags = format!(
        "-C target-cpu=cortex-a9 -C debuginfo=0 -C target-feature=+crt-static -C link-arg=-static --remap-path-prefix={}={} --remap-path-prefix=/usr/local/cargo=/cargo --remap-path-prefix=/usr/local/rustup=/rustup",
        repo.display(),
        "/mzd-kit"
    );
    let mut c = Command::new("cargo");
    c.current_dir(repo)
        .env("TZ", "UTC")
        .env("LC_ALL", "C")
        .env("SOURCE_DATE_EPOCH", "0")
        .env("CARGO_INCREMENTAL", "0")
        .env("CARGO_TARGET_DIR", target_dir)
        .env(
            "CARGO_TARGET_ARMV7_UNKNOWN_LINUX_GNUEABIHF_LINKER",
            "arm-linux-gnueabihf-gcc",
        )
        .env(
            "CARGO_TARGET_ARMV7_UNKNOWN_LINUX_GNUEABIHF_RUSTFLAGS",
            &glibc_flags,
        )
        .env(
            "CARGO_TARGET_ARMV7_UNKNOWN_LINUX_MUSLEABIHF_LINKER",
            "rust-lld",
        )
        .env(
            "CARGO_TARGET_ARMV7_UNKNOWN_LINUX_MUSLEABIHF_RUSTFLAGS",
            &musl_flags,
        )
        .args([
            "build",
            "--locked",
            "--release",
            "--target",
            spec.triple,
            "-p",
            spec.pkg,
            "--bin",
            spec.bin,
        ]);
    if offline {
        c.arg("--offline");
    }
    run_status(&mut c, &format!("cargo build {}", spec.bin))?;

    let built = target_dir.join(spec.triple).join("release").join(spec.bin);
    let out_bin = out_root.join(spec.bin);
    fs::copy(&built, &out_bin).map_err(|e| format!("copy {}: {e}", built.display()))?;
    run_status(
        Command::new("arm-linux-gnueabihf-strip")
            .arg("--strip-all")
            .arg(&out_bin),
        &format!("strip {}", spec.bin),
    )?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        fs::set_permissions(&out_bin, fs::Permissions::from_mode(0o755))
            .map_err(|e| format!("chmod {}: {e}", out_bin.display()))?;
    }
    audit_built_target(&out_bin, spec, max_glibc)
}

fn run_in_container_pass(
    repo: &Path,
    out_root: &Path,
    target_dir: &Path,
    targets: &[&TargetSpec],
    offline: bool,
    clippy: bool,
    max_glibc: GlibcVersion,
) -> Result<(), String> {
    fs::create_dir_all(out_root).map_err(|e| format!("mkdir {}: {e}", out_root.display()))?;
    fs::create_dir_all(target_dir).map_err(|e| format!("mkdir {}: {e}", target_dir.display()))?;

    if clippy {
        let mut c = Command::new("cargo");
        c.current_dir(repo)
            .env("CARGO_TARGET_DIR", target_dir)
            .args([
                "clippy",
                "--locked",
                "--workspace",
                "--all-targets",
                "--target",
                TRIPLE_GNUEABIHF,
                "--",
                "-D",
                "warnings",
            ]);
        if offline {
            c.arg("--offline");
        }
        run_status(&mut c, "cargo clippy armv7")?;
    }

    for &spec in targets {
        build_one_target_in_container(repo, out_root, target_dir, spec, offline, max_glibc)?;
    }
    let sorted: BTreeSet<&str> = targets.iter().map(|s| s.bin).collect();
    let mut sums = String::new();
    for bin in sorted {
        let sha = sha256_file(&out_root.join(bin))?;
        sums.push_str(&format!("{sha}  {bin}\n"));
    }
    fs::write(out_root.join("SHA256SUMS"), sums).map_err(|e| format!("write SHA256SUMS: {e}"))?;
    Ok(())
}

fn run_repro_in_container(
    repo: &Path,
    out_dir: &Path,
    targets: &[&TargetSpec],
    args: &BuildArmhfArgs,
    max_glibc: GlibcVersion,
) -> Result<(), String> {
    let pid = std::process::id();
    let p1_out = PathBuf::from(format!("/tmp/mzd-repro-out-1-{pid}"));
    let p2_out = PathBuf::from(format!("/tmp/mzd-repro-out-2-{pid}"));
    let p1_tgt = PathBuf::from(format!("/tmp/mzd-repro-tgt-1-{pid}"));
    let p2_tgt = PathBuf::from(format!("/tmp/mzd-repro-tgt-2-{pid}"));
    for d in [&p1_out, &p2_out, &p1_tgt, &p2_tgt] {
        let _ = fs::remove_dir_all(d);
    }
    let res = (|| -> Result<(), String> {
        run_in_container_pass(
            repo,
            &p1_out,
            &p1_tgt,
            targets,
            args.offline,
            args.mode.clippy,
            max_glibc,
        )?;
        run_in_container_pass(
            repo,
            &p2_out,
            &p2_tgt,
            targets,
            args.offline,
            false,
            max_glibc,
        )?;
        for &spec in targets {
            let b1 = fs::read(p1_out.join(spec.bin))
                .map_err(|e| format!("read pass1 {}: {e}", spec.bin))?;
            let b2 = fs::read(p2_out.join(spec.bin))
                .map_err(|e| format!("read pass2 {}: {e}", spec.bin))?;
            if b1 != b2 {
                return Err(format!("reproducibility mismatch on `{}`", spec.bin));
            }
        }
        let s1 = fs::read(p1_out.join("SHA256SUMS"))
            .map_err(|e| format!("read pass1 SHA256SUMS: {e}"))?;
        let s2 = fs::read(p2_out.join("SHA256SUMS"))
            .map_err(|e| format!("read pass2 SHA256SUMS: {e}"))?;
        if s1 != s2 {
            return Err("reproducibility mismatch on SHA256SUMS".to_string());
        }
        fs::create_dir_all(out_dir).map_err(|e| format!("mkdir {}: {e}", out_dir.display()))?;
        for &spec in targets {
            fs::copy(p1_out.join(spec.bin), out_dir.join(spec.bin))
                .map_err(|e| format!("copy {}: {e}", spec.bin))?;
        }
        fs::copy(p1_out.join("SHA256SUMS"), out_dir.join("SHA256SUMS"))
            .map_err(|e| format!("copy SHA256SUMS: {e}"))?;
        println!(
            "[build-armhf] REPRO_CMP_OK: {} target(s) identical across 2 clean passes",
            targets.len()
        );
        Ok(())
    })();
    for d in [&p1_out, &p2_out, &p1_tgt, &p2_tgt] {
        let _ = fs::remove_dir_all(d);
    }
    res
}

fn clean_active_cargo_target(target_vol: &str) -> Result<(), String> {
    if target_vol.contains('/') {
        let safe = ensure_safe_out_dir(Path::new(target_vol), "MZD_CARGO_TARGET_DIR", false)?;
        for ent in fs::read_dir(&safe).map_err(|e| format!("read_dir {}: {e}", safe.display()))? {
            let ent = ent.map_err(|e| format!("read_dir entry: {e}"))?;
            let p = ent.path();
            if p.is_dir() {
                fs::remove_dir_all(&p)
                    .map_err(|e| format!("remove_dir_all {}: {e}", p.display()))?;
            } else {
                fs::remove_file(&p).map_err(|e| format!("remove_file {}: {e}", p.display()))?;
            }
        }
    } else {
        let _ = Command::new("docker")
            .args(["volume", "rm", "-f", target_vol])
            .status();
    }
    Ok(())
}

pub fn run(repo: &Path, args: &BuildArmhfArgs) -> Result<(), String> {
    let targets = parse_targets(&args.targets)?;
    let max_glibc: GlibcVersion = args
        .max_glibc
        .parse()
        .map_err(|_| format!("invalid --max-glibc `{}`", args.max_glibc))?;
    let out_dir = args
        .out_dir
        .clone()
        .unwrap_or_else(|| repo.join("dist/armhf-bins"));

    if args.in_container {
        if args.mode.repro {
            return run_repro_in_container(repo, &out_dir, &targets, args, max_glibc);
        }
        let target_dir = PathBuf::from(
            std::env::var("CARGO_TARGET_DIR").unwrap_or_else(|_| "/cargo-target".to_string()),
        );
        if args.mode.clean && target_dir.is_dir() {
            let _ = fs::remove_dir_all(&target_dir);
        }
        return run_in_container_pass(
            repo,
            &out_dir,
            &target_dir,
            &targets,
            args.offline,
            args.mode.clippy,
            max_glibc,
        );
    }

    let out_canon = ensure_safe_out_dir(&out_dir, "--out-dir", true)?;
    let docker_env = ensure_rust_armhf_docker_env(repo, args.image.as_deref())?;

    if args.mode.clean && !args.mode.repro {
        clean_active_cargo_target(&docker_env.target_vol)?;
    }

    let target_csv = targets.iter().map(|s| s.bin).collect::<Vec<_>>().join(",");
    let mut inner: Vec<&str> = vec!["cargo", "run", "--locked"];
    if args.offline {
        inner.push("--offline");
    }
    inner.extend([
        "-p",
        "xtask",
        "--",
        "build-armhf-bins",
        "--in-container",
        "--targets",
        &target_csv,
        "--out-dir",
        "/tmp/mzd-out",
        "--max-glibc",
        &args.max_glibc,
    ]);
    if args.mode.repro {
        inner.push("--repro");
    }
    if args.mode.clippy {
        inner.push("--clippy");
    }
    if args.offline {
        inner.push("--offline");
    }

    run_rust_armhf_docker_and_cp(
        repo,
        &docker_env,
        &inner,
        "/tmp/mzd-out/.",
        &out_canon,
        "build-armhf-bins",
    )?;
    for &spec in &targets {
        let f = out_canon.join(spec.bin);
        if !f.is_file() || fs::metadata(&f).map_or(0, |m| m.len()) == 0 {
            return Err(format!("missing output binary: {}", f.display()));
        }
    }
    Ok(())
}
