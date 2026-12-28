// SPDX-License-Identifier: GPL-3.0-or-later
//! Zero-dependency, deterministic Rust public-API extractor for `docs/RUST_SDK.md`.
//!
//! Parses `sdk/crates/{mzd-protocol,mzd-display,mzd-dmabuf-egl}/src/*.rs` directly and emits
//! compiler-synced Markdown API reference blocks covering every public `const`, `type`, `struct`
//! (with `#[derive(...)]` and public fields & types), `enum` (with `#[derive(...)]` and all
//! variants & fields), `trait`, free `pub fn`, inherent `impl` methods/consts, and key trait impls
//! (`AsRawFd`, `DrmMasterControl`, `TryFrom<...>`, manual `Default`), while preserving
//! `#[cfg(...)]` attributes and first-line `///` doc comments and skipping `#[cfg(test)]`.

#![forbid(unsafe_code)]

mod lexer;
mod parser;
mod specs;
#[cfg(test)]
mod tests;

use lexer::parse_ident;
use parser::parse_module_api;
use specs::{CrateSpec, DISPLAY_SPEC, DMABUF_SPEC, PROTOCOL_SPEC};
use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::fs;
use std::path::Path;

#[derive(Debug, Clone)]
pub(super) struct PubConst {
    pub(super) cfgs: Vec<String>,
    pub(super) doc: Option<String>,
    pub(super) sig: String,
}

#[derive(Debug, Clone)]
pub(super) struct PubTypeAlias {
    pub(super) cfgs: Vec<String>,
    pub(super) doc: Option<String>,
    pub(super) sig: String,
}

#[derive(Debug, Clone)]
pub(super) struct PubFn {
    pub(super) cfgs: Vec<String>,
    pub(super) doc: Option<String>,
    pub(super) sig: String,
}

#[derive(Debug, Clone)]
pub(super) struct PubItemBlock {
    pub(super) name: String,
    pub(super) kind: &'static str,
    pub(super) cfgs: Vec<String>,
    pub(super) derives: Vec<String>,
    pub(super) doc: Option<String>,
    pub(super) body: String,
    pub(super) impl_consts: Vec<PubConst>,
    pub(super) impl_fns: Vec<PubFn>,
    pub(super) trait_impls: Vec<String>,
}

#[derive(Debug, Default)]
pub(super) struct ModuleApi {
    pub(super) consts: Vec<PubConst>,
    pub(super) types: Vec<PubTypeAlias>,
    pub(super) items: Vec<PubItemBlock>,
    pub(super) free_fns: Vec<PubFn>,
    pub(super) sub_modules: Vec<(String, ModuleApi)>,
}

impl ModuleApi {
    pub(super) fn is_empty(&self) -> bool {
        self.consts.is_empty()
            && self.types.is_empty()
            && self.items.is_empty()
            && self.free_fns.is_empty()
            && self.sub_modules.is_empty()
    }
}

pub fn render_rust_sdk_protocol_md(repo_root: &Path) -> Result<String, String> {
    render_crate_md(repo_root, &PROTOCOL_SPEC)
}

pub fn render_rust_sdk_display_md(repo_root: &Path) -> Result<String, String> {
    render_crate_md(repo_root, &DISPLAY_SPEC)
}

pub fn render_rust_sdk_dmabuf_md(repo_root: &Path) -> Result<String, String> {
    render_crate_md(repo_root, &DMABUF_SPEC)
}

fn extract_mod_cfgs(lib_src: &str) -> BTreeMap<String, Vec<String>> {
    let mut map: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut pending_cfgs: Vec<String> = Vec::new();
    for raw in lib_src.lines() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with("//") {
            continue;
        }
        if line.starts_with("#[cfg(") {
            pending_cfgs.push(line.to_string());
            continue;
        }
        if line.starts_with("#[") {
            continue;
        }
        if let Some(rest) = line.strip_prefix("pub mod ") {
            let name = parse_ident(rest.trim_start());
            if !name.is_empty() && !pending_cfgs.is_empty() {
                map.insert(name.to_string(), std::mem::take(&mut pending_cfgs));
                continue;
            }
        }
        pending_cfgs.clear();
    }
    map
}

fn render_crate_md(repo_root: &Path, spec: &CrateSpec) -> Result<String, String> {
    let mut out = String::new();
    let _ = writeln!(
        out,
        "> Extracted directly from `{}/` by `cargo xtask docs`. All primary types and constants are re-exported at the `{}` crate root unless nested under a submodule.",
        spec.src_root, spec.crate_name
    );

    let src_root = repo_root.join(spec.src_root);
    let lib_path = src_root.join("lib.rs");
    let mod_cfgs = fs::read_to_string(&lib_path)
        .map(|s| extract_mod_cfgs(&s))
        .unwrap_or_default();

    for m in spec.modules {
        let src = m.read_sources(&src_root)?;
        let api = parse_module_api(&src);
        if api.is_empty() {
            continue;
        }
        let _ = writeln!(
            out,
            "\n### `{}` (`{}/{}`)\n",
            m.title, spec.src_root, m.display_path
        );
        if let Some(short_mod) = m.title.strip_prefix(&format!("{}::", spec.crate_name)) {
            if let Some(cfgs) = mod_cfgs.get(short_mod) {
                let _ = writeln!(out, "> Gated by `{}`.\n", cfgs.join(" "));
            }
        }
        render_module_body(&mut out, &api);
    }

    Ok(out)
}

pub(super) fn render_module_body(out: &mut String, api: &ModuleApi) {
    if !api.consts.is_empty() || !api.types.is_empty() {
        out.push_str("```rust\n");
        for c in &api.consts {
            write_doc_and_cfgs(out, "", c.doc.as_deref(), &c.cfgs);
            let _ = writeln!(out, "{}", c.sig);
        }
        for t in &api.types {
            write_doc_and_cfgs(out, "", t.doc.as_deref(), &t.cfgs);
            let _ = writeln!(out, "{}", t.sig);
        }
        out.push_str("```\n\n");
    }

    for item in &api.items {
        let _ = writeln!(out, "#### `{}` ({})\n", item.name, item.kind);
        out.push_str("```rust\n");
        write_doc_and_cfgs(out, "", item.doc.as_deref(), &item.cfgs);
        for derive_attr in &item.derives {
            let _ = writeln!(out, "{derive_attr}");
        }
        out.push_str(&item.body);
        if !item.body.ends_with('\n') {
            out.push('\n');
        }
        if !item.trait_impls.is_empty() {
            for ti in &item.trait_impls {
                let _ = writeln!(out, "// {ti}");
            }
        }
        if !item.impl_consts.is_empty() || !item.impl_fns.is_empty() {
            let _ = writeln!(out, "\nimpl {} {{", item.name);
            for c in &item.impl_consts {
                write_doc_and_cfgs(out, "    ", c.doc.as_deref(), &c.cfgs);
                let _ = writeln!(out, "    {}", c.sig);
            }
            for f in &item.impl_fns {
                write_doc_and_cfgs(out, "    ", f.doc.as_deref(), &f.cfgs);
                let _ = writeln!(out, "    {};", f.sig);
            }
            out.push_str("}\n");
        }
        out.push_str("```\n\n");
    }

    if !api.free_fns.is_empty() {
        out.push_str("#### Free Functions\n\n```rust\n");
        for f in &api.free_fns {
            write_doc_and_cfgs(out, "", f.doc.as_deref(), &f.cfgs);
            let _ = writeln!(out, "{};", f.sig);
        }
        out.push_str("```\n\n");
    }

    for (sub_name, sub_api) in &api.sub_modules {
        if sub_api.is_empty() {
            continue;
        }
        let _ = writeln!(out, "#### Submodule `pub mod {sub_name}`\n");
        render_module_body(out, sub_api);
    }
}

pub(super) fn write_doc_and_cfgs(
    out: &mut String,
    indent: &str,
    doc: Option<&str>,
    cfgs: &[String],
) {
    if let Some(d) = doc {
        let _ = writeln!(out, "{indent}/// {d}");
    }
    for cfg in cfgs {
        let _ = writeln!(out, "{indent}{cfg}");
    }
}
