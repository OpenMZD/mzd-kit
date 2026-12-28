// SPDX-License-Identifier: GPL-3.0-or-later
//! Item-level Rust public API parser for `rust_sdk_doc`.

use super::lexer::{
    collapse_ws, find_matching_delim, find_stmt_end_or_brace, find_top_level_comma, is_fn_prefix,
    is_pub_root, parse_ident, skip_item, skip_ws_and_plain_comments, starts_with_kw,
    strip_comments_in_snippet, PendingMeta,
};
use super::{write_doc_and_cfgs, ModuleApi, PubConst, PubFn, PubItemBlock, PubTypeAlias};
use std::collections::BTreeMap;
use std::fmt::Write as _;

struct DeferredImpl {
    target_ty: String,
    consts: Vec<PubConst>,
    fns: Vec<PubFn>,
    traits: Vec<String>,
}

struct ModuleParser<'a> {
    src: &'a str,
    api: ModuleApi,
    item_index: BTreeMap<String, usize>,
    deferred_impls: Vec<DeferredImpl>,
    meta: PendingMeta,
}

impl<'a> ModuleParser<'a> {
    fn new(src: &'a str) -> Self {
        Self {
            src,
            api: ModuleApi::default(),
            item_index: BTreeMap::new(),
            deferred_impls: Vec::new(),
            meta: PendingMeta::default(),
        }
    }

    fn parse(mut self) -> ModuleApi {
        let mut pos = 0usize;
        while pos < self.src.len() {
            pos = skip_ws_and_plain_comments(self.src, pos);
            if pos >= self.src.len() {
                break;
            }
            pos = self.step_item(pos);
        }

        for imp in self.deferred_impls {
            if let Some(&idx) = self.item_index.get(&imp.target_ty) {
                self.api.items[idx].impl_consts.extend(imp.consts);
                self.api.items[idx].impl_fns.extend(imp.fns);
                self.api.items[idx].trait_impls.extend(imp.traits);
            }
        }
        self.api
    }

    fn step_item(&mut self, pos: usize) -> usize {
        let rest = &self.src[pos..];

        // Outer doc comment `///`
        if rest.starts_with("///") && !rest.starts_with("////") {
            let line_end = rest.find('\n').map_or(self.src.len(), |n| pos + n);
            self.meta.push_doc(&self.src[pos + 3..line_end]);
            return if line_end < self.src.len() {
                line_end + 1
            } else {
                self.src.len()
            };
        }

        // Attribute `#[...]` or inner `#![...]`
        if rest.starts_with("#![") {
            let close = find_matching_delim(self.src, pos + 2, b'[', b']');
            return (close + 1).min(self.src.len());
        }
        if rest.starts_with("#[") {
            let close = find_matching_delim(self.src, pos + 1, b'[', b']');
            let end = (close + 1).min(self.src.len());
            self.meta.push_attr(&self.src[pos..end]);
            return end;
        }

        // Skip entire `#[cfg(test)]` item/module.
        if self.meta.is_cfg_test {
            self.meta.clear();
            return skip_item(self.src, pos);
        }

        if starts_with_kw(rest, "impl")
            || (starts_with_kw(rest, "unsafe")
                && starts_with_kw(rest["unsafe".len()..].trim_start(), "impl"))
        {
            return self.parse_impl_block(pos);
        }

        // Non-public items (including `pub(crate)`, `use`, `fn`, `struct`, `const _: () = ...`, macros)
        if !is_pub_root(rest) {
            self.meta.clear();
            return skip_item(self.src, pos);
        }

        self.parse_pub_item(pos)
    }

    fn parse_impl_block(&mut self, pos: usize) -> usize {
        let m = self.meta.take();
        let (brace_pos, delim) = find_stmt_end_or_brace(self.src, pos);
        if delim != Some(b'{') {
            return skip_item(self.src, pos);
        }
        let close = find_matching_delim(self.src, brace_pos, b'{', b'}');
        let header = collapse_ws(&self.src[pos..brace_pos]);
        let body = &self.src[brace_pos + 1..close];
        if let Some((target_ty, trait_note)) = parse_impl_target(&header) {
            if let Some(note) = trait_note {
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
            } else {
                let (consts, fns) = parse_impl_members(body, &m.cfgs);
                if !consts.is_empty() || !fns.is_empty() {
                    self.deferred_impls.push(DeferredImpl {
                        target_ty,
                        consts,
                        fns,
                        traits: Vec::new(),
                    });
                }
            }
        }
        (close + 1).min(self.src.len())
    }

    fn parse_pub_item(&mut self, pos: usize) -> usize {
        let after_pub = self.src[pos + "pub".len()..].trim_start();

        // Skip `pub use ...;` re-exports (they're documented in their defining modules).
        if starts_with_kw(after_pub, "use") {
            self.meta.clear();
            return skip_item(self.src, pos);
        }

        // `pub mod foo { ... }` (inline public submodule like `pub mod tlv_tags`)
        if starts_with_kw(after_pub, "mod") {
            return self.parse_pub_mod(pos, after_pub);
        }

        let m = self.meta.take();

        if is_pub_const_item(after_pub) {
            return self.parse_pub_const(pos, m);
        }
        if starts_with_kw(after_pub, "type") {
            let (end, _) = find_stmt_end_or_brace(self.src, pos);
            let sig = format!("{};", collapse_ws(&self.src[pos..end]));
            self.api.types.push(PubTypeAlias {
                cfgs: m.cfgs,
                doc: m.doc_first_line,
                sig,
            });
            return (end + 1).min(self.src.len());
        }
        if is_fn_prefix(after_pub) {
            return self.parse_pub_free_fn(pos, m);
        }
        if starts_with_kw(after_pub, "struct") {
            return self.parse_pub_struct(pos, after_pub, m);
        }
        if starts_with_kw(after_pub, "enum") {
            return self.parse_pub_enum(pos, after_pub, m);
        }
        if starts_with_kw(after_pub, "trait") {
            return self.parse_pub_trait(pos, after_pub, m);
        }

        skip_item(self.src, pos)
    }

    fn parse_pub_mod(&mut self, pos: usize, after_pub: &str) -> usize {
        let mod_name = parse_ident(after_pub["mod".len()..].trim_start()).to_string();
        let (end, delim) = find_stmt_end_or_brace(self.src, pos);
        self.meta.clear();
        if delim == Some(b'{') {
            let close = find_matching_delim(self.src, end, b'{', b'}');
            let sub = parse_module_api(&self.src[end + 1..close]);
            if !sub.is_empty() {
                self.api.sub_modules.push((mod_name, sub));
            }
            (close + 1).min(self.src.len())
        } else {
            (end + 1).min(self.src.len())
        }
    }

    fn parse_pub_const(&mut self, pos: usize, m: PendingMeta) -> usize {
        let (end, delim) = find_stmt_end_or_brace(self.src, pos);
        let next_pos = if delim == Some(b';') {
            end + 1
        } else {
            skip_item(self.src, pos)
        };
        let sig = format_pub_const(&self.src[pos..end.min(self.src.len())]);
        self.api.consts.push(PubConst {
            cfgs: m.cfgs,
            doc: m.doc_first_line,
            sig,
        });
        next_pos
    }

    fn parse_pub_free_fn(&mut self, pos: usize, m: PendingMeta) -> usize {
        let (end, delim) = find_stmt_end_or_brace(self.src, pos);
        let sig = collapse_ws(&self.src[pos..end]);
        self.api.free_fns.push(PubFn {
            cfgs: m.cfgs,
            doc: m.doc_first_line,
            sig,
        });
        advance_after_fn(self.src, end, delim)
    }

    fn parse_pub_struct(&mut self, pos: usize, after_pub: &str, m: PendingMeta) -> usize {
        let name = parse_ident(after_pub["struct".len()..].trim_start()).to_string();
        let (end, delim) = find_stmt_end_or_brace(self.src, pos);
        let (body, next_pos) = match delim {
            Some(b';') => (format!("{};", collapse_ws(&self.src[pos..end])), end + 1),
            Some(b'{') => {
                let close = find_matching_delim(self.src, end, b'{', b'}');
                let header = collapse_ws(&self.src[pos..end]);
                let fields_str = format_struct_fields(&self.src[end + 1..close]);
                let rendered = if fields_str.is_empty() {
                    format!("{header} {{}}")
                } else {
                    format!("{header} {{\n{fields_str}}}")
                };
                (rendered, (close + 1).min(self.src.len()))
            }
            _ => (collapse_ws(&self.src[pos..end]), self.src.len()),
        };
        self.push_item(name, "struct", m.cfgs, m.derives, m.doc_first_line, body);
        next_pos
    }

    fn parse_pub_enum(&mut self, pos: usize, after_pub: &str, m: PendingMeta) -> usize {
        let name = parse_ident(after_pub["enum".len()..].trim_start()).to_string();
        let (end, delim) = find_stmt_end_or_brace(self.src, pos);
        let (body, next_pos) = if delim == Some(b'{') {
            let close = find_matching_delim(self.src, end, b'{', b'}');
            let header = collapse_ws(&self.src[pos..end]);
            let variants_str = format_enum_variants(&self.src[end + 1..close]);
            let rendered = format!("{header} {{\n{variants_str}}}");
            (rendered, (close + 1).min(self.src.len()))
        } else {
            (collapse_ws(&self.src[pos..end]), skip_item(self.src, pos))
        };
        self.push_item(name, "enum", m.cfgs, m.derives, m.doc_first_line, body);
        next_pos
    }

    fn parse_pub_trait(&mut self, pos: usize, after_pub: &str, m: PendingMeta) -> usize {
        let name = parse_ident(after_pub["trait".len()..].trim_start()).to_string();
        let (end, delim) = find_stmt_end_or_brace(self.src, pos);
        let (body, next_pos) = if delim == Some(b'{') {
            let close = find_matching_delim(self.src, end, b'{', b'}');
            let header = collapse_ws(&self.src[pos..end]);
            let methods_str = format_trait_body(&self.src[end + 1..close]);
            let rendered = format!("{header} {{\n{methods_str}}}");
            (rendered, (close + 1).min(self.src.len()))
        } else {
            (collapse_ws(&self.src[pos..end]), skip_item(self.src, pos))
        };
        self.push_item(name, "trait", m.cfgs, Vec::new(), m.doc_first_line, body);
        next_pos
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
}

pub(super) fn parse_module_api(src: &str) -> ModuleApi {
    ModuleParser::new(src).parse()
}

fn is_pub_const_item(after_pub: &str) -> bool {
    starts_with_kw(after_pub, "const")
        && !starts_with_kw(after_pub["const".len()..].trim_start(), "fn")
        && !starts_with_kw(after_pub["const".len()..].trim_start(), "unsafe")
}

fn advance_after_fn(src: &str, end: usize, delim: Option<u8>) -> usize {
    match delim {
        Some(b'{') => (find_matching_delim(src, end, b'{', b'}') + 1).min(src.len()),
        Some(b';') => (end + 1).min(src.len()),
        _ => src.len(),
    }
}

fn format_pub_const(raw: &str) -> String {
    // Keep concise single-line scalar values (e.g. `= 1 << 2`, `= 64`, `= "MZD_RUN_DIR"`),
    // and elide multi-line arrays / raw shader strings (`pub const NAME: Type;`).
    if let Some((lhs, rhs)) = raw.split_once('=') {
        let lhs_clean = collapse_ws(lhs);
        let rhs_trim = rhs.trim();
        let is_short_scalar = !rhs_trim.contains('\n')
            && !rhs_trim.starts_with("&[")
            && !rhs_trim.starts_with('[')
            && !rhs_trim.starts_with("r#")
            && rhs_trim.len() <= 48;
        if is_short_scalar {
            format!("{lhs_clean} = {rhs_trim};")
        } else {
            format!("{lhs_clean};")
        }
    } else {
        format!("{};", collapse_ws(raw))
    }
}

/// Parse an `impl` header into `(TargetTypeName, Option<NotableTraitSummary>)`.
/// Surfaces high-signal trait impls (`AsRawFd`, `DrmMasterControl`, `TryFrom<...>`, manual `Default`)
/// while omitting noisy internal trait impls (`Display`, `Drop`, `Error`, etc.).
fn parse_impl_target(header: &str) -> Option<(String, Option<String>)> {
    let rest = header.strip_prefix("unsafe ").unwrap_or(header);
    let rest = rest.strip_prefix("impl")?.trim_start();
    // Skip optional generic `<...>` on `impl<...>`
    let after_gen = if rest.starts_with('<') {
        let mut depth = 0usize;
        let mut idx = 0usize;
        for (i, ch) in rest.char_indices() {
            match ch {
                '<' => depth += 1,
                '>' => {
                    depth = depth.saturating_sub(1);
                    if depth == 0 {
                        idx = i + 1;
                        break;
                    }
                }
                _ => {}
            }
        }
        rest[idx..].trim_start()
    } else {
        rest
    };

    if let Some((trait_part, for_part)) = after_gen.split_once(" for ") {
        let trait_clean = trait_part.trim();
        let target_base = extract_type_ident(for_part.trim())?;
        // Strip module prefix only before any `<...>` generic list (e.g. `core::convert::TryFrom<u8>` -> `TryFrom<u8>`).
        let (short_base, short_trait) = match trait_clean.find('<') {
            Some(lt) => {
                let base = trait_clean[..lt].trim();
                let sb = base.rsplit("::").next().unwrap_or(base);
                (sb, format!("{sb}{}", &trait_clean[lt..]))
            }
            None => {
                let sb = trait_clean.rsplit("::").next().unwrap_or(trait_clean);
                (sb, sb.to_string())
            }
        };
        if matches!(
            short_base,
            "AsRawFd" | "DrmMasterControl" | "TryFrom" | "Default"
        ) {
            return Some((
                target_base.to_string(),
                Some(format!("impl {short_trait} for {target_base}")),
            ));
        }
        return None;
    }

    let target_base = extract_type_ident(after_gen)?;
    Some((target_base.to_string(), None))
}

fn extract_type_ident(s: &str) -> Option<&str> {
    let trimmed = s.trim_start();
    let base = trimmed
        .split(|c: char| !c.is_ascii_alphanumeric() && c != '_' && c != ':')
        .next()?;
    let ident = base.rsplit("::").next()?;
    if ident.is_empty() {
        None
    } else {
        Some(ident)
    }
}

fn consume_doc_or_attr(body: &str, pos: usize, meta: &mut PendingMeta) -> Option<usize> {
    let rest = &body[pos..];
    if rest.starts_with("///") && !rest.starts_with("////") {
        let line_end = rest.find('\n').map_or(body.len(), |n| pos + n);
        meta.push_doc(&body[pos + 3..line_end]);
        return Some(if line_end < body.len() {
            line_end + 1
        } else {
            body.len()
        });
    }
    if rest.starts_with("#[") {
        let close = find_matching_delim(body, pos + 1, b'[', b']');
        let end = (close + 1).min(body.len());
        meta.push_attr(&body[pos..end]);
        return Some(end);
    }
    None
}

fn parse_impl_members(body: &str, outer_cfgs: &[String]) -> (Vec<PubConst>, Vec<PubFn>) {
    let mut consts = Vec::new();
    let mut fns = Vec::new();
    let mut pos = 0usize;
    let mut meta = PendingMeta::default();

    while pos < body.len() {
        pos = skip_ws_and_plain_comments(body, pos);
        if pos >= body.len() {
            break;
        }
        if let Some(next_pos) = consume_doc_or_attr(body, pos, &mut meta) {
            pos = next_pos;
            continue;
        }
        let rest = &body[pos..];
        if meta.is_cfg_test || !is_pub_root(rest) {
            meta.clear();
            pos = skip_item(body, pos);
            continue;
        }
        let mut m = meta.take();
        let mut combined_cfgs = outer_cfgs.to_vec();
        combined_cfgs.append(&mut m.cfgs);

        let after_pub = rest["pub".len()..].trim_start();
        if is_pub_const_item(after_pub) {
            let (end, delim) = find_stmt_end_or_brace(body, pos);
            let sig = format_pub_const(&body[pos..end.min(body.len())]);
            consts.push(PubConst {
                cfgs: combined_cfgs,
                doc: m.doc_first_line,
                sig,
            });
            pos = if delim == Some(b';') {
                (end + 1).min(body.len())
            } else {
                skip_item(body, pos)
            };
            continue;
        }
        if is_fn_prefix(after_pub) {
            let (end, delim) = find_stmt_end_or_brace(body, pos);
            let sig = collapse_ws(&body[pos..end]);
            fns.push(PubFn {
                cfgs: combined_cfgs,
                doc: m.doc_first_line,
                sig,
            });
            pos = advance_after_fn(body, end, delim);
            continue;
        }
        pos = skip_item(body, pos);
    }

    (consts, fns)
}

fn format_struct_fields(body: &str) -> String {
    let mut out = String::new();
    let mut has_private = false;
    let mut pos = 0usize;
    let mut meta = PendingMeta::default();

    while pos < body.len() {
        pos = skip_ws_and_plain_comments(body, pos);
        if pos >= body.len() {
            break;
        }
        if let Some(next_pos) = consume_doc_or_attr(body, pos, &mut meta) {
            pos = next_pos;
            continue;
        }

        // Scan to next top-level comma.
        let field_end = find_top_level_comma(body, pos);
        let raw_field = body[pos..field_end].trim();
        let m = meta.take();
        if !raw_field.is_empty() {
            if is_pub_root(raw_field) {
                write_doc_and_cfgs(&mut out, "    ", m.doc_first_line.as_deref(), &m.cfgs);
                let _ = writeln!(out, "    {},", collapse_ws(raw_field));
            } else {
                has_private = true;
            }
        }
        pos = if field_end < body.len() {
            field_end + 1
        } else {
            body.len()
        };
    }

    if has_private {
        out.push_str("    /* private fields */\n");
    }
    out
}

fn format_enum_variants(body: &str) -> String {
    let mut out = String::new();
    let mut pos = 0usize;
    let mut meta = PendingMeta::default();

    while pos < body.len() {
        pos = skip_ws_and_plain_comments(body, pos);
        if pos >= body.len() {
            break;
        }
        if let Some(next_pos) = consume_doc_or_attr(body, pos, &mut meta) {
            pos = next_pos;
            continue;
        }

        let var_end = find_top_level_comma(body, pos);
        let raw_var = body[pos..var_end].trim();
        let m = meta.take();
        if !raw_var.is_empty() {
            write_doc_and_cfgs(&mut out, "    ", m.doc_first_line.as_deref(), &m.cfgs);
            let cleaned = strip_comments_in_snippet(raw_var);
            let rendered = collapse_ws(&cleaned)
                .replace(", }", " }")
                .replace("( ", "(")
                .replace(", )", ")");
            let _ = writeln!(out, "    {rendered},");
        }
        pos = if var_end < body.len() {
            var_end + 1
        } else {
            body.len()
        };
    }
    out
}

fn format_trait_body(body: &str) -> String {
    let mut out = String::new();
    let mut pos = 0usize;
    let mut meta = PendingMeta::default();

    while pos < body.len() {
        pos = skip_ws_and_plain_comments(body, pos);
        if pos >= body.len() {
            break;
        }
        if let Some(next_pos) = consume_doc_or_attr(body, pos, &mut meta) {
            pos = next_pos;
            continue;
        }
        let m = meta.take();
        let (end, delim) = find_stmt_end_or_brace(body, pos);
        write_doc_and_cfgs(&mut out, "    ", m.doc_first_line.as_deref(), &m.cfgs);
        let _ = writeln!(out, "    {};", collapse_ws(&body[pos..end]));
        pos = advance_after_fn(body, end, delim);
    }
    out
}
