// SPDX-License-Identifier: GPL-3.0-or-later
//! Strict fail-closed `serde` + `toml` parser for `mzd-guest.toml`.

use super::validate::{
    validate_arg_token, validate_cmdline_extra, validate_entrypoint_path, validate_guest_id,
    validate_install_tip, validate_rel_path,
};
use super::{
    GuestLayerSpec, GuestManifest, MAX_INSTALL_TIPS, MAX_TOML_BYTES, PackManifestError,
    SUPPORTED_SCHEMA,
};
use serde::Deserialize;
use std::collections::HashSet;

/// Parse and strictly validate `mzd-guest.toml` (production defaults: `allow_bench_cmdline = false`).
pub fn parse_guest_manifest(text: &str) -> Result<GuestManifest, PackManifestError> {
    parse_guest_manifest_with_options(text, false)
}

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawGuestFields {
    schema: Option<u32>,
    id: Option<String>,
    name: Option<String>,
    version: Option<String>,
    license: Option<String>,
    board: Option<String>,
    entrypoint: Option<String>,
    binary: Option<String>,
    rootfs: Option<String>,
    args: Option<Vec<String>>,
    assets: Option<Vec<String>>,
    install_tips: Option<Vec<String>>,
    cmdline_extra: Option<String>,
}

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawRuntimeSection {
    protocol_version: Option<u32>,
    healthy_timeout_ms: Option<u32>,
    quiesce_budget_ms: Option<u32>,
    mzdd: Option<bool>,
}

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawDisplaySection {
    width: Option<u16>,
    height: Option<u16>,
    refresh_hz: Option<u16>,
    drm_required: Option<bool>,
}

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawStorageSection {
    quota_mib: Option<u32>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawLayerSection {
    id: Option<String>,
    path: Option<String>,
    #[serde(default)]
    optional: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawGuestManifest {
    #[serde(flatten)]
    flat: RawGuestFields,
    guest: Option<RawGuestFields>,
    runtime: Option<RawRuntimeSection>,
    display: Option<RawDisplaySection>,
    storage: Option<RawStorageSection>,
    #[serde(default)]
    layers: Vec<RawLayerSection>,
}

fn merge_opt<T>(key: &str, a: Option<T>, b: Option<T>) -> Result<Option<T>, PackManifestError> {
    match (a, b) {
        (Some(_), Some(_)) => Err(PackManifestError(format!(
            "duplicate key `{key}` in both top-level and [guest]"
        ))),
        (Some(v), None) | (None, Some(v)) => Ok(Some(v)),
        (None, None) => Ok(None),
    }
}

fn validate_sections_and_layers(
    rt: &RawRuntimeSection,
    disp: &RawDisplaySection,
    stor: &RawStorageSection,
    raw_layers: Vec<RawLayerSection>,
) -> Result<Vec<GuestLayerSpec>, PackManifestError> {
    if let Some(n) = rt.healthy_timeout_ms
        && !(100..=60_000).contains(&n)
    {
        return Err(PackManifestError(
            "`healthy_timeout_ms` out of range (100..=60000)".to_string(),
        ));
    }
    if let Some(n) = rt.quiesce_budget_ms
        && !(1..=410).contains(&n)
    {
        return Err(PackManifestError(
            "`quiesce_budget_ms` out of range (1..=410 ms ACC cut window)".to_string(),
        ));
    }
    if let Some(w) = disp.width
        && !(1..=4096).contains(&w)
    {
        return Err(PackManifestError(
            "display `width` out of range".to_string(),
        ));
    }
    if let Some(h) = disp.height
        && !(1..=4096).contains(&h)
    {
        return Err(PackManifestError(
            "display `height` out of range".to_string(),
        ));
    }
    if let Some(hz) = disp.refresh_hz
        && !(1..=120).contains(&hz)
    {
        return Err(PackManifestError(
            "display `refresh_hz` out of range".to_string(),
        ));
    }
    if let Some(q) = stor.quota_mib
        && !(1..=512).contains(&q)
    {
        return Err(PackManifestError(
            "storage `quota_mib` out of range (1..=512 MiB)".to_string(),
        ));
    }
    let mut seen_layer_ids = HashSet::new();
    let mut layers = Vec::with_capacity(raw_layers.len());
    for l in raw_layers {
        let lid = l.id.ok_or_else(|| {
            PackManifestError("[[layers]] block missing required `id`".to_string())
        })?;
        validate_guest_id(&lid)?;
        if !seen_layer_ids.insert(lid.clone()) {
            return Err(PackManifestError(format!(
                "duplicate [[layers]] id `{lid}` in mzd-guest.toml"
            )));
        }
        let lpath = l
            .path
            .map(|p| validate_rel_path(&p, "layers.path"))
            .transpose()?;
        layers.push(GuestLayerSpec {
            id: lid,
            path: lpath,
            optional: l.optional,
        });
    }
    Ok(layers)
}

fn validate_guest_fields(
    g: RawGuestFields,
    rt: RawRuntimeSection,
    disp: RawDisplaySection,
    stor: RawStorageSection,
    raw_layers: Vec<RawLayerSection>,
    allow_bench_cmdline: bool,
) -> Result<GuestManifest, PackManifestError> {
    if let Some(s) = g.schema
        && s != SUPPORTED_SCHEMA
    {
        return Err(PackManifestError(format!(
            "unsupported schema {s} (expected {SUPPORTED_SCHEMA})"
        )));
    }
    if let Some(pv) = rt.protocol_version
        && pv != SUPPORTED_SCHEMA
    {
        return Err(PackManifestError(format!(
            "unsupported protocol_version {pv} (expected {SUPPORTED_SCHEMA})"
        )));
    }
    let resolved_schema = g.schema.or(rt.protocol_version).ok_or_else(|| {
        PackManifestError(
            "missing `schema = 1` or `[runtime] protocol_version = 1` in mzd-guest.toml"
                .to_string(),
        )
    })?;
    let id =
        g.id.ok_or_else(|| PackManifestError("missing `id`".to_string()))?;
    validate_guest_id(&id)?;
    let name = g
        .name
        .ok_or_else(|| PackManifestError("missing `name`".to_string()))?;
    if name.is_empty() || name.len() > 80 || name.bytes().any(|b| b.is_ascii_control()) {
        return Err(PackManifestError(
            "`name` must be 1..=80 printable characters".to_string(),
        ));
    }
    if let Some(ref v) = g.version
        && (v.is_empty()
            || v.len() > 32
            || v.bytes()
                .any(|b| b.is_ascii_control() || b.is_ascii_whitespace()))
    {
        return Err(PackManifestError(format!("invalid `version` string `{v}`")));
    }
    if let Some(ref lic) = g.license
        && (lic.is_empty() || lic.len() > 64 || lic.bytes().any(|b| b.is_ascii_control()))
    {
        return Err(PackManifestError(format!(
            "invalid `license` string `{lic}`"
        )));
    }
    let board = g.board.unwrap_or_else(|| "mazda-gen1".to_string());
    if board != "mazda-gen1" && board != "mazda-gen1-imx6q" {
        return Err(PackManifestError(format!(
            "unsupported board `{board}` (expected `mazda-gen1` or `mazda-gen1-imx6q`)"
        )));
    }
    let entrypoint = validate_entrypoint_path(
        &g.entrypoint
            .ok_or_else(|| PackManifestError("missing `entrypoint`".to_string()))?,
    )?;
    let binary = g
        .binary
        .map(|b| validate_rel_path(&b, "binary"))
        .transpose()?;
    let rootfs = g
        .rootfs
        .map(|r| validate_rel_path(&r, "rootfs"))
        .transpose()?;
    let args = g.args.unwrap_or_default();
    for a in &args {
        validate_arg_token(a)?;
    }
    let assets = g
        .assets
        .unwrap_or_default()
        .into_iter()
        .map(|item| validate_rel_path(&item, "assets"))
        .collect::<Result<Vec<_>, _>>()?;
    let raw_tips = g.install_tips.unwrap_or_default();
    if raw_tips.len() > MAX_INSTALL_TIPS {
        return Err(PackManifestError(format!(
            "`install_tips` has {} entries (max {MAX_INSTALL_TIPS})",
            raw_tips.len()
        )));
    }
    let install_tips = raw_tips
        .iter()
        .map(|t| validate_install_tip(t))
        .collect::<Result<Vec<_>, _>>()?;
    let cmdline_extra = match g.cmdline_extra {
        Some(s) if !s.is_empty() => {
            validate_cmdline_extra(&s, allow_bench_cmdline)?;
            Some(s)
        }
        _ => None,
    };
    let layers = validate_sections_and_layers(&rt, &disp, &stor, raw_layers)?;

    Ok(GuestManifest {
        schema: resolved_schema,
        id,
        name,
        version: g.version,
        license: g.license,
        board,
        entrypoint,
        binary,
        rootfs,
        args,
        assets,
        install_tips,
        layers,
        cmdline_extra,
        healthy_timeout_ms: rt.healthy_timeout_ms,
        quiesce_budget_ms: rt.quiesce_budget_ms,
        mzdd_enabled: rt.mzdd.unwrap_or(true),
        display_width: disp.width,
        display_height: disp.height,
        display_refresh_hz: disp.refresh_hz,
        drm_required: disp.drm_required,
        storage_quota_mib: stor.quota_mib,
    })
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
    let raw: RawGuestManifest = toml::from_str(text)
        .map_err(|e| PackManifestError(format!("invalid mzd-guest.toml: {e}")))?;
    let sec = raw.guest.unwrap_or_default();
    let merged = RawGuestFields {
        schema: merge_opt("schema", raw.flat.schema, sec.schema)?,
        id: merge_opt("id", raw.flat.id, sec.id)?,
        name: merge_opt("name", raw.flat.name, sec.name)?,
        version: merge_opt("version", raw.flat.version, sec.version)?,
        license: merge_opt("license", raw.flat.license, sec.license)?,
        board: merge_opt("board", raw.flat.board, sec.board)?,
        entrypoint: merge_opt("entrypoint", raw.flat.entrypoint, sec.entrypoint)?,
        binary: merge_opt("binary", raw.flat.binary, sec.binary)?,
        rootfs: merge_opt("rootfs", raw.flat.rootfs, sec.rootfs)?,
        args: merge_opt("args", raw.flat.args, sec.args)?,
        assets: merge_opt("assets", raw.flat.assets, sec.assets)?,
        install_tips: merge_opt("install_tips", raw.flat.install_tips, sec.install_tips)?,
        cmdline_extra: merge_opt("cmdline_extra", raw.flat.cmdline_extra, sec.cmdline_extra)?,
    };
    validate_guest_fields(
        merged,
        raw.runtime.unwrap_or_default(),
        raw.display.unwrap_or_default(),
        raw.storage.unwrap_or_default(),
        raw.layers,
        allow_bench_cmdline,
    )
}
