// SPDX-License-Identifier: GPL-3.0-or-later
//! Artifact auto-discovery helpers for `mzd-carrier pack`.

use super::PackError;
use crate::manifest::PayloadKind;
use std::fs;
use std::path::{Path, PathBuf};

/// Resolved source paths for the 4 payloads before packing.
#[derive(Debug, Clone)]
pub struct DiscoveredArtifacts {
    pub kexec_module: PathBuf,
    pub kernel: PathBuf,
    pub dtb: PathBuf,
    pub initramfs: PathBuf,
}

/// Resolved source paths when `initramfs` is optional (e.g. `KexecMode::Staged` with initramfs
/// embedded inside `zImage` via `CONFIG_INITRAMFS_SOURCE`).
#[derive(Debug, Clone)]
pub struct DiscoveredArtifactsOptional {
    pub kexec_module: PathBuf,
    pub kernel: PathBuf,
    pub dtb: PathBuf,
    pub initramfs: Option<PathBuf>,
}

/// Auto-discover standard build outputs in an artifact directory.
///
/// Any explicitly supplied override takes precedence; missing slots are resolved from
/// `artifact_dir` (and `artifact_dir/boot` if present). Fails with an explicit candidate
/// list if a slot is missing or ambiguous.
pub fn discover_artifacts(
    artifact_dir: &Path,
    kexec_override: Option<PathBuf>,
    kernel_override: Option<PathBuf>,
    dtb_override: Option<PathBuf>,
    initramfs_override: Option<PathBuf>,
) -> Result<DiscoveredArtifacts, PackError> {
    let found = discover_artifacts_optional(
        artifact_dir,
        kexec_override,
        kernel_override,
        dtb_override,
        initramfs_override,
        false,
        false,
    )?;
    let initramfs = found.initramfs.ok_or_else(|| {
        PackError::Discovery(format!(
            "no `initramfs` artifact found in {} (pass --initramfs explicitly)",
            artifact_dir.display()
        ))
    })?;
    Ok(DiscoveredArtifacts {
        kexec_module: found.kexec_module,
        kernel: found.kernel,
        dtb: found.dtb,
        initramfs,
    })
}

/// Auto-discover build outputs with optional standalone `initramfs` handling for `KexecMode::Staged`:
/// - `omit_initramfs == true`: skips initramfs discovery entirely (`initramfs = None`).
/// - `allow_missing_initramfs == true`: returns `initramfs = None` if no standalone initramfs
///   archive is present in `artifact_dir` (still rejects ambiguous multiple matches).
pub fn discover_artifacts_optional(
    artifact_dir: &Path,
    kexec_override: Option<PathBuf>,
    kernel_override: Option<PathBuf>,
    dtb_override: Option<PathBuf>,
    initramfs_override: Option<PathBuf>,
    omit_initramfs: bool,
    allow_missing_initramfs: bool,
) -> Result<DiscoveredArtifactsOptional, PackError> {
    let mut files = Vec::new();
    collect_regular_files(artifact_dir, &mut files)?;
    let boot_sub = artifact_dir.join("boot");
    if boot_sub.is_dir() {
        collect_regular_files(&boot_sub, &mut files)?;
    }
    files.sort();

    let kexec_module = match kexec_override {
        Some(p) => p,
        None => discover_kexec_module(&files, artifact_dir)?,
    };
    let kernel = match kernel_override {
        Some(p) => p,
        None => discover_kernel(&files, artifact_dir)?,
    };
    let dtb = match dtb_override {
        Some(p) => p,
        None => pick_unique(&files, PayloadKind::Dtb, |name| name.ends_with(".dtb"))?,
    };
    let initramfs = if omit_initramfs {
        None
    } else {
        match initramfs_override {
            Some(p) => Some(p),
            None => discover_initramfs(&files, artifact_dir, allow_missing_initramfs)?,
        }
    };

    Ok(DiscoveredArtifactsOptional {
        kexec_module,
        kernel,
        dtb,
        initramfs,
    })
}

fn discover_kexec_module(files: &[PathBuf], artifact_dir: &Path) -> Result<PathBuf, PackError> {
    let mut candidates: Vec<&PathBuf> = files
        .iter()
        .filter(|p| {
            file_name_str(p)
                .map(|n| n.starts_with("oc_kexec") && n.ends_with(".ko"))
                .unwrap_or(false)
        })
        .collect();
    // When both decoupled `oc_kexec_jump*.ko` and legacy monolithic `oc_kexec*.ko` exist,
    // prefer the decoupled jump module (bypasses 11.86 MiB MODULES_VADDR ceiling).
    if candidates.len() > 1 {
        let jump_only: Vec<&PathBuf> = candidates
            .iter()
            .copied()
            .filter(|p| {
                file_name_str(p)
                    .map(|n| n.starts_with("oc_kexec_jump"))
                    .unwrap_or(false)
            })
            .collect();
        if jump_only.len() == 1 {
            candidates = jump_only;
        }
    }
    choose_one(candidates, PayloadKind::KexecModule, artifact_dir)
}

fn discover_kernel(files: &[PathBuf], artifact_dir: &Path) -> Result<PathBuf, PackError> {
    let mut candidates: Vec<&PathBuf> = files
        .iter()
        .filter(|p| {
            file_name_str(p)
                .map(|n| n.starts_with("zImage"))
                .unwrap_or(false)
        })
        .collect();
    // If both raw `zImage-*` and appended `zImage-*-dtb` exist, prefer the raw zImage
    // when a standalone `.dtb` is also packed; otherwise accept the unique zImage*.
    if candidates.len() > 1 {
        let non_dtb: Vec<&PathBuf> = candidates
            .iter()
            .copied()
            .filter(|p| {
                file_name_str(p)
                    .map(|n| !n.ends_with("-dtb"))
                    .unwrap_or(false)
            })
            .collect();
        if non_dtb.len() == 1 {
            candidates = non_dtb;
        }
    }
    choose_one(candidates, PayloadKind::Kernel, artifact_dir)
}

fn is_initramfs_ext(n: &str) -> bool {
    n.ends_with(".cpio")
        || n.ends_with(".cpio.lz4")
        || n.ends_with(".cpio.zst")
        || n.ends_with(".cpio.xz")
        || n.ends_with(".cpio.gz")
}

fn discover_initramfs(
    files: &[PathBuf],
    artifact_dir: &Path,
    allow_missing_initramfs: bool,
) -> Result<Option<PathBuf>, PackError> {
    let mut candidates: Vec<&PathBuf> = files
        .iter()
        .filter(|p| {
            file_name_str(p)
                .map(|n| n.starts_with("initramfs") && is_initramfs_ext(n))
                .unwrap_or(false)
        })
        .collect();
    if candidates.is_empty() {
        candidates = files
            .iter()
            .filter(|p| {
                file_name_str(p)
                    .map(|n| is_initramfs_ext(n) && !n.contains("overlay"))
                    .unwrap_or(false)
            })
            .collect();
    }
    // Prefer uncompressed `.cpio` (single-pass LZ4 zImage companion) if present uniquely alongside legacy compressed archives.
    if candidates.len() > 1 {
        let raw_only: Vec<&PathBuf> = candidates
            .iter()
            .copied()
            .filter(|p| {
                file_name_str(p)
                    .map(|n| n.ends_with(".cpio"))
                    .unwrap_or(false)
            })
            .collect();
        if raw_only.len() == 1 {
            candidates = raw_only;
        }
    }
    if candidates.is_empty() && allow_missing_initramfs {
        Ok(None)
    } else {
        choose_one(candidates, PayloadKind::Initramfs, artifact_dir).map(Some)
    }
}

fn collect_regular_files(dir: &Path, out: &mut Vec<PathBuf>) -> Result<(), PackError> {
    let entries = fs::read_dir(dir).map_err(|e| PackError::Io {
        path: dir.to_path_buf(),
        detail: e.to_string(),
    })?;
    for entry in entries.flatten() {
        let path = entry.path();
        if let Ok(meta) = fs::symlink_metadata(&path)
            && !meta.file_type().is_symlink()
            && meta.file_type().is_file()
        {
            out.push(path);
        }
    }
    Ok(())
}

fn file_name_str(path: &Path) -> Option<&str> {
    path.file_name().and_then(|n| n.to_str())
}

fn pick_unique<F>(files: &[PathBuf], kind: PayloadKind, pred: F) -> Result<PathBuf, PackError>
where
    F: Fn(&str) -> bool,
{
    let matches: Vec<&PathBuf> = files
        .iter()
        .filter(|p| file_name_str(p).map(&pred).unwrap_or(false))
        .collect();
    let root = files
        .first()
        .and_then(|p| p.parent())
        .unwrap_or_else(|| Path::new("."));
    choose_one(matches, kind, root)
}

fn choose_one(
    matches: Vec<&PathBuf>,
    kind: PayloadKind,
    search_dir: &Path,
) -> Result<PathBuf, PackError> {
    match matches.len() {
        0 => Err(PackError::Discovery(format!(
            "no `{kind}` artifact found in {} (pass --{} explicitly)",
            search_dir.display(),
            kind.as_key().replace('_', "-")
        ))),
        1 => Ok(matches[0].clone()),
        _ => {
            let names: Vec<String> = matches.iter().map(|p| p.display().to_string()).collect();
            Err(PackError::Discovery(format!(
                "multiple `{kind}` candidates found ({}); pass --{} explicitly",
                names.join(", "),
                kind.as_key().replace('_', "-")
            )))
        }
    }
}
