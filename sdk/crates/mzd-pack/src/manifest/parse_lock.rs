// SPDX-License-Identifier: GPL-3.0-or-later
//! Strict fail-closed parser for `mzd-kit.lock`.

use super::validate::{
    collect_toml_logical_lines, parse_quoted, validate_guest_id, validate_rel_path,
};
use super::{KitLock, LockedLayer, MAX_TOML_BYTES, PackManifestError, SUPPORTED_SCHEMA};
use mzd_boot_kexec::sha256::Digest;
use std::collections::HashSet;
use std::path::PathBuf;

#[derive(Default)]
struct PendingLockedLayer {
    id: Option<String>,
    bundle: Option<PathBuf>,
    sha256: Option<Digest>,
    seen: HashSet<String>,
}

#[derive(Default)]
struct KitLockBuilder {
    schema: Option<u32>,
    kit_version: Option<String>,
    profile: Option<String>,
    base_bundle: Option<PathBuf>,
    base_sha256: Option<Digest>,
    layers: Vec<LockedLayer>,
    seen_layer_ids: HashSet<String>,
    cur_layer: Option<PendingLockedLayer>,
}

impl KitLockBuilder {
    fn flush_layer(&mut self) -> Result<(), PackManifestError> {
        if let Some(pending) = self.cur_layer.take() {
            let id_val = pending.id.ok_or_else(|| {
                PackManifestError("[[layers]] block missing `id` in mzd-kit.lock".to_string())
            })?;
            if !self.seen_layer_ids.insert(id_val.clone()) {
                return Err(PackManifestError(format!(
                    "duplicate [[layers]] id `{id_val}` in mzd-kit.lock"
                )));
            }
            let bundle_val = pending.bundle.ok_or_else(|| {
                PackManifestError(format!(
                    "[[layers]] `{id_val}` missing `bundle` in mzd-kit.lock"
                ))
            })?;
            let sha_val = pending.sha256.ok_or_else(|| {
                PackManifestError(format!(
                    "[[layers]] `{id_val}` missing `sha256` in mzd-kit.lock"
                ))
            })?;
            self.layers.push(LockedLayer {
                id: id_val,
                bundle: bundle_val,
                sha256: sha_val,
            });
        }
        Ok(())
    }

    fn apply_layer_field(
        &mut self,
        line_no: usize,
        key: &str,
        v: &str,
    ) -> Result<(), PackManifestError> {
        let Some(ref mut pending) = self.cur_layer else {
            return Err(PackManifestError(format!(
                "line {line_no}: internal layer lock state error"
            )));
        };
        if !pending.seen.insert(key.to_string()) {
            return Err(PackManifestError(format!(
                "line {line_no}: duplicate key `{key}` in [[layers]] of mzd-kit.lock"
            )));
        }
        match key {
            "id" => {
                let s = parse_quoted(v, line_no, key)?;
                validate_guest_id(&s)?;
                pending.id = Some(s);
            }
            "bundle" => {
                let s = parse_quoted(v, line_no, key)?;
                pending.bundle = Some(validate_rel_path(&s, "layers.bundle")?);
            }
            "sha256" => {
                let s = parse_quoted(v, line_no, key)?;
                let d = Digest::from_hex(&s).map_err(|_| {
                    PackManifestError(format!(
                        "line {line_no}: invalid 64-hex SHA-256 for `layers.sha256`"
                    ))
                })?;
                pending.sha256 = Some(d);
            }
            other => {
                return Err(PackManifestError(format!(
                    "line {line_no}: unknown key `[[layers]].{other}` in mzd-kit.lock"
                )));
            }
        }
        Ok(())
    }

    fn apply_base_field(
        &mut self,
        line_no: usize,
        key: &str,
        v: &str,
    ) -> Result<(), PackManifestError> {
        match key {
            "schema" => {
                let n = v.trim().parse::<u32>().map_err(|_| {
                    PackManifestError(format!("line {line_no}: invalid integer for `schema`"))
                })?;
                if n != SUPPORTED_SCHEMA {
                    return Err(PackManifestError(format!(
                        "line {line_no}: unsupported schema {n}"
                    )));
                }
                self.schema = Some(n);
            }
            "kit_version" => {
                let s = parse_quoted(v, line_no, key)?;
                if s.is_empty()
                    || !s.bytes().all(|b| {
                        b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_' | b'+')
                    })
                {
                    return Err(PackManifestError(format!(
                        "line {line_no}: invalid `kit_version`: `{s}`"
                    )));
                }
                self.kit_version = Some(s);
            }
            "profile" => {
                let s = parse_quoted(v, line_no, key)?;
                if s != "sd-only" && s != "fastboot-emmc-boot1" {
                    return Err(PackManifestError(format!(
                        "line {line_no}: unsupported profile `{s}`"
                    )));
                }
                self.profile = Some(s);
            }
            "base_bundle" => {
                let s = parse_quoted(v, line_no, key)?;
                self.base_bundle = Some(validate_rel_path(&s, key)?);
            }
            "base_sha256" => {
                let s = parse_quoted(v, line_no, key)?;
                let d = Digest::from_hex(&s).map_err(|_| {
                    PackManifestError(format!(
                        "line {line_no}: invalid 64-hex SHA-256 for `base_sha256`"
                    ))
                })?;
                self.base_sha256 = Some(d);
            }
            other => {
                return Err(PackManifestError(format!(
                    "line {line_no}: unknown key `{other}` in mzd-kit.lock"
                )));
            }
        }
        Ok(())
    }

    fn finish(mut self) -> Result<KitLock, PackManifestError> {
        self.flush_layer()?;
        Ok(KitLock {
            schema: self
                .schema
                .ok_or_else(|| PackManifestError("missing `schema = 1`".to_string()))?,
            kit_version: self
                .kit_version
                .ok_or_else(|| PackManifestError("missing `kit_version`".to_string()))?,
            profile: self
                .profile
                .unwrap_or_else(|| "fastboot-emmc-boot1".to_string()),
            base_bundle: self
                .base_bundle
                .ok_or_else(|| PackManifestError("missing `base_bundle`".to_string()))?,
            base_sha256: self
                .base_sha256
                .ok_or_else(|| PackManifestError("missing `base_sha256`".to_string()))?,
            layers: self.layers,
        })
    }
}

/// Parse and strictly validate `mzd-kit.lock`.
pub fn parse_kit_lock(text: &str) -> Result<KitLock, PackManifestError> {
    if text.len() as u64 > MAX_TOML_BYTES {
        return Err(PackManifestError(format!(
            "mzd-kit.lock exceeds maximum {MAX_TOML_BYTES} bytes"
        )));
    }
    let mut seen: HashSet<String> = HashSet::new();
    let mut in_layers = false;
    let mut builder = KitLockBuilder::default();

    for (line_no, raw_logical) in collect_toml_logical_lines(text)? {
        let line = raw_logical.as_str();
        if line.starts_with("[[") && line.ends_with("]]") {
            let sec = line[2..line.len() - 2].trim();
            if sec != "layers" {
                return Err(PackManifestError(format!(
                    "line {line_no}: unknown array section [[{sec}]] in mzd-kit.lock"
                )));
            }
            builder.flush_layer()?;
            builder.cur_layer = Some(PendingLockedLayer::default());
            in_layers = true;
            continue;
        }
        if line.starts_with('[') && line.ends_with(']') {
            builder.flush_layer()?;
            let sec = line[1..line.len() - 1].trim();
            if sec != "base" {
                return Err(PackManifestError(format!(
                    "line {line_no}: unknown section [{sec}] in mzd-kit.lock"
                )));
            }
            in_layers = false;
            continue;
        }
        let (k, v) = line
            .split_once('=')
            .ok_or_else(|| PackManifestError(format!("line {line_no}: expected `key = value`")))?;
        let key = k.trim();
        if in_layers {
            builder.apply_layer_field(line_no, key, v)?;
            continue;
        }
        if !seen.insert(key.to_string()) {
            return Err(PackManifestError(format!(
                "line {line_no}: duplicate key `{key}` in mzd-kit.lock"
            )));
        }
        builder.apply_base_field(line_no, key, v)?;
    }

    builder.finish()
}
