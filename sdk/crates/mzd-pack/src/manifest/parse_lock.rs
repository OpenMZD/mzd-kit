// SPDX-License-Identifier: GPL-3.0-or-later
//! Strict fail-closed `serde` + `toml` parser for `mzd-kit.lock`.

use super::validate::{validate_guest_id, validate_rel_path};
use super::{KitLock, LockedLayer, MAX_TOML_BYTES, PackManifestError, SUPPORTED_SCHEMA};
use mzd_boot_kexec::sha256::Digest;
use serde::Deserialize;
use std::collections::HashSet;

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawBaseFields {
    schema: Option<u32>,
    kit_version: Option<String>,
    profile: Option<String>,
    base_bundle: Option<String>,
    base_sha256: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawLockedLayer {
    id: Option<String>,
    bundle: Option<String>,
    sha256: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawKitLock {
    #[serde(flatten)]
    flat: RawBaseFields,
    base: Option<RawBaseFields>,
    #[serde(default)]
    layers: Vec<RawLockedLayer>,
}

fn merge_opt<T>(key: &str, a: Option<T>, b: Option<T>) -> Result<Option<T>, PackManifestError> {
    match (a, b) {
        (Some(_), Some(_)) => Err(PackManifestError(format!(
            "duplicate key `{key}` in mzd-kit.lock"
        ))),
        (Some(v), None) | (None, Some(v)) => Ok(Some(v)),
        (None, None) => Ok(None),
    }
}

/// Parse and strictly validate `mzd-kit.lock`.
pub fn parse_kit_lock(text: &str) -> Result<KitLock, PackManifestError> {
    if text.len() as u64 > MAX_TOML_BYTES {
        return Err(PackManifestError(format!(
            "mzd-kit.lock exceeds maximum {MAX_TOML_BYTES} bytes"
        )));
    }
    let raw: RawKitLock = toml::from_str(text)
        .map_err(|e| PackManifestError(format!("invalid mzd-kit.lock: {e}")))?;
    let sec = raw.base.unwrap_or_default();
    let schema = merge_opt("schema", raw.flat.schema, sec.schema)?
        .ok_or_else(|| PackManifestError("missing `schema = 1`".to_string()))?;
    if schema != SUPPORTED_SCHEMA {
        return Err(PackManifestError(format!("unsupported schema {schema}")));
    }

    let kit_version = merge_opt("kit_version", raw.flat.kit_version, sec.kit_version)?
        .ok_or_else(|| PackManifestError("missing `kit_version`".to_string()))?;
    if kit_version.is_empty()
        || !kit_version
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_' | b'+'))
    {
        return Err(PackManifestError(format!(
            "invalid `kit_version`: `{kit_version}`"
        )));
    }

    let profile = merge_opt("profile", raw.flat.profile, sec.profile)?
        .unwrap_or_else(|| "fastboot-emmc-boot1".to_string());
    if profile != "sd-only" && profile != "fastboot-emmc-boot1" {
        return Err(PackManifestError(format!(
            "unsupported profile `{profile}`"
        )));
    }

    let base_bundle_raw = merge_opt("base_bundle", raw.flat.base_bundle, sec.base_bundle)?
        .ok_or_else(|| PackManifestError("missing `base_bundle`".to_string()))?;
    let base_bundle = validate_rel_path(&base_bundle_raw, "base_bundle")?;

    let base_sha_raw = merge_opt("base_sha256", raw.flat.base_sha256, sec.base_sha256)?
        .ok_or_else(|| PackManifestError("missing `base_sha256`".to_string()))?;
    let base_sha256 = Digest::from_hex(&base_sha_raw)
        .map_err(|_| PackManifestError("invalid 64-hex SHA-256 for `base_sha256`".to_string()))?;

    let mut seen_ids = HashSet::new();
    let mut layers = Vec::with_capacity(raw.layers.len());
    for l in raw.layers {
        let id = l.id.ok_or_else(|| {
            PackManifestError("[[layers]] block missing `id` in mzd-kit.lock".to_string())
        })?;
        validate_guest_id(&id)?;
        if !seen_ids.insert(id.clone()) {
            return Err(PackManifestError(format!(
                "duplicate [[layers]] id `{id}` in mzd-kit.lock"
            )));
        }
        let bundle_raw = l.bundle.ok_or_else(|| {
            PackManifestError(format!(
                "[[layers]] `{id}` missing `bundle` in mzd-kit.lock"
            ))
        })?;
        let bundle = validate_rel_path(&bundle_raw, "layers.bundle")?;
        let sha_raw = l.sha256.ok_or_else(|| {
            PackManifestError(format!(
                "[[layers]] `{id}` missing `sha256` in mzd-kit.lock"
            ))
        })?;
        let sha256 = Digest::from_hex(&sha_raw).map_err(|_| {
            PackManifestError("invalid 64-hex SHA-256 for `layers.sha256`".to_string())
        })?;
        layers.push(LockedLayer { id, bundle, sha256 });
    }

    Ok(KitLock {
        schema,
        kit_version,
        profile,
        base_bundle,
        base_sha256,
        layers,
    })
}
