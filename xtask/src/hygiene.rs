// SPDX-License-Identifier: GPL-3.0-or-later
//! Documentation discovery, Markdown link/anchor verification, and global hygiene lints.

use crate::markdown::{
    collect_markdown_anchors, extract_markdown_links, resolve_repo_relative_path,
};
use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};

fn collect_md_in_dir(root: &Path, rel_dir: &str) -> Result<Vec<PathBuf>, Vec<String>> {
    let dir = root.join(rel_dir);
    if !dir.is_dir() {
        return Ok(Vec::new());
    }
    let entries =
        fs::read_dir(&dir).map_err(|e| vec![format!("failed to read {}: {e}", dir.display())])?;
    let mut found = Vec::new();
    for ent in entries {
        let ent = ent.map_err(|e| vec![format!("failed reading {rel_dir}/ entry: {e}")])?;
        let path = ent.path();
        if path.is_file() && path.extension().and_then(|s| s.to_str()) == Some("md") {
            if let Some(name) = path.file_name() {
                found.push(PathBuf::from(rel_dir).join(name));
            }
        }
    }
    found.sort();
    Ok(found)
}

fn collect_nested_readmes(root: &Path, rel_parent: &str) -> Result<Vec<PathBuf>, Vec<String>> {
    let parent = root.join(rel_parent);
    if !parent.is_dir() {
        return Ok(Vec::new());
    }
    let entries = fs::read_dir(&parent)
        .map_err(|e| vec![format!("failed to read {}: {e}", parent.display())])?;
    let mut found = Vec::new();
    for ent in entries {
        let ent = ent.map_err(|e| vec![format!("failed reading {rel_parent}/ entry: {e}")])?;
        let path = ent.path();
        if path.is_dir() && path.join("README.md").is_file() {
            if let Some(name) = path.file_name() {
                found.push(PathBuf::from(rel_parent).join(name).join("README.md"));
            }
        }
    }
    found.sort();
    Ok(found)
}

fn collect_doc_markdown_files(root: &Path) -> Result<Vec<PathBuf>, Vec<String>> {
    let mut rels = Vec::new();
    for top in ["README.md", "AGENTS.md", "boot/stage1/README.md"] {
        if root.join(top).is_file() {
            rels.push(PathBuf::from(top));
        }
    }
    let docs_dir = root.join("docs");
    if !docs_dir.is_dir() {
        return Err(vec![format!(
            "missing docs directory {}",
            docs_dir.display()
        )]);
    }
    rels.extend(collect_md_in_dir(root, "docs")?);
    rels.extend(collect_md_in_dir(root, "boot/docs")?);
    rels.extend(collect_nested_readmes(root, "boot/crates")?);
    rels.extend(collect_nested_readmes(root, "sdk/crates")?);
    rels.extend(collect_nested_readmes(root, "sdk/templates")?);
    Ok(rels)
}

pub(crate) fn verify_markdown_links_and_anchors(
    root: &Path,
    md_files: &[PathBuf],
) -> Result<(), Vec<String>> {
    let mut errors = Vec::new();
    let mut anchor_cache: BTreeMap<PathBuf, HashSet<String>> = BTreeMap::new();
    let mut text_cache: BTreeMap<PathBuf, String> = BTreeMap::new();

    for rel in md_files {
        let full = root.join(rel);
        let content = match fs::read_to_string(&full) {
            Ok(s) => s,
            Err(e) => {
                errors.push(format!("failed to read {}: {e}", rel.display()));
                continue;
            }
        };
        anchor_cache
            .entry(full.clone())
            .or_insert_with(|| collect_markdown_anchors(&content));
        text_cache.insert(full, content);
    }

    for rel in md_files {
        let full = root.join(rel);
        let Some(content) = text_cache.get(&full) else {
            continue;
        };
        for (line_no, target) in extract_markdown_links(content) {
            check_single_link(
                root,
                rel,
                &full,
                line_no,
                &target,
                &mut anchor_cache,
                &mut errors,
            );
        }
    }

    if errors.is_empty() {
        Ok(())
    } else {
        Err(errors)
    }
}

fn check_single_link(
    root: &Path,
    rel: &Path,
    full: &Path,
    line_no: usize,
    target: &str,
    anchor_cache: &mut BTreeMap<PathBuf, HashSet<String>>,
    errors: &mut Vec<String>,
) {
    let mut parts = target.splitn(2, '#');
    let file_part = parts.next().unwrap_or("");
    let frag = parts.next();

    let target_path = if file_part.is_empty() {
        full.to_path_buf()
    } else {
        match resolve_repo_relative_path(root, rel, file_part) {
            Ok(p) => p,
            Err(msg) => {
                errors.push(format!("{}:{line_no}: {msg}", rel.display()));
                return;
            }
        }
    };

    if !target_path.exists() {
        errors.push(format!(
            "{}:{line_no}: broken relative link `{target}` (target `{}` does not exist)",
            rel.display(),
            target_path
                .strip_prefix(root)
                .unwrap_or(&target_path)
                .display()
        ));
        return;
    }

    let Some(anchor) = frag.filter(|a| !a.is_empty()) else {
        return;
    };
    let is_md = target_path.extension().and_then(|s| s.to_str()) == Some("md");
    if is_md && target_path.is_file() {
        let anchors = anchor_cache.entry(target_path.clone()).or_insert_with(|| {
            fs::read_to_string(&target_path)
                .map(|s| collect_markdown_anchors(&s))
                .unwrap_or_default()
        });
        if !anchors.contains(anchor) {
            errors.push(format!(
                "{}:{line_no}: broken heading anchor `#{anchor}` in `{}`",
                rel.display(),
                target_path
                    .strip_prefix(root)
                    .unwrap_or(&target_path)
                    .display()
            ));
        }
    }
}

fn contains_exact_token(line: &str, token: &str) -> bool {
    let bytes = line.as_bytes();
    let tlen = token.len();
    for (idx, _) in line.match_indices(token) {
        let before_ok =
            idx == 0 || !(bytes[idx - 1].is_ascii_alphanumeric() || bytes[idx - 1] == b'_');
        let after_idx = idx + tlen;
        let after_ok = after_idx >= bytes.len()
            || !(bytes[after_idx].is_ascii_alphanumeric() || bytes[after_idx] == b'_');
        if before_ok && after_ok {
            return true;
        }
    }
    false
}

pub(crate) fn check_retired_tokens_in_text(rel_path: &str, text: &str) -> Vec<String> {
    let mut errors = Vec::new();
    for (idx, line) in text.lines().enumerate() {
        let line_no = idx + 1;
        let lower = line.to_ascii_lowercase();
        if lower.contains("quad-core") {
            errors.push(format!(
                "{rel_path}:{line_no}: retired/wrong hardware token `quad-core` (Mazda Gen-1 i.MX6Q is fused dual-core cpu0/cpu1)"
            ));
        }
        if lower.contains("max9260") {
            errors.push(format!(
                "{rel_path}:{line_no}: retired/wrong silicon token `MAX9260` (Gen-1 GMSL deserializer dev_id=0x06 is `MAX9264`)"
            ));
        }
        if lower.contains("max9265") {
            errors.push(format!(
                "{rel_path}:{line_no}: retired/wrong silicon token `MAX9265` (serializer ID 0x07; Gen-1 deserializer dev_id=0x06 is `MAX9264`)"
            ));
        }
        if lower.contains("5 s escape hatch") || lower.contains("5s escape hatch") {
            errors.push(format!(
                "{rel_path}:{line_no}: retired token `5 s escape hatch` (replaced by `Hold Back while booting`)"
            ));
        }
        if line.contains("VehicleSettingKey") && line.contains("0..=10") {
            errors.push(format!(
                "{rel_path}:{line_no}: stale schema range `VehicleSettingKey` `0..=10` (current schema is `0..=31`)"
            ));
        }
        if !rel_path.starts_with("boot/") && lower.contains("split-toob") {
            errors.push(format!(
                "{rel_path}:{line_no}: retired layout token `Split-TOOB` (replaced by Two-Stage `p3`/`p4` + Live-USB)"
            ));
        }
        for bogus in ["M take", "M untake", "M keyframe"] {
            if contains_exact_token(line, bogus) {
                errors.push(format!(
                    "{rel_path}:{line_no}: retired/bogus hid.sock token `{bogus}` (mode/keyframe commands live on `/run/cprxd/control.sock`)"
                ));
            }
        }
        if lower.contains("--debug-udp") {
            errors.push(format!(
                "{rel_path}:{line_no}: retired cprxd flag `--debug-udp` (removed from `cprxd`)"
            ));
        }
    }
    errors
}

pub(crate) fn check_hello_cmu_readme_dep_honesty(cargo_toml: &str, readme: &str) -> Vec<String> {
    let mut in_deps = false;
    let mut third_party = Vec::new();
    for raw in cargo_toml.lines() {
        let line = raw.split('#').next().unwrap_or("").trim();
        if line.is_empty() {
            continue;
        }
        if line.starts_with('[') && line.ends_with(']') {
            let sec = &line[1..line.len() - 1].trim();
            in_deps = *sec == "dependencies" || sec.ends_with(".dependencies");
            continue;
        }
        if in_deps {
            if let Some((k, _)) = line.split_once('=') {
                let dep = k.trim();
                if dep != "libc" && !dep.starts_with("mzd-") {
                    third_party.push(dep.to_string());
                }
            }
        }
    }
    if third_party.is_empty() {
        return Vec::new();
    }
    let normalized = readme.replace('`', "").to_ascii_lowercase();
    if normalized.contains("zero external crates beyond libc") {
        vec![format!(
            "sdk/templates/hello-cmu/README.md claims `zero external crates beyond libc` while Cargo.toml depends on third-party crate(s): {}",
            third_party.join(", ")
        )]
    } else {
        Vec::new()
    }
}

pub(crate) fn check_ambiguous_wire_ranges_in_text(rel_path: &str, text: &str) -> Vec<String> {
    let mut errors = Vec::new();
    for (idx, line) in text.lines().enumerate() {
        let line_no = idx + 1;
        let bytes = line.as_bytes();
        let mut i = 0;
        while i < bytes.len() {
            if let Some(next_i) = match_payload_range(bytes, i) {
                let snippet = &line[i..next_i];
                errors.push(format!(
                    "{rel_path}:{line_no}: ambiguous wire range `{snippet}` (use inclusive `..=` for payload byte spans)"
                ));
                i = next_i;
                continue;
            }
            if let Some(next_i) = match_hex_range(bytes, i) {
                let snippet = &line[i..next_i];
                errors.push(format!(
                    "{rel_path}:{line_no}: ambiguous hex range `{snippet}` (use inclusive `..=`)"
                ));
                i = next_i;
                continue;
            }
            i += 1;
        }
    }
    errors
}

/// Pattern 1: `p[<digits>..<digits>]` (must use `..=`, whereas `p[2..]` stays valid).
fn match_payload_range(bytes: &[u8], i: usize) -> Option<usize> {
    if bytes[i] != b'p'
        || bytes.get(i + 1) != Some(&b'[')
        || (i > 0 && (bytes[i - 1].is_ascii_alphanumeric() || bytes[i - 1] == b'_'))
    {
        return None;
    }
    let mut j = i + 2;
    let start_digits = j;
    while j < bytes.len() && bytes[j].is_ascii_digit() {
        j += 1;
    }
    if j == start_digits
        || bytes.get(j) != Some(&b'.')
        || bytes.get(j + 1) != Some(&b'.')
        || bytes.get(j + 2) == Some(&b'=')
        || bytes.get(j + 2) == Some(&b'.')
    {
        return None;
    }
    let mut k = j + 2;
    let end_digits = k;
    while k < bytes.len() && bytes[k].is_ascii_digit() {
        k += 1;
    }
    (k > end_digits && bytes.get(k) == Some(&b']')).then_some(k + 1)
}

/// Pattern 2: `0x<hex>..0x<hex>` (must use inclusive `0xAAAA..=0xBBBB`).
fn match_hex_range(bytes: &[u8], i: usize) -> Option<usize> {
    if bytes[i] != b'0'
        || !matches!(bytes.get(i + 1), Some(b'x' | b'X'))
        || (i > 0 && (bytes[i - 1].is_ascii_alphanumeric() || bytes[i - 1] == b'_'))
    {
        return None;
    }
    let mut j = i + 2;
    let h1 = j;
    while j < bytes.len() && bytes[j].is_ascii_hexdigit() {
        j += 1;
    }
    if j == h1
        || bytes.get(j) != Some(&b'.')
        || bytes.get(j + 1) != Some(&b'.')
        || bytes.get(j + 2) != Some(&b'0')
        || !matches!(bytes.get(j + 3), Some(b'x' | b'X'))
    {
        return None;
    }
    let mut k = j + 4;
    let h2 = k;
    while k < bytes.len() && bytes[k].is_ascii_hexdigit() {
        k += 1;
    }
    (k > h2).then_some(k)
}

pub(crate) fn verify_doc_hygiene(root: &Path) -> Result<(), Vec<String>> {
    let mut errors = Vec::new();
    let md_files = collect_doc_markdown_files(root)?;

    if let Err(mut link_errs) = verify_markdown_links_and_anchors(root, &md_files) {
        errors.append(&mut link_errs);
    }

    // Retired / wrong hardware token lint across README.md, docs/*.md, and docs/site/index.html.
    let mut token_targets: Vec<PathBuf> = md_files
        .iter()
        .filter(|p| p.as_path() != Path::new("AGENTS.md"))
        .cloned()
        .collect();
    token_targets.push(PathBuf::from("docs/site/index.html"));
    for rel in &token_targets {
        let full = root.join(rel);
        match fs::read_to_string(&full) {
            Ok(text) => errors.extend(check_retired_tokens_in_text(&rel.to_string_lossy(), &text)),
            Err(e) => errors.push(format!("failed to read {}: {e}", rel.display())),
        }
    }

    // Ambiguous inclusive wire-range lint across VIP/bus specs & machine-readable catalog.
    for rel in [
        "docs/VIP_SPI_MAP.md",
        "docs/BOARD_BUS_MAP.md",
        "mzdd/crates/mzd-hal-mazda-gen1/src/vip_catalog.rs",
    ] {
        let full = root.join(rel);
        match fs::read_to_string(&full) {
            Ok(text) => errors.extend(check_ambiguous_wire_ranges_in_text(rel, &text)),
            Err(e) => errors.push(format!("failed to read {rel}: {e}")),
        }
    }

    // Verify hello-cmu/README.md does not claim "zero external crates beyond libc" when third-party deps exist.
    let hello_cargo = root.join("sdk/templates/hello-cmu/Cargo.toml");
    let hello_readme = root.join("sdk/templates/hello-cmu/README.md");
    if hello_cargo.is_file() && hello_readme.is_file() {
        match (
            fs::read_to_string(&hello_cargo),
            fs::read_to_string(&hello_readme),
        ) {
            (Ok(c), Ok(r)) => errors.extend(check_hello_cmu_readme_dep_honesty(&c, &r)),
            (Err(e), _) => errors.push(format!("failed to read {}: {e}", hello_cargo.display())),
            (_, Err(e)) => errors.push(format!("failed to read {}: {e}", hello_readme.display())),
        }
    }

    if errors.is_empty() {
        Ok(())
    } else {
        Err(errors)
    }
}
