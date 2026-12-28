// SPDX-License-Identifier: GPL-3.0-or-later
//! Version & compatibility checks across `PROTOCOL_V1`, `mzd-protocol`/`mzd-dmabuf-egl` crates,
//! `mzd-kit-base` release bundles, and `mzd-kit.lock` (`docs/VERSIONING.md`).
//!
//! Pure safe Rust (`#![forbid(unsafe_code)]`), zero external dependencies.

#![forbid(unsafe_code)]

mod cargo;

pub use cargo::{
    CargoSdkDeps, discover_cargo_sdk_deps, parse_cargo_lock_sdk_deps, parse_cargo_toml_sdk_deps,
};

use crate::manifest::{GuestManifest, KitLock};
use std::fmt;

/// Supported `/run/mzd/*` wire protocol major version (`PROTOCOL_V1`).
pub const SUPPORTED_PROTOCOL_VERSION: u32 = 1;
/// Earliest `mzd-kit-base` release implementing finalized Fork A/B/C `PROTOCOL_V1`.
pub const MIN_PROTOCOL_V1_BASE: SemVer = SemVer::new(0, 2, 0);
/// Earliest `mzd-protocol` / `mzd-dmabuf-egl` crate release implementing finalized `PROTOCOL_V1`.
pub const MIN_PROTOCOL_V1_CRATE: SemVer = SemVer::new(0, 2, 0);
/// Earliest `mzd-kit-base` / `mzd-protocol` release introducing additive `0.4.0` extended
/// telemetry (`EvtEnergyEconomy`, `EvtMaintenance`, `CmdMaintenanceAction`, 31 typed Vehicle
/// Settings, `0x0153` DC-DC flags) under `PROTOCOL_V1`.
pub const MIN_EXTENDED_TELEMETRY_RELEASE: SemVer = SemVer::new(0, 4, 0);

/// Parsed `major.minor.patch` semantic version (ignoring optional prerelease/build suffixes).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct SemVer {
    pub major: u32,
    pub minor: u32,
    pub patch: u32,
}

impl SemVer {
    pub const fn new(major: u32, minor: u32, patch: u32) -> Self {
        Self {
            major,
            minor,
            patch,
        }
    }

    /// Parse `X.Y` or `X.Y.Z` (with optional leading `v` and optional `-pre` / `+build` suffix).
    pub fn parse(raw: &str) -> Option<Self> {
        let trimmed = raw.trim();
        let no_v = trimmed.strip_prefix('v').unwrap_or(trimmed);
        let core = no_v.split(['-', '+']).next()?;
        if core.is_empty() {
            return None;
        }
        let mut parts = core.split('.');
        let major = parts.next()?.parse::<u32>().ok()?;
        let minor = parts.next()?.parse::<u32>().ok()?;
        let patch = match parts.next() {
            Some(p) => p.parse::<u32>().ok()?,
            None => 0,
        };
        if parts.next().is_some() {
            return None;
        }
        Some(Self {
            major,
            minor,
            patch,
        })
    }
}

impl fmt::Display for SemVer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}.{}.{}", self.major, self.minor, self.patch)
    }
}

/// Compile-time SemVer of this `mzd-pack` / `mzd-check` SDK toolchain.
pub fn tool_semver() -> SemVer {
    SemVer::parse(env!("CARGO_PKG_VERSION")).unwrap_or(SemVer::new(0, 3, 0))
}

/// Top-level metadata extracted from `manifest.json` inside `mzd-kit-base-<ver>.tar(.zst|.gz)`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BaseManifestMeta {
    pub schema_version: Option<u32>,
    pub kit_version: Option<String>,
    pub profile: Option<String>,
    pub board: Option<String>,
}

fn skip_json_ws(b: &[u8], idx: &mut usize) {
    while *idx < b.len() && b[*idx].is_ascii_whitespace() {
        *idx += 1;
    }
}

fn parse_json_str(b: &[u8], idx: &mut usize) -> Option<String> {
    if *idx >= b.len() || b[*idx] != b'"' {
        return None;
    }
    *idx += 1;
    let mut out = Vec::new();
    while *idx < b.len() {
        let c = b[*idx];
        *idx += 1;
        if c == b'"' {
            return String::from_utf8(out).ok();
        }
        if c == b'\\' {
            if *idx >= b.len() {
                return None;
            }
            let esc = b[*idx];
            *idx += 1;
            match esc {
                b'"' => out.push(b'"'),
                b'\\' => out.push(b'\\'),
                b'/' => out.push(b'/'),
                b'n' => out.push(b'\n'),
                b'r' => out.push(b'\r'),
                b't' => out.push(b'\t'),
                other if other.is_ascii() => out.push(other),
                _ => return None,
            }
        } else if c < 0x20 {
            return None;
        } else {
            out.push(c);
        }
    }
    None
}

/// Parse top-level `"schema_version"`, `"kit_version"`, `"profile"`, and `"board"` fields from
/// `manifest.json` without external JSON dependencies (strictly ignoring nested objects such as
/// `"components": { ... }`).
pub fn parse_base_manifest_json(text: &str) -> BaseManifestMeta {
    let mut meta = BaseManifestMeta::default();
    let bytes = text.as_bytes();
    let mut i = 0usize;
    let mut obj_depth = 0usize;
    let mut arr_depth = 0usize;

    while i < bytes.len() {
        skip_json_ws(bytes, &mut i);
        if i >= bytes.len() {
            break;
        }
        match bytes[i] {
            b'{' => {
                obj_depth += 1;
                i += 1;
            }
            b'}' => {
                obj_depth = obj_depth.saturating_sub(1);
                i += 1;
            }
            b'[' => {
                arr_depth += 1;
                i += 1;
            }
            b']' => {
                arr_depth = arr_depth.saturating_sub(1);
                i += 1;
            }
            b'"' => {
                let Some(s) = parse_json_str(bytes, &mut i) else {
                    break;
                };
                if obj_depth == 1 && arr_depth == 0 {
                    let save = i;
                    skip_json_ws(bytes, &mut i);
                    if i < bytes.len() && bytes[i] == b':' {
                        i += 1;
                        skip_json_ws(bytes, &mut i);
                        match s.as_str() {
                            "kit_version" => {
                                if let Some(val) = parse_json_str(bytes, &mut i) {
                                    meta.kit_version = Some(val);
                                }
                            }
                            "profile" => {
                                if let Some(val) = parse_json_str(bytes, &mut i) {
                                    meta.profile = Some(val);
                                }
                            }
                            "board" => {
                                if let Some(val) = parse_json_str(bytes, &mut i) {
                                    meta.board = Some(val);
                                }
                            }
                            "schema_version" => {
                                let start = i;
                                while i < bytes.len() && bytes[i].is_ascii_digit() {
                                    i += 1;
                                }
                                if i > start
                                    && let Ok(num_str) = std::str::from_utf8(&bytes[start..i])
                                    && let Ok(v) = num_str.parse::<u32>()
                                {
                                    meta.schema_version = Some(v);
                                }
                            }
                            _ => {}
                        }
                    } else {
                        i = save;
                    }
                }
            }
            _ => {
                i += 1;
            }
        }
    }

    meta
}

/// Infer a SemVer `kit_version` from a tarball root directory prefix such as `mzd-kit-base-0.2.0`.
pub fn infer_kit_version_from_prefix(prefix: &str) -> Option<String> {
    let rest = prefix.strip_prefix("mzd-kit-base-")?;
    SemVer::parse(rest)?;
    Some(rest.to_string())
}

/// Non-fatal compatibility warning emitted by `mzd-pack` or `mzd-check`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompatWarning {
    pub code: &'static str,
    pub message: String,
}

impl fmt::Display for CompatWarning {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "[{}] {}", self.code, self.message)
    }
}

/// Inputs to the unified `mzd-kit` version & compatibility check.
#[derive(Debug)]
pub struct CompatCheckInput<'a> {
    pub tool_version: SemVer,
    pub guest: Option<&'a GuestManifest>,
    pub lock: Option<&'a KitLock>,
    pub base_meta: Option<&'a BaseManifestMeta>,
    pub cargo_deps: Option<&'a CargoSdkDeps>,
}

fn check_lock_and_guest_vs_base(
    guest: Option<&GuestManifest>,
    lock: Option<&KitLock>,
    base_meta: Option<&BaseManifestMeta>,
    warnings: &mut Vec<CompatWarning>,
) {
    if let (Some(lock), Some(meta)) = (lock, base_meta) {
        if let Some(ref base_ver) = meta.kit_version
            && base_ver != &lock.kit_version
        {
            warnings.push(CompatWarning {
                code: "LOCK_BASE_VERSION_MISMATCH",
                message: format!(
                    "mzd-kit.lock declares kit_version = \"{}\" but base bundle manifest.json reports kit_version = \"{}\"; \
                     re-run `mzd-pack lock --base <bundle> --kit-version {} --profile {} --out mzd-kit.lock` \
                     (note: kit_version tracks the mzd-kit-base release, not the mzd-protocol crate version; see docs/VERSIONING.md)",
                    lock.kit_version,
                    base_ver,
                    base_ver,
                    meta.profile.as_deref().unwrap_or(&lock.profile)
                ),
            });
        }
        if let Some(ref base_profile) = meta.profile
            && base_profile != &lock.profile
        {
            warnings.push(CompatWarning {
                code: "LOCK_BASE_PROFILE_MISMATCH",
                message: format!(
                    "mzd-kit.lock declares profile = \"{}\" but base bundle manifest.json reports profile = \"{}\"; \
                     re-run `mzd-pack lock --profile {} ...`",
                    lock.profile, base_profile, base_profile
                ),
            });
        }
    }

    if let (Some(guest), Some(meta)) = (guest, base_meta) {
        if let Some(ref base_board) = meta.board
            && base_board != &guest.board
        {
            warnings.push(CompatWarning {
                code: "BASE_BOARD_MISMATCH",
                message: format!(
                    "mzd-guest.toml targets board `{}` but base bundle manifest.json targets `{}`",
                    guest.board, base_board
                ),
            });
        }
        if let Some(base_schema) = meta.schema_version
            && base_schema != guest.schema
        {
            warnings.push(CompatWarning {
                code: "BASE_SCHEMA_MISMATCH",
                message: format!(
                    "mzd-guest.toml declares protocol/schema v{} but base bundle manifest.json declares schema_version {} (see docs/VERSIONING.md)",
                    guest.schema, base_schema
                ),
            });
        }
    }
}

fn check_cargo_sdk_versions(
    deps: &CargoSdkDeps,
    tool: SemVer,
    effective_kit_ver: Option<SemVer>,
    warnings: &mut Vec<CompatWarning>,
) {
    let src_label = deps
        .source_path
        .as_ref()
        .map(|p| p.display().to_string())
        .unwrap_or_else(|| "Cargo.lock".to_string());

    for (crate_name, versions, enforce_v1_floor) in [
        ("mzd-protocol", &deps.mzd_protocol, true),
        ("mzd-dmabuf-egl", &deps.mzd_dmabuf_egl, true),
        ("mzd-display", &deps.mzd_display, false),
    ] {
        for raw_ver in versions {
            let Some(cv) = SemVer::parse(raw_ver) else {
                continue;
            };
            if enforce_v1_floor && cv < MIN_PROTOCOL_V1_CRATE {
                warnings.push(CompatWarning {
                    code: "CRATE_PRE_PROTOCOL_V1",
                    message: format!(
                        "{crate_name} {cv} (from {src_label}) predates finalized PROTOCOL_V1 ({MIN_PROTOCOL_V1_CRATE}+); \
                         upgrade to {crate_name} {tool} for compatibility with mzd-kit-base {}",
                        effective_kit_ver
                            .map(|v| v.to_string())
                            .unwrap_or_else(|| format!(">= {MIN_PROTOCOL_V1_BASE}"))
                    ),
                });
            } else if let Some(kv) = effective_kit_ver {
                if cv.major != kv.major {
                    warnings.push(CompatWarning {
                        code: "CRATE_MAJOR_MISMATCH",
                        message: format!(
                            "{crate_name} {cv} (from {src_label}) has a different major version than mzd-kit-base {kv}; \
                             verify wire compatibility in docs/VERSIONING.md"
                        ),
                    });
                } else {
                    if tool.major == 0 && cv.major == 0 && cv.minor > tool.minor {
                        warnings.push(CompatWarning {
                            code: "CRATE_NEWER_THAN_TOOL",
                            message: format!(
                                "{crate_name} {cv} (from {src_label}) is newer than this mzd-kit toolchain ({tool}) \
                                 paired with mzd-kit-base {kv}; verify compatibility in docs/VERSIONING.md or upgrade host tools"
                            ),
                        });
                    }
                    if crate_name == "mzd-protocol"
                        && cv >= MIN_EXTENDED_TELEMETRY_RELEASE
                        && kv < MIN_EXTENDED_TELEMETRY_RELEASE
                    {
                        warnings.push(CompatWarning {
                            code: "CRATE_BASE_MINOR_DRIFT",
                            message: format!(
                                "mzd-protocol {cv} (from {src_label}) targets 0.4.0+ features (extended telemetry, \
                                 maintenance, 31 vehicle settings) while mzd-kit-base is {kv} (< 0.4.0); \
                                 older base bundles safely ignore/reject unknown additive opcodes, or upgrade mzd-kit-base to >= 0.4.0 (see docs/VERSIONING.md)"
                            ),
                        });
                    }
                }
            } else if (tool.major == 0 && cv.major >= 1) || cv.major > tool.major {
                warnings.push(CompatWarning {
                    code: "CRATE_MAJOR_MISMATCH",
                    message: format!(
                        "{crate_name} {cv} (from {src_label}) has a newer major version than this mzd-kit toolchain ({tool}); \
                         upgrade host tools and verify docs/VERSIONING.md"
                    ),
                });
            } else if tool.major == 0 && cv.major == 0 && cv.minor > tool.minor {
                warnings.push(CompatWarning {
                    code: "CRATE_NEWER_THAN_TOOL",
                    message: format!(
                        "{crate_name} {cv} (from {src_label}) is newer than this mzd-kit toolchain ({tool}); \
                         verify compatibility in docs/VERSIONING.md or upgrade host tools"
                    ),
                });
            }
        }
    }
}

/// Evaluate version and metadata compatibility across `mzd-guest.toml`, `mzd-kit.lock`,
/// `mzd-kit-base` `manifest.json`, Guest Cargo SDK crates, and the active `mzd-pack`/`mzd-check`
/// toolchain.
///
/// Known-good `PROTOCOL_V1` pairings (for example `mzd-kit-base 0.2.0` with `mzd-protocol 0.2.x`/
/// `0.3.x`, or `mzd-kit-base 0.4.0` with `mzd-protocol 0.4.x` and tool `0.4.0`) produce zero warnings.
pub fn check_compatibility(input: &CompatCheckInput<'_>) -> Vec<CompatWarning> {
    let mut warnings = Vec::new();
    let tool = input.tool_version;

    // 1 & 2. Cross-check lockfile and guest manifest against base bundle manifest.json.
    check_lock_and_guest_vs_base(input.guest, input.lock, input.base_meta, &mut warnings);

    // 3. Validate effective mzd-kit-base version against PROTOCOL_V1 & host tool version.
    let effective_kit_raw = input
        .base_meta
        .and_then(|m| m.kit_version.as_deref())
        .or_else(|| input.lock.map(|l| l.kit_version.as_str()));

    let mut effective_kit_ver: Option<SemVer> = None;
    if let Some(raw_kit) = effective_kit_raw {
        match SemVer::parse(raw_kit) {
            None => {
                warnings.push(CompatWarning {
                    code: "UNPARSABLE_KIT_VERSION",
                    message: format!(
                        "kit_version `{raw_kit}` is not a standard X.Y.Z SemVer; unable to verify PROTOCOL_V1 compatibility (see docs/VERSIONING.md)"
                    ),
                });
            }
            Some(kv) => {
                effective_kit_ver = Some(kv);
                if kv < MIN_PROTOCOL_V1_BASE {
                    warnings.push(CompatWarning {
                        code: "BASE_PRE_PROTOCOL_V1",
                        message: format!(
                            "mzd-kit-base {kv} predates finalized PROTOCOL_V1 ({MIN_PROTOCOL_V1_BASE}+); \
                             Guests built on mzd-protocol 0.2.x/0.3.x may fail on /run/mzd/* — upgrade mzd-kit-base to >= {MIN_PROTOCOL_V1_BASE}"
                        ),
                    });
                } else if (tool.major == 0 && kv.major >= 1)
                    || kv.major > tool.major
                    || (tool.major == 0 && kv.major == 0 && kv.minor > tool.minor)
                {
                    warnings.push(CompatWarning {
                        code: "BASE_NEWER_THAN_TOOL",
                        message: format!(
                            "mzd-kit-base {kv} is newer than this mzd-kit toolchain ({tool}); \
                             upgrade mzd-pack/mzd-check and check docs/VERSIONING.md for compatibility"
                        ),
                    });
                }
            }
        }
    }

    // 4. Validate Rust Guest SDK crate versions (`mzd-protocol`, `mzd-dmabuf-egl`, `mzd-display`)
    // against PROTOCOL_V1 & base bundle.
    if let Some(deps) = input.cargo_deps {
        check_cargo_sdk_versions(deps, tool, effective_kit_ver, &mut warnings);
    }

    warnings
}
