// SPDX-License-Identifier: GPL-3.0-or-later
//! `syn`-backed item-level Rust public API extractor for `rust_sdk_doc`.

use super::{write_doc_and_cfgs, ModuleApi, PubConst, PubFn, PubItemBlock, PubTypeAlias};
use proc_macro2::{TokenStream, TokenTree};
use quote::ToTokens;
use std::collections::BTreeMap;
use std::fmt::Write as _;
use syn::{
    Attribute, Expr, Fields, ImplItem, Item, ItemImpl, Lit, Meta, TraitItem, Type, Visibility,
};

#[derive(Default)]
struct ItemMeta {
    doc_first_line: Option<String>,
    cfgs: Vec<String>,
    derives: Vec<String>,
    is_cfg_test: bool,
}

struct DeferredImpl {
    target_ty: String,
    consts: Vec<PubConst>,
    fns: Vec<PubFn>,
    traits: Vec<String>,
}

#[derive(Default)]
struct ModuleCollector {
    api: ModuleApi,
    item_index: BTreeMap<String, usize>,
    deferred_impls: Vec<DeferredImpl>,
}

impl ModuleCollector {
    fn visit_items(&mut self, src: &str, items: &[Item]) {
        for item in items {
            match item {
                Item::Impl(imp) => self.visit_impl(src, imp),
                Item::Const(c) if is_pub_root(&c.vis) => {
                    let m = extract_meta(&c.attrs, src);
                    if !m.is_cfg_test {
                        let sig = format_const(src, &c.vis, &c.ty, &c.expr);
                        self.api.consts.push(PubConst {
                            cfgs: m.cfgs,
                            doc: m.doc_first_line,
                            sig,
                        });
                    }
                }
                Item::Type(t) if is_pub_root(&t.vis) => {
                    let m = extract_meta(&t.attrs, src);
                    if !m.is_cfg_test {
                        let sig = format!("{};", collapse_ws(slice_between(src, &t.vis, &t.ty)));
                        self.api.types.push(PubTypeAlias {
                            cfgs: m.cfgs,
                            doc: m.doc_first_line,
                            sig,
                        });
                    }
                }
                Item::Fn(f) if is_pub_root(&f.vis) => {
                    let m = extract_meta(&f.attrs, src);
                    if !m.is_cfg_test {
                        let sig = collapse_ws(slice_between(src, &f.vis, &f.sig));
                        self.api.free_fns.push(PubFn {
                            cfgs: m.cfgs,
                            doc: m.doc_first_line,
                            sig,
                        });
                    }
                }
                Item::Struct(s) if is_pub_root(&s.vis) => {
                    let m = extract_meta(&s.attrs, src);
                    if !m.is_cfg_test {
                        let body = format_struct(src, s);
                        self.push_item(
                            s.ident.to_string(),
                            "struct",
                            m.cfgs,
                            m.derives,
                            m.doc_first_line,
                            body,
                        );
                    }
                }
                Item::Enum(e) if is_pub_root(&e.vis) => {
                    let m = extract_meta(&e.attrs, src);
                    if !m.is_cfg_test {
                        let body = format_enum(src, e);
                        self.push_item(
                            e.ident.to_string(),
                            "enum",
                            m.cfgs,
                            m.derives,
                            m.doc_first_line,
                            body,
                        );
                    }
                }
                Item::Trait(t) if is_pub_root(&t.vis) => {
                    let m = extract_meta(&t.attrs, src);
                    if !m.is_cfg_test {
                        let body = format_trait(src, t);
                        self.push_item(
                            t.ident.to_string(),
                            "trait",
                            m.cfgs,
                            Vec::new(),
                            m.doc_first_line,
                            body,
                        );
                    }
                }
                Item::Mod(m) if is_pub_root(&m.vis) => {
                    let meta = extract_meta(&m.attrs, src);
                    if !meta.is_cfg_test {
                        if let Some((_, sub_items)) = &m.content {
                            let mut sub = ModuleCollector::default();
                            sub.visit_items(src, sub_items);
                            let sub_api = sub.finish();
                            if !sub_api.is_empty() {
                                self.api.sub_modules.push((m.ident.to_string(), sub_api));
                            }
                        }
                    }
                }
                _ => {}
            }
        }
    }

    fn visit_impl(&mut self, src: &str, imp: &ItemImpl) {
        let m = extract_meta(&imp.attrs, src);
        if m.is_cfg_test {
            return;
        }
        let Some(target_ty) = type_base_ident(&imp.self_ty) else {
            return;
        };
        if let Some((_, trait_path, _)) = &imp.trait_ {
            let Some(seg) = trait_path.segments.last() else {
                return;
            };
            let short_base = seg.ident.to_string();
            if !matches!(
                short_base.as_str(),
                "AsRawFd" | "DrmMasterControl" | "TryFrom" | "Default"
            ) {
                return;
            }
            let short_trait = if seg.arguments.is_empty() {
                short_base
            } else {
                format!(
                    "{short_base}{}",
                    collapse_ws(slice_node(src, &seg.arguments))
                )
            };
            let note = format!("impl {short_trait} for {target_ty}");
            let full_note = if m.cfgs.is_empty() {
                note
            } else {
                format!("{} {note}", m.cfgs.join(" "))
            };
            self.deferred_impls.push(DeferredImpl {
                target_ty,
                consts: Vec::new(),
                fns: Vec::new(),
                traits: vec![full_note],
            });
            return;
        }

        let mut consts = Vec::new();
        let mut fns = Vec::new();
        for member in &imp.items {
            match member {
                ImplItem::Const(c) if is_pub_root(&c.vis) => {
                    let mut cm = extract_meta(&c.attrs, src);
                    if !cm.is_cfg_test {
                        let mut cfgs = m.cfgs.clone();
                        cfgs.append(&mut cm.cfgs);
                        consts.push(PubConst {
                            cfgs,
                            doc: cm.doc_first_line,
                            sig: format_const(src, &c.vis, &c.ty, &c.expr),
                        });
                    }
                }
                ImplItem::Fn(f) if is_pub_root(&f.vis) => {
                    let mut fm = extract_meta(&f.attrs, src);
                    if !fm.is_cfg_test {
                        let mut cfgs = m.cfgs.clone();
                        cfgs.append(&mut fm.cfgs);
                        fns.push(PubFn {
                            cfgs,
                            doc: fm.doc_first_line,
                            sig: collapse_ws(slice_between(src, &f.vis, &f.sig)),
                        });
                    }
                }
                _ => {}
            }
        }
        if !consts.is_empty() || !fns.is_empty() {
            self.deferred_impls.push(DeferredImpl {
                target_ty,
                consts,
                fns,
                traits: Vec::new(),
            });
        }
    }

    fn push_item(
        &mut self,
        name: String,
        kind: &'static str,
        cfgs: Vec<String>,
        derives: Vec<String>,
        doc: Option<String>,
        body: String,
    ) {
        let idx = self.api.items.len();
        self.api.items.push(PubItemBlock {
            name: name.clone(),
            kind,
            cfgs,
            derives,
            doc,
            body,
            impl_consts: Vec::new(),
            impl_fns: Vec::new(),
            trait_impls: Vec::new(),
        });
        self.item_index.insert(name, idx);
    }

    fn finish(mut self) -> ModuleApi {
        for imp in self.deferred_impls {
            if let Some(&idx) = self.item_index.get(&imp.target_ty) {
                self.api.items[idx].impl_consts.extend(imp.consts);
                self.api.items[idx].impl_fns.extend(imp.fns);
                self.api.items[idx].trait_impls.extend(imp.traits);
            }
        }
        self.api
    }
}

pub(super) fn parse_module_files(files: &[(String, String)]) -> Result<ModuleApi, String> {
    let mut collector = ModuleCollector::default();
    for (label, src) in files {
        let parsed = syn::parse_file(src).map_err(|e| format!("failed to parse {label}: {e}"))?;
        collector.visit_items(src, &parsed.items);
    }
    Ok(collector.finish())
}

#[cfg(test)]
pub(super) fn parse_module_api(src: &str) -> ModuleApi {
    let parsed = syn::parse_file(src).expect("valid Rust sample");
    let mut collector = ModuleCollector::default();
    collector.visit_items(src, &parsed.items);
    collector.finish()
}

pub(super) fn extract_mod_cfgs(
    label: &str,
    lib_src: &str,
) -> Result<BTreeMap<String, Vec<String>>, String> {
    let parsed = syn::parse_file(lib_src).map_err(|e| format!("failed to parse {label}: {e}"))?;
    let mut map = BTreeMap::new();
    for item in parsed.items {
        if let Item::Mod(m) = item {
            if is_pub_root(&m.vis) {
                let meta = extract_meta(&m.attrs, lib_src);
                if !meta.is_cfg_test && !meta.cfgs.is_empty() {
                    map.insert(m.ident.to_string(), meta.cfgs);
                }
            }
        }
    }
    Ok(map)
}

fn is_pub_root(vis: &Visibility) -> bool {
    matches!(vis, Visibility::Public(_))
}

fn type_base_ident(ty: &Type) -> Option<String> {
    match ty {
        Type::Path(tp) => tp.path.segments.last().map(|s| s.ident.to_string()),
        Type::Group(g) => type_base_ident(&g.elem),
        _ => None,
    }
}

fn extract_meta(attrs: &[Attribute], src: &str) -> ItemMeta {
    let mut meta = ItemMeta::default();
    for attr in attrs {
        if attr.path().is_ident("doc") {
            if meta.doc_first_line.is_none() {
                if let Meta::NameValue(nv) = &attr.meta {
                    if let Expr::Lit(el) = &nv.value {
                        if let Lit::Str(ls) = &el.lit {
                            if let Some(first) =
                                ls.value().lines().map(str::trim).find(|l| !l.is_empty())
                            {
                                meta.doc_first_line = Some(first.to_string());
                            }
                        }
                    }
                }
            }
            continue;
        }
        let compact = collapse_ws(slice_node(src, attr));
        if compact.contains("cfg(test)") {
            meta.is_cfg_test = true;
        } else if compact.starts_with("#[cfg(") {
            meta.cfgs.push(compact);
        } else if compact.starts_with("#[derive(") {
            meta.derives.push(compact);
        }
    }
    meta
}

fn format_const(src: &str, vis: &Visibility, ty: &Type, expr: &Expr) -> String {
    let lhs = collapse_ws(slice_between(src, vis, ty));
    let rhs = slice_node(src, expr).trim();
    let is_short_scalar = !rhs.contains('\n')
        && !rhs.starts_with("&[")
        && !rhs.starts_with('[')
        && !rhs.starts_with("r#")
        && rhs.len() <= 48;
    if is_short_scalar {
        format!("{lhs} = {rhs};")
    } else {
        format!("{lhs};")
    }
}

fn format_struct(src: &str, s: &syn::ItemStruct) -> String {
    match &s.fields {
        Fields::Named(fields) => {
            let start = token_bounds(s.vis.to_token_stream()).map_or(0, |(a, _)| a);
            let brace_start = fields.brace_token.span.open().byte_range().start;
            let header = collapse_ws(&src[start..brace_start]);
            let mut body = String::new();
            let mut has_private = false;
            for f in &fields.named {
                let m = extract_meta(&f.attrs, src);
                if is_pub_root(&f.vis) {
                    write_doc_and_cfgs(&mut body, "    ", m.doc_first_line.as_deref(), &m.cfgs);
                    let field_sig = collapse_ws(slice_between(src, &f.vis, &f.ty));
                    let _ = writeln!(body, "    {field_sig},");
                } else {
                    has_private = true;
                }
            }
            if has_private {
                body.push_str("    /* private fields */\n");
            }
            if body.is_empty() {
                format!("{header} {{}}")
            } else {
                format!("{header} {{\n{body}}}")
            }
        }
        Fields::Unnamed(_) | Fields::Unit => {
            let start = token_bounds(s.vis.to_token_stream()).map_or(0, |(a, _)| a);
            let end = s
                .semi_token
                .map(|semi| semi.span.byte_range().start)
                .or_else(|| token_bounds(s.to_token_stream()).map(|(_, b)| b))
                .unwrap_or(src.len());
            format!("{};", collapse_ws(&src[start..end]))
        }
    }
}

fn format_enum(src: &str, e: &syn::ItemEnum) -> String {
    let start = token_bounds(e.vis.to_token_stream()).map_or(0, |(a, _)| a);
    let brace_start = e.brace_token.span.open().byte_range().start;
    let header = collapse_ws(&src[start..brace_start]);
    let mut variants = String::new();
    for v in &e.variants {
        let m = extract_meta(&v.attrs, src);
        write_doc_and_cfgs(&mut variants, "    ", m.doc_first_line.as_deref(), &m.cfgs);
        let v_start = v.ident.span().byte_range().start;
        let v_end = if let Some((_, expr)) = &v.discriminant {
            token_bounds(expr.to_token_stream()).map_or(v_start, |(_, b)| b)
        } else if !matches!(v.fields, Fields::Unit) {
            token_bounds(v.fields.to_token_stream()).map_or(v_start, |(_, b)| b)
        } else {
            v.ident.span().byte_range().end
        };
        let cleaned = strip_comments(&src[v_start..v_end]);
        let rendered = collapse_ws(&cleaned);
        let _ = writeln!(variants, "    {rendered},");
    }
    format!("{header} {{\n{variants}}}")
}

fn format_trait(src: &str, t: &syn::ItemTrait) -> String {
    let start = token_bounds(t.vis.to_token_stream()).map_or(0, |(a, _)| a);
    let brace_start = t.brace_token.span.open().byte_range().start;
    let header = collapse_ws(&src[start..brace_start]);
    let mut methods = String::new();
    for item in &t.items {
        if let TraitItem::Fn(f) = item {
            let m = extract_meta(&f.attrs, src);
            write_doc_and_cfgs(&mut methods, "    ", m.doc_first_line.as_deref(), &m.cfgs);
            let _ = writeln!(methods, "    {};", collapse_ws(slice_node(src, &f.sig)));
        }
    }
    format!("{header} {{\n{methods}}}")
}

fn token_bounds(ts: TokenStream) -> Option<(usize, usize)> {
    fn visit(stream: TokenStream, bounds: &mut Option<(usize, usize)>) {
        for tt in stream {
            let r = tt.span().byte_range();
            *bounds = Some(match *bounds {
                Some((s, e)) => (s.min(r.start), e.max(r.end)),
                None => (r.start, r.end),
            });
            if let TokenTree::Group(g) = tt {
                visit(g.stream(), bounds);
            }
        }
    }
    let mut bounds = None;
    visit(ts, &mut bounds);
    bounds
}

fn slice_node<'a>(src: &'a str, node: &impl ToTokens) -> &'a str {
    let Some((s, e)) = token_bounds(node.to_token_stream()) else {
        return "";
    };
    src.get(s..e).unwrap_or("")
}

fn slice_between<'a>(src: &'a str, first: &impl ToTokens, last: &impl ToTokens) -> &'a str {
    let Some((s, _)) = token_bounds(first.to_token_stream()) else {
        return "";
    };
    let Some((_, e)) = token_bounds(last.to_token_stream()) else {
        return "";
    };
    src.get(s..e).unwrap_or("")
}

fn collapse_ws(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut prev_space = false;
    for ch in s.chars() {
        if ch.is_whitespace() {
            if !prev_space && !out.is_empty() {
                out.push(' ');
                prev_space = true;
            }
        } else {
            out.push(ch);
            prev_space = false;
        }
    }
    while out.ends_with(' ') {
        out.pop();
    }
    out.replace("( ", "(")
        .replace(", )", ")")
        .replace(" )", ")")
        .replace(", }", " }")
}

fn strip_comments(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = String::with_capacity(s.len());
    let mut pos = 0usize;
    while pos < bytes.len() {
        if bytes[pos] == b'/' && bytes.get(pos + 1) == Some(&b'/') {
            while pos < bytes.len() && bytes[pos] != b'\n' {
                pos += 1;
            }
            continue;
        }
        if bytes[pos] == b'/' && bytes.get(pos + 1) == Some(&b'*') {
            pos += 2;
            let mut depth = 1usize;
            while pos + 1 < bytes.len() && depth > 0 {
                if bytes[pos] == b'/' && bytes[pos + 1] == b'*' {
                    depth += 1;
                    pos += 2;
                } else if bytes[pos] == b'*' && bytes[pos + 1] == b'/' {
                    depth -= 1;
                    pos += 2;
                } else {
                    pos += 1;
                }
            }
            continue;
        }
        let ch = s[pos..].chars().next().expect("valid utf-8");
        out.push(ch);
        pos += ch.len_utf8();
    }
    out
}
