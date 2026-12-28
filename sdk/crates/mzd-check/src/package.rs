// SPDX-License-Identifier: GPL-3.0-or-later
//! `mzd-check package` subcommand — manifest + compiled ARMv7 ELF + lock compatibility checks.

use crate::{has_help_flag, parse_glibc_arg};
use mzd_check::{GlibcVersion, check_elf_file};
use mzd_pack::compat::{
    CompatCheckInput, check_compatibility, discover_cargo_sdk_deps, tool_semver,
};
use mzd_pack::manifest::{KitLock, MAX_TOML_BYTES, parse_guest_manifest, parse_kit_lock};
use std::fs;
use std::path::{Path, PathBuf};

pub(crate) fn print_package_usage() {
    println!(
        "\
mzd-check package — Manifest + compiled ARMv7 binary + lock compatibility check

USAGE:
  mzd-check package <mzd-guest.toml> [--binary <PATH>] [--lock <mzd-kit.lock>] [--max-glibc 2.34]

OPTIONS:
  --binary <PATH>     Override compiled Guest ELF path (highest precedence)
  --lock <FILE>       Explicit mzd-kit.lock path (auto-discovers sibling mzd-kit.lock if omitted)
  --max-glibc <VER>   Maximum allowed GLIBC_* symbol version (default: 2.34)
  -h, --help          Show this help text

BINARY RESOLUTION PRECEDENCE:
  1. --binary <PATH>
  2. [guest] binary = \"...\" in mzd-guest.toml
  3. <manifest dir>/<rootfs>/<entrypoint> (when [guest] rootfs is set)
  4. <manifest dir>/<entrypoint basename>"
    );
}

pub(crate) fn read_toml_bounded(path: &Path) -> Result<String, String> {
    let meta = fs::symlink_metadata(path).map_err(|e| format!("stat {}: {e}", path.display()))?;
    if meta.file_type().is_symlink() || !meta.is_file() {
        return Err(format!(
            "refusing non-regular or symlink file: {}",
            path.display()
        ));
    }
    if meta.len() > MAX_TOML_BYTES {
        return Err(format!(
            "{} exceeds maximum {MAX_TOML_BYTES} bytes",
            path.display()
        ));
    }
    fs::read_to_string(path).map_err(|e| format!("read {}: {e}", path.display()))
}

struct PackageArgs {
    manifest_path: PathBuf,
    binary_override: Option<PathBuf>,
    lock_override: Option<PathBuf>,
    max_glibc: GlibcVersion,
}

fn parse_package_args(args: &[String]) -> Result<PackageArgs, String> {
    let mut manifest_path: Option<PathBuf> = None;
    let mut binary_override: Option<PathBuf> = None;
    let mut lock_override: Option<PathBuf> = None;
    let mut max_glibc = GlibcVersion(2, 34, 0);
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--binary" => {
                i += 1;
                let Some(v) = args.get(i).filter(|s| !s.is_empty()) else {
                    return Err("--binary requires a non-empty path".to_string());
                };
                binary_override = Some(PathBuf::from(v));
            }
            "--lock" => {
                i += 1;
                let Some(v) = args.get(i).filter(|s| !s.is_empty()) else {
                    return Err("--lock requires a non-empty path".to_string());
                };
                lock_override = Some(PathBuf::from(v));
            }
            "--max-glibc" => {
                i += 1;
                let Some(v) = args.get(i) else {
                    return Err("missing value for --max-glibc".to_string());
                };
                max_glibc = parse_glibc_arg(v)?;
            }
            p if !p.starts_with('-') => manifest_path = Some(PathBuf::from(p)),
            other => return Err(format!("unknown argument `{other}`")),
        }
        i += 1;
    }
    let Some(manifest_path) = manifest_path else {
        return Err("missing mzd-guest.toml path".to_string());
    };
    Ok(PackageArgs {
        manifest_path,
        binary_override,
        lock_override,
        max_glibc,
    })
}

fn load_package_lock(
    base_dir: &Path,
    lock_override: Option<&Path>,
) -> Result<Option<KitLock>, String> {
    if let Some(lp) = lock_override {
        let lock_text = read_toml_bounded(lp)?;
        let lock = parse_kit_lock(&lock_text)
            .map_err(|e| format!("invalid lockfile {}: {e}", lp.display()))?;
        return Ok(Some(lock));
    }

    let sibling_lock = base_dir.join("mzd-kit.lock");
    if fs::symlink_metadata(&sibling_lock).is_ok() {
        match read_toml_bounded(&sibling_lock).and_then(|t| {
            parse_kit_lock(&t).map_err(|e| format!("invalid {}: {e}", sibling_lock.display()))
        }) {
            Ok(l) => Ok(Some(l)),
            Err(e) => {
                eprintln!("MZD_COMPAT_WARN: [LOCK_PARSE] {e}");
                Ok(None)
            }
        }
    } else {
        Ok(None)
    }
}

pub(crate) fn cmd_package(args: &[String]) -> i32 {
    if has_help_flag(args) {
        print_package_usage();
        return 0;
    }
    let parsed = match parse_package_args(args) {
        Ok(p) => p,
        Err(e) => {
            eprintln!("error: {e}");
            return 2;
        }
    };
    let text = match read_toml_bounded(&parsed.manifest_path) {
        Ok(t) => t,
        Err(e) => {
            eprintln!("MZD_CHECK_PKG_FAIL: {e}");
            return 1;
        }
    };
    let guest = match parse_guest_manifest(&text) {
        Ok(g) => g,
        Err(e) => {
            eprintln!("MZD_CHECK_PKG_FAIL: {e}");
            return 1;
        }
    };
    let base_dir = parsed
        .manifest_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));

    let loaded_lock = match load_package_lock(base_dir, parsed.lock_override.as_deref()) {
        Ok(l) => l,
        Err(e) => {
            eprintln!("MZD_CHECK_PKG_FAIL: {e}");
            return 1;
        }
    };

    let cargo_deps = discover_cargo_sdk_deps(base_dir);
    let compat_warnings = check_compatibility(&CompatCheckInput {
        tool_version: tool_semver(),
        guest: Some(&guest),
        lock: loaded_lock.as_ref(),
        base_meta: None,
        cargo_deps: if cargo_deps.is_empty() {
            None
        } else {
            Some(&cargo_deps)
        },
    });
    for w in &compat_warnings {
        eprintln!("MZD_COMPAT_WARN: {w}");
    }

    if let Some(ref lock) = loaded_lock {
        let missing_layers: Vec<&str> = guest
            .layers
            .iter()
            .filter(|spec| !spec.optional && !lock.layers.iter().any(|l| l.id == spec.id))
            .map(|spec| spec.id.as_str())
            .collect();
        if !missing_layers.is_empty() {
            for id in &missing_layers {
                eprintln!(
                    "MZD_CHECK_PKG_FAIL: required [[layers]] `{id}` declared in {} is not pinned in mzd-kit.lock — re-run `mzd-pack lock ... --layer {id}=<PATH>`",
                    parsed.manifest_path.display()
                );
            }
            return 1;
        }
    }

    let resolved = match guest.resolve_binary(base_dir, parsed.binary_override.as_deref()) {
        Ok(r) => r,
        Err(e) => {
            eprintln!("MZD_CHECK_PKG_FAIL: {e}");
            return 1;
        }
    };
    let bin_path = resolved.host_path;
    match check_elf_file(&bin_path, parsed.max_glibc) {
        Ok(rep) if rep.is_ok() => {
            println!(
                "MZD_CHECK_PKG_OK: id={} bin={} max_glibc={:?}",
                guest.id,
                bin_path.display(),
                rep.max_glibc_found.map(|g| g.to_string())
            );
            0
        }
        Ok(rep) => {
            for v in rep.violations {
                eprintln!("MZD_CHECK_PKG_FAIL: {v}");
            }
            1
        }
        Err(e) => {
            eprintln!("MZD_CHECK_PKG_FAIL: {e}");
            1
        }
    }
}
