// SPDX-License-Identifier: GPL-3.0-or-later
//! `cargo xtask build-armhf-bins`: reproducible ARMv7-A hard-float & static musl Layer-1 builder.

use crate::bsp::{ensure_docker_image, ensure_safe_out_dir, run_capture, run_status, sha256_file};
use clap::Args;
use mzd_check::{
    check_elf_file_abi_only, check_elf_file_with_options, check_static_arm32_elf_file,
    ElfCheckOptions, GlibcVersion,
};
use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

pub const ALL_TARGETS: &[&str] = &[
    "mzdd",
    "mzdctl",
    "mzd-persist",
    "mzd-init",
    "mzd-net",
    "mzd-diag",
    "mzd-check",
    "mzd-boot",
    "mzd-carrier",
    "option-a2-ffx00",
    "mzd-cam",
    "mzd-vpu",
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

fn parse_targets(raw: &str) -> Result<Vec<String>, String> {
    let list = if raw == "all" {
        ALL_TARGETS
            .iter()
            .map(|s| (*s).to_string())
            .collect::<Vec<_>>()
    } else {
        raw.split(',')
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(String::from)
            .collect()
    };
    if list.is_empty() {
        return Err("empty --targets list".to_string());
    }
    for t in &list {
        if !ALL_TARGETS.contains(&t.as_str()) {
            return Err(format!(
                "unsupported target `{t}` (supported: {})",
                ALL_TARGETS.join(",")
            ));
        }
    }
    Ok(list)
}

fn parse_glibc(raw: &str) -> Result<GlibcVersion, String> {
    let parts: Vec<&str> = raw.split('.').collect();
    if parts.len() < 2 || parts.len() > 3 {
        return Err(format!("invalid --max-glibc `{raw}`"));
    }
    let maj = parts[0]
        .parse::<u32>()
        .map_err(|_| format!("invalid --max-glibc `{raw}`"))?;
    let min = parts[1]
        .parse::<u32>()
        .map_err(|_| format!("invalid --max-glibc `{raw}`"))?;
    let pat = parts
        .get(2)
        .map(|p| {
            p.parse::<u32>()
                .map_err(|_| format!("invalid --max-glibc `{raw}`"))
        })
        .transpose()?
        .unwrap_or(0);
    Ok(GlibcVersion(maj, min, pat))
}

fn audit_built_target(out_bin: &Path, target: &str, max_glibc: GlibcVersion) -> Result<(), String> {
    let rep = match target {
        "mzdd" | "mzd-persist" | "mzd-init" | "mzd-net" | "mzd-diag" | "mzd-cam" | "mzd-vpu" => {
            check_elf_file_with_options(
                out_bin,
                ElfCheckOptions {
                    max_glibc,
                    layer1_daemon: true,
                },
            )?
        }
        "mzd-boot" | "mzd-carrier" | "option-a2-ffx00" => {
            let l1 = check_elf_file_with_options(
                out_bin,
                ElfCheckOptions {
                    max_glibc,
                    layer1_daemon: true,
                },
            )?;
            if !l1.is_ok() {
                return Err(format!(
                    "{target} Layer-1 ELF check failed: {:?}",
                    l1.violations
                ));
            }
            check_static_arm32_elf_file(out_bin, false, None)?
        }
        "mzd-check" => check_elf_file_abi_only(out_bin, max_glibc)?,
        _ => check_elf_file_with_options(
            out_bin,
            ElfCheckOptions {
                max_glibc,
                layer1_daemon: false,
            },
        )?,
    };
    if !rep.is_ok() {
        return Err(format!("{target} ABI check failed: {:?}", rep.violations));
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

fn build_cargo_armhf_bin(
    repo: &Path,
    out_root: &Path,
    target_dir: &Path,
    triple: &str,
    pkg: &str,
    bin: &str,
    offline: bool,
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
            triple,
            "-p",
            pkg,
            "--bin",
            bin,
        ]);
    if offline {
        c.arg("--offline");
    }
    run_status(&mut c, &format!("cargo build {bin}"))?;
    let built = target_dir.join(triple).join("release").join(bin);
    fs::copy(&built, out_root.join(bin)).map_err(|e| format!("copy {}: {e}", built.display()))?;
    Ok(())
}

fn build_one_target_in_container(
    repo: &Path,
    out_root: &Path,
    target_dir: &Path,
    target: &str,
    offline: bool,
    max_glibc: GlibcVersion,
) -> Result<(), String> {
    match target {
        "mzdd" | "mzdctl" | "mzd-persist" | "mzd-init" | "mzd-net" | "mzd-diag" | "mzd-check" => {
            build_cargo_armhf_bin(
                repo,
                out_root,
                target_dir,
                "armv7-unknown-linux-gnueabihf",
                target,
                target,
                offline,
            )?
        }
        "mzd-boot" => build_cargo_armhf_bin(
            repo,
            out_root,
            target_dir,
            "armv7-unknown-linux-musleabihf",
            "mzd-boot-cli",
            "mzd-boot",
            offline,
        )?,
        "mzd-carrier" => build_cargo_armhf_bin(
            repo,
            out_root,
            target_dir,
            "armv7-unknown-linux-musleabihf",
            "mzd-carrier",
            "mzd-carrier",
            offline,
        )?,
        "option-a2-ffx00" => build_cargo_armhf_bin(
            repo,
            out_root,
            target_dir,
            "armv7-unknown-linux-musleabihf",
            "mzd-option-a2-ffx00",
            "option-a2-ffx00",
            offline,
        )?,
        "mzd-cam" => run_status(
            Command::new("arm-linux-gnueabihf-gcc")
                .current_dir(repo)
                .args([
                    "-std=c11",
                    "-O2",
                    "-mcpu=cortex-a9",
                    "-mfpu=neon",
                    "-mfloat-abi=hard",
                    &format!("-ffile-prefix-map={}=/mzd-kit", repo.display()),
                    "-Wl,--build-id=none",
                    "-ffunction-sections",
                    "-fdata-sections",
                    "-Wl,--gc-sections",
                    "-Wall",
                    "-Wextra",
                    "-Werror",
                    "bsp/daemons/mzd-cam/mzd_cam.c",
                    "-o",
                ])
                .arg(out_root.join("mzd-cam")),
            "arm-linux-gnueabihf-gcc mzd-cam",
        )?,
        "mzd-vpu" => run_status(
            Command::new("arm-linux-gnueabihf-g++")
                .current_dir(repo)
                .args([
                    "-Os",
                    "-mcpu=cortex-a9",
                    "-mfpu=neon",
                    "-mfloat-abi=hard",
                    &format!("-ffile-prefix-map={}=/mzd-kit", repo.display()),
                    "-Wl,--build-id=none",
                    "-fno-exceptions",
                    "-fno-rtti",
                    "-ffunction-sections",
                    "-fdata-sections",
                    "-Wl,--gc-sections",
                    "-Wall",
                    "-Wextra",
                    "-Werror",
                    "bsp/daemons/mzd-vpu/mzd_vpu.cpp",
                    "-o",
                ])
                .arg(out_root.join("mzd-vpu"))
                .arg("-lpthread"),
            "arm-linux-gnueabihf-g++ mzd-vpu",
        )?,
        other => return Err(format!("unknown target `{other}`")),
    }

    let out_bin = out_root.join(target);
    run_status(
        Command::new("arm-linux-gnueabihf-strip")
            .arg("--strip-all")
            .arg(&out_bin),
        &format!("strip {target}"),
    )?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let _ = fs::set_permissions(&out_bin, fs::Permissions::from_mode(0o755));
    }
    audit_built_target(&out_bin, target, max_glibc)
}

fn run_in_container_pass(
    repo: &Path,
    out_root: &Path,
    target_dir: &Path,
    targets: &[String],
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
                "armv7-unknown-linux-gnueabihf",
                "--",
                "-D",
                "warnings",
            ]);
        if offline {
            c.arg("--offline");
        }
        run_status(&mut c, "cargo clippy armv7")?;
    }

    for t in targets {
        build_one_target_in_container(repo, out_root, target_dir, t, offline, max_glibc)?;
    }
    let sorted: BTreeSet<&String> = targets.iter().collect();
    let mut sums = String::new();
    for t in sorted {
        let sha = sha256_file(&out_root.join(t))?;
        sums.push_str(&format!("{sha}  {t}\n"));
    }
    fs::write(out_root.join("SHA256SUMS"), sums).map_err(|e| format!("write SHA256SUMS: {e}"))?;
    Ok(())
}

fn run_repro_in_container(
    repo: &Path,
    out_dir: &Path,
    targets: &[String],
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
        for t in targets {
            if fs::read(p1_out.join(t)).ok() != fs::read(p2_out.join(t)).ok() {
                return Err(format!("reproducibility mismatch on `{t}`"));
            }
        }
        if fs::read(p1_out.join("SHA256SUMS")).ok() != fs::read(p2_out.join("SHA256SUMS")).ok() {
            return Err("reproducibility mismatch on SHA256SUMS".to_string());
        }
        fs::create_dir_all(out_dir).map_err(|e| format!("mkdir {}: {e}", out_dir.display()))?;
        for t in targets {
            fs::copy(p1_out.join(t), out_dir.join(t)).map_err(|e| format!("copy {t}: {e}"))?;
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
    let max_glibc = parse_glibc(&args.max_glibc)?;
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
    let dockerfile = repo.join("bsp/docker/Dockerfile.rust-armhf");
    let df_hash = sha256_file(&dockerfile)?;
    let image_tag = args
        .image
        .clone()
        .or_else(|| {
            std::env::var("MZD_ARMHF_IMAGE")
                .ok()
                .filter(|s| !s.is_empty())
        })
        .unwrap_or_else(|| format!("mzd-kit-armhf:{}", &df_hash[..12]));
    ensure_docker_image(&image_tag, &dockerfile, &repo.join("bsp/docker"))?;

    let reg_vol = std::env::var("GREENLIGHT_CARGO_REG_VOL")
        .unwrap_or_else(|_| "mzd-cargo-registry".to_string());
    let git_vol =
        std::env::var("GREENLIGHT_CARGO_GIT_VOL").unwrap_or_else(|_| "mzd-cargo-git".to_string());
    let target_vol = std::env::var("MZD_CARGO_TARGET_DIR")
        .ok()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "mzd-kit-cargo-target-armhf".to_string());

    if args.mode.clean && !args.mode.repro {
        clean_active_cargo_target(&target_vol)?;
    }

    let mut inner: Vec<String> = vec!["cargo".into(), "run".into(), "--locked".into()];
    if args.offline {
        inner.push("--offline".into());
    }
    inner.extend([
        "-p".into(),
        "xtask".into(),
        "--".into(),
        "build-armhf-bins".into(),
        "--in-container".into(),
        "--targets".into(),
        targets.join(","),
        "--out-dir".into(),
        "/tmp/mzd-out".into(),
        "--max-glibc".into(),
        args.max_glibc.clone(),
    ]);
    if args.mode.repro {
        inner.push("--repro".into());
    }
    if args.mode.clippy {
        inner.push("--clippy".into());
    }
    if args.offline {
        inner.push("--offline".into());
    }

    let cid = run_capture(
        Command::new("docker")
            .args(["create", "-v"])
            .arg(format!("{}:/src:ro", repo.display()))
            .args(["-v", &format!("{reg_vol}:/usr/local/cargo/registry")])
            .args(["-v", &format!("{git_vol}:/usr/local/cargo/git")])
            .args(["-v", &format!("{target_vol}:/cargo-target")])
            .args([
                "-e",
                "CARGO_TARGET_DIR=/cargo-target",
                "-w",
                "/src",
                &image_tag,
            ])
            .args(&inner),
        "docker create",
    )?;

    let res = (|| -> Result<(), String> {
        run_status(
            Command::new("docker").args(["start", "-a", &cid]),
            "docker start",
        )?;
        run_status(
            Command::new("docker")
                .args(["cp", &format!("{cid}:/tmp/mzd-out/.")])
                .arg(&out_canon),
            "docker cp",
        )?;
        for t in &targets {
            let f = out_canon.join(t);
            if !f.is_file() || fs::metadata(&f).map_or(0, |m| m.len()) == 0 {
                return Err(format!("missing output binary: {}", f.display()));
            }
        }
        Ok(())
    })();
    let _ = Command::new("docker").args(["rm", "-f", &cid]).status();
    res
}
