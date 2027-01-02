// SPDX-License-Identifier: GPL-3.0-or-later
//! Discovery of `mzd-protocol`, `mzd-dmabuf-egl`, and `mzd-display` versions in Guest Cargo files
//! using typed `serde` + `toml` deserialization.

use super::SemVer;
use serde::Deserialize;
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

const MAX_CARGO_TOML_BYTES: u64 = 128 * 1024;
const MAX_CARGO_LOCK_BYTES: u64 = 4 * 1024 * 1024;
const MAX_WORKSPACE_ASCENT: usize = 4;

/// `mzd-protocol`, `mzd-dmabuf-egl`, and `mzd-display` crate versions discovered from a Rust Guest project.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CargoSdkDeps {
    pub source_path: Option<PathBuf>,
    pub mzd_protocol: Vec<String>,
    pub mzd_dmabuf_egl: Vec<String>,
    pub mzd_display: Vec<String>,
}

impl CargoSdkDeps {
    pub fn is_empty(&self) -> bool {
        self.mzd_protocol.is_empty()
            && self.mzd_dmabuf_egl.is_empty()
            && self.mzd_display.is_empty()
    }
}

#[derive(Default, Deserialize)]
struct CargoLockDoc {
    #[serde(default)]
    package: Vec<CargoLockPkg>,
}

#[derive(Deserialize)]
struct CargoLockPkg {
    name: String,
    version: String,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum DepSpec {
    Simple(String),
    Detailed { version: Option<String> },
}

#[derive(Default, Deserialize)]
struct DepsHolder {
    #[serde(default)]
    dependencies: BTreeMap<String, DepSpec>,
}

#[derive(Default, Deserialize)]
struct CargoTomlDoc {
    #[serde(default)]
    dependencies: BTreeMap<String, DepSpec>,
    #[serde(default)]
    workspace: Option<DepsHolder>,
    #[serde(default)]
    target: BTreeMap<String, DepsHolder>,
}

fn read_small_regular_utf8(path: &Path, max_bytes: u64) -> Option<String> {
    let meta = fs::symlink_metadata(path).ok()?;
    if meta.file_type().is_symlink() || !meta.is_file() || meta.len() > max_bytes {
        return None;
    }
    fs::read_to_string(path).ok()
}

/// Extract resolved `mzd-protocol`, `mzd-dmabuf-egl`, and `mzd-display` versions from `Cargo.lock`.
pub fn parse_cargo_lock_sdk_deps(text: &str) -> (Vec<String>, Vec<String>, Vec<String>) {
    let Ok(doc) = toml::from_str::<CargoLockDoc>(text) else {
        return (Vec::new(), Vec::new(), Vec::new());
    };
    let (mut proto, mut dmabuf, mut display) = (BTreeSet::new(), BTreeSet::new(), BTreeSet::new());
    for pkg in doc.package {
        match pkg.name.as_str() {
            "mzd-protocol" => {
                proto.insert(pkg.version);
            }
            "mzd-dmabuf-egl" => {
                dmabuf.insert(pkg.version);
            }
            "mzd-display" => {
                display.insert(pkg.version);
            }
            _ => {}
        }
    }
    (
        proto.into_iter().collect(),
        dmabuf.into_iter().collect(),
        display.into_iter().collect(),
    )
}

fn extract_simple_cargo_req(spec: &str) -> Option<String> {
    let s = spec.trim();
    if s.contains(',') || s.contains('*') {
        return None;
    }
    let clean = s
        .strip_prefix('^')
        .or_else(|| s.strip_prefix('~'))
        .or_else(|| s.strip_prefix('='))
        .unwrap_or(s)
        .trim();
    SemVer::parse(clean)?;
    Some(clean.to_string())
}

fn collect_deps_map(
    map: &BTreeMap<String, DepSpec>,
    proto: &mut BTreeSet<String>,
    dmabuf: &mut BTreeSet<String>,
    display: &mut BTreeSet<String>,
) {
    for (name, target) in [
        ("mzd-protocol", &mut *proto),
        ("mzd-dmabuf-egl", &mut *dmabuf),
        ("mzd-display", &mut *display),
    ] {
        let raw = match map.get(name) {
            Some(DepSpec::Simple(v)) => Some(v.as_str()),
            Some(DepSpec::Detailed { version }) => version.as_deref(),
            None => None,
        };
        if let Some(ver) = raw.and_then(extract_simple_cargo_req) {
            target.insert(ver);
        }
    }
}

/// Extract direct `mzd-protocol`, `mzd-dmabuf-egl`, and `mzd-display` version requirements from `Cargo.toml`.
pub fn parse_cargo_toml_sdk_deps(text: &str) -> (Vec<String>, Vec<String>, Vec<String>) {
    let Ok(doc) = toml::from_str::<CargoTomlDoc>(text) else {
        return (Vec::new(), Vec::new(), Vec::new());
    };
    let (mut proto, mut dmabuf, mut display) = (BTreeSet::new(), BTreeSet::new(), BTreeSet::new());
    collect_deps_map(&doc.dependencies, &mut proto, &mut dmabuf, &mut display);
    if let Some(ref ws) = doc.workspace {
        collect_deps_map(&ws.dependencies, &mut proto, &mut dmabuf, &mut display);
    }
    for cfg in doc.target.values() {
        collect_deps_map(&cfg.dependencies, &mut proto, &mut dmabuf, &mut display);
    }
    (
        proto.into_iter().collect(),
        dmabuf.into_iter().collect(),
        display.into_iter().collect(),
    )
}

/// Discover `mzd-protocol`, `mzd-dmabuf-egl`, and `mzd-display` crate versions for a Rust Guest directory.
pub fn discover_cargo_sdk_deps(guest_root: &Path) -> CargoSdkDeps {
    let root = if guest_root.as_os_str().is_empty() {
        Path::new(".")
    } else {
        guest_root
    };
    let manifest_path = root.join("Cargo.toml");
    let Some(toml_text) = read_small_regular_utf8(&manifest_path, MAX_CARGO_TOML_BYTES) else {
        return CargoSdkDeps::default();
    };

    let start_dir = fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
    let mut cur: Option<&Path> = Some(start_dir.as_path());
    for depth in 0..=MAX_WORKSPACE_ASCENT {
        let Some(dir) = cur else {
            break;
        };
        if depth > 0 {
            let Some(parent_toml) =
                read_small_regular_utf8(&dir.join("Cargo.toml"), MAX_CARGO_TOML_BYTES)
            else {
                break;
            };
            if !parent_toml.contains("[workspace]") {
                break;
            }
        }
        let lock_path = dir.join("Cargo.lock");
        if let Some(lock_text) = read_small_regular_utf8(&lock_path, MAX_CARGO_LOCK_BYTES) {
            let (mzd_protocol, mzd_dmabuf_egl, mzd_display) = parse_cargo_lock_sdk_deps(&lock_text);
            if !mzd_protocol.is_empty() || !mzd_dmabuf_egl.is_empty() || !mzd_display.is_empty() {
                return CargoSdkDeps {
                    source_path: Some(lock_path),
                    mzd_protocol,
                    mzd_dmabuf_egl,
                    mzd_display,
                };
            }
            break;
        }
        cur = dir.parent().filter(|p| !p.as_os_str().is_empty());
    }

    let (mzd_protocol, mzd_dmabuf_egl, mzd_display) = parse_cargo_toml_sdk_deps(&toml_text);
    if !mzd_protocol.is_empty() || !mzd_dmabuf_egl.is_empty() || !mzd_display.is_empty() {
        return CargoSdkDeps {
            source_path: Some(manifest_path),
            mzd_protocol,
            mzd_dmabuf_egl,
            mzd_display,
        };
    }

    CargoSdkDeps::default()
}
