// SPDX-License-Identifier: GPL-3.0-or-later
//! Validation, TOML serialization/parsing, and atomic disk persistence for `MZD_RECOVERY/journal.toml`.

#![forbid(unsafe_code)]

use super::{
    RecoveryError, RecoveryJournal, RecoveryOperation, RecoveryStage, MAX_RECOVERY_JOURNAL_BYTES,
    RECOVERY_JOURNAL_SCHEMA,
};
use crate::os_meta::{
    escape_toml, parse_quoted, parse_u32, parse_u64, strip_toml_comment, validate_sha256_hex,
};
use std::collections::HashSet;
use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::path::Path;

impl RecoveryJournal {
    pub fn new(operation: RecoveryOperation, os_name: impl Into<String>) -> Self {
        let stage = match operation {
            RecoveryOperation::Install => RecoveryStage::InstallBackupP1Started,
            RecoveryOperation::Uninstall => RecoveryStage::UninstallBackupP1Started,
        };
        Self {
            schema: RECOVERY_JOURNAL_SCHEMA,
            operation,
            stage,
            os_name: os_name.into(),
            p1_tar_sha256: None,
            p1_tree_sha256: None,
            p1_file_count: 0,
            p1_total_bytes: 0,
            mbr_factory_sha256: None,
            ffx00_sector0_sha256: None,
            target_p1_sectors: 0,
            target_p3_start: 0,
            target_p3_sectors: 0,
        }
    }

    pub fn validate(&self) -> Result<(), RecoveryError> {
        if self.schema != RECOVERY_JOURNAL_SCHEMA {
            return Err(RecoveryError(format!(
                "unsupported recovery journal schema {} (expected {RECOVERY_JOURNAL_SCHEMA})",
                self.schema
            )));
        }
        if self.os_name.len() > 64 || !self.os_name.is_ascii() {
            return Err(RecoveryError(
                "recovery journal os_name must be ASCII <= 64 bytes".to_string(),
            ));
        }
        if let Some(ref s) = self.p1_tar_sha256 {
            validate_sha256_hex("p1_tar_sha256", s)?;
        }
        if let Some(ref s) = self.p1_tree_sha256 {
            validate_sha256_hex("p1_tree_sha256", s)?;
        }
        if let Some(ref s) = self.mbr_factory_sha256 {
            validate_sha256_hex("mbr_factory_sha256", s)?;
        }
        if let Some(ref s) = self.ffx00_sector0_sha256 {
            validate_sha256_hex("ffx00_sector0_sha256", s)?;
        }
        // Fail closed if stage claims backup was verified but SHA-256 digests are missing!
        if !matches!(
            self.stage,
            RecoveryStage::InstallBackupP1Started | RecoveryStage::UninstallBackupP1Started
        ) && (self.p1_tar_sha256.is_none()
            || self.p1_tree_sha256.is_none()
            || self.mbr_factory_sha256.is_none()
            || self.ffx00_sector0_sha256.is_none())
        {
            return Err(RecoveryError(format!(
                "stage `{}` requires verified p1_tar, p1_tree, mbr_factory, and ffx00_sector0 SHA-256 digests",
                self.stage.as_str()
            )));
        }
        Ok(())
    }

    pub fn to_toml_string(&self) -> String {
        let mut out = String::with_capacity(512);
        out.push_str("# mzd-boot MZD_RECOVERY journal (do not delete until operation completes)\n");
        out.push_str(&format!("schema = {}\n", self.schema));
        out.push_str(&format!("operation = \"{}\"\n", self.operation.as_str()));
        out.push_str(&format!("stage = \"{}\"\n", self.stage.as_str()));
        out.push_str(&format!("os_name = \"{}\"\n", escape_toml(&self.os_name)));
        if let Some(ref s) = self.p1_tar_sha256 {
            out.push_str(&format!("p1_tar_sha256 = \"{}\"\n", escape_toml(s)));
        }
        if let Some(ref s) = self.p1_tree_sha256 {
            out.push_str(&format!("p1_tree_sha256 = \"{}\"\n", escape_toml(s)));
        }
        out.push_str(&format!("p1_file_count = {}\n", self.p1_file_count));
        out.push_str(&format!("p1_total_bytes = {}\n", self.p1_total_bytes));
        if let Some(ref s) = self.mbr_factory_sha256 {
            out.push_str(&format!("mbr_factory_sha256 = \"{}\"\n", escape_toml(s)));
        }
        if let Some(ref s) = self.ffx00_sector0_sha256 {
            out.push_str(&format!("ffx00_sector0_sha256 = \"{}\"\n", escape_toml(s)));
        }
        out.push_str(&format!("target_p1_sectors = {}\n", self.target_p1_sectors));
        out.push_str(&format!("target_p3_start = {}\n", self.target_p3_start));
        out.push_str(&format!("target_p3_sectors = {}\n", self.target_p3_sectors));
        out
    }

    pub fn parse_toml(text: &str) -> Result<Self, RecoveryError> {
        if text.len() as u64 > MAX_RECOVERY_JOURNAL_BYTES {
            return Err(RecoveryError(format!(
                "journal.toml exceeds maximum {MAX_RECOVERY_JOURNAL_BYTES} bytes"
            )));
        }
        let mut seen = HashSet::new();
        let mut schema = None;
        let mut operation = None;
        let mut stage = None;
        let mut os_name = String::from("<unnamed>");
        let mut p1_tar_sha256 = None;
        let mut p1_tree_sha256 = None;
        let mut p1_file_count = 0u64;
        let mut p1_total_bytes = 0u64;
        let mut mbr_factory_sha256 = None;
        let mut ffx00_sector0_sha256 = None;
        let mut target_p1_sectors = 0u64;
        let mut target_p3_start = 0u64;
        let mut target_p3_sectors = 0u64;

        for (idx, raw_line) in text.lines().enumerate() {
            let line_no = idx + 1;
            let line = strip_toml_comment(raw_line).trim();
            if line.is_empty() {
                continue;
            }
            let (k_raw, v_raw) = line
                .split_once('=')
                .ok_or_else(|| RecoveryError(format!("line {line_no}: expected `key = value`")))?;
            let key = k_raw.trim();
            let val = v_raw.trim();
            if !seen.insert(key.to_string()) {
                return Err(RecoveryError(format!(
                    "line {line_no}: duplicate key `{key}`"
                )));
            }
            match key {
                "schema" => schema = Some(parse_u32(val, line_no, key)?),
                "operation" => {
                    let s = parse_quoted(val, line_no, key)?;
                    operation = Some(RecoveryOperation::parse(&s).ok_or_else(|| {
                        RecoveryError(format!("line {line_no}: invalid operation `{s}`"))
                    })?);
                }
                "stage" => {
                    let s = parse_quoted(val, line_no, key)?;
                    stage = Some(RecoveryStage::parse(&s).ok_or_else(|| {
                        RecoveryError(format!("line {line_no}: invalid stage `{s}`"))
                    })?);
                }
                "os_name" => os_name = parse_quoted(val, line_no, key)?,
                "p1_tar_sha256" => {
                    let s = parse_quoted(val, line_no, key)?;
                    if !s.is_empty() {
                        p1_tar_sha256 = Some(s.to_ascii_lowercase());
                    }
                }
                "p1_tree_sha256" => {
                    let s = parse_quoted(val, line_no, key)?;
                    if !s.is_empty() {
                        p1_tree_sha256 = Some(s.to_ascii_lowercase());
                    }
                }
                "p1_file_count" => p1_file_count = parse_u64(val, line_no, key)?,
                "p1_total_bytes" => p1_total_bytes = parse_u64(val, line_no, key)?,
                "mbr_factory_sha256" => {
                    let s = parse_quoted(val, line_no, key)?;
                    if !s.is_empty() {
                        mbr_factory_sha256 = Some(s.to_ascii_lowercase());
                    }
                }
                "ffx00_sector0_sha256" => {
                    let s = parse_quoted(val, line_no, key)?;
                    if !s.is_empty() {
                        ffx00_sector0_sha256 = Some(s.to_ascii_lowercase());
                    }
                }
                "target_p1_sectors" => target_p1_sectors = parse_u64(val, line_no, key)?,
                "target_p3_start" => target_p3_start = parse_u64(val, line_no, key)?,
                "target_p3_sectors" => target_p3_sectors = parse_u64(val, line_no, key)?,
                other => {
                    return Err(RecoveryError(format!(
                        "line {line_no}: unknown recovery journal key `{other}`"
                    )));
                }
            }
        }

        let journal = Self {
            schema: schema.ok_or_else(|| RecoveryError("missing `schema`".to_string()))?,
            operation: operation.ok_or_else(|| RecoveryError("missing `operation`".to_string()))?,
            stage: stage.ok_or_else(|| RecoveryError("missing `stage`".to_string()))?,
            os_name,
            p1_tar_sha256,
            p1_tree_sha256,
            p1_file_count,
            p1_total_bytes,
            mbr_factory_sha256,
            ffx00_sector0_sha256,
            target_p1_sectors,
            target_p3_start,
            target_p3_sectors,
        };
        journal.validate()?;
        Ok(journal)
    }
}

/// Read and validate `MZD_RECOVERY/journal.toml` (rejects symlinks & oversized files).
pub fn load_recovery_journal(path: &Path) -> Result<RecoveryJournal, RecoveryError> {
    let meta = fs::symlink_metadata(path)
        .map_err(|e| RecoveryError(format!("lstat {}: {e}", path.display())))?;
    if meta.file_type().is_symlink() || !meta.file_type().is_file() {
        return Err(RecoveryError(format!(
            "recovery journal {} must be a regular non-symlink file",
            path.display()
        )));
    }
    if meta.len() > MAX_RECOVERY_JOURNAL_BYTES {
        return Err(RecoveryError(format!(
            "recovery journal {} exceeds {MAX_RECOVERY_JOURNAL_BYTES} bytes",
            path.display()
        )));
    }
    let text = fs::read_to_string(path)
        .map_err(|e| RecoveryError(format!("read {}: {e}", path.display())))?;
    RecoveryJournal::parse_toml(&text)
}

/// Atomically persist `MZD_RECOVERY/journal.toml` (`tmp -> write_all -> sync_all -> rename -> dir sync`).
pub fn save_recovery_journal_atomic(
    path: &Path,
    journal: &RecoveryJournal,
) -> Result<(), RecoveryError> {
    journal.validate()?;
    let parent = path
        .parent()
        .ok_or_else(|| RecoveryError(format!("journal path {} has no parent", path.display())))?;
    fs::create_dir_all(parent)
        .map_err(|e| RecoveryError(format!("create_dir_all {}: {e}", parent.display())))?;
    let tmp_path = parent.join(format!(".journal.toml.tmp.{}", std::process::id()));
    let _ = fs::remove_file(&tmp_path);
    let data = journal.to_toml_string();
    {
        let mut f = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp_path)
            .map_err(|e| RecoveryError(format!("create {}: {e}", tmp_path.display())))?;
        f.write_all(data.as_bytes())
            .map_err(|e| RecoveryError(format!("write {}: {e}", tmp_path.display())))?;
        f.sync_all()
            .map_err(|e| RecoveryError(format!("fsync {}: {e}", tmp_path.display())))?;
    }
    fs::rename(&tmp_path, path).map_err(|e| {
        let _ = fs::remove_file(&tmp_path);
        RecoveryError(format!(
            "rename {} -> {}: {e}",
            tmp_path.display(),
            path.display()
        ))
    })?;
    if let Ok(dir_f) = File::open(parent) {
        let _ = dir_f.sync_all();
    }
    Ok(())
}
