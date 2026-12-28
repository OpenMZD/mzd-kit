// SPDX-License-Identifier: GPL-3.0-or-later
//! Strict fail-closed parser for `mzd-guest.toml`.

use super::validate::{
    collect_toml_logical_lines, parse_bool, parse_quoted, parse_string_array, validate_arg_token,
    validate_cmdline_extra, validate_entrypoint_path, validate_guest_id, validate_install_tip,
    validate_rel_path,
};
use super::{
    GuestLayerSpec, GuestManifest, MAX_INSTALL_TIPS, MAX_TOML_BYTES, PackManifestError,
    SUPPORTED_SCHEMA,
};
use std::collections::HashSet;
use std::path::PathBuf;

/// Parse and strictly validate `mzd-guest.toml` (production defaults: `allow_bench_cmdline = false`).
pub fn parse_guest_manifest(text: &str) -> Result<GuestManifest, PackManifestError> {
    parse_guest_manifest_with_options(text, false)
}

#[derive(Default)]
struct PendingGuestLayer {
    id: Option<String>,
    path: Option<PathBuf>,
    optional: bool,
    seen: HashSet<String>,
}

struct GuestManifestBuilder {
    allow_bench_cmdline: bool,
    schema: Option<u32>,
    protocol_version: Option<u32>,
    id: Option<String>,
    name: Option<String>,
    version: Option<String>,
    license: Option<String>,
    board: Option<String>,
    entrypoint: Option<PathBuf>,
    binary: Option<PathBuf>,
    rootfs: Option<PathBuf>,
    args: Vec<String>,
    assets: Vec<PathBuf>,
    install_tips: Vec<String>,
    layers: Vec<GuestLayerSpec>,
    cur_layer: Option<PendingGuestLayer>,
    seen_layer_ids: HashSet<String>,
    cmdline_extra: Option<String>,
    healthy_timeout_ms: Option<u32>,
    quiesce_budget_ms: Option<u32>,
    mzdd_enabled: bool,
    display_width: Option<u16>,
    display_height: Option<u16>,
    display_refresh_hz: Option<u16>,
    drm_required: Option<bool>,
    storage_quota_mib: Option<u32>,
}

impl GuestManifestBuilder {
    fn new(allow_bench_cmdline: bool) -> Self {
        Self {
            allow_bench_cmdline,
            schema: None,
            protocol_version: None,
            id: None,
            name: None,
            version: None,
            license: None,
            board: None,
            entrypoint: None,
            binary: None,
            rootfs: None,
            args: Vec::new(),
            assets: Vec::new(),
            install_tips: Vec::new(),
            layers: Vec::new(),
            cur_layer: None,
            seen_layer_ids: HashSet::new(),
            cmdline_extra: None,
            healthy_timeout_ms: None,
            quiesce_budget_ms: None,
            mzdd_enabled: true,
            display_width: None,
            display_height: None,
            display_refresh_hz: None,
            drm_required: None,
            storage_quota_mib: None,
        }
    }

    fn flush_layer(&mut self) -> Result<(), PackManifestError> {
        if let Some(pending) = self.cur_layer.take() {
            let id_val = pending.id.ok_or_else(|| {
                PackManifestError("[[layers]] block missing required `id`".to_string())
            })?;
            if !self.seen_layer_ids.insert(id_val.clone()) {
                return Err(PackManifestError(format!(
                    "duplicate [[layers]] id `{id_val}` in mzd-guest.toml"
                )));
            }
            self.layers.push(GuestLayerSpec {
                id: id_val,
                path: pending.path,
                optional: pending.optional,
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
                "line {line_no}: internal layer parser state error"
            )));
        };
        if !pending.seen.insert(key.to_string()) {
            return Err(PackManifestError(format!(
                "line {line_no}: duplicate key `{key}` in [[layers]]"
            )));
        }
        match key {
            "id" => {
                let s = parse_quoted(v, line_no, key)?;
                validate_guest_id(&s)?;
                pending.id = Some(s);
            }
            "path" => {
                let s = parse_quoted(v, line_no, key)?;
                pending.path = Some(validate_rel_path(&s, "layers.path")?);
            }
            "optional" => {
                pending.optional = parse_bool(v, line_no, key)?;
            }
            other => {
                return Err(PackManifestError(format!(
                    "line {line_no}: unknown key `[[layers]].{other}` in mzd-guest.toml"
                )));
            }
        }
        Ok(())
    }

    fn apply_guest_field(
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
                        "line {line_no}: unsupported schema {n} (expected {SUPPORTED_SCHEMA})"
                    )));
                }
                self.schema = Some(n);
            }
            "id" => {
                let s = parse_quoted(v, line_no, key)?;
                validate_guest_id(&s)?;
                self.id = Some(s);
            }
            "name" => {
                let s = parse_quoted(v, line_no, key)?;
                if s.is_empty() || s.len() > 80 {
                    return Err(PackManifestError(format!(
                        "line {line_no}: `name` must be 1..=80 characters"
                    )));
                }
                self.name = Some(s);
            }
            "version" => {
                let s = parse_quoted(v, line_no, key)?;
                if s.is_empty()
                    || s.len() > 32
                    || s.bytes()
                        .any(|b| b.is_ascii_control() || b.is_ascii_whitespace())
                {
                    return Err(PackManifestError(format!(
                        "line {line_no}: invalid `version` string `{s}`"
                    )));
                }
                self.version = Some(s);
            }
            "license" => {
                let s = parse_quoted(v, line_no, key)?;
                if s.is_empty() || s.len() > 64 || s.bytes().any(|b| b.is_ascii_control()) {
                    return Err(PackManifestError(format!(
                        "line {line_no}: invalid `license` string `{s}`"
                    )));
                }
                self.license = Some(s);
            }
            "board" => {
                let s = parse_quoted(v, line_no, key)?;
                if s != "mazda-gen1" && s != "mazda-gen1-imx6q" {
                    return Err(PackManifestError(format!(
                        "line {line_no}: unsupported board `{s}` (expected `mazda-gen1` or `mazda-gen1-imx6q`)"
                    )));
                }
                self.board = Some(s);
            }
            "entrypoint" => {
                let s = parse_quoted(v, line_no, key)?;
                self.entrypoint = Some(validate_entrypoint_path(&s)?);
            }
            "binary" => {
                let s = parse_quoted(v, line_no, key)?;
                self.binary = Some(validate_rel_path(&s, "binary")?);
            }
            "rootfs" => {
                let s = parse_quoted(v, line_no, key)?;
                self.rootfs = Some(validate_rel_path(&s, "rootfs")?);
            }
            "args" => {
                let arr = parse_string_array(v, line_no, key)?;
                for a in &arr {
                    validate_arg_token(a)?;
                }
                self.args = arr;
            }
            "assets" => {
                let arr = parse_string_array(v, line_no, key)?;
                let mut parsed = Vec::with_capacity(arr.len());
                for item in arr {
                    parsed.push(validate_rel_path(&item, key)?);
                }
                self.assets = parsed;
            }
            "install_tips" => {
                let arr = parse_string_array(v, line_no, key)?;
                if arr.len() > MAX_INSTALL_TIPS {
                    return Err(PackManifestError(format!(
                        "line {line_no}: `install_tips` has {} entries (max {MAX_INSTALL_TIPS})",
                        arr.len()
                    )));
                }
                let mut parsed = Vec::with_capacity(arr.len());
                for item in arr {
                    parsed.push(validate_install_tip(&item, line_no)?);
                }
                self.install_tips = parsed;
            }
            "cmdline_extra" => {
                let s = parse_quoted(v, line_no, key)?;
                if !s.is_empty() {
                    validate_cmdline_extra(&s, self.allow_bench_cmdline)?;
                    self.cmdline_extra = Some(s);
                }
            }
            other => {
                return Err(PackManifestError(format!(
                    "line {line_no}: unknown key `[guest].{other}` in mzd-guest.toml"
                )));
            }
        }
        Ok(())
    }

    fn apply_section_field(
        &mut self,
        section: &str,
        line_no: usize,
        key: &str,
        v: &str,
    ) -> Result<(), PackManifestError> {
        match (section, key) {
            ("guest", _) => self.apply_guest_field(line_no, key, v),
            ("runtime", "protocol_version") => {
                let n = v.trim().parse::<u32>().map_err(|_| {
                    PackManifestError(format!(
                        "line {line_no}: invalid integer for `protocol_version`"
                    ))
                })?;
                if n != SUPPORTED_SCHEMA {
                    return Err(PackManifestError(format!(
                        "line {line_no}: unsupported protocol_version {n} (expected {SUPPORTED_SCHEMA})"
                    )));
                }
                self.protocol_version = Some(n);
                Ok(())
            }
            ("runtime", "healthy_timeout_ms") => {
                let n = v.trim().parse::<u32>().map_err(|_| {
                    PackManifestError(format!(
                        "line {line_no}: invalid integer for `healthy_timeout_ms`"
                    ))
                })?;
                if !(100..=60_000).contains(&n) {
                    return Err(PackManifestError(format!(
                        "line {line_no}: `healthy_timeout_ms` out of range (100..=60000)"
                    )));
                }
                self.healthy_timeout_ms = Some(n);
                Ok(())
            }
            ("runtime", "quiesce_budget_ms") => {
                let n = v.trim().parse::<u32>().map_err(|_| {
                    PackManifestError(format!(
                        "line {line_no}: invalid integer for `quiesce_budget_ms`"
                    ))
                })?;
                if !(1..=410).contains(&n) {
                    return Err(PackManifestError(format!(
                        "line {line_no}: `quiesce_budget_ms` out of range (1..=410 ms ACC cut window)"
                    )));
                }
                self.quiesce_budget_ms = Some(n);
                Ok(())
            }
            ("runtime", "mzdd") => {
                self.mzdd_enabled = parse_bool(v, line_no, key)?;
                Ok(())
            }
            ("display", "width") => {
                let n = v.trim().parse::<u16>().map_err(|_| {
                    PackManifestError(format!("line {line_no}: invalid integer for `width`"))
                })?;
                if !(1..=4096).contains(&n) {
                    return Err(PackManifestError(format!(
                        "line {line_no}: display `width` out of range"
                    )));
                }
                self.display_width = Some(n);
                Ok(())
            }
            ("display", "height") => {
                let n = v.trim().parse::<u16>().map_err(|_| {
                    PackManifestError(format!("line {line_no}: invalid integer for `height`"))
                })?;
                if !(1..=4096).contains(&n) {
                    return Err(PackManifestError(format!(
                        "line {line_no}: display `height` out of range"
                    )));
                }
                self.display_height = Some(n);
                Ok(())
            }
            ("display", "refresh_hz") => {
                let n = v.trim().parse::<u16>().map_err(|_| {
                    PackManifestError(format!("line {line_no}: invalid integer for `refresh_hz`"))
                })?;
                if !(1..=120).contains(&n) {
                    return Err(PackManifestError(format!(
                        "line {line_no}: display `refresh_hz` out of range"
                    )));
                }
                self.display_refresh_hz = Some(n);
                Ok(())
            }
            ("display", "drm_required") => {
                self.drm_required = Some(parse_bool(v, line_no, key)?);
                Ok(())
            }
            ("storage", "quota_mib") => {
                let n = v.trim().parse::<u32>().map_err(|_| {
                    PackManifestError(format!("line {line_no}: invalid integer for `quota_mib`"))
                })?;
                if !(1..=512).contains(&n) {
                    return Err(PackManifestError(format!(
                        "line {line_no}: storage `quota_mib` out of range (1..=512 MiB)"
                    )));
                }
                self.storage_quota_mib = Some(n);
                Ok(())
            }
            (sec, other) => Err(PackManifestError(format!(
                "line {line_no}: unknown key `[{sec}].{other}` in mzd-guest.toml"
            ))),
        }
    }

    fn finish(mut self) -> Result<GuestManifest, PackManifestError> {
        self.flush_layer()?;
        let resolved_schema = self.schema.or(self.protocol_version).ok_or_else(|| {
            PackManifestError(
                "missing `schema = 1` or `[runtime] protocol_version = 1` in mzd-guest.toml"
                    .to_string(),
            )
        })?;

        Ok(GuestManifest {
            schema: resolved_schema,
            id: self
                .id
                .ok_or_else(|| PackManifestError("missing `id`".to_string()))?,
            name: self
                .name
                .ok_or_else(|| PackManifestError("missing `name`".to_string()))?,
            version: self.version,
            license: self.license,
            board: self.board.unwrap_or_else(|| "mazda-gen1".to_string()),
            entrypoint: self
                .entrypoint
                .ok_or_else(|| PackManifestError("missing `entrypoint`".to_string()))?,
            binary: self.binary,
            rootfs: self.rootfs,
            args: self.args,
            assets: self.assets,
            install_tips: self.install_tips,
            layers: self.layers,
            cmdline_extra: self.cmdline_extra,
            healthy_timeout_ms: self.healthy_timeout_ms,
            quiesce_budget_ms: self.quiesce_budget_ms,
            mzdd_enabled: self.mzdd_enabled,
            display_width: self.display_width,
            display_height: self.display_height,
            display_refresh_hz: self.display_refresh_hz,
            drm_required: self.drm_required,
            storage_quota_mib: self.storage_quota_mib,
        })
    }
}

/// Parse and strictly validate `mzd-guest.toml` with explicit bench-cmdline policy.
pub fn parse_guest_manifest_with_options(
    text: &str,
    allow_bench_cmdline: bool,
) -> Result<GuestManifest, PackManifestError> {
    if text.len() as u64 > MAX_TOML_BYTES {
        return Err(PackManifestError(format!(
            "mzd-guest.toml exceeds maximum {MAX_TOML_BYTES} bytes"
        )));
    }
    let mut seen: HashSet<(String, String)> = HashSet::new();
    let mut section = String::from("guest");
    let mut builder = GuestManifestBuilder::new(allow_bench_cmdline);

    for (line_no, raw_logical) in collect_toml_logical_lines(text)? {
        let line = raw_logical.as_str();
        if line.starts_with("[[") && line.ends_with("]]") {
            let sec = line[2..line.len() - 2].trim();
            if sec != "layers" {
                return Err(PackManifestError(format!(
                    "line {line_no}: unknown array section [[{sec}]] in mzd-guest.toml"
                )));
            }
            builder.flush_layer()?;
            builder.cur_layer = Some(PendingGuestLayer::default());
            section = "layers".to_string();
            continue;
        }
        if line.starts_with('[') && line.ends_with(']') {
            builder.flush_layer()?;
            let sec = line[1..line.len() - 1].trim();
            if !matches!(sec, "guest" | "runtime" | "display" | "storage") {
                return Err(PackManifestError(format!(
                    "line {line_no}: unknown section [{sec}] in mzd-guest.toml"
                )));
            }
            section = sec.to_string();
            continue;
        }
        let (k, v) = line
            .split_once('=')
            .ok_or_else(|| PackManifestError(format!("line {line_no}: expected `key = value`")))?;
        let key = k.trim();
        if section == "layers" {
            builder.apply_layer_field(line_no, key, v)?;
            continue;
        }
        if !seen.insert((section.clone(), key.to_string())) {
            return Err(PackManifestError(format!(
                "line {line_no}: duplicate key `[{section}].{key}` in mzd-guest.toml"
            )));
        }
        builder.apply_section_field(section.as_str(), line_no, key, v)?;
    }

    builder.finish()
}
