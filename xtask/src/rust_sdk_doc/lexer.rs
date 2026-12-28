// SPDX-License-Identifier: GPL-3.0-or-later
//! Deterministic Rust lexical scanning and delimiter-matching primitives for `rust_sdk_doc`.

#[derive(Default)]
pub(super) struct PendingMeta {
    pub(super) doc_first_line: Option<String>,
    pub(super) cfgs: Vec<String>,
    pub(super) derives: Vec<String>,
    pub(super) is_cfg_test: bool,
}

impl PendingMeta {
    pub(super) fn take(&mut self) -> Self {
        std::mem::take(self)
    }

    pub(super) fn clear(&mut self) {
        self.doc_first_line = None;
        self.cfgs.clear();
        self.derives.clear();
        self.is_cfg_test = false;
    }

    pub(super) fn push_doc(&mut self, line: &str) {
        if self.doc_first_line.is_some() {
            return;
        }
        let trimmed = line.trim();
        if !trimmed.is_empty() {
            self.doc_first_line = Some(trimmed.to_string());
        }
    }

    pub(super) fn push_attr(&mut self, attr: &str) {
        let compact = collapse_ws(attr);
        if compact.contains("cfg(test)") {
            self.is_cfg_test = true;
            return;
        }
        if compact.starts_with("#[cfg(") {
            self.cfgs.push(compact);
        } else if compact.starts_with("#[derive(") {
            self.derives.push(compact);
        }
    }
}

pub(super) fn collapse_ws(s: &str) -> String {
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

/// Skip whitespace & non-doc comments starting at `pos`, returning new byte offset.
pub(super) fn skip_ws_and_plain_comments(src: &str, mut pos: usize) -> usize {
    let bytes = src.as_bytes();
    while pos < bytes.len() {
        if bytes[pos].is_ascii_whitespace() {
            pos += 1;
            continue;
        }
        if bytes[pos] == b'/' && bytes.get(pos + 1) == Some(&b'/') {
            // Keep outer doc comments (`///` except `////`) for metadata parser.
            let is_outer_doc =
                bytes.get(pos + 2) == Some(&b'/') && bytes.get(pos + 3) != Some(&b'/');
            if is_outer_doc {
                break;
            }
            while pos < bytes.len() && bytes[pos] != b'\n' {
                pos += 1;
            }
            continue;
        }
        if bytes[pos] == b'/' && bytes.get(pos + 1) == Some(&b'*') {
            pos = skip_block_comment(bytes, pos);
            continue;
        }
        break;
    }
    pos
}

pub(super) fn skip_block_comment(bytes: &[u8], mut pos: usize) -> usize {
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
    pos
}

fn skip_raw_string(bytes: &[u8], pos: usize) -> Option<usize> {
    let mut p = if bytes[pos] == b'r' {
        pos + 1
    } else if bytes[pos] == b'b' && bytes.get(pos + 1) == Some(&b'r') {
        pos + 2
    } else {
        return None;
    };
    let mut hashes = 0usize;
    while p < bytes.len() && bytes[p] == b'#' {
        hashes += 1;
        p += 1;
    }
    if bytes.get(p) != Some(&b'"') {
        return None;
    }
    p += 1;
    while p < bytes.len() {
        if bytes[p] == b'"' {
            let mut close_h = 0usize;
            while close_h < hashes && bytes.get(p + 1 + close_h) == Some(&b'#') {
                close_h += 1;
            }
            if close_h == hashes {
                return Some(p + 1 + hashes);
            }
        }
        p += 1;
    }
    Some(bytes.len())
}

fn skip_quoted_string(bytes: &[u8], pos: usize) -> Option<usize> {
    let mut p = if bytes[pos] == b'"' {
        pos + 1
    } else if bytes[pos] == b'b' && bytes.get(pos + 1) == Some(&b'"') {
        pos + 2
    } else {
        return None;
    };
    while p < bytes.len() {
        if bytes[p] == b'\\' {
            p += 2;
            continue;
        }
        if bytes[p] == b'"' {
            return Some(p + 1);
        }
        p += 1;
    }
    Some(bytes.len())
}

fn skip_char_literal(bytes: &[u8], pos: usize) -> Option<usize> {
    let p = if bytes[pos] == b'\'' {
        pos + 1
    } else if bytes[pos] == b'b' && bytes.get(pos + 1) == Some(&b'\'') {
        pos + 2
    } else {
        return None;
    };
    if bytes.get(p) == Some(&b'\\') {
        let mut q = p + 2;
        while q < bytes.len() && q < p + 12 && bytes[q] != b'\n' {
            if bytes[q] == b'\'' {
                return Some(q + 1);
            }
            q += 1;
        }
        return None;
    }
    if p + 1 < bytes.len() && bytes[p] != b'\'' && bytes[p] != b'\n' {
        // Decode single UTF-8 char and check if immediately followed by `'`
        let s = std::str::from_utf8(&bytes[p..bytes.len().min(p + 4)]).ok()?;
        let ch = s.chars().next()?;
        let after = p + ch.len_utf8();
        if bytes.get(after) == Some(&b'\'') {
            return Some(after + 1);
        }
    }
    None
}

/// Advance past a Rust string literal (`"..."` or `r#*"..."#*`), char literal, or comment.
/// Returns `Some(next_pos)` if `bytes[pos]` started one of these, otherwise `None`.
pub(super) fn skip_literal_or_comment(bytes: &[u8], pos: usize) -> Option<usize> {
    if pos >= bytes.len() {
        return None;
    }
    if bytes[pos] == b'/' && bytes.get(pos + 1) == Some(&b'/') {
        let mut p = pos + 2;
        while p < bytes.len() && bytes[p] != b'\n' {
            p += 1;
        }
        return Some(p);
    }
    if bytes[pos] == b'/' && bytes.get(pos + 1) == Some(&b'*') {
        return Some(skip_block_comment(bytes, pos));
    }
    skip_raw_string(bytes, pos)
        .or_else(|| skip_quoted_string(bytes, pos))
        .or_else(|| skip_char_literal(bytes, pos))
}

/// Find matching closing delimiter (`}` for `{`, `]` for `[`, `)` for `(`) given `open_pos`.
pub(super) fn find_matching_delim(src: &str, open_pos: usize, open: u8, close: u8) -> usize {
    let bytes = src.as_bytes();
    let mut pos = open_pos + 1;
    let mut depth = 1usize;
    while pos < bytes.len() && depth > 0 {
        if let Some(next) = skip_literal_or_comment(bytes, pos) {
            pos = next;
            continue;
        }
        if bytes[pos] == open {
            depth += 1;
        } else if bytes[pos] == close {
            depth -= 1;
            if depth == 0 {
                return pos;
            }
        }
        pos += 1;
    }
    bytes.len()
}

/// Find next top-level `;` or `{` from `start`, respecting nested `(...)`, `[...]`, strings & comments.
pub(super) fn find_stmt_end_or_brace(src: &str, start: usize) -> (usize, Option<u8>) {
    let bytes = src.as_bytes();
    let mut pos = start;
    let mut paren = 0usize;
    let mut bracket = 0usize;
    while pos < bytes.len() {
        if let Some(next) = skip_literal_or_comment(bytes, pos) {
            pos = next;
            continue;
        }
        match bytes[pos] {
            b'(' => paren += 1,
            b')' => paren = paren.saturating_sub(1),
            b'[' => bracket += 1,
            b']' => bracket = bracket.saturating_sub(1),
            b';' if paren == 0 && bracket == 0 => return (pos, Some(b';')),
            b'{' if paren == 0 && bracket == 0 => return (pos, Some(b'{')),
            _ => {}
        }
        pos += 1;
    }
    (bytes.len(), None)
}

/// Skip a complete item (header + `{ ... }` or `;`) starting at `start`.
pub(super) fn skip_item(src: &str, start: usize) -> usize {
    let (end, kind) = find_stmt_end_or_brace(src, start);
    match kind {
        Some(b';') => end + 1,
        Some(b'{') => {
            let close = find_matching_delim(src, end, b'{', b'}');
            if close < src.len() {
                close + 1
            } else {
                src.len()
            }
        }
        _ => src.len(),
    }
}

pub(super) fn parse_ident(s: &str) -> &str {
    let bytes = s.as_bytes();
    let mut end = 0;
    while end < bytes.len() && (bytes[end].is_ascii_alphanumeric() || bytes[end] == b'_') {
        end += 1;
    }
    &s[..end]
}

pub(super) fn starts_with_kw(s: &str, kw: &str) -> bool {
    if let Some(rest) = s.strip_prefix(kw) {
        rest.is_empty()
            || !rest
                .as_bytes()
                .first()
                .is_some_and(|b| b.is_ascii_alphanumeric() || *b == b'_')
    } else {
        false
    }
}

pub(super) fn is_pub_root(s: &str) -> bool {
    if !starts_with_kw(s, "pub") {
        return false;
    }
    let after_pub = s["pub".len()..].trim_start();
    // Exclude `pub(crate)`, `pub(super)`, `pub(in ...)`
    !after_pub.starts_with('(')
}

pub(super) fn is_fn_prefix(s: &str) -> bool {
    let mut cur = s.trim_start();
    for kw in ["const", "async", "unsafe"] {
        if starts_with_kw(cur, kw) {
            cur = cur[kw.len()..].trim_start();
        }
    }
    starts_with_kw(cur, "fn")
}

pub(super) fn find_top_level_comma(s: &str, start: usize) -> usize {
    let bytes = s.as_bytes();
    let mut pos = start;
    let mut brace = 0usize;
    let mut paren = 0usize;
    let mut bracket = 0usize;
    while pos < bytes.len() {
        if let Some(next) = skip_literal_or_comment(bytes, pos) {
            pos = next;
            continue;
        }
        match bytes[pos] {
            b'{' => brace += 1,
            b'}' => brace = brace.saturating_sub(1),
            b'(' => paren += 1,
            b')' => paren = paren.saturating_sub(1),
            b'[' => bracket += 1,
            b']' => bracket = bracket.saturating_sub(1),
            b',' if brace == 0 && paren == 0 && bracket == 0 => return pos,
            _ => {}
        }
        pos += 1;
    }
    bytes.len()
}

pub(super) fn strip_comments_in_snippet(s: &str) -> String {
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
            pos = skip_block_comment(bytes, pos);
            continue;
        }
        let ch = s[pos..].chars().next().expect("valid utf-8");
        out.push(ch);
        pos += ch.len_utf8();
    }
    out
}
