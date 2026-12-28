// SPDX-License-Identifier: GPL-3.0-or-later
//! Line-oriented strict parser for `cmu-boot.toml` (schema = 1).

#![forbid(unsafe_code)]

use super::{
    is_valid_manifest_id, LiveUsbManifest, ManifestError, ManifestSafety, DEFAULT_UNNAMED_OS,
    MAX_ID_BYTES, MAX_MANIFEST_BYTES, MAX_VERSION_BYTES, SUPPORTED_SCHEMA,
};
use crate::sha256::Digest;
use std::collections::HashSet;
use std::path::{Component, Path, PathBuf};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Section {
    Root,
    Sha256,
    Safety,
}

impl Section {
    fn id(self) -> u8 {
        match self {
            Self::Root => 0,
            Self::Sha256 => 1,
            Self::Safety => 2,
        }
    }
}

fn strip_comment(line: &str) -> &str {
    let mut in_quotes = false;
    let mut escaped = false;
    for (idx, ch) in line.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        match ch {
            '\\' if in_quotes => escaped = true,
            '"' => in_quotes = !in_quotes,
            '#' if !in_quotes => return &line[..idx],
            _ => {}
        }
    }
    line
}

fn parse_quoted_string(val: &str, line_no: usize, key: &str) -> Result<String, ManifestError> {
    let t = val.trim();
    if t.len() < 2 || !t.starts_with('"') || !t.ends_with('"') {
        return Err(ManifestError(format!(
            "line {line_no}: expected quoted string for `{key}`"
        )));
    }
    let inner = &t[1..t.len() - 1];
    let mut out = String::with_capacity(inner.len());
    let mut chars = inner.chars();
    while let Some(c) = chars.next() {
        if c == '\\' {
            match chars.next() {
                Some('"') => out.push('"'),
                Some('\\') => out.push('\\'),
                Some(other) => {
                    return Err(ManifestError(format!(
                        "line {line_no}: unsupported escape '\\{other}' in `{key}`"
                    )));
                }
                None => {
                    return Err(ManifestError(format!(
                        "line {line_no}: trailing backslash in `{key}`"
                    )));
                }
            }
        } else if (c as u32) < 0x20 || c as u32 == 0x7f {
            return Err(ManifestError(format!(
                "line {line_no}: control character forbidden in `{key}`"
            )));
        } else {
            out.push(c);
        }
    }
    Ok(out)
}

fn parse_bool(val: &str, line_no: usize, key: &str) -> Result<bool, ManifestError> {
    match val.trim() {
        "true" => Ok(true),
        "false" => Ok(false),
        other => Err(ManifestError(format!(
            "line {line_no}: invalid boolean '{other}' for `{key}`"
        ))),
    }
}

fn parse_optional_version(
    val: &str,
    line_no: usize,
    key: &str,
) -> Result<Option<String>, ManifestError> {
    let s = parse_quoted_string(val, line_no, key)?;
    let trimmed = s.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    if !trimmed.is_ascii() || trimmed.len() > MAX_VERSION_BYTES {
        return Err(ManifestError(format!(
            "line {line_no}: `{key}` must be printable ASCII <= {MAX_VERSION_BYTES} bytes"
        )));
    }
    Ok(Some(trimmed.to_string()))
}

fn parse_sha256_value(
    val: &str,
    line_no: usize,
    key: &str,
    prefix: &str,
) -> Result<Digest, ManifestError> {
    let s = parse_quoted_string(val, line_no, key)?;
    Digest::from_hex(&s).map_err(|e| ManifestError(format!("line {line_no}: {prefix}{key}: {e}")))
}

fn parse_artifact_path(val: &str, line_no: usize, key: &str) -> Result<PathBuf, ManifestError> {
    let s = parse_quoted_string(val, line_no, key)?;
    validate_relative_artifact_path(&s, line_no, key)
}

fn validate_relative_artifact_path(
    raw: &str,
    line_no: usize,
    key: &str,
) -> Result<PathBuf, ManifestError> {
    if raw.is_empty() || raw.len() > 256 {
        return Err(ManifestError(format!(
            "line {line_no}: invalid path length for `{key}`"
        )));
    }
    if raw.starts_with('/') || raw.contains('\\') || raw.contains('\0') {
        return Err(ManifestError(format!(
            "line {line_no}: `{key}` must be a clean relative POSIX path"
        )));
    }
    let path = Path::new(raw);
    let mut comp_count = 0usize;
    for comp in path.components() {
        match comp {
            Component::Normal(seg) => {
                let s = seg.to_str().ok_or_else(|| {
                    ManifestError(format!("line {line_no}: non-UTF-8 segment in `{key}`"))
                })?;
                if s.is_empty() || s == "." || s == ".." {
                    return Err(ManifestError(format!(
                        "line {line_no}: traversal segment forbidden in `{key}`"
                    )));
                }
                comp_count += 1;
            }
            _ => {
                return Err(ManifestError(format!(
                    "line {line_no}: path traversal or root component forbidden in `{key}`"
                )));
            }
        }
    }
    if comp_count == 0 {
        return Err(ManifestError(format!("line {line_no}: empty path `{key}`")));
    }
    Ok(path.to_path_buf())
}

#[derive(Default)]
struct ManifestBuilder {
    schema: Option<u32>,
    id: Option<String>,
    name: Option<String>,
    version: Option<String>,
    mzd_boot_version: Option<String>,
    board: Option<String>,
    kexec_module: Option<PathBuf>,
    kernel: Option<PathBuf>,
    dtb: Option<PathBuf>,
    initramfs: Option<PathBuf>,
    stage1_bin: Option<PathBuf>,
    stage2_overlay: Option<PathBuf>,
    slot_initramfs: Option<PathBuf>,
    cmdline: Option<String>,
    kexec_module_sha256: Option<Digest>,
    kernel_sha256: Option<Digest>,
    dtb_sha256: Option<Digest>,
    initramfs_sha256: Option<Digest>,
    stage1_bin_sha256: Option<Digest>,
    stage2_overlay_sha256: Option<Digest>,
    slot_initramfs_sha256: Option<Digest>,
    rootfs_tar_sha256: Option<Digest>,
    safety: ManifestSafety,
}

impl ManifestBuilder {
    fn set_rootfs_tar_sha256(
        &mut self,
        val: &str,
        line_no: usize,
        key: &str,
    ) -> Result<(), ManifestError> {
        if self.rootfs_tar_sha256.is_some() {
            return Err(ManifestError(format!(
                "line {line_no}: duplicate rootfs_tar SHA-256 definition (`{key}`)"
            )));
        }
        self.rootfs_tar_sha256 = Some(parse_sha256_value(val, line_no, key, "")?);
        Ok(())
    }

    fn apply_root_key(
        &mut self,
        key: &str,
        val: &str,
        line_no: usize,
    ) -> Result<(), ManifestError> {
        match key {
            "schema" => {
                let n = val.parse::<u32>().map_err(|_| {
                    ManifestError(format!("line {line_no}: invalid integer for schema"))
                })?;
                if n != SUPPORTED_SCHEMA {
                    return Err(ManifestError(format!(
                        "line {line_no}: unsupported schema {n} (expected {SUPPORTED_SCHEMA})"
                    )));
                }
                self.schema = Some(n);
            }
            "id" => {
                let s = parse_quoted_string(val, line_no, key)?;
                let trimmed = s.trim();
                if !trimmed.is_empty() {
                    if !is_valid_manifest_id(trimmed) {
                        return Err(ManifestError(format!(
                            "line {line_no}: `id` `{trimmed}` must match [a-z0-9][a-z0-9_-]{{0,{}}}",
                            MAX_ID_BYTES - 1
                        )));
                    }
                    self.id = Some(trimmed.to_string());
                }
            }
            "name" => self.name = Some(parse_quoted_string(val, line_no, key)?),
            "version" => self.version = parse_optional_version(val, line_no, key)?,
            "mzd_boot_version" => {
                self.mzd_boot_version = parse_optional_version(val, line_no, key)?;
            }
            "board" => self.board = Some(parse_quoted_string(val, line_no, key)?),
            "kexec_mode" => {
                // Validated for compatibility with Stock carrier manifests (`staged` or `direct`).
                let mode = parse_quoted_string(val, line_no, key)?;
                if mode != "staged" && mode != "direct" {
                    return Err(ManifestError(format!(
                        "line {line_no}: unsupported kexec_mode '{mode}'"
                    )));
                }
            }
            "kexec_module" => self.kexec_module = Some(parse_artifact_path(val, line_no, key)?),
            "kernel" => self.kernel = Some(parse_artifact_path(val, line_no, key)?),
            "dtb" => self.dtb = Some(parse_artifact_path(val, line_no, key)?),
            "initramfs" => self.initramfs = Some(parse_artifact_path(val, line_no, key)?),
            "stage1_bin" => self.stage1_bin = Some(parse_artifact_path(val, line_no, key)?),
            "stage2_overlay" => self.stage2_overlay = Some(parse_artifact_path(val, line_no, key)?),
            "slot_initramfs" => self.slot_initramfs = Some(parse_artifact_path(val, line_no, key)?),
            "cmdline" => {
                let s = parse_quoted_string(val, line_no, key)?;
                if s.len() > 512 {
                    return Err(ManifestError(format!(
                        "line {line_no}: cmdline exceeds 512 bytes"
                    )));
                }
                self.cmdline = Some(s);
            }
            "rootfs_tar_sha256" => self.set_rootfs_tar_sha256(val, line_no, key)?,
            other => {
                return Err(ManifestError(format!(
                    "line {line_no}: unknown key `{other}`"
                )));
            }
        }
        Ok(())
    }

    fn apply_sha256_key(
        &mut self,
        key: &str,
        val: &str,
        line_no: usize,
    ) -> Result<(), ManifestError> {
        match key {
            "kexec_module" => {
                self.kexec_module_sha256 = Some(parse_sha256_value(val, line_no, key, "sha256.")?);
            }
            "kernel" => {
                self.kernel_sha256 = Some(parse_sha256_value(val, line_no, key, "sha256.")?);
            }
            "dtb" => {
                self.dtb_sha256 = Some(parse_sha256_value(val, line_no, key, "sha256.")?);
            }
            "initramfs" => {
                self.initramfs_sha256 = Some(parse_sha256_value(val, line_no, key, "sha256.")?);
            }
            "stage1_bin" => {
                self.stage1_bin_sha256 = Some(parse_sha256_value(val, line_no, key, "sha256.")?);
            }
            "stage2_overlay" => {
                self.stage2_overlay_sha256 =
                    Some(parse_sha256_value(val, line_no, key, "sha256.")?);
            }
            "slot_initramfs" => {
                self.slot_initramfs_sha256 =
                    Some(parse_sha256_value(val, line_no, key, "sha256.")?);
            }
            "rootfs_tar" | "rootfs_tar_sha256" => self.set_rootfs_tar_sha256(val, line_no, key)?,
            other => {
                return Err(ManifestError(format!(
                    "line {line_no}: unknown key `{other}`"
                )));
            }
        }
        Ok(())
    }

    fn apply_safety_key(
        &mut self,
        key: &str,
        val: &str,
        line_no: usize,
    ) -> Result<(), ManifestError> {
        match key {
            "max_unsettled_boots" => {
                let n = val.parse::<u32>().map_err(|_| {
                    ManifestError(format!(
                        "line {line_no}: invalid integer for max_unsettled_boots"
                    ))
                })?;
                if n == 0 || n > 10 {
                    return Err(ManifestError(format!(
                        "line {line_no}: max_unsettled_boots {n} outside [1, 10]"
                    )));
                }
                self.safety.max_unsettled_boots = n;
            }
            "defer_on_reverse" => {
                self.safety.defer_on_reverse = parse_bool(val, line_no, key)?;
            }
            "escape_hatch" => {
                let s = parse_quoted_string(val, line_no, key)?;
                if s != "hold-back" && s != "none" {
                    return Err(ManifestError(format!(
                        "line {line_no}: unsupported escape_hatch '{s}'"
                    )));
                }
                self.safety.escape_hatch = s;
            }
            other => {
                return Err(ManifestError(format!(
                    "line {line_no}: unknown key `{other}`"
                )));
            }
        }
        Ok(())
    }

    fn finish(self) -> Result<LiveUsbManifest, ManifestError> {
        let schema = self
            .schema
            .ok_or_else(|| ManifestError("missing required `schema = 1`".to_string()))?;
        let name = self
            .name
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| DEFAULT_UNNAMED_OS.to_string());
        let board = self
            .board
            .ok_or_else(|| ManifestError("missing required `board`".to_string()))?;
        let kernel = self
            .kernel
            .ok_or_else(|| ManifestError("missing required `kernel`".to_string()))?;
        let dtb = self
            .dtb
            .ok_or_else(|| ManifestError("missing required `dtb`".to_string()))?;
        let kernel_sha256 = self
            .kernel_sha256
            .ok_or_else(|| ManifestError("missing required `[sha256].kernel`".to_string()))?;
        let dtb_sha256 = self
            .dtb_sha256
            .ok_or_else(|| ManifestError("missing required `[sha256].dtb`".to_string()))?;

        for (lhs, rhs, msg) in [
            (
                self.kexec_module.is_some(),
                self.kexec_module_sha256.is_some(),
                "`kexec_module` and `[sha256].kexec_module` must either both be set or both omitted",
            ),
            (
                self.initramfs.is_some(),
                self.initramfs_sha256.is_some(),
                "`initramfs` and `[sha256].initramfs` must either both be set or both omitted",
            ),
            (
                self.stage1_bin.is_some(),
                self.stage1_bin_sha256.is_some(),
                "`stage1_bin` and `[sha256].stage1_bin` must either both be set or both omitted",
            ),
            (
                self.stage2_overlay.is_some(),
                self.stage2_overlay_sha256.is_some(),
                "`stage2_overlay` and `[sha256].stage2_overlay` must either both be set or both omitted",
            ),
            (
                self.stage1_bin.is_some(),
                self.stage2_overlay.is_some(),
                "`stage1_bin` and `stage2_overlay` must either both be set or both omitted",
            ),
            (
                self.slot_initramfs.is_some(),
                self.slot_initramfs_sha256.is_some(),
                "`slot_initramfs` and `[sha256].slot_initramfs` must either both be set or both omitted",
            ),
        ] {
            if lhs != rhs {
                return Err(ManifestError(msg.to_string()));
            }
        }

        Ok(LiveUsbManifest {
            schema,
            id: self.id,
            name,
            version: self.version,
            mzd_boot_version: self.mzd_boot_version,
            board,
            kexec_module: self.kexec_module,
            kernel,
            dtb,
            initramfs: self.initramfs,
            stage1_bin: self.stage1_bin,
            stage2_overlay: self.stage2_overlay,
            slot_initramfs: self.slot_initramfs,
            cmdline: self.cmdline,
            kexec_module_sha256: self.kexec_module_sha256,
            kernel_sha256,
            dtb_sha256,
            initramfs_sha256: self.initramfs_sha256,
            stage1_bin_sha256: self.stage1_bin_sha256,
            stage2_overlay_sha256: self.stage2_overlay_sha256,
            slot_initramfs_sha256: self.slot_initramfs_sha256,
            rootfs_tar_sha256: self.rootfs_tar_sha256,
            safety: self.safety,
        })
    }
}

/// Parse and strictly validate a `cmu-boot.toml` document.
pub fn parse_manifest(text: &str) -> Result<LiveUsbManifest, ManifestError> {
    if text.len() as u64 > MAX_MANIFEST_BYTES {
        return Err(ManifestError(format!(
            "manifest exceeds maximum {MAX_MANIFEST_BYTES} bytes"
        )));
    }

    let mut section = Section::Root;
    let mut seen_keys: HashSet<(u8, String)> = HashSet::new();
    let mut builder = ManifestBuilder::default();

    for (idx, raw_line) in text.lines().enumerate() {
        let line_no = idx + 1;
        let line = strip_comment(raw_line).trim();
        if line.is_empty() {
            continue;
        }
        if line.starts_with('[') && line.ends_with(']') {
            let sec_name = line[1..line.len() - 1].trim();
            section = match sec_name {
                "sha256" => Section::Sha256,
                "safety" => Section::Safety,
                other => {
                    return Err(ManifestError(format!(
                        "line {line_no}: unknown section [{other}]"
                    )));
                }
            };
            continue;
        }

        let (key_raw, val_raw) = line.split_once('=').ok_or_else(|| {
            ManifestError(format!("line {line_no}: expected `key = value` assignment"))
        })?;
        let key = key_raw.trim();
        let val = val_raw.trim();
        if !seen_keys.insert((section.id(), key.to_string())) {
            return Err(ManifestError(format!(
                "line {line_no}: duplicate key `{key}`"
            )));
        }

        match section {
            Section::Root => builder.apply_root_key(key, val, line_no)?,
            Section::Sha256 => builder.apply_sha256_key(key, val, line_no)?,
            Section::Safety => builder.apply_safety_key(key, val, line_no)?,
        }
    }

    builder.finish()
}
