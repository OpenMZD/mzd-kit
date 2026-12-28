// SPDX-License-Identifier: GPL-3.0-or-later
//! `mzd-pack` CLI — Zero-kernel-compile guest overlay packer for `mzd-kit`.

#![forbid(unsafe_code)]

use mzd_pack::{
    OutputFormat, PackOptions, check_lock_bundle_compatibility, pack_guest,
    verify_live_usb_dir_with_options, write_lock_for_bundle_and_layers,
};
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::process::ExitCode;

fn print_usage() {
    println!(
        "\
mzd-pack {} — Zero-Kernel-Compile Guest & Composable Sidecar Packer for Mazda Connect Gen-1

USAGE:
  mzd-pack pack   --guest <mzd-guest.toml> --lock <mzd-kit.lock> --out <DIR>
                  [--binary <PATH>] [--base <mzd-kit-base.tar.zst>] [--layer <id>=<PATH>]...
                  [--format live-usb]
                  [--rootfs-dir <DIR> | --rootfs-tar <FILE>]
                  [--stage1-bin <FILE> --stage2-overlay <FILE> [--slot-initramfs <FILE>]]
                  [--allow-host-binary] [--allow-bench-cmdline] [--live-only-no-rootfs]
  mzd-pack lock   --base <mzd-kit-base.tar.zst> --kit-version <VER>
                  [--profile sd-only|fastboot-emmc-boot1]
                  [--layer <id>=<PATH>]... --out <mzd-kit.lock>
  mzd-pack verify --dir <LIVE_USB_DIR> [--allow-no-rootfs]
",
        env!("CARGO_PKG_VERSION")
    );
}

fn parse_layer_kv(raw: &str) -> Result<(String, PathBuf), String> {
    let Some((id, path)) = raw.split_once('=') else {
        return Err(format!("invalid --layer `{raw}` (expected `<id>=<path>`)"));
    };
    if id.is_empty() || path.is_empty() {
        return Err(format!(
            "invalid --layer `{raw}` (expected non-empty `<id>=<path>`)"
        ));
    }
    Ok((id.to_string(), PathBuf::from(path)))
}

fn next_val(args: &[String], i: &mut usize, flag: &str) -> Result<String, String> {
    *i += 1;
    args.get(*i)
        .cloned()
        .ok_or_else(|| format!("missing value for `{flag}`"))
}

fn next_non_empty_path(args: &[String], i: &mut usize, flag: &str) -> Result<PathBuf, String> {
    let v = next_val(args, i, flag)?;
    if v.is_empty() {
        return Err(format!("{flag} requires a non-empty path"));
    }
    Ok(PathBuf::from(v))
}

fn parse_pack_args(args: &[String]) -> Result<PackOptions, String> {
    let mut guest_manifest_path = PathBuf::from("mzd-guest.toml");
    let mut lock_path = PathBuf::from("mzd-kit.lock");
    let mut binary_override: Option<PathBuf> = None;
    let mut base_bundle_override: Option<PathBuf> = None;
    let mut layer_overrides: BTreeMap<String, PathBuf> = BTreeMap::new();
    let mut out_dir: Option<PathBuf> = None;
    let mut format = OutputFormat::LiveUsb;
    let mut rootfs_dir: Option<PathBuf> = None;
    let mut rootfs_tar: Option<PathBuf> = None;
    let mut stage1_bin: Option<PathBuf> = None;
    let mut stage2_overlay: Option<PathBuf> = None;
    let mut slot_initramfs: Option<PathBuf> = None;
    let mut allow_host_binary = false;
    let mut allow_bench_cmdline = false;
    let mut allow_live_only_no_rootfs = false;

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--guest" => guest_manifest_path = PathBuf::from(next_val(args, &mut i, "--guest")?),
            "--lock" => lock_path = PathBuf::from(next_val(args, &mut i, "--lock")?),
            "--binary" => binary_override = Some(next_non_empty_path(args, &mut i, "--binary")?),
            "--base" => {
                base_bundle_override = Some(PathBuf::from(next_val(args, &mut i, "--base")?))
            }
            "--layer" => {
                let (id, path) = parse_layer_kv(&next_val(args, &mut i, "--layer")?)?;
                layer_overrides.insert(id, path);
            }
            "--out" => out_dir = Some(PathBuf::from(next_val(args, &mut i, "--out")?)),
            "--format" => {
                let v = next_val(args, &mut i, "--format")?;
                match v.as_str() {
                    "live-usb" => format = OutputFormat::LiveUsb,
                    "split-toob" | "both" => {
                        return Err(format!(
                            "--format `{v}` was retired with Split-TOOB; use `--format live-usb`"
                        ));
                    }
                    other => {
                        return Err(format!("invalid --format `{other}` (expected `live-usb`)"));
                    }
                }
            }
            "--rootfs-dir" => {
                rootfs_dir = Some(next_non_empty_path(args, &mut i, "--rootfs-dir")?);
            }
            "--rootfs-tar" => {
                rootfs_tar = Some(next_non_empty_path(args, &mut i, "--rootfs-tar")?);
            }
            "--mzd-boot-initramfs" => {
                return Err(
                    "--mzd-boot-initramfs was retired (Two-Stage mzd-boot uses --stage1-bin + --stage2-overlay)"
                        .to_string(),
                );
            }
            "--stage1-bin" => {
                stage1_bin = Some(next_non_empty_path(args, &mut i, "--stage1-bin")?);
            }
            "--stage2-overlay" => {
                stage2_overlay = Some(next_non_empty_path(args, &mut i, "--stage2-overlay")?);
            }
            "--slot-initramfs" => {
                slot_initramfs = Some(next_non_empty_path(args, &mut i, "--slot-initramfs")?);
            }
            "--allow-host-binary" => allow_host_binary = true,
            "--allow-bench-cmdline" => allow_bench_cmdline = true,
            "--live-only-no-rootfs" => allow_live_only_no_rootfs = true,
            other => return Err(format!("unknown argument `{other}`")),
        }
        i += 1;
    }

    let Some(out_dir) = out_dir else {
        return Err("--out <DIR> is required".to_string());
    };
    let guest_dir = guest_manifest_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| std::path::Path::new("."))
        .to_path_buf();

    Ok(PackOptions {
        guest_dir,
        guest_manifest_path,
        lock_path,
        binary_override,
        base_bundle_override,
        layer_overrides,
        out_dir,
        format,
        rootfs_dir,
        rootfs_tar,
        stage1_bin,
        stage2_overlay,
        slot_initramfs,
        allow_host_binary,
        allow_bench_cmdline,
        allow_live_only_no_rootfs,
    })
}

fn cmd_pack(args: &[String]) -> i32 {
    let opts = match parse_pack_args(args) {
        Ok(o) => o,
        Err(e) => {
            eprintln!("error: {e}");
            return 2;
        }
    };

    match pack_guest(&opts) {
        Ok(rep) => {
            for w in &rep.compat_warnings {
                eprintln!("MZD_COMPAT_WARN: {w}");
            }
            let rf_part = match rep.rootfs_tar_bytes {
                Some(b) => format!(" rootfs_tar={b}B"),
                None => String::new(),
            };
            let s1_part = match (rep.stage1_bin_bytes, rep.stage1_version.as_deref()) {
                (Some(b), Some(v)) => format!(" stage1={b}B({v})"),
                _ => String::new(),
            };
            let ov_part = match rep.stage2_overlay_bytes {
                Some(b) => format!(" stage2_overlay={b}B"),
                None => String::new(),
            };
            let si_part = match rep.slot_initramfs_bytes {
                Some(b) => format!(" slot_initramfs={b}B"),
                None => String::new(),
            };
            println!(
                "MZD_PACK_OK: guest={} kit={} profile={} format={:?} layers={} layer_cpio={}B overlay_cpio={}B initramfs={}B{}{}{}{} elapsed_ms={}",
                rep.guest_id,
                rep.kit_version,
                rep.profile,
                rep.format,
                rep.layers_applied.len(),
                rep.layer_overlay_cpio_bytes,
                rep.guest_overlay_cpio_bytes,
                rep.final_initramfs_bytes,
                rf_part,
                s1_part,
                ov_part,
                si_part,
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

fn cmd_lock(args: &[String]) -> i32 {
    let mut base: Option<PathBuf> = None;
    let mut kit_version = "0.2.0".to_string();
    let mut profile = "fastboot-emmc-boot1".to_string();
    let mut layer_specs: Vec<(String, PathBuf)> = Vec::new();
    let mut out = PathBuf::from("mzd-kit.lock");

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--base" => match next_val(args, &mut i, "--base") {
                Ok(v) => base = Some(PathBuf::from(v)),
                Err(e) => {
                    eprintln!("error: {e}");
                    return 2;
                }
            },
            "--kit-version" => match next_val(args, &mut i, "--kit-version") {
                Ok(v) => kit_version = v,
                Err(e) => {
                    eprintln!("error: {e}");
                    return 2;
                }
            },
            "--profile" => match next_val(args, &mut i, "--profile") {
                Ok(v) => profile = v,
                Err(e) => {
                    eprintln!("error: {e}");
                    return 2;
                }
            },
            "--layer" => match next_val(args, &mut i, "--layer") {
                Ok(v) => match parse_layer_kv(&v) {
                    Ok(pair) => layer_specs.push(pair),
                    Err(e) => {
                        eprintln!("error: {e}");
                        return 2;
                    }
                },
                Err(e) => {
                    eprintln!("error: {e}");
                    return 2;
                }
            },
            "--out" => match next_val(args, &mut i, "--out") {
                Ok(v) => out = PathBuf::from(v),
                Err(e) => {
                    eprintln!("error: {e}");
                    return 2;
                }
            },
            other => {
                eprintln!("error: unknown argument `{other}`");
                return 2;
            }
        }
        i += 1;
    }

    let Some(base) = base else {
        eprintln!("error: --base <BUNDLE> is required");
        return 2;
    };
    match write_lock_for_bundle_and_layers(&base, &kit_version, &profile, &layer_specs, &out) {
        Ok(lock) => {
            for w in check_lock_bundle_compatibility(&base, &lock) {
                eprintln!("MZD_COMPAT_WARN: {w}");
            }
            println!(
                "MZD_LOCK_OK: out={} sha256={} layers={}",
                out.display(),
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

fn cmd_verify(args: &[String]) -> i32 {
    let mut dir: Option<PathBuf> = None;
    let mut allow_no_rootfs = false;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--dir" => match next_val(args, &mut i, "--dir") {
                Ok(v) => dir = Some(PathBuf::from(v)),
                Err(e) => {
                    eprintln!("error: {e}");
                    return 2;
                }
            },
            "--allow-no-rootfs" => allow_no_rootfs = true,
            other => {
                eprintln!("error: unknown argument `{other}`");
                return 2;
            }
        }
        i += 1;
    }
    let Some(dir) = dir else {
        eprintln!("error: --dir <LIVE_USB_DIR> is required");
        return 2;
    };
    match verify_live_usb_dir_with_options(&dir, allow_no_rootfs) {
        Ok(m) => {
            println!(
                "MZD_VERIFY_OK: name={} board={} kernel={} dtb={} initramfs={}",
                m.name,
                m.board,
                m.kernel.display(),
                m.dtb.display(),
                m.initramfs
                    .as_ref()
                    .map(|p| p.display().to_string())
                    .unwrap_or_else(|| "<none>".to_string())
            );
            println!(
                "Next step: copy {}/* to the root of a FAT32 USB drive.",
                dir.display()
            );
            0
        }
        Err(e) => {
            eprintln!("MZD_VERIFY_FAIL: {e}");
            1
        }
    }
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.is_empty() || matches!(args[0].as_str(), "-h" | "--help" | "help") {
        print_usage();
        return ExitCode::SUCCESS;
    }
    if matches!(args[0].as_str(), "-V" | "--version") {
        println!("mzd-pack {}", env!("CARGO_PKG_VERSION"));
        return ExitCode::SUCCESS;
    }
    let code = match args[0].as_str() {
        "pack" => cmd_pack(&args[1..]),
        "lock" => cmd_lock(&args[1..]),
        "verify" => cmd_verify(&args[1..]),
        other => {
            eprintln!("error: unknown subcommand `{other}`");
            print_usage();
            2
        }
    };
    ExitCode::from(code as u8)
}
