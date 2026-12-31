// SPDX-License-Identifier: GPL-3.0-or-later
//! Validation, TOML serialization/parsing, and atomic disk persistence for `MZD_RECOVERY/journal.toml`.

#![forbid(unsafe_code)]

use super::{
    RecoveryError, RecoveryJournal, RecoveryOperation, RecoveryStage, MAX_RECOVERY_JOURNAL_BYTES,
    RECOVERY_JOURNAL_SCHEMA,
};
use crate::os_meta::{line_from_span, validate_sha256_hex};
use serde::{Deserialize, Serialize};
use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::path::Path;

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawRecoveryJournal {
    schema: Option<u32>,
    operation: Option<String>,
    stage: Option<String>,
    os_name: Option<String>,
    p1_tar_sha256: Option<String>,
    p1_tree_sha256: Option<String>,
    #[serde(default)]
    p1_file_count: u64,
    #[serde(default)]
    p1_total_bytes: u64,
    mbr_factory_sha256: Option<String>,
    ffx00_sector0_sha256: Option<String>,
    #[serde(default)]
    target_p1_sectors: u64,
    #[serde(default)]
    target_p3_start: u64,
    #[serde(default)]
    target_p3_sectors: u64,
}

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
        if self.os_name.len() > 64
            || !self.os_name.is_ascii()
            || self.os_name.bytes().any(|b| b < 0x20 || b == 0x7f)
        {
            return Err(RecoveryError(
                "recovery journal os_name must be printable ASCII <= 64 bytes".to_string(),
            ));
        }
        for (field, val) in [
            ("p1_file_count", self.p1_file_count),
            ("p1_total_bytes", self.p1_total_bytes),
            ("target_p1_sectors", self.target_p1_sectors),
            ("target_p3_start", self.target_p3_start),
            ("target_p3_sectors", self.target_p3_sectors),
        ] {
            if val > i64::MAX as u64 {
                return Err(RecoveryError(format!(
                    "recovery journal `{field}` exceeds TOML signed 64-bit integer range"
                )));
            }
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
        let raw = RawRecoveryJournal {
            schema: Some(self.schema),
            operation: Some(self.operation.as_str().to_string()),
            stage: Some(self.stage.as_str().to_string()),
            os_name: Some(self.os_name.clone()),
            p1_tar_sha256: self.p1_tar_sha256.clone(),
            p1_tree_sha256: self.p1_tree_sha256.clone(),
            p1_file_count: self.p1_file_count,
            p1_total_bytes: self.p1_total_bytes,
            mbr_factory_sha256: self.mbr_factory_sha256.clone(),
            ffx00_sector0_sha256: self.ffx00_sector0_sha256.clone(),
            target_p1_sectors: self.target_p1_sectors,
            target_p3_start: self.target_p3_start,
            target_p3_sectors: self.target_p3_sectors,
        };
        let body = toml::to_string(&raw).expect("RecoveryJournal fields fit in TOML");
        format!("# mzd-boot MZD_RECOVERY journal (do not delete until operation completes)\n{body}")
    }

    pub fn parse_toml(text: &str) -> Result<Self, RecoveryError> {
        if text.len() as u64 > MAX_RECOVERY_JOURNAL_BYTES {
            return Err(RecoveryError(format!(
                "journal.toml exceeds maximum {MAX_RECOVERY_JOURNAL_BYTES} bytes"
            )));
        }
        let parsed: RawRecoveryJournal = toml::from_str(text).map_err(|e| {
            RecoveryError(format!(
                "line {}: {}",
                line_from_span(text, e.span()),
                e.message()
            ))
        })?;

        let schema = parsed
            .schema
            .ok_or_else(|| RecoveryError("missing `schema`".to_string()))?;
        let op_raw = parsed
            .operation
            .ok_or_else(|| RecoveryError("missing `operation`".to_string()))?;
        let operation = RecoveryOperation::parse(&op_raw)
            .ok_or_else(|| RecoveryError(format!("invalid operation `{op_raw}`")))?;
        let stage_raw = parsed
            .stage
            .ok_or_else(|| RecoveryError("missing `stage`".to_string()))?;
        let stage = RecoveryStage::parse(&stage_raw)
            .ok_or_else(|| RecoveryError(format!("invalid stage `{stage_raw}`")))?;

        let normalize_sha = |opt: Option<String>| {
            opt.filter(|s| !s.is_empty())
                .map(|s| s.to_ascii_lowercase())
        };
        let journal = Self {
            schema,
            operation,
            stage,
            os_name: parsed.os_name.unwrap_or_else(|| "<unnamed>".to_string()),
            p1_tar_sha256: normalize_sha(parsed.p1_tar_sha256),
            p1_tree_sha256: normalize_sha(parsed.p1_tree_sha256),
            p1_file_count: parsed.p1_file_count,
            p1_total_bytes: parsed.p1_total_bytes,
            mbr_factory_sha256: normalize_sha(parsed.mbr_factory_sha256),
            ffx00_sector0_sha256: normalize_sha(parsed.ffx00_sector0_sha256),
            target_p1_sectors: parsed.target_p1_sectors,
            target_p3_start: parsed.target_p3_start,
            target_p3_sectors: parsed.target_p3_sectors,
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
