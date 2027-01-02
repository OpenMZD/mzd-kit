// SPDX-License-Identifier: GPL-3.0-or-later
//! Single `serde` + `toml` parser, domain validator, and serializer for `.mzd` bundle
//! `manifest.toml` (schema v2).

#![forbid(unsafe_code)]

use super::types::has_control_chars;
use super::{
    is_valid_manifest_id, BootManifest, EscapeHatch, KexecMode, ManifestError, SafeRelPath,
    SafetyPolicy, Sha256Manifest, DEFAULT_UNNAMED_OS, MANIFEST_SCHEMA_V2, MAX_ID_BYTES,
    MAX_INSTALL_TIPS, MAX_INSTALL_TIP_BYTES, MAX_LIVE_USB_UNSETTLED_BOOTS, MAX_MANIFEST_BYTES,
    MAX_VERSION_BYTES,
};
use crate::sha256::Digest;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

#[derive(Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawSafetySection {
    max_unsettled_boots: Option<u32>,
    defer_on_reverse: Option<bool>,
    escape_hatch: Option<EscapeHatch>,
}

#[derive(Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawBundleManifestV2 {
    schema: Option<u32>,
    id: Option<String>,
    name: Option<String>,
    version: Option<String>,
    mzd_boot_version: Option<String>,
    board: Option<String>,
    cmdline: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    install_tips: Vec<String>,
    #[serde(default)]
    files: BTreeMap<String, String>,
    #[serde(default)]
    safety: RawSafetySection,
}

#[derive(Default)]
struct BundleSlots {
    kexec_module: Option<(SafeRelPath, Digest)>,
    kernel: Option<(SafeRelPath, Digest)>,
    dtb: Option<(SafeRelPath, Digest)>,
    initramfs: Option<(SafeRelPath, Digest)>,
    stage1_bin: Option<(SafeRelPath, Digest)>,
    stage2_overlay: Option<(SafeRelPath, Digest)>,
    slot_initramfs: Option<(SafeRelPath, Digest)>,
}

/// Validate one printable-ASCII install tip (`1..=MAX_INSTALL_TIP_BYTES` bytes after space trim).
/// Rejects control chars and non-ASCII bytes (including `\t`, `\n`, `\r`, `\u{00a0}`) before trim.
pub fn validate_install_tip(raw: &str) -> Result<String, ManifestError> {
    if !raw.bytes().all(|b| (0x20..=0x7e).contains(&b)) {
        return Err(ManifestError::InvalidValue {
            field: "install_tips".to_string(),
            reason: format!("install tip must be printable ASCII (0x20..=0x7E): {raw:?}"),
        });
    }
    let tip = raw.trim();
    if tip.is_empty() || tip.len() > MAX_INSTALL_TIP_BYTES {
        return Err(ManifestError::InvalidValue {
            field: "install_tips".to_string(),
            reason: format!("install tip must be 1..={MAX_INSTALL_TIP_BYTES} bytes: {tip:?}"),
        });
    }
    Ok(tip.to_string())
}

fn parse_install_tips(raw: Vec<String>) -> Result<Vec<String>, ManifestError> {
    if raw.len() > MAX_INSTALL_TIPS {
        return Err(ManifestError::InvalidValue {
            field: "install_tips".to_string(),
            reason: format!(
                "exceeds maximum {MAX_INSTALL_TIPS} entries (got {})",
                raw.len()
            ),
        });
    }
    raw.into_iter().map(|t| validate_install_tip(&t)).collect()
}

/// Parse and strictly validate a `.mzd` OS bundle `manifest.toml` document (schema v2, `[files]`).
pub fn parse_bundle_manifest(input: &str) -> Result<BootManifest, ManifestError> {
    if input.len() as u64 > MAX_MANIFEST_BYTES {
        return Err(ManifestError::InvalidValue {
            field: "manifest".to_string(),
            reason: format!("manifest exceeds {MAX_MANIFEST_BYTES} bytes"),
        });
    }
    let clean = input.strip_prefix('\u{feff}').unwrap_or(input);
    let raw: RawBundleManifestV2 =
        toml::from_str(clean).map_err(|err| ManifestError::Toml(err.to_string()))?;
    let schema = raw.schema.ok_or(ManifestError::MissingField("schema"))?;
    if schema != MANIFEST_SCHEMA_V2 {
        return Err(ManifestError::UnsupportedSchema {
            got: schema,
            expected: MANIFEST_SCHEMA_V2,
        });
    }

    let id = parse_optional_id(raw.id)?;
    let name = parse_optional_name(raw.name)?;
    let version = parse_optional_ascii_version(raw.version, "version")?;
    let mzd_boot_version = parse_optional_ascii_version(raw.mzd_boot_version, "mzd_boot_version")?;
    let board = raw.board.ok_or(ManifestError::MissingField("board"))?;
    validate_non_empty_single_line(&board, "board")?;
    let cmdline = parse_cmdline(raw.cmdline)?;
    let install_tips = parse_install_tips(raw.install_tips)?;
    let safety = parse_safety_policy(raw.safety)?;

    let mut slots = BundleSlots::default();
    for (path, hex) in raw.files {
        let (slot, field) = match path.as_str() {
            "os/zImage" => (&mut slots.kernel, "files.\"os/zImage\""),
            "os/board.dtb" => (&mut slots.dtb, "files.\"os/board.dtb\""),
            "os/initramfs.cpio.zst"
            | "os/initramfs.cpio.gz"
            | "os/initramfs.cpio.lz4"
            | "os/initramfs.cpio" => (&mut slots.initramfs, "files.initramfs"),
            "boot/loader.bin" => (&mut slots.stage1_bin, "files.\"boot/loader.bin\""),
            "boot/recovery.cpio.gz" | "boot/recovery.cpio" => {
                (&mut slots.stage2_overlay, "files.recovery")
            }
            "boot/early-init.cpio.lz4"
            | "boot/early-init.cpio.zst"
            | "boot/early-init.cpio.gz"
            | "boot/early-init.cpio" => (&mut slots.slot_initramfs, "files.early-init"),
            "boot/kexec.ko" => (&mut slots.kexec_module, "files.\"boot/kexec.ko\""),
            _ => {
                return Err(ManifestError::InvalidPath {
                    path,
                    reason: "unsupported .mzd bundle file path".to_string(),
                });
            }
        };
        let rel = SafeRelPath::parse(&path)?;
        let digest = parse_digest(&hex, field)?;
        if slot.replace((rel, digest)).is_some() {
            return Err(ManifestError::InvalidPath {
                path,
                reason: "duplicate .mzd bundle payload slot".to_string(),
            });
        }
    }

    let (kernel, kernel_sha) = slots
        .kernel
        .ok_or(ManifestError::MissingField("os/zImage"))?;
    let (dtb, dtb_sha) = slots
        .dtb
        .ok_or(ManifestError::MissingField("os/board.dtb"))?;
    if slots.stage1_bin.is_some() != slots.stage2_overlay.is_some() {
        return Err(ManifestError::InvalidValue {
            field: if slots.stage1_bin.is_none() {
                "boot/loader.bin".to_string()
            } else {
                "boot/recovery.cpio.gz".to_string()
            },
            reason:
                "boot/loader.bin and boot/recovery.cpio.* must either both be set or both omitted"
                    .to_string(),
        });
    }

    let (kexec_module, sha_kexec_module) = split_slot(slots.kexec_module);
    let (initramfs, sha_initramfs) = split_slot(slots.initramfs);
    let (stage1_bin, sha_stage1_bin) = split_slot(slots.stage1_bin);
    let (stage2_overlay, sha_stage2_overlay) = split_slot(slots.stage2_overlay);
    let (slot_initramfs, sha_slot_initramfs) = split_slot(slots.slot_initramfs);

    Ok(BootManifest {
        schema: MANIFEST_SCHEMA_V2,
        id,
        name,
        version,
        mzd_boot_version,
        board,
        kexec_mode: KexecMode::Staged,
        kexec_module,
        kernel,
        dtb,
        initramfs,
        stage1_bin,
        stage2_overlay,
        slot_initramfs,
        cmdline,
        install_tips,
        sha256: Sha256Manifest {
            kexec_module: sha_kexec_module,
            kernel: kernel_sha,
            dtb: dtb_sha,
            initramfs: sha_initramfs,
            stage1_bin: sha_stage1_bin,
            stage2_overlay: sha_stage2_overlay,
            slot_initramfs: sha_slot_initramfs,
        },
        safety,
    })
}

fn split_slot(slot: Option<(SafeRelPath, Digest)>) -> (Option<SafeRelPath>, Option<Digest>) {
    match slot {
        Some((p, d)) => (Some(p), Some(d)),
        None => (None, None),
    }
}

pub(super) fn serialize_bundle_manifest(manifest: &BootManifest) -> String {
    let files: BTreeMap<String, String> = manifest
        .payloads()
        .into_iter()
        .map(|(_, rel, digest)| (rel.as_str().to_string(), digest.to_hex()))
        .collect();
    let raw = RawBundleManifestV2 {
        schema: Some(MANIFEST_SCHEMA_V2),
        id: manifest.id.clone(),
        name: Some(manifest.name.clone()),
        version: manifest.version.clone(),
        mzd_boot_version: manifest.mzd_boot_version.clone(),
        board: Some(manifest.board.clone()),
        cmdline: manifest.cmdline.clone(),
        install_tips: manifest.install_tips.clone(),
        files,
        safety: RawSafetySection {
            max_unsettled_boots: Some(manifest.safety.max_unsettled_boots),
            defer_on_reverse: Some(manifest.safety.defer_on_reverse),
            escape_hatch: Some(manifest.safety.escape_hatch),
        },
    };
    let body = toml::to_string(&raw).expect("BootManifest serializes to valid schema v2 TOML");
    format!("# OpenMZD OS Bundle Manifest (schema v2)\n{body}")
}

fn parse_optional_id(raw: Option<String>) -> Result<Option<String>, ManifestError> {
    let Some(s) = raw else {
        return Ok(None);
    };
    if has_control_chars(&s) {
        return Err(ManifestError::InvalidValue {
            field: "id".to_string(),
            reason: "id must not contain control characters".to_string(),
        });
    }
    let trimmed = s.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    if !is_valid_manifest_id(trimmed) {
        return Err(ManifestError::InvalidValue {
            field: "id".to_string(),
            reason: format!("id must match [a-z0-9][a-z0-9_-]{{0,{}}}", MAX_ID_BYTES - 1),
        });
    }
    Ok(Some(trimmed.to_string()))
}

fn parse_optional_name(raw: Option<String>) -> Result<String, ManifestError> {
    let Some(s) = raw else {
        return Ok(DEFAULT_UNNAMED_OS.to_string());
    };
    if has_control_chars(&s) {
        return Err(ManifestError::InvalidValue {
            field: "name".to_string(),
            reason: "must not contain control characters".to_string(),
        });
    }
    let trimmed = s.trim();
    if trimmed.is_empty() {
        Ok(DEFAULT_UNNAMED_OS.to_string())
    } else {
        Ok(trimmed.to_string())
    }
}

fn parse_optional_ascii_version(
    raw: Option<String>,
    field: &str,
) -> Result<Option<String>, ManifestError> {
    let Some(s) = raw else {
        return Ok(None);
    };
    if has_control_chars(&s) {
        return Err(ManifestError::InvalidValue {
            field: field.to_string(),
            reason: format!("{field} must be printable ASCII <= {MAX_VERSION_BYTES} bytes"),
        });
    }
    let trimmed = s.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    if !trimmed.is_ascii() || trimmed.len() > MAX_VERSION_BYTES {
        return Err(ManifestError::InvalidValue {
            field: field.to_string(),
            reason: format!("{field} must be printable ASCII <= {MAX_VERSION_BYTES} bytes"),
        });
    }
    Ok(Some(trimmed.to_string()))
}

fn validate_non_empty_single_line(s: &str, field: &str) -> Result<(), ManifestError> {
    if s.trim().is_empty() {
        return Err(ManifestError::InvalidValue {
            field: field.to_string(),
            reason: "must not be empty".to_string(),
        });
    }
    if has_control_chars(s) {
        return Err(ManifestError::InvalidValue {
            field: field.to_string(),
            reason: "must not contain control characters".to_string(),
        });
    }
    Ok(())
}

fn parse_cmdline(raw: Option<String>) -> Result<Option<String>, ManifestError> {
    let Some(s) = raw else {
        return Ok(None);
    };
    if has_control_chars(&s) {
        return Err(ManifestError::InvalidValue {
            field: "cmdline".to_string(),
            reason: "cmdline must not contain NUL or ASCII control characters".to_string(),
        });
    }
    if s.len() > 512 {
        return Err(ManifestError::InvalidValue {
            field: "cmdline".to_string(),
            reason: "cmdline exceeds 512 bytes".to_string(),
        });
    }
    Ok(Some(s))
}

fn parse_digest(raw: &str, field: &str) -> Result<Digest, ManifestError> {
    Digest::from_hex_strict(raw).map_err(|source| ManifestError::InvalidDigest {
        field: field.to_string(),
        source,
    })
}

fn parse_safety_policy(raw: RawSafetySection) -> Result<SafetyPolicy, ManifestError> {
    let mut safety = SafetyPolicy::default();
    if let Some(v) = raw.max_unsettled_boots {
        if v == 0 || v > MAX_LIVE_USB_UNSETTLED_BOOTS {
            return Err(ManifestError::InvalidValue {
                field: "safety.max_unsettled_boots".to_string(),
                reason: format!("must be between 1 and {MAX_LIVE_USB_UNSETTLED_BOOTS} (got {v})"),
            });
        }
        safety.max_unsettled_boots = v;
    }
    if let Some(defer) = raw.defer_on_reverse {
        safety.defer_on_reverse = defer;
    }
    if let Some(hatch) = raw.escape_hatch {
        safety.escape_hatch = hatch;
    }
    Ok(safety)
}
