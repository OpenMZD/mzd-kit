// SPDX-License-Identifier: GPL-3.0-or-later
//! Base bundle (`mzd-kit-base-*.tar.*`) SHA-256 verification, extraction, and lockfile generation.

use crate::archive::{self, parse_base_tarball_bytes, write_file_atomic};
use crate::bsp::{ArtifactReport, BOOTSTRAP_BIN_TAR_PATH, verify_static_arm32_elf};
use crate::compat::{
    BaseManifestMeta, CompatCheckInput, CompatWarning, check_compatibility,
    infer_kit_version_from_prefix, parse_base_manifest_json, tool_semver,
};
use crate::manifest::{KitLock, LockedLayer, format_kit_lock, parse_kit_lock, validate_guest_id};
use crate::{PackError, read_regular_no_symlink, sha256_bytes, write_file_strict};
use mzd_boot_kexec::sha256::Digest;
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

pub(crate) struct ExtractedBase {
    pub(crate) zimage: Vec<u8>,
    pub(crate) dtb: Vec<u8>,
    pub(crate) initramfs: Vec<u8>,
    pub(crate) kexec_ko: Option<(String, Vec<u8>)>,
    pub(crate) stage1_bin: Option<(String, Vec<u8>)>,
    pub(crate) stage2_overlay: Option<(String, Vec<u8>)>,
    pub(crate) slot_initramfs: Option<(String, Vec<u8>)>,
    pub(crate) base_meta: BaseManifestMeta,
}

fn extract_base_meta_from_raw_entries(entries: &BTreeMap<String, Vec<u8>>) -> BaseManifestMeta {
    let mut meta = BaseManifestMeta::default();
    let mut inferred_prefix_ver: Option<String> = None;

    for (raw_key, payload) in entries {
        let stripped = match raw_key.split_once('/') {
            Some((root, rest)) if !rest.is_empty() => {
                if inferred_prefix_ver.is_none() {
                    inferred_prefix_ver = infer_kit_version_from_prefix(root);
                }
                rest
            }
            _ => raw_key.as_str(),
        };
        if stripped == "manifest.json"
            && let Ok(text) = std::str::from_utf8(payload)
        {
            meta = parse_base_manifest_json(text);
        }
    }

    if meta.kit_version.is_none() {
        meta.kit_version = inferred_prefix_ver;
    }
    meta
}

fn verify_base_sha256sums(normalized: &BTreeMap<String, Vec<u8>>) -> Result<(), PackError> {
    let sums_bytes = normalized
        .get("SHA256SUMS")
        .ok_or_else(|| PackError::Integrity("base bundle missing SHA256SUMS".to_string()))?;
    let sums_text = std::str::from_utf8(sums_bytes)
        .map_err(|_| PackError::Integrity("base bundle SHA256SUMS is not UTF-8".to_string()))?;
    let mut verified = BTreeSet::new();
    for raw_line in sums_text.lines() {
        let line = raw_line.trim();
        if line.is_empty() {
            continue;
        }
        let (hex, rel) = line
            .split_once("  ")
            .ok_or_else(|| PackError::Integrity(format!("malformed SHA256SUMS line `{line}`")))?;
        if rel == "SHA256SUMS" {
            return Err(PackError::Integrity(
                "base bundle SHA256SUMS must not self-reference SHA256SUMS".to_string(),
            ));
        }
        let expected = Digest::from_hex(hex).map_err(|_| {
            PackError::Integrity(format!("invalid SHA-256 hex in SHA256SUMS: `{hex}`"))
        })?;
        if !verified.insert(rel.to_string()) {
            return Err(PackError::Integrity(format!(
                "duplicate SHA256SUMS entry `{rel}` in base bundle"
            )));
        }
        let payload = normalized.get(rel).ok_or_else(|| {
            PackError::Integrity(format!("SHA256SUMS entry `{rel}` missing from base bundle"))
        })?;
        let got = sha256_bytes(payload);
        if got != expected {
            return Err(PackError::Integrity(format!(
                "base bundle component `{rel}` SHA-256 mismatch"
            )));
        }
    }
    if verified.len() < 3 {
        return Err(PackError::Integrity(
            "base bundle SHA256SUMS verified fewer than 3 components".to_string(),
        ));
    }
    for rel in normalized.keys() {
        if rel != "SHA256SUMS" && !verified.contains(rel) {
            return Err(PackError::Integrity(format!(
                "base bundle entry `{rel}` is not covered by SHA256SUMS"
            )));
        }
    }
    Ok(())
}

struct VerifiedBaseTarball {
    entries: BTreeMap<String, Vec<u8>>,
    inferred_prefix_ver: Option<String>,
}

fn normalize_and_verify_base_tarball(raw_bundle: &[u8]) -> Result<VerifiedBaseTarball, PackError> {
    let entries = parse_base_tarball_bytes(raw_bundle)?;

    // Strip leading single root folder `mzd-kit-base-<ver>/` consistently.
    let mut normalized: BTreeMap<String, Vec<u8>> = BTreeMap::new();
    let mut inferred_prefix_ver: Option<String> = None;
    for (k, v) in entries {
        let stripped = match k.split_once('/') {
            Some((root, rest)) if !rest.is_empty() => {
                if inferred_prefix_ver.is_none() {
                    inferred_prefix_ver = infer_kit_version_from_prefix(root);
                }
                rest.to_string()
            }
            _ => k,
        };
        if normalized.insert(stripped.clone(), v).is_some() {
            return Err(PackError::Integrity(format!(
                "duplicate normalized base entry `{stripped}`"
            )));
        }
    }

    // Fail-closed 1:1 verification of SHA256SUMS inside the base bundle.
    verify_base_sha256sums(&normalized)?;
    Ok(VerifiedBaseTarball {
        entries: normalized,
        inferred_prefix_ver,
    })
}

fn take_optional_component<F>(
    normalized: &mut BTreeMap<String, Vec<u8>>,
    default_name: &str,
    err_label: &str,
    predicate: F,
) -> Result<Option<(String, Vec<u8>)>, PackError>
where
    F: Fn(&str) -> bool,
{
    let Some(key) = normalized.keys().find(|k| predicate(k)).cloned() else {
        return Ok(None);
    };
    let name = key.rsplit('/').next().unwrap_or(default_name).to_string();
    let bytes = normalized
        .remove(&key)
        .ok_or_else(|| PackError::Integrity(format!("failed to extract {err_label}")))?;
    Ok(Some((name, bytes)))
}

pub(crate) fn extract_and_verify_base(
    bundle_path: &Path,
    lock: &KitLock,
) -> Result<ExtractedBase, PackError> {
    // Verify lock SHA-256 BEFORE decompressing or parsing a single untrusted byte (zero TOCTOU).
    let raw_bundle = read_regular_no_symlink(bundle_path, archive::MAX_BASE_TAR_BYTES)?;
    let actual_sha = sha256_bytes(&raw_bundle);
    if actual_sha != lock.base_sha256 {
        return Err(PackError::Integrity(format!(
            "base bundle SHA-256 mismatch for {}: expected {}, got {}",
            bundle_path.display(),
            lock.base_sha256.to_hex(),
            actual_sha.to_hex()
        )));
    }
    let VerifiedBaseTarball {
        entries: mut normalized,
        inferred_prefix_ver,
    } = normalize_and_verify_base_tarball(&raw_bundle)?;

    let mut base_meta = normalized
        .get("manifest.json")
        .and_then(|b| std::str::from_utf8(b).ok())
        .map(parse_base_manifest_json)
        .unwrap_or_default();
    if base_meta.kit_version.is_none() {
        base_meta.kit_version = inferred_prefix_ver;
    }

    // `bootstrap/mzd-bootstrap` (present in mzd-kit-base >= 0.6.0) is verified by SHA256SUMS above
    // and intentionally excluded from `.mzd` OS bundles; use `extract_bootstrap_from_base`.
    let _ = normalized.remove(BOOTSTRAP_BIN_TAR_PATH);

    let zimage = normalized
        .remove("zImage")
        .ok_or_else(|| PackError::Integrity("base bundle missing zImage".to_string()))?;

    let (_, dtb) = take_optional_component(&mut normalized, "imx6q-mazda-cmu.dtb", "dtb", |k| {
        k.starts_with("dtb/") && k.ends_with(".dtb")
    })?
    .ok_or_else(|| PackError::Integrity("base bundle missing dtb/*.dtb".to_string()))?;

    let (_, initramfs) =
        take_optional_component(&mut normalized, "initramfs.cpio", "initramfs", |k| {
            k.starts_with("initramfs/")
        })?
        .ok_or_else(|| PackError::Integrity("base bundle missing initramfs/*".to_string()))?;

    let kexec_ko =
        take_optional_component(&mut normalized, "oc_kexec_jump.ko", "kexec module", |k| {
            k.starts_with("kexec/") && k.ends_with(".ko")
        })?;
    let stage1_bin =
        take_optional_component(&mut normalized, "mzd-stage1.bin", "stage1_bin", |k| {
            k.starts_with("stage1/") && k.ends_with(".bin")
        })?;
    let stage2_overlay = take_optional_component(
        &mut normalized,
        "stage2-overlay.cpio.gz",
        "stage2_overlay",
        |k| {
            k.starts_with("stage2/")
                && (k.ends_with("stage2-overlay.cpio.gz") || k.ends_with("stage2-overlay.cpio"))
        },
    )?;
    let slot_initramfs = take_optional_component(
        &mut normalized,
        "slot-initramfs.cpio.zst",
        "slot_initramfs",
        |k| k.starts_with("stage2/") && k.contains("slot-initramfs"),
    )?;

    Ok(ExtractedBase {
        zimage,
        dtb,
        initramfs,
        kexec_ko,
        stage1_bin,
        stage2_overlay,
        slot_initramfs,
        base_meta,
    })
}

/// Extract and fail-closed verify the static ARMv7 musl `bootstrap/mzd-bootstrap` binary from a
/// `mzd-kit-base-<ver>.tar.{zst,gz,}` bundle, writing it atomically with mode `0755` on Unix.
pub fn extract_bootstrap_from_base(
    base_bundle: &Path,
    out_path: &Path,
) -> Result<ArtifactReport, PackError> {
    let raw_bundle = read_regular_no_symlink(base_bundle, archive::MAX_BASE_TAR_BYTES)?;
    let verified = normalize_and_verify_base_tarball(&raw_bundle)?;
    let bytes = verified
        .entries
        .get(BOOTSTRAP_BIN_TAR_PATH)
        .ok_or_else(|| {
            PackError::Integrity(format!(
                "base bundle missing `{BOOTSTRAP_BIN_TAR_PATH}` (requires mzd-kit-base >= 0.6.0)"
            ))
        })?;
    verify_static_arm32_elf(bytes, BOOTSTRAP_BIN_TAR_PATH)?;
    write_file_atomic(out_path, bytes, 0o755)?;
    Ok(ArtifactReport {
        out_path: out_path.to_path_buf(),
        bytes: bytes.len(),
        raw_bytes: None,
        sha256: sha256_bytes(bytes).to_hex(),
    })
}

/// Best-effort compatibility inspection for `mzd-pack lock`: compares the written lockfile's
/// `kit_version` and `profile` against `manifest.json` inside `bundle_path` (when readable) and
/// the `PROTOCOL_V1` compatibility policy. Never fails locking if decompression tools are absent.
pub fn check_lock_bundle_compatibility(bundle_path: &Path, lock: &KitLock) -> Vec<CompatWarning> {
    let base_meta = read_regular_no_symlink(bundle_path, archive::MAX_BASE_TAR_BYTES)
        .ok()
        .and_then(|raw| parse_base_tarball_bytes(&raw).ok())
        .map(|entries| extract_base_meta_from_raw_entries(&entries))
        .or_else(|| {
            let fname = bundle_path.file_name()?.to_str()?;
            let stem = fname
                .strip_suffix(".tar.zst")
                .or_else(|| fname.strip_suffix(".tar.gz"))
                .or_else(|| fname.strip_suffix(".tar"))?;
            let ver = infer_kit_version_from_prefix(stem)?;
            Some(BaseManifestMeta {
                kit_version: Some(ver),
                ..BaseManifestMeta::default()
            })
        });

    check_compatibility(&CompatCheckInput {
        tool_version: tool_semver(),
        guest: None,
        lock: Some(lock),
        base_meta: base_meta.as_ref(),
        cargo_deps: None,
    })
}

/// Generate a pinned `mzd-kit.lock` for a `mzd-kit-base` tarball (zero sidecar layers).
pub fn write_lock_for_bundle(
    bundle_path: &Path,
    kit_version: &str,
    profile: &str,
    out_lock: &Path,
) -> Result<KitLock, PackError> {
    write_lock_for_bundle_and_layers(bundle_path, kit_version, profile, &[], out_lock)
}

/// Generate a pinned `mzd-kit.lock` for a `mzd-kit-base` tarball plus zero or more sidecar layers.
pub fn write_lock_for_bundle_and_layers(
    bundle_path: &Path,
    kit_version: &str,
    profile: &str,
    layer_specs: &[(String, PathBuf)],
    out_lock: &Path,
) -> Result<KitLock, PackError> {
    let raw = read_regular_no_symlink(bundle_path, archive::MAX_BASE_TAR_BYTES)?;
    let digest = sha256_bytes(&raw);
    let fname = bundle_path
        .file_name()
        .and_then(|s| s.to_str())
        .ok_or_else(|| PackError::Safety("invalid bundle filename".to_string()))?;

    let mut locked_layers = Vec::with_capacity(layer_specs.len());
    for (id, path) in layer_specs {
        validate_guest_id(id)?;
        let lraw = read_regular_no_symlink(path, archive::MAX_BASE_TAR_BYTES)?;
        let lsha = sha256_bytes(&lraw);
        let lfname = path
            .file_name()
            .and_then(|s| s.to_str())
            .ok_or_else(|| PackError::Safety(format!("invalid layer filename for `{id}`")))?;
        locked_layers.push(LockedLayer {
            id: id.clone(),
            bundle: PathBuf::from(lfname),
            sha256: lsha,
        });
    }

    let lock = KitLock {
        schema: 1,
        kit_version: kit_version.to_string(),
        profile: profile.to_string(),
        base_bundle: PathBuf::from(fname),
        base_sha256: digest,
        layers: locked_layers,
    };
    let text = format_kit_lock(&lock);
    let parsed = parse_kit_lock(&text)?;
    write_file_strict(out_lock, text.as_bytes())?;
    Ok(parsed)
}
