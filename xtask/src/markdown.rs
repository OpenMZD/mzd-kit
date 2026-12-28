// SPDX-License-Identifier: GPL-3.0-or-later
//! Pure Markdown heading slugging, anchor extraction, and relative link parsing helpers.

use std::collections::{HashMap, HashSet};
use std::path::{Component, Path, PathBuf};

pub(crate) fn is_safe_rel_path(rel: &str) -> bool {
    if rel.is_empty() || rel.starts_with('/') {
        return false;
    }
    let p = Path::new(rel);
    p.components()
        .all(|c| matches!(c, Component::Normal(_) | Component::CurDir))
}

fn strip_heading_markdown(raw: &str) -> String {
    let trimmed = raw.trim();
    // Strip optional ATX closing hash sequence preceded by whitespace.
    let without_closing = {
        let stripped = trimmed.trim_end_matches('#');
        if stripped.len() < trimmed.len()
            && (stripped.is_empty() || stripped.ends_with(char::is_whitespace))
        {
            stripped.trim_end()
        } else {
            trimmed
        }
    };

    // Strip markdown links `[label](url)` -> `label`, inline HTML tags `<...>`, backticks, and
    // emphasis tokens (`**`, `~~`, `*`) while preserving literal contents inside inline code spans
    // (e.g. `` `/var/lib/mzd/guest/<id>/` `` keeps `id`) and underscores inside identifiers.
    let bytes = without_closing.as_bytes();
    let mut out = String::with_capacity(without_closing.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'`' {
            i = push_inline_code_text(without_closing, i, &mut out);
            continue;
        }
        if bytes[i] == b'[' {
            if let Some((label, after_link)) = parse_inline_link_label(without_closing, i) {
                out.push_str(&strip_heading_markdown(&label));
                i = after_link;
                continue;
            }
        }
        if bytes[i] == b'<' {
            if let Some(after_tag) = skip_inline_html_tag(without_closing, i) {
                i = after_tag;
                continue;
            }
        }
        if i + 1 < bytes.len()
            && ((bytes[i] == b'*' && bytes[i + 1] == b'*')
                || (bytes[i] == b'~' && bytes[i + 1] == b'~'))
        {
            i += 2;
            continue;
        }
        if bytes[i] == b'*' {
            i += 1;
            continue;
        }
        let ch = without_closing[i..]
            .chars()
            .next()
            .expect("valid utf-8 boundary");
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn push_inline_code_text(s: &str, start: usize, out: &mut String) -> usize {
    let bytes = s.as_bytes();
    let mut ticks = 0;
    while start + ticks < bytes.len() && bytes[start + ticks] == b'`' {
        ticks += 1;
    }
    let content_start = start + ticks;
    let mut i = content_start;
    while i < bytes.len() {
        if bytes[i] == b'`' {
            let mut close_ticks = 0;
            while i + close_ticks < bytes.len() && bytes[i + close_ticks] == b'`' {
                close_ticks += 1;
            }
            if close_ticks == ticks {
                out.push_str(&s[content_start..i]);
                return i + close_ticks;
            }
            i += close_ticks;
        } else {
            i += 1;
        }
    }
    out.push_str(&s[content_start..]);
    bytes.len()
}

fn skip_inline_html_tag(s: &str, open_lt: usize) -> Option<usize> {
    let rel_close = s[open_lt + 1..].find('>')?;
    let inner = &s[open_lt + 1..open_lt + 1 + rel_close];
    let looks_like_tag = inner
        .chars()
        .next()
        .is_some_and(|c| c.is_ascii_alphabetic() || c == '/');
    looks_like_tag.then_some(open_lt + rel_close + 2)
}

/// Advance past a CommonMark §6.1 inline code span starting at `bytes[start] == b'`'`.
/// If no closing backtick run of identical length exists before EOL, treats the opening run as
/// literal text and returns `start + ticks`.
fn advance_inline_code_span(bytes: &[u8], start: usize) -> usize {
    let mut ticks = 0;
    while start + ticks < bytes.len() && bytes[start + ticks] == b'`' {
        ticks += 1;
    }
    let mut j = start + ticks;
    while j < bytes.len() {
        if bytes[j] == b'`' {
            let mut close_ticks = 0;
            while j + close_ticks < bytes.len() && bytes[j + close_ticks] == b'`' {
                close_ticks += 1;
            }
            j += close_ticks;
            if close_ticks == ticks {
                return j;
            }
        } else {
            j += 1;
        }
    }
    start + ticks
}

fn parse_inline_link_label(s: &str, open_bracket: usize) -> Option<(String, usize)> {
    let bytes = s.as_bytes();
    if bytes.get(open_bracket) != Some(&b'[') {
        return None;
    }
    let mut i = open_bracket + 1;
    let mut depth = 1usize;
    while i < bytes.len() {
        if bytes[i] == b'`' {
            i = advance_inline_code_span(bytes, i);
            continue;
        }
        match bytes[i] {
            b'[' => depth += 1,
            b']' => {
                depth -= 1;
                if depth == 0 {
                    let label = s[open_bracket + 1..i].to_string();
                    if bytes.get(i + 1) != Some(&b'(') {
                        return None;
                    }
                    let end = find_matching_paren(bytes, i + 2)?;
                    return Some((label, end));
                }
            }
            _ => {}
        }
        i += 1;
    }
    None
}

fn find_matching_paren(bytes: &[u8], start: usize) -> Option<usize> {
    let mut j = start;
    let mut paren_depth = 1usize;
    while j < bytes.len() {
        match bytes[j] {
            b'(' => paren_depth += 1,
            b')' => {
                paren_depth -= 1;
                if paren_depth == 0 {
                    return Some(j + 1);
                }
            }
            _ => {}
        }
        j += 1;
    }
    None
}

fn github_slug(heading: &str) -> String {
    let cleaned = strip_heading_markdown(heading);
    let mut slug = String::with_capacity(cleaned.len());
    for ch in cleaned.trim().chars() {
        if ch.is_alphanumeric() || ch == '-' || ch == '_' {
            for lc in ch.to_lowercase() {
                slug.push(lc);
            }
        } else if ch == ' ' {
            slug.push('-');
        }
    }
    slug
}

fn parse_fence_marker(trimmed: &str) -> Option<(u8, usize)> {
    let first = *trimmed.as_bytes().first()?;
    if first != b'`' && first != b'~' {
        return None;
    }
    let count = trimmed.bytes().take_while(|&b| b == first).count();
    if count < 3 {
        return None;
    }
    // CommonMark §4.5: backtick code fence info strings cannot contain backticks
    // (otherwise a line starting with an inline triple-backtick code span like
    // ```` ```code``` see [link](...) ```` would be misparsed as an unclosed fence).
    if first == b'`' && trimmed.as_bytes()[count..].contains(&b'`') {
        return None;
    }
    Some((first, count))
}

fn update_fence_state(active_fence: &mut Option<(u8, usize)>, trimmed: &str) -> bool {
    if let Some((fch, flen)) = *active_fence {
        if let Some((c, n)) = parse_fence_marker(trimmed) {
            if c == fch && n >= flen && trimmed[n..].trim().is_empty() {
                *active_fence = None;
            }
        }
        return true;
    }
    if let Some(fence) = parse_fence_marker(trimmed) {
        *active_fence = Some(fence);
        return true;
    }
    false
}

pub(crate) fn collect_markdown_anchors(md: &str) -> HashSet<String> {
    let mut anchors = HashSet::new();
    let mut counts: HashMap<String, usize> = HashMap::new();
    let mut active_fence: Option<(u8, usize)> = None;

    for line in md.lines() {
        let trimmed = line.trim_start();
        if update_fence_state(&mut active_fence, trimmed) {
            continue;
        }
        if let Some(rest) = trimmed.strip_prefix('#') {
            let hashes = 1 + rest.bytes().take_while(|&b| b == b'#').count();
            let after_hashes = &trimmed[hashes..];
            if hashes <= 6 && after_hashes.starts_with(' ') {
                let base = github_slug(after_hashes.trim());
                if !base.is_empty() {
                    let seen = counts.entry(base.clone()).or_insert(0);
                    let final_slug = if *seen == 0 {
                        base
                    } else {
                        format!("{base}-{}", *seen)
                    };
                    *seen += 1;
                    anchors.insert(final_slug);
                }
            }
        }
        collect_html_anchor_attrs(line, &mut anchors);
    }
    anchors
}

fn collect_html_anchor_attrs(line: &str, anchors: &mut HashSet<String>) {
    // Also collect explicit HTML anchor ids/names if present (e.g. `<a id="foo">`).
    for attr in ["id=\"", "name=\""] {
        let mut search = line;
        while let Some(pos) = search.find(attr) {
            let rest = &search[pos + attr.len()..];
            if let Some(end) = rest.find('"') {
                let val = &rest[..end];
                if !val.is_empty() && !val.contains(char::is_whitespace) {
                    anchors.insert(val.to_string());
                }
                search = &rest[end + 1..];
            } else {
                break;
            }
        }
    }
}

pub(crate) fn extract_markdown_links(md: &str) -> Vec<(usize, String)> {
    let mut links = Vec::new();
    let mut active_fence: Option<(u8, usize)> = None;

    for (idx, line) in md.lines().enumerate() {
        let line_no = idx + 1;
        let trimmed = line.trim_start();
        if update_fence_state(&mut active_fence, trimmed) {
            continue;
        }
        extract_line_links(line, line_no, &mut links);
    }
    links
}

fn extract_line_links(line: &str, line_no: usize, links: &mut Vec<(usize, String)>) {
    let bytes = line.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        // Skip inline code spans (`...`, ``...``, etc.); unclosed backtick runs are literal.
        if bytes[i] == b'`' {
            i = advance_inline_code_span(bytes, i);
            continue;
        }
        if bytes[i] == b'[' {
            if let Some((cleaned, next_i)) = parse_relative_link_at(line, i) {
                if !cleaned.is_empty() && !is_external_link(&cleaned) {
                    links.push((line_no, cleaned));
                }
                i = next_i;
                continue;
            }
        }
        i += 1;
    }
}

fn parse_relative_link_at(line: &str, open_bracket: usize) -> Option<(String, usize)> {
    let bytes = line.as_bytes();
    let mut j = open_bracket + 1;
    let mut depth = 1usize;
    while j < bytes.len() && depth > 0 {
        if bytes[j] == b'`' {
            j = advance_inline_code_span(bytes, j);
            continue;
        }
        match bytes[j] {
            b'[' => depth += 1,
            b']' => depth -= 1,
            _ => {}
        }
        j += 1;
    }
    if depth != 0 || bytes.get(j) != Some(&b'(') {
        return None;
    }
    let target_start = j + 1;
    let after_paren = find_matching_paren(bytes, target_start)?;
    let raw_target = line[target_start..after_paren - 1].trim();
    Some((clean_markdown_link_target(raw_target), after_paren))
}

fn clean_markdown_link_target(raw: &str) -> String {
    let trimmed = raw.trim();
    if let Some(inner) = trimmed.strip_prefix('<') {
        if let Some(end) = inner.find('>') {
            return inner[..end].trim().to_string();
        }
    }
    // Strip optional Markdown link title after whitespace (`path/to/file.md "title"`).
    trimmed.split_whitespace().next().unwrap_or("").to_string()
}

fn is_external_link(target: &str) -> bool {
    let lower = target.to_ascii_lowercase();
    lower.starts_with("http://")
        || lower.starts_with("https://")
        || lower.starts_with("mailto:")
        || lower.starts_with("tel:")
        || lower.starts_with("data:")
        || lower.starts_with("javascript:")
}

pub(crate) fn resolve_repo_relative_path(
    root: &Path,
    source_rel: &Path,
    target_file: &str,
) -> Result<PathBuf, String> {
    if target_file.starts_with('/') {
        return Err(format!(
            "absolute link path `{target_file}` is not portable"
        ));
    }
    let mut stack: Vec<String> = Vec::new();
    if let Some(parent) = source_rel.parent() {
        for comp in parent.components() {
            if let Component::Normal(seg) = comp {
                stack.push(seg.to_string_lossy().into_owned());
            }
        }
    }
    for seg in target_file.split('/') {
        match seg {
            "" | "." => {}
            ".." => {
                if stack.pop().is_none() {
                    return Err(format!(
                        "relative link `{target_file}` escapes repository root"
                    ));
                }
            }
            other => stack.push(other.to_string()),
        }
    }
    let mut resolved = root.to_path_buf();
    for seg in stack {
        resolved.push(seg);
    }
    Ok(resolved)
}
