// SPDX-License-Identifier: GPL-3.0-or-later
//! Discovery of `mzd-protocol`, `mzd-dmabuf-egl`, and `mzd-display` versions in Guest Cargo files.

use super::SemVer;
use std::collections::BTreeSet;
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

fn read_small_regular_utf8(path: &Path, max_bytes: u64) -> Option<String> {
    let meta = fs::symlink_metadata(path).ok()?;
    if meta.file_type().is_symlink() || !meta.is_file() || meta.len() > max_bytes {
        return None;
    }
    fs::read_to_string(path).ok()
}

fn parse_quoted_toml_value(raw: &str) -> Option<String> {
    let t = raw.trim();
    if t.len() >= 2 && t.starts_with('"') && t.ends_with('"') {
        Some(t[1..t.len() - 1].to_string())
    } else {
        None
    }
}

/// Extract resolved `mzd-protocol`, `mzd-dmabuf-egl`, and `mzd-display` versions from a `Cargo.lock` document.
pub fn parse_cargo_lock_sdk_deps(text: &str) -> (Vec<String>, Vec<String>, Vec<String>) {
    let mut proto = BTreeSet::new();
    let mut dmabuf = BTreeSet::new();
    let mut display = BTreeSet::new();
    let mut cur_name: Option<String> = None;
    let mut cur_ver: Option<String> = None;

    let flush = |name: &mut Option<String>,
                 ver: &mut Option<String>,
                 proto: &mut BTreeSet<String>,
                 dmabuf: &mut BTreeSet<String>,
                 display: &mut BTreeSet<String>| {
        if let (Some(n), Some(v)) = (name.take(), ver.take()) {
            match n.as_str() {
                "mzd-protocol" => {
                    proto.insert(v);
                }
                "mzd-dmabuf-egl" => {
                    dmabuf.insert(v);
                }
                "mzd-display" => {
                    display.insert(v);
                }
                _ => {}
            }
        } else {
            *name = None;
            *ver = None;
        }
    };

    for raw_line in text.lines() {
        let line = raw_line.split('#').next().unwrap_or("").trim();
        if line == "[[package]]" || line.starts_with('[') {
            flush(
                &mut cur_name,
                &mut cur_ver,
                &mut proto,
                &mut dmabuf,
                &mut display,
            );
            continue;
        }
        if let Some((k, v)) = line.split_once('=') {
            match k.trim() {
                "name" => cur_name = parse_quoted_toml_value(v),
                "version" => cur_ver = parse_quoted_toml_value(v),
                _ => {}
            }
        }
    }
    flush(
        &mut cur_name,
        &mut cur_ver,
        &mut proto,
        &mut dmabuf,
        &mut display,
    );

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

/// Extract direct `mzd-protocol`, `mzd-dmabuf-egl`, and `mzd-display` version requirements from `Cargo.toml`.
pub fn parse_cargo_toml_sdk_deps(text: &str) -> (Vec<String>, Vec<String>, Vec<String>) {
    let mut proto = BTreeSet::new();
    let mut dmabuf = BTreeSet::new();
    let mut display = BTreeSet::new();
    let mut in_deps = false;

    for raw_line in text.lines() {
        let line = raw_line.split('#').next().unwrap_or("").trim();
        if line.is_empty() {
            continue;
        }
        if line.starts_with('[') && line.ends_with(']') {
            let sec = line[1..line.len() - 1].trim();
            in_deps = sec == "dependencies"
                || sec == "workspace.dependencies"
                || sec.ends_with(".dependencies");
            continue;
        }
        if !in_deps {
            continue;
        }
        let Some((k, v)) = line.split_once('=') else {
            continue;
        };
        let key = k.trim();
        if !matches!(key, "mzd-protocol" | "mzd-dmabuf-egl" | "mzd-display") {
            continue;
        }
        let val = v.trim();
        let extracted = if let Some(q) = parse_quoted_toml_value(val) {
            extract_simple_cargo_req(&q)
        } else if val.starts_with('{') && val.ends_with('}') {
            let inner = &val[1..val.len() - 1];
            inner.split(',').find_map(|part| {
                let (ik, iv) = part.split_once('=')?;
                if ik.trim() == "version" {
                    let q = parse_quoted_toml_value(iv)?;
                    extract_simple_cargo_req(&q)
                } else {
                    None
                }
            })
        } else {
            None
        };
        if let Some(ver) = extracted {
            match key {
                "mzd-protocol" => {
                    proto.insert(ver);
                }
                "mzd-dmabuf-egl" => {
                    dmabuf.insert(ver);
                }
                "mzd-display" => {
                    display.insert(ver);
                }
                _ => {}
            }
        }
    }

    (
        proto.into_iter().collect(),
        dmabuf.into_iter().collect(),
        display.into_iter().collect(),
    )
}

/// Discover `mzd-protocol`, `mzd-dmabuf-egl`, and `mzd-display` crate versions for a Rust Guest directory.
///
/// Only inspects Cargo files when `<guest_root>/Cargo.toml` exists so non-Rust Guests (C11/C++/Zig)
/// never accidentally pick up an unrelated parent `Cargo.lock`.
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

    // 1. Prefer exact resolved versions from Cargo.lock in guest_root or an enclosing workspace.
    // Canonicalize when possible so relative guest_root (e.g. `.`) can still walk up workspace parents.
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

    // 2. Fallback to direct version requirements declared in <guest_root>/Cargo.toml.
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
