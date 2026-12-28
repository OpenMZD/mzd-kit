// SPDX-License-Identifier: GPL-3.0-or-later
//! `mzd-carrier pack` CLI subcommand.

use super::next_val;
use mzd_carrier::manifest::{EscapeHatch, KexecMode, SafetyPolicy};
use mzd_carrier::pack::{PackOptions, discover_artifacts_optional, pack_boot_dir};
use std::path::PathBuf;

struct ParsedPackArgs {
    out_dir: PathBuf,
    artifact_dir: Option<PathBuf>,
    kexec_src: Option<PathBuf>,
    kernel_src: Option<PathBuf>,
    dtb_src: Option<PathBuf>,
    initramfs_src: Option<PathBuf>,
    omit_initramfs: bool,
    name: String,
    board: String,
    cmdline: Option<String>,
    kexec_mode: Option<KexecMode>,
    safety: SafetyPolicy,
    boot_subdir: String,
    in_place: bool,
}

fn parse_pack_args(args: &[String]) -> Result<ParsedPackArgs, String> {
    let mut out_dir: Option<PathBuf> = None;
    let mut artifact_dir: Option<PathBuf> = None;
    let mut kexec_src: Option<PathBuf> = None;
    let mut kernel_src: Option<PathBuf> = None;
    let mut dtb_src: Option<PathBuf> = None;
    let mut initramfs_src: Option<PathBuf> = None;
    let mut omit_initramfs = false;
    let mut name = "mzd-kit Linux".to_string();
    let mut board = "mazda-gen1-imx6q".to_string();
    let mut cmdline: Option<String> = None;
    let mut kexec_mode: Option<KexecMode> = None;
    let mut safety = SafetyPolicy::default();
    let mut boot_subdir = "boot".to_string();
    let mut in_place = false;

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--out-dir" => out_dir = Some(PathBuf::from(next_val(args, &mut i, "--out-dir")?)),
            "--artifact-dir" => {
                artifact_dir = Some(PathBuf::from(next_val(args, &mut i, "--artifact-dir")?));
            }
            "--kexec-module" => {
                kexec_src = Some(PathBuf::from(next_val(args, &mut i, "--kexec-module")?));
            }
            "--kernel" => kernel_src = Some(PathBuf::from(next_val(args, &mut i, "--kernel")?)),
            "--dtb" => dtb_src = Some(PathBuf::from(next_val(args, &mut i, "--dtb")?)),
            "--initramfs" => {
                initramfs_src = Some(PathBuf::from(next_val(args, &mut i, "--initramfs")?));
            }
            "--no-initramfs" => omit_initramfs = true,
            "--name" => name = next_val(args, &mut i, "--name")?,
            "--board" => board = next_val(args, &mut i, "--board")?,
            "--cmdline" => cmdline = Some(next_val(args, &mut i, "--cmdline")?),
            "--kexec-mode" => {
                let raw = next_val(args, &mut i, "--kexec-mode")?;
                kexec_mode = match raw.as_str() {
                    "auto" => None,
                    other => Some(KexecMode::parse(other).map_err(|e| e.to_string())?),
                };
            }
            "--max-unsettled-boots" => {
                let raw = next_val(args, &mut i, "--max-unsettled-boots")?;
                safety.max_unsettled_boots = raw
                    .parse()
                    .map_err(|_| format!("invalid --max-unsettled-boots `{raw}`"))?;
            }
            "--defer-on-reverse" => {
                let raw = next_val(args, &mut i, "--defer-on-reverse")?;
                safety.defer_on_reverse = match raw.as_str() {
                    "true" => true,
                    "false" => false,
                    _ => {
                        return Err(format!(
                            "invalid --defer-on-reverse `{raw}` (use true/false)"
                        ));
                    }
                };
            }
            "--escape-hatch" => {
                let raw = next_val(args, &mut i, "--escape-hatch")?;
                safety.escape_hatch = EscapeHatch::parse(&raw).map_err(|e| e.to_string())?;
            }
            "--boot-subdir" => boot_subdir = next_val(args, &mut i, "--boot-subdir")?,
            "--in-place" => in_place = true,
            other => return Err(format!("unknown argument `{other}`")),
        }
        i += 1;
    }

    let out_dir = out_dir.ok_or_else(|| "`pack` requires `--out-dir <DIR>`".to_string())?;
    if omit_initramfs && initramfs_src.is_some() {
        return Err("`--no-initramfs` and `--initramfs` are mutually exclusive".to_string());
    }

    Ok(ParsedPackArgs {
        out_dir,
        artifact_dir,
        kexec_src,
        kernel_src,
        dtb_src,
        initramfs_src,
        omit_initramfs,
        name,
        board,
        cmdline,
        kexec_mode,
        safety,
        boot_subdir,
        in_place,
    })
}

fn resolve_pack_options(parsed: ParsedPackArgs) -> Result<PackOptions, (i32, String)> {
    let search_dir = parsed
        .artifact_dir
        .or_else(|| parsed.in_place.then(|| parsed.out_dir.clone()));

    let (kexec_module_src, kernel_src, dtb_src, initramfs_src) = if let Some(dir) = search_dir {
        let d = discover_artifacts_optional(
            &dir,
            parsed.kexec_src,
            parsed.kernel_src,
            parsed.dtb_src,
            parsed.initramfs_src,
            parsed.omit_initramfs,
            true,
        )
        .map_err(|e| (1, format!("PACK_FAIL: {e}")))?;
        (
            d.kexec_module,
            d.kernel,
            d.dtb,
            d.initramfs.unwrap_or_default(),
        )
    } else {
        match (
            parsed.kexec_src,
            parsed.kernel_src,
            parsed.dtb_src,
            parsed.initramfs_src,
        ) {
            (Some(a), Some(b), Some(c), Some(d)) => (a, b, c, d),
            (Some(a), Some(b), Some(c), None) => (a, b, c, PathBuf::new()),
            _ => {
                return Err((
                    1,
                    "error: `pack` requires either `--artifact-dir <DIR>` or --kexec-module/--kernel/--dtb (with optional --initramfs)".to_string(),
                ));
            }
        }
    };

    Ok(PackOptions {
        out_dir: parsed.out_dir,
        name: parsed.name,
        board: parsed.board,
        cmdline: parsed.cmdline,
        kexec_mode: parsed.kexec_mode,
        safety: parsed.safety,
        kexec_module_src,
        kernel_src,
        dtb_src,
        initramfs_src,
        boot_subdir: parsed.boot_subdir,
        in_place: parsed.in_place,
    })
}

pub(crate) fn cmd_pack(args: &[String]) -> i32 {
    let parsed = match parse_pack_args(args) {
        Ok(p) => p,
        Err(e) => {
            eprintln!("error: {e}");
            return 1;
        }
    };
    let opts = match resolve_pack_options(parsed) {
        Ok(o) => o,
        Err((code, msg)) => {
            eprintln!("{msg}");
            return code;
        }
    };

    match pack_boot_dir(&opts) {
        Ok(res) => {
            println!(
                "PACK_OK: manifest={} kexec_mode={} total_bytes={} state={}",
                res.manifest_path.display(),
                res.manifest.kexec_mode,
                res.report.total_bytes,
                res.state.status
            );
            for p in &res.report.payloads {
                println!(
                    "  [{:12}] {} ({} bytes) sha256={}",
                    p.kind.as_key(),
                    p.rel_path,
                    p.size_bytes,
                    p.sha256
                );
            }
            0
        }
        Err(e) => {
            eprintln!("PACK_FAIL: {e}");
            1
        }
    }
}
