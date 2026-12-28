// SPDX-License-Identifier: GPL-3.0-or-later
//! Strict schema v1 TOML lexer, field builder, and serializer helpers for `BootManifest`.

use super::toml_lex::{parse_bool, parse_digest_field, parse_string, parse_u32, strip_comment};
use super::{
    BootManifest, EscapeHatch, KexecMode, MANIFEST_SCHEMA_V1, MAX_UNSETTLED_BOOTS_LIMIT,
    ManifestError, SafeRelPath, SafetyPolicy, Sha256Manifest,
};
use crate::sha256::Digest;
use std::collections::BTreeSet;

#[derive(Copy, Clone, PartialEq, Eq)]
enum Section {
    Root,
    Sha256,
    Safety,
}

#[derive(Default)]
struct ManifestBuilder {
    schema: Option<u32>,
    id: Option<String>,
    name: Option<String>,
    version: Option<String>,
    mzd_boot_version: Option<String>,
    board: Option<String>,
    kexec_mode: KexecMode,
    kexec_module: Option<SafeRelPath>,
    kernel: Option<SafeRelPath>,
    dtb: Option<SafeRelPath>,
    initramfs: Option<SafeRelPath>,
    stage1_bin: Option<SafeRelPath>,
    stage2_overlay: Option<SafeRelPath>,
    slot_initramfs: Option<SafeRelPath>,
    cmdline: Option<String>,
    sha_kexec: Option<Digest>,
    sha_kernel: Option<Digest>,
    sha_dtb: Option<Digest>,
    sha_initramfs: Option<Digest>,
    sha_stage1_bin: Option<Digest>,
    sha_stage2_overlay: Option<Digest>,
    sha_slot_initramfs: Option<Digest>,
    sha_rootfs_tar: Option<Digest>,
    safety: SafetyPolicy,
}

impl ManifestBuilder {
    fn apply_root_field(
        &mut self,
        key: &str,
        val_str: &str,
        line_no: usize,
    ) -> Result<(), ManifestError> {
        match key {
            "schema" => {
                let v = parse_u32(val_str, line_no, "schema")?;
                if v != MANIFEST_SCHEMA_V1 {
                    return Err(ManifestError::UnsupportedSchema {
                        got: v,
                        expected: MANIFEST_SCHEMA_V1,
                    });
                }
                self.schema = Some(v);
            }
            "id" => {
                let s = parse_string(val_str, line_no, "id")?;
                let trimmed = s.trim();
                if !trimmed.is_empty() {
                    if !mzd_boot_kexec::manifest::is_valid_manifest_id(trimmed) {
                        return Err(ManifestError::InvalidValue {
                            field: "id".to_string(),
                            reason: "id must match [a-z0-9][a-z0-9_-]{0,47}".to_string(),
                        });
                    }
                    self.id = Some(trimmed.to_string());
                }
            }
            "name" => {
                let s = parse_string(val_str, line_no, "name")?;
                let trimmed = s.trim();
                if !trimmed.is_empty() {
                    validate_non_empty_single_line(trimmed, "name")?;
                    self.name = Some(trimmed.to_string());
                }
            }
            "version" => {
                self.version = parse_optional_ascii_version(val_str, line_no, "version")?;
            }
            "mzd_boot_version" => {
                self.mzd_boot_version =
                    parse_optional_ascii_version(val_str, line_no, "mzd_boot_version")?;
            }
            "board" => {
                let s = parse_string(val_str, line_no, "board")?;
                validate_non_empty_single_line(&s, "board")?;
                self.board = Some(s);
            }
            "kexec_mode" => {
                let s = parse_string(val_str, line_no, "kexec_mode")?;
                self.kexec_mode = KexecMode::parse(&s)?;
            }
            "kexec_module" => self.kexec_module = Some(parse_rel_path(val_str, line_no, key)?),
            "kernel" => self.kernel = Some(parse_rel_path(val_str, line_no, key)?),
            "dtb" => self.dtb = Some(parse_rel_path(val_str, line_no, key)?),
            "initramfs" => self.initramfs = Some(parse_rel_path(val_str, line_no, key)?),
            "stage1_bin" => self.stage1_bin = Some(parse_rel_path(val_str, line_no, key)?),
            "stage2_overlay" => self.stage2_overlay = Some(parse_rel_path(val_str, line_no, key)?),
            "slot_initramfs" => self.slot_initramfs = Some(parse_rel_path(val_str, line_no, key)?),
            "cmdline" => {
                let s = parse_string(val_str, line_no, "cmdline")?;
                if s.bytes().any(|b| b < 0x20 || b == 0x7f) {
                    return Err(ManifestError::InvalidValue {
                        field: "cmdline".to_string(),
                        reason: "cmdline must not contain NUL or ASCII control characters"
                            .to_string(),
                    });
                }
                self.cmdline = Some(s);
            }
            _ => {
                return Err(ManifestError::UnknownKey {
                    line: line_no,
                    key: key.to_string(),
                });
            }
        }
        Ok(())
    }

    fn apply_sha256_field(
        &mut self,
        key: &str,
        full_key: &str,
        val_str: &str,
        line_no: usize,
    ) -> Result<(), ManifestError> {
        match key {
            "kexec_module" => {
                self.sha_kexec = Some(parse_digest_field(val_str, line_no, "sha256.kexec_module")?);
            }
            "kernel" => {
                self.sha_kernel = Some(parse_digest_field(val_str, line_no, "sha256.kernel")?);
            }
            "dtb" => self.sha_dtb = Some(parse_digest_field(val_str, line_no, "sha256.dtb")?),
            "initramfs" => {
                self.sha_initramfs =
                    Some(parse_digest_field(val_str, line_no, "sha256.initramfs")?);
            }
            "stage1_bin" => {
                self.sha_stage1_bin =
                    Some(parse_digest_field(val_str, line_no, "sha256.stage1_bin")?);
            }
            "stage2_overlay" => {
                self.sha_stage2_overlay = Some(parse_digest_field(
                    val_str,
                    line_no,
                    "sha256.stage2_overlay",
                )?);
            }
            "slot_initramfs" => {
                self.sha_slot_initramfs = Some(parse_digest_field(
                    val_str,
                    line_no,
                    "sha256.slot_initramfs",
                )?);
            }
            "rootfs_tar" | "rootfs_tar_sha256" => {
                if self.sha_rootfs_tar.is_some() {
                    return Err(ManifestError::DuplicateKey {
                        line: line_no,
                        key: full_key.to_string(),
                    });
                }
                self.sha_rootfs_tar = Some(parse_digest_field(val_str, line_no, full_key)?);
            }
            _ => {
                return Err(ManifestError::UnknownKey {
                    line: line_no,
                    key: full_key.to_string(),
                });
            }
        }
        Ok(())
    }

    fn apply_safety_field(
        &mut self,
        key: &str,
        full_key: &str,
        val_str: &str,
        line_no: usize,
    ) -> Result<(), ManifestError> {
        match key {
            "max_unsettled_boots" => {
                let v = parse_u32(val_str, line_no, "safety.max_unsettled_boots")?;
                if v == 0 || v > MAX_UNSETTLED_BOOTS_LIMIT {
                    return Err(ManifestError::InvalidValue {
                        field: "safety.max_unsettled_boots".to_string(),
                        reason: format!(
                            "must be between 1 and {MAX_UNSETTLED_BOOTS_LIMIT} (got {v})"
                        ),
                    });
                }
                self.safety.max_unsettled_boots = v;
            }
            "defer_on_reverse" => {
                self.safety.defer_on_reverse =
                    parse_bool(val_str, line_no, "safety.defer_on_reverse")?;
            }
            "escape_hatch" => {
                let s = parse_string(val_str, line_no, "safety.escape_hatch")?;
                self.safety.escape_hatch = EscapeHatch::parse(&s)?;
            }
            _ => {
                return Err(ManifestError::UnknownKey {
                    line: line_no,
                    key: full_key.to_string(),
                });
            }
        }
        Ok(())
    }

    fn finish(self) -> Result<BootManifest, ManifestError> {
        let schema = self.schema.ok_or(ManifestError::MissingField("schema"))?;
        let name = self.name.unwrap_or_else(|| "<unnamed>".to_string());
        let board = self.board.ok_or(ManifestError::MissingField("board"))?;
        let kexec_module = self
            .kexec_module
            .ok_or(ManifestError::MissingField("kexec_module"))?;
        let kernel = self.kernel.ok_or(ManifestError::MissingField("kernel"))?;
        let dtb = self.dtb.ok_or(ManifestError::MissingField("dtb"))?;

        // Strict fail-closed `path` <-> `sha256.<path>` pairing for optional slots.
        let (initramfs, sha_initramfs) = pair_optional_slot(
            self.initramfs,
            self.sha_initramfs,
            "initramfs",
            "sha256.initramfs",
        )?;
        let (stage1_bin, sha_stage1_bin) = pair_optional_slot(
            self.stage1_bin,
            self.sha_stage1_bin,
            "stage1_bin",
            "sha256.stage1_bin",
        )?;
        let (stage2_overlay, sha_stage2_overlay) = pair_optional_slot(
            self.stage2_overlay,
            self.sha_stage2_overlay,
            "stage2_overlay",
            "sha256.stage2_overlay",
        )?;
        if stage1_bin.is_some() != stage2_overlay.is_some() {
            return Err(ManifestError::InvalidValue {
                field: if stage1_bin.is_none() {
                    "stage1_bin".to_string()
                } else {
                    "stage2_overlay".to_string()
                },
                reason: "stage1_bin and stage2_overlay must either both be set or both omitted"
                    .to_string(),
            });
        }
        let (slot_initramfs, sha_slot_initramfs) = pair_optional_slot(
            self.slot_initramfs,
            self.sha_slot_initramfs,
            "slot_initramfs",
            "sha256.slot_initramfs",
        )?;

        let sha256 = Sha256Manifest {
            kexec_module: self
                .sha_kexec
                .ok_or(ManifestError::MissingField("sha256.kexec_module"))?,
            kernel: self
                .sha_kernel
                .ok_or(ManifestError::MissingField("sha256.kernel"))?,
            dtb: self
                .sha_dtb
                .ok_or(ManifestError::MissingField("sha256.dtb"))?,
            initramfs: sha_initramfs,
            stage1_bin: sha_stage1_bin,
            stage2_overlay: sha_stage2_overlay,
            slot_initramfs: sha_slot_initramfs,
            rootfs_tar: self.sha_rootfs_tar,
        };

        Ok(BootManifest {
            schema,
            id: self.id,
            name,
            version: self.version,
            mzd_boot_version: self.mzd_boot_version,
            board,
            kexec_mode: self.kexec_mode,
            kexec_module,
            kernel,
            dtb,
            initramfs,
            stage1_bin,
            stage2_overlay,
            slot_initramfs,
            cmdline: self.cmdline,
            sha256,
            safety: self.safety,
        })
    }
}

fn pair_optional_slot(
    path: Option<SafeRelPath>,
    digest: Option<Digest>,
    path_field: &'static str,
    sha_field: &'static str,
) -> Result<(Option<SafeRelPath>, Option<Digest>), ManifestError> {
    match (path, digest) {
        (Some(_), None) => Err(ManifestError::MissingField(sha_field)),
        (None, Some(_)) => Err(ManifestError::MissingField(path_field)),
        pair => Ok(pair),
    }
}

fn parse_rel_path(
    val_str: &str,
    line_no: usize,
    field: &str,
) -> Result<SafeRelPath, ManifestError> {
    let s = parse_string(val_str, line_no, field)?;
    SafeRelPath::parse(&s)
}

fn parse_optional_ascii_version(
    val_str: &str,
    line_no: usize,
    field: &str,
) -> Result<Option<String>, ManifestError> {
    let s = parse_string(val_str, line_no, field)?;
    let trimmed = s.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    if !trimmed.is_ascii() || trimmed.len() > 24 || trimmed.bytes().any(|b| b < 0x20 || b == 0x7f) {
        return Err(ManifestError::InvalidValue {
            field: field.to_string(),
            reason: format!("{field} must be printable ASCII <= 24 bytes"),
        });
    }
    Ok(Some(trimmed.to_string()))
}

pub(super) fn parse_manifest(input: &str) -> Result<BootManifest, ManifestError> {
    let input = input.strip_prefix('\u{feff}').unwrap_or(input);
    let mut section = Section::Root;
    let mut seen_tables = BTreeSet::new();
    let mut seen_keys = BTreeSet::new();
    let mut builder = ManifestBuilder::default();

    for (idx, raw_line) in input.lines().enumerate() {
        let line_no = idx + 1;
        let line = strip_comment(raw_line, line_no)?.trim();
        if line.is_empty() {
            continue;
        }

        if line.starts_with('[') {
            section = parse_table_header(line, line_no, &mut seen_tables)?;
            continue;
        }

        let Some((raw_key, raw_val)) = line.split_once('=') else {
            return Err(ManifestError::Syntax {
                line: line_no,
                reason: "expected `key = value` assignment".to_string(),
            });
        };
        let key = raw_key.trim();
        validate_bare_key(key, line_no)?;
        let val_str = raw_val.trim();
        if val_str.is_empty() {
            return Err(ManifestError::Syntax {
                line: line_no,
                reason: format!("missing value for key `{key}`"),
            });
        }

        let full_key = match section {
            Section::Root => key.to_string(),
            Section::Sha256 => format!("sha256.{key}"),
            Section::Safety => format!("safety.{key}"),
        };
        if !seen_keys.insert(full_key.clone()) {
            return Err(ManifestError::DuplicateKey {
                line: line_no,
                key: full_key,
            });
        }

        match section {
            Section::Root => builder.apply_root_field(key, val_str, line_no)?,
            Section::Sha256 => builder.apply_sha256_field(key, &full_key, val_str, line_no)?,
            Section::Safety => builder.apply_safety_field(key, &full_key, val_str, line_no)?,
        }
    }

    builder.finish()
}

fn parse_table_header(
    line: &str,
    line_no: usize,
    seen_tables: &mut BTreeSet<String>,
) -> Result<Section, ManifestError> {
    if !line.ends_with(']') {
        return Err(ManifestError::Syntax {
            line: line_no,
            reason: "unterminated table header".to_string(),
        });
    }
    let table_name = line[1..line.len() - 1].trim();
    let next_section = match table_name {
        "sha256" => Section::Sha256,
        "safety" => Section::Safety,
        other => {
            return Err(ManifestError::UnknownTable {
                line: line_no,
                table: other.to_string(),
            });
        }
    };
    if !seen_tables.insert(table_name.to_string()) {
        return Err(ManifestError::DuplicateTable {
            line: line_no,
            table: table_name.to_string(),
        });
    }
    Ok(next_section)
}

fn validate_bare_key(key: &str, line: usize) -> Result<(), ManifestError> {
    if key.is_empty()
        || !key
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
    {
        return Err(ManifestError::Syntax {
            line,
            reason: format!("invalid bare key {key:?}"),
        });
    }
    Ok(())
}

fn validate_non_empty_single_line(s: &str, field: &str) -> Result<(), ManifestError> {
    if s.trim().is_empty() {
        return Err(ManifestError::InvalidValue {
            field: field.to_string(),
            reason: "must not be empty".to_string(),
        });
    }
    if s.bytes().any(|b| b < 0x20 || b == 0x7f) {
        return Err(ManifestError::InvalidValue {
            field: field.to_string(),
            reason: "must not contain control characters".to_string(),
        });
    }
    Ok(())
}
