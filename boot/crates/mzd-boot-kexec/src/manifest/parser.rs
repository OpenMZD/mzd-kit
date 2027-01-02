// SPDX-License-Identifier: GPL-3.0-or-later
//! Single `serde` + `toml` parser, domain validator, and serializer for `cmu-boot.toml` (schema v1).

#![forbid(unsafe_code)]

use super::types::has_control_chars;
use super::{
    is_valid_manifest_id, BootManifest, EscapeHatch, KexecMode, LiveUsbManifest, ManifestError,
    SafeRelPath, SafetyPolicy, Sha256Manifest, DEFAULT_UNNAMED_OS, MANIFEST_SCHEMA_V1,
    MANIFEST_SCHEMA_V2, MAX_ID_BYTES, MAX_INSTALL_TIPS, MAX_INSTALL_TIP_BYTES,
    MAX_LIVE_USB_UNSETTLED_BOOTS, MAX_MANIFEST_BYTES, MAX_UNSETTLED_BOOTS_LIMIT, MAX_VERSION_BYTES,
};
use crate::sha256::Digest;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

#[derive(Copy, Clone, PartialEq, Eq)]
enum ParseProfile {
    Carrier,
    LiveUsb,
}

#[derive(Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawSha256Section {
    kexec_module: Option<String>,
    kernel: Option<String>,
    dtb: Option<String>,
    initramfs: Option<String>,
    stage1_bin: Option<String>,
    stage2_overlay: Option<String>,
    slot_initramfs: Option<String>,
    rootfs_tar: Option<String>,
    rootfs_tar_sha256: Option<String>,
}

#[derive(Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawSafetySection {
    max_unsettled_boots: Option<u32>,
    defer_on_reverse: Option<bool>,
    escape_hatch: Option<EscapeHatch>,
}

#[derive(Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawCmuBootManifest {
    schema: Option<u32>,
    id: Option<String>,
    name: Option<String>,
    version: Option<String>,
    mzd_boot_version: Option<String>,
    board: Option<String>,
    kexec_mode: Option<KexecMode>,
    kexec_module: Option<String>,
    kernel: Option<String>,
    dtb: Option<String>,
    initramfs: Option<String>,
    stage1_bin: Option<String>,
    stage2_overlay: Option<String>,
    slot_initramfs: Option<String>,
    cmdline: Option<String>,
    rootfs_tar_sha256: Option<String>,
    #[serde(default)]
    sha256: RawSha256Section,
    #[serde(default)]
    safety: RawSafetySection,
}

struct ParsedOptionalSlots {
    kexec_module: Option<SafeRelPath>,
    initramfs: Option<SafeRelPath>,
    stage1_bin: Option<SafeRelPath>,
    stage2_overlay: Option<SafeRelPath>,
    slot_initramfs: Option<SafeRelPath>,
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

/// Parse and strictly validate a Live-USB `cmu-boot.toml` document (schema v1).
pub fn parse_manifest(text: &str) -> Result<LiveUsbManifest, ManifestError> {
    parse_live_usb_manifest(text).map(LiveUsbManifest::from)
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
    let install_tips = parse_install_tips(raw.install_tips)?;
    let mut v1 = RawCmuBootManifest {
        schema: Some(MANIFEST_SCHEMA_V1),
        id: raw.id,
        name: raw.name,
        version: raw.version,
        mzd_boot_version: raw.mzd_boot_version,
        board: raw.board,
        cmdline: raw.cmdline,
        safety: raw.safety,
        ..RawCmuBootManifest::default()
    };
    for (path, hex) in raw.files {
        let (path_slot, sha_slot) = match path.as_str() {
            "os/zImage" => (&mut v1.kernel, &mut v1.sha256.kernel),
            "os/board.dtb" => (&mut v1.dtb, &mut v1.sha256.dtb),
            "os/initramfs.cpio.zst"
            | "os/initramfs.cpio.gz"
            | "os/initramfs.cpio.lz4"
            | "os/initramfs.cpio" => (&mut v1.initramfs, &mut v1.sha256.initramfs),
            "boot/loader.bin" => (&mut v1.stage1_bin, &mut v1.sha256.stage1_bin),
            "boot/recovery.cpio.gz" | "boot/recovery.cpio" => {
                (&mut v1.stage2_overlay, &mut v1.sha256.stage2_overlay)
            }
            "boot/early-init.cpio.lz4"
            | "boot/early-init.cpio.zst"
            | "boot/early-init.cpio.gz"
            | "boot/early-init.cpio" => (&mut v1.slot_initramfs, &mut v1.sha256.slot_initramfs),
            "boot/kexec.ko" => (&mut v1.kexec_module, &mut v1.sha256.kexec_module),
            _ => {
                return Err(ManifestError::InvalidPath {
                    path,
                    reason: "unsupported .mzd bundle file path".to_string(),
                });
            }
        };
        if path_slot.replace(path.clone()).is_some() {
            return Err(ManifestError::InvalidPath {
                path,
                reason: "duplicate .mzd bundle payload slot".to_string(),
            });
        }
        *sha_slot = Some(hex);
    }
    let mut manifest = parse_raw_manifest(v1, ParseProfile::LiveUsb)?;
    manifest.schema = MANIFEST_SCHEMA_V2;
    manifest.install_tips = install_tips;
    Ok(manifest)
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

pub(super) fn parse_carrier_manifest(input: &str) -> Result<BootManifest, ManifestError> {
    parse_with_profile(input, ParseProfile::Carrier)
}

pub(super) fn parse_live_usb_manifest(input: &str) -> Result<BootManifest, ManifestError> {
    parse_with_profile(input, ParseProfile::LiveUsb)
}

pub(super) fn serialize_boot_manifest(manifest: &BootManifest) -> String {
    let raw = RawCmuBootManifest {
        schema: Some(manifest.schema),
        id: manifest.id.clone(),
        name: Some(manifest.name.clone()),
        version: manifest.version.clone(),
        mzd_boot_version: manifest.mzd_boot_version.clone(),
        board: Some(manifest.board.clone()),
        kexec_mode: Some(manifest.kexec_mode),
        kexec_module: manifest
            .kexec_module
            .as_ref()
            .map(|p| p.as_str().to_string()),
        kernel: Some(manifest.kernel.as_str().to_string()),
        dtb: Some(manifest.dtb.as_str().to_string()),
        initramfs: manifest.initramfs.as_ref().map(|p| p.as_str().to_string()),
        stage1_bin: manifest.stage1_bin.as_ref().map(|p| p.as_str().to_string()),
        stage2_overlay: manifest
            .stage2_overlay
            .as_ref()
            .map(|p| p.as_str().to_string()),
        slot_initramfs: manifest
            .slot_initramfs
            .as_ref()
            .map(|p| p.as_str().to_string()),
        cmdline: manifest.cmdline.clone(),
        rootfs_tar_sha256: None,
        sha256: RawSha256Section {
            kexec_module: manifest.sha256.kexec_module.map(|d| d.to_hex()),
            kernel: Some(manifest.sha256.kernel.to_hex()),
            dtb: Some(manifest.sha256.dtb.to_hex()),
            initramfs: manifest.sha256.initramfs.map(|d| d.to_hex()),
            stage1_bin: manifest.sha256.stage1_bin.map(|d| d.to_hex()),
            stage2_overlay: manifest.sha256.stage2_overlay.map(|d| d.to_hex()),
            slot_initramfs: manifest.sha256.slot_initramfs.map(|d| d.to_hex()),
            rootfs_tar: manifest.sha256.rootfs_tar.map(|d| d.to_hex()),
            rootfs_tar_sha256: None,
        },
        safety: RawSafetySection {
            max_unsettled_boots: Some(manifest.safety.max_unsettled_boots),
            defer_on_reverse: Some(manifest.safety.defer_on_reverse),
            escape_hatch: Some(manifest.safety.escape_hatch),
        },
    };
    let body = toml::to_string(&raw).expect("BootManifest serializes to valid TOML");
    format!("# mzd-boot SD-Card Chainload Descriptor (schema v1)\n{body}")
}

fn decode_raw_toml(input: &str) -> Result<RawCmuBootManifest, ManifestError> {
    if input.len() as u64 > MAX_MANIFEST_BYTES {
        return Err(ManifestError::InvalidValue {
            field: "manifest".to_string(),
            reason: format!(
                "manifest exceeds maximum size of {MAX_MANIFEST_BYTES} bytes (got {})",
                input.len()
            ),
        });
    }
    let clean = input.strip_prefix('\u{feff}').unwrap_or(input);
    toml::from_str::<RawCmuBootManifest>(clean).map_err(|err| ManifestError::Toml(err.to_string()))
}

fn parse_with_profile(input: &str, profile: ParseProfile) -> Result<BootManifest, ManifestError> {
    parse_raw_manifest(decode_raw_toml(input)?, profile)
}

fn parse_raw_manifest(
    mut raw: RawCmuBootManifest,
    profile: ParseProfile,
) -> Result<BootManifest, ManifestError> {
    if profile == ParseProfile::Carrier && raw.rootfs_tar_sha256.is_some() {
        return Err(ManifestError::InvalidValue {
            field: "rootfs_tar_sha256".to_string(),
            reason: "top-level rootfs_tar_sha256 is unsupported; use [sha256].rootfs_tar"
                .to_string(),
        });
    }

    let schema = raw.schema.ok_or(ManifestError::MissingField("schema"))?;
    if schema != MANIFEST_SCHEMA_V1 {
        return Err(ManifestError::UnsupportedSchema {
            got: schema,
            expected: MANIFEST_SCHEMA_V1,
        });
    }

    let id = parse_optional_id(raw.id.take())?;
    let name = parse_optional_name(raw.name.take())?;
    let version = parse_optional_ascii_version(raw.version.take(), "version")?;
    let mzd_boot_version =
        parse_optional_ascii_version(raw.mzd_boot_version.take(), "mzd_boot_version")?;
    let board = raw
        .board
        .take()
        .ok_or(ManifestError::MissingField("board"))?;
    validate_non_empty_single_line(&board, "board")?;
    let kexec_mode = raw.kexec_mode.unwrap_or_default();
    let kernel = SafeRelPath::parse(
        &raw.kernel
            .take()
            .ok_or(ManifestError::MissingField("kernel"))?,
    )?;
    let dtb = SafeRelPath::parse(&raw.dtb.take().ok_or(ManifestError::MissingField("dtb"))?)?;
    let cmdline = parse_cmdline(raw.cmdline.take(), profile)?;
    let safety = parse_safety_policy(std::mem::take(&mut raw.safety), profile)?;
    let (slots, sha256) = parse_slots_and_sha256(raw, profile)?;

    Ok(BootManifest {
        schema,
        id,
        name,
        version,
        mzd_boot_version,
        board,
        kexec_mode,
        kexec_module: slots.kexec_module,
        kernel,
        dtb,
        initramfs: slots.initramfs,
        stage1_bin: slots.stage1_bin,
        stage2_overlay: slots.stage2_overlay,
        slot_initramfs: slots.slot_initramfs,
        cmdline,
        install_tips: Vec::new(),
        sha256,
        safety,
    })
}

fn parse_slots_and_sha256(
    raw: RawCmuBootManifest,
    profile: ParseProfile,
) -> Result<(ParsedOptionalSlots, Sha256Manifest), ManifestError> {
    let sha = raw.sha256;
    let (kexec_module, sha_kexec_module) = if profile == ParseProfile::Carrier {
        let rel = SafeRelPath::parse(
            &raw.kexec_module
                .ok_or(ManifestError::MissingField("kexec_module"))?,
        )?;
        let dig = parse_digest(
            &sha.kexec_module
                .ok_or(ManifestError::MissingField("sha256.kexec_module"))?,
            "sha256.kexec_module",
        )?;
        (Some(rel), Some(dig))
    } else {
        pair_optional_slot(
            raw.kexec_module,
            sha.kexec_module,
            "kexec_module",
            "sha256.kexec_module",
        )?
    };

    let (initramfs, sha_initramfs) = pair_optional_slot(
        raw.initramfs,
        sha.initramfs,
        "initramfs",
        "sha256.initramfs",
    )?;
    let (stage1_bin, sha_stage1_bin) = pair_optional_slot(
        raw.stage1_bin,
        sha.stage1_bin,
        "stage1_bin",
        "sha256.stage1_bin",
    )?;
    let (stage2_overlay, sha_stage2_overlay) = pair_optional_slot(
        raw.stage2_overlay,
        sha.stage2_overlay,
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
        raw.slot_initramfs,
        sha.slot_initramfs,
        "slot_initramfs",
        "sha256.slot_initramfs",
    )?;
    let rootfs_tar = parse_rootfs_tar_sha256(
        raw.rootfs_tar_sha256.as_deref(),
        sha.rootfs_tar.as_deref(),
        sha.rootfs_tar_sha256.as_deref(),
    )?;

    let sha256 = Sha256Manifest {
        kexec_module: sha_kexec_module,
        kernel: parse_digest(
            &sha.kernel
                .ok_or(ManifestError::MissingField("sha256.kernel"))?,
            "sha256.kernel",
        )?,
        dtb: parse_digest(
            &sha.dtb.ok_or(ManifestError::MissingField("sha256.dtb"))?,
            "sha256.dtb",
        )?,
        initramfs: sha_initramfs,
        stage1_bin: sha_stage1_bin,
        stage2_overlay: sha_stage2_overlay,
        slot_initramfs: sha_slot_initramfs,
        rootfs_tar,
    };
    Ok((
        ParsedOptionalSlots {
            kexec_module,
            initramfs,
            stage1_bin,
            stage2_overlay,
            slot_initramfs,
        },
        sha256,
    ))
}

fn parse_optional_id(raw: Option<String>) -> Result<Option<String>, ManifestError> {
    let s = match raw {
        Some(s) => s,
        None => return Ok(None),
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
    let s = match raw {
        Some(s) => s,
        None => return Ok(DEFAULT_UNNAMED_OS.to_string()),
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
    let s = match raw {
        Some(s) => s,
        None => return Ok(None),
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

fn parse_cmdline(
    raw: Option<String>,
    profile: ParseProfile,
) -> Result<Option<String>, ManifestError> {
    let s = match raw {
        Some(s) => s,
        None => return Ok(None),
    };
    if has_control_chars(&s) {
        return Err(ManifestError::InvalidValue {
            field: "cmdline".to_string(),
            reason: "cmdline must not contain NUL or ASCII control characters".to_string(),
        });
    }
    if profile == ParseProfile::LiveUsb && s.len() > 512 {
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

fn parse_rootfs_tar_sha256(
    root_sha: Option<&str>,
    sec_tar: Option<&str>,
    sec_tar_sha: Option<&str>,
) -> Result<Option<Digest>, ManifestError> {
    let mut found: Option<Digest> = None;
    for (field, val) in [
        ("rootfs_tar_sha256", root_sha),
        ("sha256.rootfs_tar", sec_tar),
        ("sha256.rootfs_tar_sha256", sec_tar_sha),
    ] {
        if let Some(hex) = val {
            if found.is_some() {
                return Err(ManifestError::InvalidValue {
                    field: field.to_string(),
                    reason: "duplicate rootfs_tar SHA-256 definition".to_string(),
                });
            }
            found = Some(parse_digest(hex, field)?);
        }
    }
    Ok(found)
}

fn pair_optional_slot(
    path: Option<String>,
    digest: Option<String>,
    path_field: &'static str,
    sha_field: &'static str,
) -> Result<(Option<SafeRelPath>, Option<Digest>), ManifestError> {
    match (path, digest) {
        (Some(p), Some(d)) => Ok((
            Some(SafeRelPath::parse(&p)?),
            Some(parse_digest(&d, sha_field)?),
        )),
        (Some(p), None) => {
            let _ = SafeRelPath::parse(&p)?;
            Err(ManifestError::MissingField(sha_field))
        }
        (None, Some(d)) => {
            let _ = parse_digest(&d, sha_field)?;
            Err(ManifestError::MissingField(path_field))
        }
        (None, None) => Ok((None, None)),
    }
}

fn parse_safety_policy(
    raw: RawSafetySection,
    profile: ParseProfile,
) -> Result<SafetyPolicy, ManifestError> {
    let mut safety = SafetyPolicy::default();
    let max_limit = match profile {
        ParseProfile::Carrier => MAX_UNSETTLED_BOOTS_LIMIT,
        ParseProfile::LiveUsb => MAX_LIVE_USB_UNSETTLED_BOOTS,
    };
    if let Some(v) = raw.max_unsettled_boots {
        if v == 0 || v > max_limit {
            return Err(ManifestError::InvalidValue {
                field: "safety.max_unsettled_boots".to_string(),
                reason: format!("must be between 1 and {max_limit} (got {v})"),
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
