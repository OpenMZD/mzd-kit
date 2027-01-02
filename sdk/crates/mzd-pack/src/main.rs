// SPDX-License-Identifier: GPL-3.0-or-later
//! `mzd-pack` CLI: single-pass `.mzd` OS bundle packer, lockfile generator, verifier, and
//! `mzd-bootstrap` extractor powered by `clap`.

#![forbid(unsafe_code)]

use clap::{Args, Parser, Subcommand};
use mzd_pack::{
    PackExtras, PackOptions, check_lock_bundle_compatibility, extract_bootstrap_from_base,
    pack_guest_with_extras, verify_mzd_bundle_file_with_required_files,
    write_lock_for_bundle_and_layers,
};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

#[derive(Parser)]
#[command(
    name = "mzd-pack",
    version,
    about = "Zero-kernel-compile .mzd OS bundle packer and verifier for Mazda Connect Gen-1"
)]
struct Cli {
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Pack a guest OS + optional sidecar layers onto mzd-kit-base into a single-file .mzd OS bundle
    Pack(Box<PackArgs>),
    /// Generate a pinned mzd-kit.lock file for a base bundle and optional layers
    Lock(LockArgs),
    /// Verify a single-file .mzd OS bundle using mzd-boot-kexec & mzd-boot-layout directly
    Verify(VerifyArgs),
    /// Extract and verify static ARMv7 bootstrap/mzd-bootstrap from mzd-kit-base-<ver>.tar.*
    ExtractBootstrap(ExtractBootstrapArgs),
}

#[derive(Args)]
struct PackPolicyFlags {
    #[arg(long)]
    allow_host_binary: bool,
    #[arg(long)]
    allow_bench_cmdline: bool,
    #[arg(long)]
    live_only_no_rootfs: bool,
}

#[derive(Args)]
struct PackArgs {
    #[arg(long, default_value = "mzd-guest.toml")]
    guest: PathBuf,
    #[arg(long, default_value = "mzd-kit.lock")]
    lock: PathBuf,
    /// Destination .mzd OS bundle file path (e.g. dist/my-os-1.0.0.mzd)
    #[arg(long)]
    out: PathBuf,
    #[arg(long)]
    binary: Option<PathBuf>,
    #[arg(long)]
    base: Option<PathBuf>,
    #[arg(long = "layer", value_parser = parse_kv_path)]
    layers: Vec<(String, PathBuf)>,
    #[arg(long)]
    stage1_bin: Option<PathBuf>,
    #[arg(long)]
    stage2_overlay: Option<PathBuf>,
    #[arg(long)]
    slot_initramfs: Option<PathBuf>,
    #[arg(long)]
    version: Option<String>,
    #[arg(long)]
    fast: bool,
    #[command(flatten)]
    policy: PackPolicyFlags,
}

#[derive(Args)]
struct LockArgs {
    #[arg(long)]
    base: PathBuf,
    #[arg(long, default_value = "0.2.0")]
    kit_version: String,
    #[arg(long, default_value = "fastboot-emmc-boot1")]
    profile: String,
    #[arg(long = "layer", value_parser = parse_kv_path)]
    layers: Vec<(String, PathBuf)>,
    #[arg(long, default_value = "mzd-kit.lock")]
    out: PathBuf,
}

#[derive(Args)]
struct VerifyArgs {
    /// Path to the single-file .mzd OS bundle archive to verify
    #[arg(long)]
    bundle: PathBuf,
    #[arg(long)]
    allow_no_rootfs: bool,
    #[arg(long)]
    strict_consumer: bool,
    /// Fail closed unless the packed guest initramfs contains this non-empty regular file path (repeatable)
    #[arg(long = "require-initramfs-file")]
    require_initramfs_files: Vec<String>,
}

#[derive(Args)]
struct ExtractBootstrapArgs {
    /// Path to mzd-kit-base-<ver>.tar.{zst,gz,} bundle
    #[arg(long)]
    base: PathBuf,
    /// Destination path for the extracted static ARMv7 mzd-bootstrap executable
    #[arg(long)]
    out: PathBuf,
}

fn parse_kv_path(raw: &str) -> Result<(String, PathBuf), String> {
    let (k, v) = raw
        .split_once('=')
        .ok_or_else(|| format!("invalid `{raw}` (expected `<key>=<path>`)"))?;
    if k.is_empty() || v.is_empty() {
        return Err(format!(
            "invalid `{raw}` (expected non-empty `<key>=<path>`)"
        ));
    }
    Ok((k.to_string(), PathBuf::from(v)))
}

fn run_pack(a: PackArgs) -> i32 {
    let guest_dir = a
        .guest
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."))
        .to_path_buf();
    let opts = PackOptions {
        guest_dir,
        guest_manifest_path: a.guest,
        lock_path: a.lock,
        binary_override: a.binary,
        base_bundle_override: a.base,
        layer_overrides: a.layers.into_iter().collect::<BTreeMap<_, _>>(),
        out_bundle: a.out,
        stage1_bin: a.stage1_bin,
        stage2_overlay: a.stage2_overlay,
        slot_initramfs: a.slot_initramfs,
        allow_host_binary: a.policy.allow_host_binary,
        allow_bench_cmdline: a.policy.allow_bench_cmdline,
        allow_live_only_no_rootfs: a.policy.live_only_no_rootfs,
    };
    let extras = PackExtras {
        version_override: a.version,
        fast: a.fast,
    };
    match pack_guest_with_extras(&opts, &extras) {
        Ok(rep) => {
            for w in &rep.compat_warnings {
                eprintln!("MZD_COMPAT_WARN: {w}");
            }
            println!(
                "MZD_PACK_OK: guest={} kit={} profile={} layers={} initramfs={}B bundle={} elapsed_ms={}",
                rep.guest_id,
                rep.kit_version,
                rep.profile,
                rep.layers_applied.len(),
                rep.final_initramfs_bytes,
                rep.mzd_bundle.display(),
                rep.elapsed.as_millis()
            );
            0
        }
        Err(e) => {
            eprintln!("MZD_PACK_FAIL: {e}");
            1
        }
    }
}

fn run_lock(a: LockArgs) -> i32 {
    match write_lock_for_bundle_and_layers(&a.base, &a.kit_version, &a.profile, &a.layers, &a.out) {
        Ok(lock) => {
            for w in check_lock_bundle_compatibility(&a.base, &lock) {
                eprintln!("MZD_COMPAT_WARN: {w}");
            }
            println!(
                "MZD_LOCK_OK: out={} sha256={} layers={}",
                a.out.display(),
                lock.base_sha256.to_hex(),
                lock.layers.len()
            );
            0
        }
        Err(e) => {
            eprintln!("MZD_LOCK_FAIL: {e}");
            1
        }
    }
}

fn run_verify(a: VerifyArgs) -> i32 {
    match verify_mzd_bundle_file_with_required_files(
        &a.bundle,
        a.allow_no_rootfs,
        a.strict_consumer,
        &a.require_initramfs_files,
    ) {
        Ok(m) => {
            println!(
                "MZD_VERIFY_OK: name={} board={} kernel={} dtb={} initramfs={}",
                m.name,
                m.board,
                m.kernel,
                m.dtb,
                m.initramfs.as_ref().map(|p| p.as_str()).unwrap_or("<none>")
            );
            0
        }
        Err(e) => {
            eprintln!("MZD_VERIFY_FAIL: {e}");
            1
        }
    }
}

fn run_extract_bootstrap(a: ExtractBootstrapArgs) -> i32 {
    match extract_bootstrap_from_base(&a.base, &a.out) {
        Ok(rep) => {
            println!(
                "MZD_BOOTSTRAP_EXTRACT_OK: out={} bytes={} sha256={}",
                rep.out_path.display(),
                rep.bytes,
                rep.sha256
            );
            0
        }
        Err(e) => {
            eprintln!("MZD_BOOTSTRAP_EXTRACT_FAIL: {e}");
            1
        }
    }
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    let code = match cli.cmd {
        Cmd::Pack(a) => run_pack(*a),
        Cmd::Lock(a) => run_lock(a),
        Cmd::Verify(a) => run_verify(a),
        Cmd::ExtractBootstrap(a) => run_extract_bootstrap(a),
    };
    ExitCode::from(code as u8)
}
